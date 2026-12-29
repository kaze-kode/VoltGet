// SPDX-License-Identifier: AGPL-3.0-only
//! The setup's language, on the Rust side.
//!
//! The window speaks every language itself (`ui/locales/<tag>.json`, built
//! into `locales.js`); Rust only decides which one it starts in, records the
//! user's choice for VoltGet (`voltget_installer::lang`), and words the few
//! things Setup says in native dialogs, from the same catalogs.
//!
//! Which language:
//!
//! * interactive: `/LANG=` if given, else the Windows display language when
//!   the installer speaks it, else English; the language screen lets the user
//!   change it, and that choice is recorded;
//! * passive (the in-app updater) and silent: `/LANG=`, else the language the
//!   installed copy recorded; the window (passive) otherwise follows Windows,
//!   and nothing new is recorded.

use voltget_installer::existing;
use voltget_installer::lang::{self, Language};
use voltget_installer::scope::Scope;
use voltget_installer::sys::System;
use voltget_installer::Hive;

use crate::cli::Args;

pub use voltget_installer::lang::text;

/// The language the installed copy (the one an update would replace)
/// recorded, if any.
pub fn recorded(sys: &System) -> Option<Language> {
    let installed = existing::find(sys);
    let i = installed.iter().find(|i| i.scope == Scope::User).or_else(|| installed.first())?;
    lang::recorded(sys, Hive::from(i.scope))
}

/// The language the window starts in.
pub fn initial(sys: &System, args: &Args) -> Language {
    let explicit = args.lang.and_then(lang::by_tag);
    if args.passive {
        return explicit.or_else(|| recorded(sys)).or_else(lang::display).unwrap_or(lang::ENGLISH);
    }
    explicit.or_else(lang::display).unwrap_or(lang::ENGLISH)
}

/// What a passive or silent run records: an explicit or earlier choice only.
pub fn unattended(sys: &System, args: &Args) -> Option<Language> {
    args.lang.and_then(lang::by_tag).or_else(|| recorded(sys))
}

/// What Setup says before its window exists: in `/LANG=`'s language, else
/// the Windows display language's.
pub fn early(args_lang: Option<&'static str>) -> Language {
    args_lang.and_then(lang::by_tag).or_else(lang::display).unwrap_or(lang::ENGLISH)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = include_str!("../ui/locales/languages.json");

    #[test]
    fn the_windows_languages_are_the_engines_and_the_nsis_installers_plus_persian() {
        let list: Vec<serde_json::Value> = serde_json::from_str(LIST).unwrap();
        assert_eq!(list.len(), lang::LANGUAGES.len());
        for (row, l) in list.iter().zip(lang::LANGUAGES) {
            assert_eq!(row["tag"], l.tag);
            assert_eq!(row["lcid"], l.lcid);
            assert_eq!(row["dir"], if lang::rtl(l) { "rtl" } else { "ltr" });
        }
        // The NSIS installer's own list, in its order.
        let conf: serde_json::Value = serde_json::from_str(include_str!("../../../desktop/src-tauri/tauri.conf.json")).unwrap();
        let nsis: Vec<&str> = conf["bundle"]["windows"]["nsis"]["languages"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        let ours: Vec<&str> = list.iter().map(|r| r["nsis"].as_str().unwrap()).collect();
        // Every NSIS language, none dropped, in its order; then Persian, which
        // the native setup adds (VoltGet itself is English, Arabic and Persian first).
        assert_eq!(&ours[..nsis.len()], &nsis[..], "every NSIS language, none dropped");
        assert_eq!(&ours[nsis.len()..], &["Farsi"], "only Persian added");
    }
}
