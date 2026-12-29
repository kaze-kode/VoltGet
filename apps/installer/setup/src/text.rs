// SPDX-License-Identifier: AGPL-3.0-only
//! What the window says, worded from what the installer reports.
//!
//! The Tauri page did this in JavaScript (`ui/app.js`: `describe`,
//! `engineFailure`, `folderMessage`, `conflictMessage`, `bytes`, `percent`,
//! `ltr`); the Slint window does it here, from the same catalogs
//! (`ui/locales`, compiled into the engine: `voltget_installer::lang`). Rust
//! still sends only codes and facts across; every sentence is a catalog's.

use voltget_installer::existing::Decision;
use voltget_installer::lang::{self, Language};
use voltget_installer::scope::{FolderProblem, Scope};
use voltget_installer::txn::ErrorKind;

use crate::flow::Failure;

/// The chosen language's catalog, with English behind it.
#[derive(Clone, Copy)]
pub struct Words(pub Language);

impl Words {
    pub fn tag(&self) -> &'static str {
        self.0.tag
    }

    /// `t(key)`: the catalog's text, else English, else the key.
    pub fn t(&self, key: &str) -> String {
        rtl_base(lang::rtl(self.0), lang::text(self.0, key))
    }

    /// `t(key, params)`: `{name}` placeholders filled; an unknown one stays.
    pub fn tp(&self, key: &str, params: &[(&str, String)]) -> String {
        fill(&self.t(key), params)
    }

    /// Whether the catalogs have this key (`has`).
    pub fn has(&self, key: &str) -> bool {
        lang::text(lang::ENGLISH, key) != key
    }

    /// A number in this language's digits and separators (`Intl.NumberFormat`).
    pub fn num(&self, n: f64, digits: usize) -> String {
        number(n, self.tag(), digits)
    }

    /// A whole percentage, where Intl puts the sign (`percent`).
    pub fn percent(&self, p: f64) -> String {
        let n = self.num(p.floor().clamp(0.0, 100.0), 0);
        match self.tag() {
            "fr" => format!("{n}\u{202F}%"),
            "de" | "ru" | "es" => format!("{n}\u{00A0}%"),
            "tr" => format!("%{n}"),
            "ar" => format!("{n}\u{200E}%\u{200E}"),
            "fa" => format!("{n}٪"),
            _ => format!("{n}%"),
        }
    }

    /// As VoltGet shows sizes: 1 KB = 1024 B, the language's digits (`bytes`).
    pub fn bytes(&self, n: u64) -> String {
        const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
        let mut v = n as f64;
        let mut i = 0;
        while v >= 1024.0 && i < UNITS.len() - 1 {
            v /= 1024.0;
            i += 1;
        }
        let d = if i == 0 || v >= 100.0 {
            0
        } else if v >= 10.0 {
            1
        } else {
            2
        };
        format!("{} {}", self.num(v, d), UNITS[i])
    }

    // ── what the installer reports, in words ──

    /// `folderMessage`.
    pub fn folder(&self, p: Option<&FolderProblem>) -> String {
        let Some(p) = p else { return self.t("folder.unusable") };
        match p {
            FolderProblem::InvalidCharacter { component } => self.tp("folder.invalid_character", &[("name", ltr(component))]),
            FolderProblem::ReservedName { component } => self.tp("folder.reserved_name", &[("name", ltr(component))]),
            FolderProblem::BadComponent { component } if component.is_empty() => self.t("folder.empty_component"),
            FolderProblem::BadComponent { component } => self.tp("folder.bad_component", &[("name", ltr(component))]),
            FolderProblem::TooLong { max } => self.tp("folder.too_long", &[("max", self.num(*max as f64, 0))]),
            FolderProblem::NotLocalPath => self.tp("folder.not_local_path", &[("example", ltr(r"C:\Apps\VoltGet"))]),
            FolderProblem::InsideUserProfile => self.tp("folder.inside_user_profile", &[("example", ltr(r"C:\Program Files\VoltGet"))]),
            other => {
                let key = format!("folder.{}", problem_kind(other));
                if self.has(&key) {
                    self.t(&key)
                } else {
                    self.t("folder.unusable")
                }
            }
        }
    }

    /// `conflictMessage`.
    pub fn conflict(&self, d: Option<&Decision>) -> String {
        match d {
            Some(Decision::Downgrade { installed }) => self.tp("fail.conflict.downgrade", &[("version", ltr(installed))]),
            Some(Decision::OtherScope { installed: Scope::Machine, .. }) => self.t("fail.conflict.machine"),
            Some(Decision::OtherScope { installed: Scope::User, .. }) => self.t("fail.conflict.user"),
            _ => self.t("fail.conflict.changed"),
        }
    }

    /// `engineFailure`: an engine error (txn.rs `ErrorKind`).
    pub fn engine(&self, e: &ErrorKind) -> Said {
        let k = |title: &str, text: &str| Said { title: self.t(title), message: self.t(text), quiet: false, technical: false };
        let tech = |title: &str, text: &str| Said { technical: true, ..k(title, text) };
        match e {
            ErrorKind::Cancelled => Said { quiet: true, ..k("fail.cancelled.title", "fail.cancelled.text") },
            ErrorKind::Folder { problem } => Said { title: self.t("fail.folder.title"), message: self.folder(Some(problem)), quiet: false, technical: false },
            ErrorKind::Unsafe => k("fail.folder.title", "folder.unsafe"),
            ErrorKind::DiskSpace { needed, free } if *needed > 0 => Said {
                title: self.t("fail.disk.title"),
                message: self.tp("fail.disk.text", &[("needed", ltr(&self.bytes(*needed))), ("free", ltr(&self.bytes(*free)))]),
                quiet: false,
                technical: false,
            },
            ErrorKind::DiskSpace { .. } => k("fail.disk.title", "fail.disk.text_unknown"),
            ErrorKind::Payload => k("fail.payload.title", "fail.payload.text"),
            ErrorKind::AccessDenied => tech("fail.access.title", "fail.access.text"),
            ErrorKind::InUse => tech("fail.in_use.title", "fail.in_use.text"),
            ErrorKind::Registry | ErrorKind::Shortcut => tech("fail.settings.title", "fail.settings.text"),
            ErrorKind::Verify => tech("fail.verify.title", "fail.verify.text"),
            ErrorKind::Journal => tech("fail.journal.title", "fail.journal.text"),
            ErrorKind::Conflict => k("fail.conflict.title", "fail.conflict.changed"),
            ErrorKind::Elevation => tech("fail.other.title", "fail.elevation_lost.text"),
            ErrorKind::Io | ErrorKind::Internal => tech("fail.other.title", "fail.other.text"),
        }
    }

    /// `describe`: a failure (flow.rs `Failure`).
    pub fn describe(&self, f: &Failure, update: bool) -> Said {
        let plain = |title: String, message: String| Said { title, message, quiet: false, technical: false };
        match f {
            Failure::Conflict { decision } => plain(self.t("fail.conflict.title"), self.conflict(Some(decision))),
            Failure::ElsewhereInstalled => plain(self.t("fail.conflict.title"), self.t("fail.conflict.elsewhere")),
            Failure::Folder { problem } => plain(self.t("fail.folder.title"), self.folder(Some(problem))),
            Failure::Unregistered => plain(self.t("fail.folder.title"), self.t("folder.unregistered")),
            Failure::NotStarted { why } => {
                let key = format!("fail.{why}.text");
                plain(
                    self.t(if update { "fail.not_started_update.title" } else { "fail.not_started.title" }),
                    if self.has(&key) { self.t(&key) } else { self.t("fail.not_started.text") },
                )
            }
            Failure::ElevationFailed { code } => plain(self.t("fail.elevation.title"), self.tp("fail.elevation.text", &[("code", ltr(&code.to_string()))])),
            Failure::Engine { error } => self.engine(error),
        }
    }
}

