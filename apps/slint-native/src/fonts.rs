// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's type, as the WebView2 renderer has it (`tokens.css` `--font` and
//! its `:lang()` stacks, `@fontsource-variable/inter` 5.3.0).
//!
//! The renderer's Inter Variable 4.001 comes as seven WOFF2 subsets chosen by
//! `unicode-range`; they are converted to TrueType unchanged
//! (`tools/woff2ttf`) and compiled in by `theme.slint`. The Latin subset keeps
//! the family name "Inter Variable"; the others are their own families
//! ("Inter Variable Cyrillic", …) and are registered here as the fallbacks of
//! their scripts, which is how a browser picks a `unicode-range` face. Scripts
//! Inter does not cover fall back to the Windows UI fonts `tokens.css` names
//! for each language.

use slint::fontique_011::fontique::{Collection, FallbackKey, FamilyId, GenericFamily, Script};
use std::sync::OnceLock;

fn ids(c: &mut Collection, names: &[&str]) -> Vec<FamilyId> {
    names.iter().filter_map(|n| c.family_id(n)).collect()
}

fn set(c: &mut Collection, key: impl Into<FallbackKey>, names: &[&str]) {
    let f = ids(c, names);
    if !f.is_empty() {
        c.set_fallbacks(key, f.into_iter());
    }
}

/// Register the fallbacks for the active language (called at start and
/// whenever the language changes).
pub fn apply(locale: &str) {
    let mut c = slint::fontique_011::shared_collection();
    let s = Script::from_str_unchecked;
    // unicode-range: the rest of Inter for Latin, Cyrillic, Greek
    set(&mut c, s("Latn"), &["Inter Variable Latin Ext", "Inter Variable Vietnamese", "Segoe UI Variable Text", "Segoe UI"]);
    set(&mut c, s("Cyrl"), &["Inter Variable Cyrillic", "Inter Variable Cyrillic Ext", "Segoe UI Variable Text", "Segoe UI"]);
    set(&mut c, s("Grek"), &["Inter Variable Greek", "Inter Variable Greek Ext", "Segoe UI Variable Text", "Segoe UI"]);
    // tokens.css :lang() stacks (fontique keeps Farsi's Arabic script apart from Arabic's)
    set(&mut c, s("Arab"), &["Segoe UI Variable Text", "Segoe UI", "Tahoma"]);
    set(&mut c, (s("Arab"), "fa"), &["Segoe UI Variable Text", "Segoe UI", "Tahoma"]);
    set(&mut c, s("Deva"), &["Nirmala UI", "Segoe UI"]);
    set(&mut c, s("Thai"), &["Leelawadee UI", "Segoe UI"]);
    set(&mut c, s("Hang"), &["Malgun Gothic", "Segoe UI"]);
    set(&mut c, s("Hira"), &["Yu Gothic UI", "Meiryo UI", "Segoe UI"]);
    set(&mut c, s("Kana"), &["Yu Gothic UI", "Meiryo UI", "Segoe UI"]);
    // Han: the regional glyphs of the active language
    let han: &[&str] = match locale {
        "ja" => &["Yu Gothic UI", "Meiryo UI", "Segoe UI"],
        "zh-TW" => &["Microsoft JhengHei UI", "Microsoft JhengHei", "Segoe UI"],
        "ko" => &["Malgun Gothic", "Segoe UI"],
        _ => &["Microsoft YaHei UI", "Microsoft YaHei", "Segoe UI"],
    };
    set(&mut c, s("Hani"), han);
    generics(&mut c, locale);
}

/// The system's own `sans-serif` and `system-ui`, kept the first time so a
/// change of language can put them back.
static GENERICS: OnceLock<[Vec<FamilyId>; 2]> = OnceLock::new();

/// Slint asks for the named family and then for the generic `sans-serif` and
/// `system-ui`, before any script fallback: a character the first family
/// lacks is taken from the generic (Arial on Windows). `--font` under
/// `:lang(ar)` / `:lang(fa)` is 'Segoe UI Variable Text', 'Segoe UI', Tahoma,
/// and Segoe UI Variable has no Arabic, so the browser draws Arabic in Segoe
/// UI: those two lead the generics there.
fn generics(c: &mut Collection, locale: &str) {
    let own = GENERICS.get_or_init(|| {
        [c.generic_families(GenericFamily::SansSerif).collect(), c.generic_families(GenericFamily::SystemUi).collect()]
    });
    let lead = if matches!(locale, "ar" | "ar-EG" | "fa") { ids(c, &["Segoe UI", "Tahoma"]) } else { Vec::new() };
    for (g, rest) in [GenericFamily::SansSerif, GenericFamily::SystemUi].into_iter().zip(own) {
        c.set_generic_families(g, lead.iter().chain(rest.iter()).copied());
    }
}

/// The primary family for a language (`--font`): Arabic and Farsi use the
/// Windows UI font for everything, every other language Inter.
pub fn family(locale: &str) -> &'static str {
    match locale {
        "ar" | "ar-EG" | "fa" => "Segoe UI Variable Text",
        _ => "Inter Variable",
    }
}
