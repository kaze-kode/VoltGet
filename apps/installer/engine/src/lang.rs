// SPDX-License-Identifier: AGPL-3.0-only
//! The installer's languages: the sixteen the NSIS installer offered
//! (`apps/desktop/src-tauri/tauri.conf.json`), each with the Windows language
//! id it recorded, and Persian (Farsi), which the native setup adds: VoltGet
//! itself is English, Arabic and Persian first.
//!
//! The setup writes the chosen one as `Software\VoltGet\InstallerLanguage`
//! (the LCID, as text) in the install scope's hive, exactly as the NSIS
//! installer's `NSIS_HOOK_POSTINSTALL` did. VoltGet reads it once, on its first
//! launch, and only when the user has never chosen a language in the app
//! (`firstRunLocale` in the renderer's `i18n/locales.ts`), so an install or
//! update never overrides the app's own language setting.
//!
//! The window's catalogs are `setup/ui/locales/<tag>.json`; their list,
//! `languages.json`, is checked against this table by the setup's tests and
//! `qa/i18n-check.mjs`.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Language {
    /// BCP 47, as the window's catalogs and VoltGet's own locales name it.
    pub tag: &'static str,
    /// The Windows language id the NSIS installer recorded.
    pub lcid: u32,
}

/// In the order the language screen lists them (the NSIS order).
pub const LANGUAGES: [Language; 17] = [
    Language { tag: "en", lcid: 1033 },
    Language { tag: "ar", lcid: 1025 },
    Language { tag: "fr", lcid: 1036 },
    Language { tag: "de", lcid: 1031 },
    Language { tag: "es", lcid: 1034 },
    Language { tag: "pt-BR", lcid: 1046 },
    Language { tag: "it", lcid: 1040 },
    Language { tag: "tr", lcid: 1055 },
    Language { tag: "ru", lcid: 1049 },
    Language { tag: "uk", lcid: 1058 },
    Language { tag: "nl", lcid: 1043 },
    Language { tag: "vi", lcid: 1066 },
    Language { tag: "ja", lcid: 1041 },
    Language { tag: "ko", lcid: 1042 },
    Language { tag: "zh-CN", lcid: 2052 },
    Language { tag: "zh-TW", lcid: 1028 },
    Language { tag: "fa", lcid: 1065 },
];

pub const ENGLISH: Language = LANGUAGES[0];

/// The value VoltGet's first launch reads (`native.rs` installer_language).
pub const VALUE: &str = "InstallerLanguage";

/// The window's catalogs, for what the setup and the uninstaller say in
/// native dialogs (before the window exists, or without one).
pub const CATALOGS: [(&str, &str); 17] = [
    ("en", include_str!("../../setup/ui/locales/en.json")),
    ("ar", include_str!("../../setup/ui/locales/ar.json")),
    ("fr", include_str!("../../setup/ui/locales/fr.json")),
    ("de", include_str!("../../setup/ui/locales/de.json")),
    ("es", include_str!("../../setup/ui/locales/es.json")),
    ("pt-BR", include_str!("../../setup/ui/locales/pt-BR.json")),
    ("it", include_str!("../../setup/ui/locales/it.json")),
    ("tr", include_str!("../../setup/ui/locales/tr.json")),
    ("ru", include_str!("../../setup/ui/locales/ru.json")),
    ("uk", include_str!("../../setup/ui/locales/uk.json")),
    ("nl", include_str!("../../setup/ui/locales/nl.json")),
    ("vi", include_str!("../../setup/ui/locales/vi.json")),
    ("ja", include_str!("../../setup/ui/locales/ja.json")),
    ("ko", include_str!("../../setup/ui/locales/ko.json")),
    ("zh-CN", include_str!("../../setup/ui/locales/zh-CN.json")),
    ("zh-TW", include_str!("../../setup/ui/locales/zh-TW.json")),
    ("fa", include_str!("../../setup/ui/locales/fa.json")),
];

/// `key` in `l`'s catalog, else English's, else the key itself.
pub fn text(l: Language, key: &str) -> String {
    let find = |tag: &str| {
        let (_, src) = CATALOGS.iter().find(|(t, _)| *t == tag)?;
        let map: std::collections::HashMap<String, String> = serde_json::from_str(src).ok()?;
        map.get(key).cloned()
    };
    find(l.tag).or_else(|| find("en")).unwrap_or_else(|| key.to_string())
}

/// Right-to-left: Arabic and Persian.
pub fn rtl(l: Language) -> bool {
    matches!(l.tag, "ar" | "fa")
}

/// The Windows display language, when the installer speaks it.
pub fn display() -> Option<Language> {
    // SAFETY: no arguments; returns the user's UI language id.
    from_langid(unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() })
}

pub fn by_tag(tag: &str) -> Option<Language> {
    LANGUAGES.iter().copied().find(|l| l.tag.eq_ignore_ascii_case(tag))
}

pub fn by_lcid(lcid: u32) -> Option<Language> {
    LANGUAGES.iter().copied().find(|l| l.lcid == lcid)
}