/// A failure, worded: a title, the message, and how its details are shown
/// (`quiet`: no "nothing was changed" line; `technical`: the engine's own
/// words are worth showing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub title: String,
    pub message: String,
    pub quiet: bool,
    pub technical: bool,
}

/// A run that reads left to right inside any sentence: a path, a folder
/// name, a version, a size, an error code (VoltGet's own `ltr`).
/// The page was `dir="rtl"` in Arabic and Persian, so every line was laid
/// out right to left; Slint takes a text's direction from its first strong
/// letter instead, so a sentence that starts with a Latin word ("VoltGet …",
/// "Windows …") gets a right-to-left mark first (as the app's `rtl_base`).
/// The catalogs themselves carry no bidi marks (`qa/i18n-check.mjs`).
fn rtl_base(rtl: bool, s: String) -> String {
    if rtl && !first_strong_rtl(&s) && s.chars().any(rtl_letter) {
        format!("\u{200F}{s}")
    } else {
        s
    }
}

/// Whether the first strong letter is right to left (digits are not letters).
fn first_strong_rtl(s: &str) -> bool {
    for c in s.chars() {
        if is_rtl_block(c) {
            if rtl_letter(c) {
                return true;
            }
        } else if c.is_alphabetic() {
            return false;
        }
    }
    false
}