/// `/LANG=`: a tag (`ar`, `pt-BR`) or a decimal LCID (`1025`).
pub fn parse(s: &str) -> Option<Language> {
    let s = s.trim();
    if !s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().ok().and_then(by_lcid);
    }
    by_tag(s)
}

/// The installer language for a Windows display language (a LANGID), the
/// way VoltGet maps a Windows language onto its own (`matchTag`): any Arabic
/// → Arabic, any Portuguese → Portuguese (Brazil), Chinese by script or
/// region. `None` when the installer does not speak it (then: English).
pub fn from_langid(langid: u16) -> Option<Language> {
    let primary = langid & 0x3ff;
    let sub = langid >> 10;
    let tag = match primary {
        0x09 => "en",
        0x01 => "ar",
        0x0c => "fr",
        0x07 => "de",
        0x0a => "es",
        0x16 => "pt-BR",
        0x10 => "it",
        0x1f => "tr",
        0x19 => "ru",
        0x22 => "uk",
        0x13 => "nl",
        0x2a => "vi",
        0x29 => "fa",
        0x11 => "ja",
        0x12 => "ko",
        // Taiwan, Hong Kong, Macao and Hant are Traditional; the rest Simplified.
        0x04 => {
            if matches!(sub, 0x01 | 0x03 | 0x05 | 0x1f) {
                "zh-TW"
            } else {
                "zh-CN"
            }
        }
        _ => return None,
    };
    by_tag(tag)
}

/// The language recorded by an earlier install in `hive`, if any.
pub fn recorded(sys: &crate::sys::System, hive: crate::Hive) -> Option<Language> {
    match sys.reg.get(hive, crate::names::VOLTGET_KEY, VALUE)? {
        crate::RegValue::Sz(s) => s.trim().parse().ok().and_then(by_lcid),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_languages_and_their_windows_ids() {
        // The NSIS installer's ids (installer_tests.rs installer_lcids), in its
        // order, then Persian.
        let ids: Vec<u32> = LANGUAGES.iter().map(|l| l.lcid).collect();
        assert_eq!(ids, [1033, 1025, 1036, 1031, 1034, 1046, 1040, 1055, 1049, 1058, 1043, 1066, 1041, 1042, 2052, 1028, 1065]);
        let mut tags: Vec<&str> = LANGUAGES.iter().map(|l| l.tag).collect();
        tags.sort();
        tags.dedup();
        assert_eq!(tags.len(), 17);
        assert!(rtl(by_tag("fa").unwrap()) && rtl(by_tag("ar").unwrap()) && !rtl(ENGLISH));
    }

    #[test]
    fn windows_display_languages_map_like_voltget_does() {
        assert_eq!(from_langid(0x0409).unwrap().tag, "en");
        assert_eq!(from_langid(0x0c01).unwrap().tag, "ar", "Egyptian Arabic");
        assert_eq!(from_langid(0x0816).unwrap().tag, "pt-BR", "Portugal");
        assert_eq!(from_langid(0x0404).unwrap().tag, "zh-TW");
        assert_eq!(from_langid(0x0c04).unwrap().tag, "zh-TW", "Hong Kong");
        assert_eq!(from_langid(0x7c04).unwrap().tag, "zh-TW", "Hant");
        assert_eq!(from_langid(0x0804).unwrap().tag, "zh-CN");
        assert_eq!(from_langid(0x1004).unwrap().tag, "zh-CN", "Singapore");
        assert_eq!(from_langid(0x0429).unwrap().tag, "fa", "Persian (Iran)");
        assert_eq!(from_langid(0x0415), None, "Polish: the installer has none, so English");
    }

    #[test]
    fn every_catalog_has_exactly_the_english_keys_and_no_empty_text() {
        let en: std::collections::BTreeMap<String, String> = serde_json::from_str(CATALOGS[0].1).unwrap();
        for (l, (tag, src)) in LANGUAGES.iter().zip(CATALOGS) {
            assert_eq!(l.tag, tag, "the catalogs follow the table");
            let c: std::collections::BTreeMap<String, String> = serde_json::from_str(src).unwrap_or_else(|e| panic!("{tag}: {e}"));
            assert_eq!(c.keys().collect::<Vec<_>>(), en.keys().collect::<Vec<_>>(), "{tag}");
            assert!(c.values().all(|v| !v.trim().is_empty()), "{tag}: an empty string");
        }
        let ar = by_tag("ar").unwrap();
        assert!(text(ar, "uninstall.done").contains("VoltGet") && text(ar, "uninstall.done") != text(ENGLISH, "uninstall.done"));
        assert_eq!(text(ar, "no.such.key"), "no.such.key");
    }

    #[test]
    fn lang_arguments_take_a_tag_or_an_lcid_and_nothing_else() {
        assert_eq!(parse("ar"), by_tag("ar"));
        assert_eq!(parse("PT-br").unwrap().tag, "pt-BR");
        assert_eq!(parse("1041").unwrap().tag, "ja");
        for bad in ["", "pl", "1045", "99999999", "en-US", "../en", "ar;rm"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