/// R and AL: Hebrew, Arabic, Syriac, Thaana, NKo, Samaritan, Mandaic, their presentation forms.
fn is_rtl_block(c: char) -> bool {
    let u = c as u32;
    (0x0590..=0x08FF).contains(&u) || (0xFB1D..=0xFDFF).contains(&u) || (0xFE70..=0xFEFF).contains(&u) || (0x10800..=0x10FFF).contains(&u) || (0x1E800..=0x1EFFF).contains(&u)
}

/// A strong right-to-left letter: not the Arabic-Indic digits, which are numbers (AN).
fn rtl_letter(c: char) -> bool {
    let u = c as u32;
    is_rtl_block(c) && !(0x0660..=0x0669).contains(&u) && !(0x06F0..=0x06F9).contains(&u)
}

pub fn ltr(s: &str) -> String {
    format!("\u{2066}{s}\u{2069}")
}

/// `{name}` placeholders from `params`; an unknown one is left as it is.
pub fn fill(s: &str, params: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('}') {
            Some(j) if after[..j].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !after[..j].is_empty() => {
                let name = &after[..j];
                match params.iter().find(|(k, _)| *k == name) {
                    Some((_, v)) => out.push_str(v),
                    None => {
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = &after[j + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A folder problem's kind as the catalogs name it (`folder.<kind>`).
fn problem_kind(p: &FolderProblem) -> String {
    serde_json::to_value(p).ok().and_then(|v| v.get("kind").and_then(|k| k.as_str().map(str::to_string))).unwrap_or_default()
}

/// Digits and separators per language (CLDR, as `Intl.NumberFormat` and the
/// app's own i18n.rs give them): decimal, group, Spanish's "no group below
/// five digits", Persian's own digits.
fn number(n: f64, tag: &str, digits: usize) -> String {
    const PERS: [char; 10] = ['۰', '۱', '۲', '۳', '۴', '۵', '۶', '۷', '۸', '۹'];
    let (decimal, group, min2) = match tag {
        "de" | "it" | "nl" | "pt-BR" | "tr" | "vi" => (',', '.', false),
        "es" => (',', '.', true),
        "fr" => (',', '\u{202F}', false),
        "ru" | "uk" => (',', '\u{00A0}', false),
        "fa" => ('٫', '٬', false),
        _ => ('.', ',', false),
    };
    let local = |c: char| match (tag, c.to_digit(10)) {
        ("fa", Some(d)) => PERS[d as usize],
        _ => c,
    };
    let s = format!("{:.*}", digits, n.abs());
    let (int, frac) = match s.split_once('.') {
        Some((a, b)) => (a.to_string(), Some(b.to_string())),
        None => (s, None),
    };
    let len = int.len();
    let mut out = String::new();
    if n < 0.0 {
        out.push('-');
    }
    for (i, ch) in int.chars().enumerate() {
        let left = len - i;
        if i > 0 && left % 3 == 0 && !(min2 && len <= 4) {
            out.push(group);
        }
        out.push(local(ch));
    }
    if let Some(f) = frac {
        out.push(decimal);
        out.extend(f.chars().map(local));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(tag: &str) -> Words {
        Words(lang::by_tag(tag).unwrap())
    }

    #[test]
    fn placeholders_are_filled_and_unknown_ones_kept() {
        assert_eq!(fill("needs {needed}; {free} free", &[("needed", "96 MB".into()), ("free", "41 MB".into())]), "needs 96 MB; 41 MB free");
        assert_eq!(fill("{x} and {y}", &[("x", "1".into())]), "1 and {y}");
        assert_eq!(fill("a { b } {", &[]), "a { b } {");
    }

    #[test]
    fn a_right_to_left_sentence_starting_with_a_latin_word_keeps_its_direction() {
        let fa = w("fa").t("complete.title");
        assert!(fa.starts_with('\u{200F}'), "{fa:?}");
        assert!(!w("fa").t("installing.title").starts_with('\u{200F}'), "it starts with a Persian word");
        assert!(!w("en").t("complete.title").contains('\u{200F}'));
        assert!(!w("ar").t("stop.yes").starts_with('\u{200F}'), "an Arabic sentence needs no mark");
    }

    #[test]
    fn numbers_sizes_and_percentages_follow_the_language() {
        assert_eq!(w("en").bytes(96 * 1024 * 1024), "96.0 MB");
        assert_eq!(w("de").bytes(41 * 1024 * 1024 + 512 * 1024), "41,5 MB");
        assert_eq!(w("en").bytes(512), "512 B");
        assert_eq!(w("en").bytes(1536), "1.50 KB");
        assert_eq!(w("en").num(12345.0, 0), "12,345");
        assert_eq!(w("es").num(1234.0, 0), "1234");
        assert_eq!(w("es").num(12345.0, 0), "12.345");
        assert_eq!(w("en").percent(72.9), "72%");
        assert_eq!(w("fr").percent(72.0), "72\u{202F}%");
        assert_eq!(w("tr").percent(5.0), "%5");
        assert_eq!(w("ar").percent(100.0), "100\u{200E}%\u{200E}");
        assert_eq!(w("fa").percent(42.0), "۴۲٪", "Persian digits and sign, as VoltGet");
        assert_eq!(w("fa").num(12345.5, 1), "۱۲٬۳۴۵٫۵");
    }

    #[test]
    fn every_failure_is_worded_from_the_catalog() {
        let en = w("en");
        let s = en.engine(&ErrorKind::DiskSpace { needed: 96 * 1024 * 1024, free: 41 * 1024 * 1024 });
        assert_eq!(s.title, en.t("fail.disk.title"));
        assert!(s.message.contains("\u{2066}96.0 MB\u{2069}") && s.message.contains("\u{2066}41.0 MB\u{2069}"), "{}", s.message);
        assert!(en.engine(&ErrorKind::Cancelled).quiet);
        assert!(en.engine(&ErrorKind::AccessDenied).technical);
        // every folder problem has words (its own, or the generic line)
        for p in [
            FolderProblem::Empty,
            FolderProblem::NotLocalPath,
            FolderProblem::InvalidCharacter { component: "a|b".into() },
            FolderProblem::ReservedName { component: "CON".into() },
            FolderProblem::BadComponent { component: String::new() },
            FolderProblem::BadComponent { component: "x.".into() },
            FolderProblem::TooLong { max: 240 },
            FolderProblem::DriveRoot,
            FolderProblem::SystemFolder,
            FolderProblem::NeedsAdministrator,
            FolderProblem::MachineLocation,
            FolderProblem::InsideUserProfile,
            FolderProblem::NetworkDrive,
            FolderProblem::RemovableDrive,
            FolderProblem::DriveMissing,
            FolderProblem::ReadOnly,
            FolderProblem::IsAFile,
            FolderProblem::NotEmpty,
        ] {
            let m = en.folder(Some(&p));
            assert!(!m.is_empty() && !m.starts_with("folder.") && !m.contains('{'), "{p:?}: {m}");
            assert_ne!(m, en.t("folder.unusable"), "{p:?} has its own words");
        }
        assert_eq!(en.describe(&Failure::NotStarted { why: "no_such_reason" }, true).title, en.t("fail.not_started_update.title"));
        let d = en.describe(&Failure::Conflict { decision: Decision::Downgrade { installed: "2.0.0".into() } }, false);
        assert!(d.message.contains("\u{2066}2.0.0\u{2069}"), "{}", d.message);
        // Arabic words come from the Arabic catalog
        assert_ne!(w("ar").t("fail.disk.title"), en.t("fail.disk.title"));
    }
}
