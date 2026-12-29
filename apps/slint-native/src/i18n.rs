// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's languages, from the same 25 locale files the WebView2 renderer
//! ships (`apps/desktop/src/renderer/src/i18n/locales`), and the same small
//! ICU MessageFormat subset (`i18n/message.ts`):
//!
//! ```text
//!   Plain text {name} interpolation
//!   {count, plural, one {# download} other {# downloads}}
//!   {count, plural, =0 {No downloads} other {…}}
//!   {kind, select, http {HTTP proxy} other {…}}
//! ```
//!
//! `#` inside a plural branch is the number, formatted for the locale. Plural
//! categories follow CLDR's cardinal rules (what `Intl.PluralRules` gives the
//! renderer) for the 25 locales. Apostrophes are ordinary characters.
//!
//! The files are compiled into the executable and only the active language
//! (plus English, the fallback for a missing key) is ever parsed.

use std::collections::HashMap;

/// Every language VoltGet speaks, in the selector's order (`locales.ts`).
pub const SUPPORTED: &[&str] = &[
    "en", "ar-EG", "ar", "fr", "de", "es", "pt-BR", "it", "tr", "ru", "uk", "pl", "nl", "cs", "ro", "el", "fa", "hi", "id",
    "vi", "th", "ja", "ko", "zh-CN", "zh-TW",
];

/// Each language in its own script, as the selector shows it.
pub fn native_name(l: &str) -> &'static str {
    match l {
        "en" => "English",
        "ar-EG" => "العربية (مصر)",
        "ar" => "العربية",
        "fr" => "Français",
        "de" => "Deutsch",
        "es" => "Español",
        "pt-BR" => "Português (Brasil)",
        "it" => "Italiano",
        "tr" => "Türkçe",
        "ru" => "Русский",
        "uk" => "Українська",
        "pl" => "Polski",
        "nl" => "Nederlands",
        "cs" => "Čeština",
        "ro" => "Română",
        "el" => "Ελληνικά",
        "fa" => "فارسی",
        "hi" => "हिन्दी",
        "id" => "Bahasa Indonesia",
        "vi" => "Tiếng Việt",
        "th" => "ไทย",
        "ja" => "日本語",
        "ko" => "한국어",
        "zh-CN" => "简体中文",
        "zh-TW" => "繁體中文",
        _ => "English",
    }
}

macro_rules! locale_files {
    ($($code:literal => $file:literal),* $(,)?) => {
        fn raw(locale: &str) -> Option<&'static str> {
            match locale {
                $($code => Some(include_str!(concat!("../../desktop/src/renderer/src/i18n/locales/", $file))),)*
                _ => None,
            }
        }
    };
}

locale_files! {
    "en" => "en.json", "ar-EG" => "ar-EG.json", "ar" => "ar.json", "fr" => "fr.json", "de" => "de.json",
    "es" => "es.json", "pt-BR" => "pt-BR.json", "it" => "it.json", "tr" => "tr.json", "ru" => "ru.json",
    "uk" => "uk.json", "pl" => "pl.json", "nl" => "nl.json", "cs" => "cs.json", "ro" => "ro.json",
    "el" => "el.json", "fa" => "fa.json", "hi" => "hi.json", "id" => "id.json", "vi" => "vi.json",
    "th" => "th.json", "ja" => "ja.json", "ko" => "ko.json", "zh-CN" => "zh-CN.json", "zh-TW" => "zh-TW.json",
}

/// The direction `dir="auto"` gives a text (UAX #9 P2–P3): right-to-left
/// when its first strong character is Hebrew or Arabic script; a text with
/// no strong character at all is left-to-right.
pub fn first_strong_rtl(s: &str) -> bool {
    for c in s.chars() {
        if is_rtl_block(c) {
            // the Arabic-Indic digits are numbers (AN), not letters
            if !rtl_letter(c) {
                continue;
            }
            return true;
        }
        if c.is_alphabetic() {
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

/// A strong right-to-left character: not the Arabic-Indic digits, which are numbers (AN).
fn rtl_letter(c: char) -> bool {
    let u = c as u32;
    is_rtl_block(c) && !(0x0660..=0x0669).contains(&u) && !(0x06F0..=0x06F9).contains(&u)
}

pub fn is_rtl(l: &str) -> bool {
    matches!(l, "ar" | "ar-EG" | "fa")
}

/// The closest VoltGet locale for one BCP 47 tag (`matchTag` in locales.ts).
pub fn match_tag(tag: &str) -> Option<&'static str> {
    let tag = tag.trim().replace('_', "-");
    let mut parts = tag.split('-').filter(|p| !p.is_empty());
    let lang = parts.next()?.to_ascii_lowercase();
    let sub: Vec<&str> = parts.collect();
    let region = sub
        .iter()
        .find(|p| (p.len() == 2 && p.chars().all(|c| c.is_ascii_alphabetic())) || (p.len() == 3 && p.chars().all(|c| c.is_ascii_digit())))
        .map(|p| p.to_ascii_uppercase());
    let script = sub.iter().find(|p| p.len() == 4 && p.chars().all(|c| c.is_ascii_alphabetic())).map(|p| p.to_ascii_lowercase());
    match lang.as_str() {
        "ar" => Some(if region.as_deref() == Some("EG") { "ar-EG" } else { "ar" }),
        "zh" => Some(match script.as_deref() {
            Some("hant") => "zh-TW",
            Some("hans") => "zh-CN",
            _ if matches!(region.as_deref(), Some("TW" | "HK" | "MO")) => "zh-TW",
            _ => "zh-CN",
        }),
        "pt" => Some("pt-BR"),
        "in" => Some("id"),
        other => SUPPORTED.iter().copied().find(|l| *l == other),
    }
}

/// Windows' preferred UI languages, most preferred first.
#[cfg(windows)]
pub fn system_tags() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let mut count = 0u32;
    let mut len = 0u32;
    // SAFETY: the documented two-call pattern: sizes first, then a buffer of that size.
    unsafe {
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut len) == 0 || len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; len as usize];
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len) == 0 {
            return Vec::new();
        }
        buf.split(|c| *c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }
}

#[cfg(not(windows))]
pub fn system_tags() -> Vec<String> {
    Vec::new()
}

/// The languages VoltGet Setup offers (`voltget_installer::lang::LANGUAGES`:
/// `INSTALLER_LOCALES` in locales.ts, and Persian, which the native setup adds).
const INSTALLER_LOCALES: &[&str] = &["en", "ar", "fr", "de", "es", "pt-BR", "it", "tr", "ru", "uk", "nl", "vi", "ja", "ko", "zh-CN", "zh-TW", "fa"];

/// Whether a stored `language` value means anything (`readPref`): "system"
/// or a supported locale. Anything else is as if nothing were stored.
pub fn stored_pref_valid(v: &str) -> bool {
    v == "system" || SUPPORTED.contains(&v)
}

/// The first launch's language (`firstRunLocale` in locales.ts): the one
/// picked in the installer, then Windows', then English. `explicit` says the
/// installer's choice differs from what following Windows would give, so it
/// is stored as the preference; otherwise the preference is "system".
pub fn first_run(system: &[String], installer: Option<&str>) -> (&'static str, bool) {
    let sys = system.iter().find_map(|t| match_tag(t));
    let Some(inst) = installer.and_then(match_tag) else { return (sys.unwrap_or("en"), false) };
    let Some(sys) = sys else { return (inst, inst != "en") };
    let base = |l: &str| l.split('-').next().unwrap_or(l).to_string();
    if base(inst) == base(sys) {
        return (sys, false);
    }
    if inst == "en" && !INSTALLER_LOCALES.contains(&sys) {
        return (sys, false);
    }
    (inst, true)
}

/// The language picked in VoltGet Setup, as a BCP 47 tag, if an install
/// recorded one: `Software\VoltGet\InstallerLanguage` (an LCID) in this
/// user's hive (a Just-me install), else the machine's (All users).
#[cfg(windows)]
pub fn installer_language() -> Option<String> {
    use windows_sys::Win32::Globalization::LCIDToLocaleName;
    let text = crate::hkcu::get_string(r"Software\VoltGet", "InstallerLanguage").or_else(|| crate::hkcu::get_machine_string(r"Software\VoltGet", "InstallerLanguage"))?;
    let lcid: u32 = text.trim().parse().ok()?;
    let mut name = [0u16; 86];
    // SAFETY: `name` has room for LOCALE_NAME_MAX_LENGTH (85) plus NUL.
    let n = unsafe { LCIDToLocaleName(lcid, name.as_mut_ptr(), name.len() as i32, 0) };
    (n > 1).then(|| String::from_utf16_lossy(&name[..(n as usize - 1)]))
}

#[cfg(not(windows))]
pub fn installer_language() -> Option<String> {
    None
}

/// The locale in effect for a stored `language` preference (`effectiveLocale`).
pub fn effective(pref: Option<&str>, system: &[String]) -> &'static str {
    if let Some(p) = pref.filter(|p| *p != "system") {
        if let Some(l) = SUPPORTED.iter().copied().find(|l| *l == p) {
            return l;
        }
    }
    system.iter().find_map(|t| match_tag(t)).unwrap_or("en")
}

// ── the message format ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Part {
    Text(String),
    Var(String),
    Hash,
    Plural(String, Vec<(String, Vec<Part>)>),
    Select(String, Vec<(String, Vec<Part>)>),
}

fn parse(src: &str) -> Option<Vec<Part>> {
    let chars: Vec<char> = src.chars().collect();
    let (parts, end) = parse_parts(&chars, 0, false)?;
    (end == chars.len()).then_some(parts)
}

fn find(s: &[char], from: usize, c: char) -> Option<usize> {
    s[from..].iter().position(|x| *x == c).map(|p| p + from)
}

fn parse_parts(s: &[char], mut i: usize, in_branch: bool) -> Option<(Vec<Part>, usize)> {
    let mut out = Vec::new();
    let mut text = String::new();
    while i < s.len() {
        let c = s[i];
        if c == '}' {
            if !in_branch {
                return None;
            }
            break;
        }
        if c == '#' && in_branch {
            if !text.is_empty() {
                out.push(Part::Text(std::mem::take(&mut text)));
            }
            out.push(Part::Hash);
            i += 1;
            continue;
        }
        if c == '{' {
            if !text.is_empty() {
                out.push(Part::Text(std::mem::take(&mut text)));
            }
            let close = find(s, i, '}')?;
            let comma = find(s, i, ',');
            if comma.is_none_or(|c| c > close) {
                let name: String = s[i + 1..close].iter().collect::<String>().trim().to_string();
                out.push(Part::Var(name));
                i = close + 1;
                continue;
            }
            let comma = comma?;
            let name: String = s[i + 1..comma].iter().collect::<String>().trim().to_string();
            let rest = find(s, comma + 1, ',')?;
            let kind: String = s[comma + 1..rest].iter().collect::<String>().trim().to_string();
            i = rest + 1;
            let mut branches = Vec::new();
            loop {
                while i < s.len() && s[i].is_whitespace() {
                    i += 1;
                }
                if i >= s.len() {
                    return None;
                }
                if s[i] == '}' {
                    i += 1;
                    break;
                }
                let open = find(s, i, '{')?;
                let key: String = s[i..open].iter().collect::<String>().trim().to_string();
                let (body, j) = parse_parts(s, open + 1, true)?;
                if s.get(j) != Some(&'}') {
                    return None;
                }
                branches.push((key, body));
                i = j + 1;
            }
            if !branches.iter().any(|(k, _)| k == "other") {
                return None;
            }
            out.push(match kind.as_str() {
                "plural" => Part::Plural(name, branches),
                "select" => Part::Select(name, branches),
                _ => return None,
            });
            continue;
        }
        text.push(c);
        i += 1;
    }
    if !text.is_empty() {
        out.push(Part::Text(text));
    }
    Some((out, i))
}

/// A variable's value: a number is formatted for the locale.
#[derive(Clone, Debug)]
pub enum Val {
    S(String),
    N(f64),
}

impl From<&str> for Val {
    fn from(s: &str) -> Self {
        Val::S(s.to_string())
    }
}
impl From<String> for Val {
    fn from(s: String) -> Self {
        Val::S(s)
    }
}
impl From<i64> for Val {
    fn from(n: i64) -> Self {
        Val::N(n as f64)
    }
}
impl From<u64> for Val {
    fn from(n: u64) -> Self {
        Val::N(n as f64)
    }
}
impl From<usize> for Val {
    fn from(n: usize) -> Self {
        Val::N(n as f64)
    }
}
impl From<i32> for Val {
    fn from(n: i32) -> Self {
        Val::N(n as f64)
    }
}

fn render(parts: &[Part], vars: &[(&str, Val)], locale: &str, hash: Option<f64>, out: &mut String) {
    let get = |n: &str| vars.iter().find(|(k, _)| *k == n).map(|(_, v)| v);
    for p in parts {
        match p {
            Part::Text(t) => out.push_str(t),
            Part::Hash => match hash {
                Some(n) => out.push_str(&number(n, locale, 0)),
                None => out.push('#'),
            },
            Part::Var(name) => match get(name) {
                Some(Val::S(s)) => out.push_str(s),
                Some(Val::N(n)) => out.push_str(&number(*n, locale, if n.fract() == 0.0 { 0 } else { 2 })),
                None => {
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
            },
            Part::Plural(name, branches) => {
                let n = match get(name) {
                    Some(Val::N(n)) => *n,
                    Some(Val::S(s)) => s.parse().unwrap_or(0.0),
                    None => 0.0,
                };
                let exact = format!("={}", n);
                let cat = plural(locale, n);
                let b = branches
                    .iter()
                    .find(|(k, _)| *k == exact)
                    .or_else(|| branches.iter().find(|(k, _)| k == cat))
                    .or_else(|| branches.iter().find(|(k, _)| k == "other"));
                if let Some((_, body)) = b {
                    render(body, vars, locale, Some(n), out);
                }
            }
            Part::Select(name, branches) => {
                let v = match get(name) {
                    Some(Val::S(s)) => s.clone(),
                    Some(Val::N(n)) => n.to_string(),
                    None => String::new(),
                };
                let b = branches.iter().find(|(k, _)| *k == v).or_else(|| branches.iter().find(|(k, _)| k == "other"));
                if let Some((_, body)) = b {
                    render(body, vars, locale, hash, out);
                }
            }
        }
    }
}

/// CLDR cardinal plural category of `n` in `locale` (integers and the
/// simple decimal cases VoltGet's strings meet).
pub fn plural(locale: &str, n: f64) -> &'static str {
    let lang = locale.split('-').next().unwrap_or(locale);
    let int = n.fract() == 0.0;
    let i = n.trunc().abs() as u64;
    let m10 = i % 10;
    let m100 = i % 100;
    match lang {
        "ja" | "ko" | "zh" | "th" | "vi" | "id" => "other",
        "fr" | "pt" => {
            if i <= 1 {
                "one"
            } else {
                "other"
            }
        }
        "hi" | "fa" => {
            if i == 0 || n == 1.0 {
                "one"
            } else {
                "other"
            }
        }
        "cs" => {
            if !int {
                "many"
            } else if i == 1 {
                "one"
            } else if (2..=4).contains(&i) {
                "few"
            } else {
                "other"
            }
        }
        "pl" => {
            if !int {
                "other"
            } else if i == 1 {
                "one"
            } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
                "few"
            } else {
                "many"
            }
        }
        "ru" | "uk" => {
            if !int {
                "other"
            } else if m10 == 1 && m100 != 11 {
                "one"
            } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
                "few"
            } else {
                "many"
            }
        }
        "ro" => {
            if int && i == 1 {
                "one"
            } else if !int || i == 0 || (2..=19).contains(&m100) {
                "few"
            } else {
                "other"
            }
        }
        "ar" => {
            if !int {
                "other"
            } else if i == 0 {
                "zero"
            } else if i == 1 {
                "one"
            } else if i == 2 {
                "two"
            } else if (3..=10).contains(&m100) {
                "few"
            } else if (11..=99).contains(&m100) {
                "many"
            } else {
                "other"
            }
        }
        // en, de, nl, it, es, tr, el
        _ => {
            if int && i == 1 {
                "one"
            } else {
                "other"
            }
        }
    }
}

struct NumberStyle {
    decimal: char,
    group: Option<char>,
    /// Digits '0'..'9' replaced by this script's (Arabic-Indic, Persian).
    digits: Option<[char; 10]>,
    /// Grouping only from five digits (es, pl), as Intl does.
    min_grouping_2: bool,
    indian: bool,
}

fn style(locale: &str) -> NumberStyle {
    const ARAB: [char; 10] = ['٠', '١', '٢', '٣', '٤', '٥', '٦', '٧', '٨', '٩'];
    const PERS: [char; 10] = ['۰', '۱', '۲', '۳', '۴', '۵', '۶', '۷', '۸', '۹'];
    let s = |decimal, group, digits, min2| NumberStyle { decimal, group, digits, min_grouping_2: min2, indian: false };
    match locale {
        "de" | "it" | "nl" | "pt-BR" | "tr" | "ro" | "el" | "id" | "vi" => s(',', Some('.'), None, false),
        "es" => s(',', Some('.'), None, true),
        "fr" => s(',', Some('\u{202F}'), None, false),
        "pl" => s(',', Some('\u{00A0}'), None, true),
        "cs" | "ru" | "uk" => s(',', Some('\u{00A0}'), None, false),
        // CLDR (and the WebView2 build): Arabic in Latin digits, Egyptian Arabic in Arabic-Indic ones
        "ar" => s('.', Some(','), None, false),
        "ar-EG" => s('٫', Some('٬'), Some(ARAB), false),
        "fa" => s('٫', Some('٬'), Some(PERS), false),
        "hi" => NumberStyle { decimal: '.', group: Some(','), digits: None, min_grouping_2: false, indian: true },
        _ => s('.', Some(','), None, false),
    }
}

/// `n` with `digits` fraction digits, grouped and in the locale's digits
/// (`Intl.NumberFormat(locale, { min/maxFractionDigits: digits })`).
pub fn number(n: f64, locale: &str, digits: usize) -> String {
    let st = style(locale);
    let neg = n < 0.0;
    let s = format!("{:.*}", digits, n.abs());
    let (int, frac) = match s.split_once('.') {
        Some((a, b)) => (a.to_string(), Some(b.to_string())),
        None => (s, None),
    };
    let mut grouped = String::new();
    let len = int.len();
    let group = st.group.filter(|_| !(st.min_grouping_2 && len <= 4));
    for (idx, ch) in int.chars().enumerate() {
        let left = len - idx;
        if idx > 0 {
            if let Some(g) = group {
                let boundary = if st.indian { left == 3 || (left > 3 && (left - 3) % 2 == 0) } else { left % 3 == 0 };
                if boundary {
                    grouped.push(g);
                }
            }
        }
        grouped.push(ch);
    }
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&grouped);
    if let Some(f) = frac {
        out.push(st.decimal);
        out.push_str(&f);
    }
    match st.digits {
        Some(d) => out.chars().map(|c| c.to_digit(10).map(|v| d[v as usize]).unwrap_or(c)).collect(),
        None => out,
    }
}

/// The locale's decimal separator ("," in German, "." in English).
pub fn decimal_separator(locale: &str) -> char {
    style(locale).decimal
}

/// `n` with at most `max` fraction digits, trailing zeros dropped, ungrouped
/// and in the locale's digits
/// (`Intl.NumberFormat(locale, { maximumFractionDigits: max, useGrouping: false })`).
pub fn number_trimmed(n: f64, locale: &str, max: usize) -> String {
    let st = style(locale);
    let mut s = format!("{:.*}", max, n);
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    let s = s.replace('.', &st.decimal.to_string());
    match st.digits {
        Some(d) => s.chars().map(|c| c.to_digit(10).map(|v| d[v as usize]).unwrap_or(c)).collect(),
        None => s,
    }
}

/// The active language's messages, with English behind them.
pub struct I18n {
    pub locale: &'static str,
    messages: HashMap<String, String>,
    english: HashMap<String, String>,
    cache: std::cell::RefCell<HashMap<String, Option<std::rc::Rc<Vec<Part>>>>>,
}

fn load(locale: &str) -> HashMap<String, String> {
    raw(locale).and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
}

/// The suffix of a message's Linux wording: `K@linux` is what Linux shows for
/// `K` (no Windows, Explorer, Defender or `.exe` there). A catalog has one only
/// where its language has the Linux text; the shared catalogs' other users
/// never ask for these keys.
pub const LINUX_SUFFIX: &str = "@linux";

/// Put each `K@linux` of one catalog in place of its `K`. Done per catalog, so
/// [`I18n::source`]'s two steps (the language, then English) become four:
/// `K@linux` in the language, `K` in the language, `K@linux` in English, `K`
/// in English. A translated `K` is never replaced by English Linux wording.
fn linux_overlay(map: &mut HashMap<String, String>) {
    let linux: Vec<(String, String)> =
        map.iter().filter_map(|(k, v)| k.strip_suffix(LINUX_SUFFIX).map(|base| (base.to_string(), v.clone()))).collect();
    for (k, v) in linux {
        map.insert(k, v);
    }
}

impl I18n {
    pub fn new(locale: &'static str) -> Self {
        let english = load("en");
        let messages = if locale == "en" { HashMap::new() } else { load(locale) };
        Self::with(locale, messages, english, cfg!(target_os = "linux"))
    }

    /// `new` with the catalogs given; `linux` applies the Linux wording.
    fn with(locale: &'static str, mut messages: HashMap<String, String>, mut english: HashMap<String, String>, linux: bool) -> Self {
        if linux {
            linux_overlay(&mut messages);
            linux_overlay(&mut english);
        }
        Self { locale, messages, english, cache: Default::default() }
    }

    pub fn rtl(&self) -> bool {
        is_rtl(self.locale)
    }

    /// A Latin run inside a line that may be right-to-left (a URL, a path, a
    /// file name, a content type): left-to-right isolated, as format.ts `ltr`
    /// and the renderer's `<bdi dir="ltr">` keep it. Only where the line can
    /// be right-to-left; elsewhere the isolate changes nothing.
    pub fn ltr(&self, s: &str) -> String {
        if self.rtl() { format!("\u{2066}{s}\u{2069}") } else { s.to_string() }
    }

    /// The one lookup: the active language, then English. On Linux each map
    /// already holds its Linux wording in place of the plain text
    /// ([`linux_overlay`]), so a lookup of `K` is `K@linux`, then `K`, in the
    /// language, then the same two in English.
    fn source(&self, key: &str) -> Option<(&str, &str)> {
        if let Some(s) = self.messages.get(key) {
            return Some((s, self.locale));
        }
        self.english.get(key).map(|s| (s.as_str(), "en"))
    }

    /// `t(key, vars)` as the renderer's: a missing key falls back to English,
    /// then to the key itself; a message that does not parse is shown as it is.
    pub fn t(&self, key: &str, vars: &[(&str, Val)]) -> String {
        let Some((src, lang)) = self.source(key) else { return key.to_string() };
        if !src.contains('{') && !src.contains('#') {
            return self.rtl_base(src.to_string());
        }
        let parsed = {
            let mut cache = self.cache.borrow_mut();
            cache.entry(format!("{lang}\u{1}{key}")).or_insert_with(|| parse(src).map(std::rc::Rc::new)).clone()
        };
        match parsed {
            Some(parts) => {
                let mut out = String::new();
                render(&parts, vars, lang, None, &mut out);
                self.rtl_base(out)
            }
            None => self.rtl_base(src.to_string()),
        }
    }

    /// The page is `dir="rtl"` in Arabic and Persian, so every line of it is laid out right to
    /// left; Slint takes a text's direction from its first strong letter instead, so a message
    /// that starts with a Latin word ("VoltGet …", "0 B of …") gets a right-to-left mark first.
    fn rtl_base(&self, s: String) -> String {
        if self.rtl() && !first_strong_rtl(&s) && s.chars().any(rtl_letter) { format!("\u{200F}{s}") } else { s }
    }

    pub fn s(&self, key: &str) -> String {
        self.t(key, &[])
    }

    pub fn has(&self, key: &str) -> bool {
        self.source(key).is_some()
    }

    pub fn num(&self, n: f64, digits: usize) -> String {
        number(n, self.locale, digits)
    }

    // ── format.ts ──

    pub fn bytes(&self, n: u64) -> String {
        const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
        let mut i = 0;
        let mut v = n as f64;
        while v >= 1024.0 && i < UNITS.len() - 1 {
            v /= 1024.0;
            i += 1;
        }
        let digits = if i == 0 {
            0
        } else if v >= 100.0 {
            0
        } else if v >= 10.0 {
            1
        } else {
            2
        };
        format!("{} {}", self.num(v, digits), UNITS[i])
    }

    /// A live transfer speed: always three decimals in KB/s, MB/s or GB/s
    /// (1024 base, as sizes), grouped and in the locale's digits. The one
    /// formatter for every live speed (list, Progress window and its graph,
    /// Properties, tray); sizes keep `bytes` and configured limits keep
    /// `limit_speed`. Not finite or not above 0 reads as 0.
    pub fn rate3(&self, bps: f64) -> String {
        const UNITS: [&str; 3] = ["KB/s", "MB/s", "GB/s"];
        let mut v = if bps.is_finite() && bps > 0.0 { bps / 1024.0 } else { 0.0 };
        let mut i = 0;
        // step up while the value as shown would read 1024 or more: 1,048,575 B/s is
        // "1,023.999 KB/s", 1,073,741,823 B/s "1.000 GB/s", never "1,024.000 MB/s"
        while i < UNITS.len() - 1 && format!("{v:.3}").parse::<f64>().unwrap_or(v) >= 1024.0 {
            v /= 1024.0;
            i += 1;
        }
        format!("{} {}", self.num(v, 3), UNITS[i])
    }

    /// A live speed, or nothing at 0 (the caller shows its own dash).
    pub fn speed(&self, bps: u64) -> String {
        if bps == 0 {
            String::new()
        } else {
            self.rate3(bps as f64)
        }
    }

    /// A live speed, 0 included ("0.000 KB/s").
    pub fn rate(&self, bps: u64) -> String {
        self.rate3(bps as f64)
    }

    /// `limitSpeed`: up to the digits needed, trailing zeros dropped.
    pub fn limit_speed(&self, bps: u64) -> String {
        if bps == 0 {
            return String::new();
        }
        const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
        let mut i = 0;
        let mut v = bps as f64;
        while v >= 1024.0 && i < UNITS.len() - 1 {
            v /= 1024.0;
            i += 1;
        }
        let digits = if v >= 100.0 {
            0
        } else if v >= 10.0 {
            1
        } else {
            2
        };
        let mut s = self.num(v, digits);
        let dec = style(self.locale).decimal;
        if s.contains(dec) {
            while s.ends_with('0') || s.ends_with('٠') || s.ends_with('۰') {
                s.pop();
            }
            if s.ends_with(dec) {
                s.pop();
            }
        }
        format!("{s} {}/s", UNITS[i])
    }

    pub fn duration(&self, seconds: u64) -> String {
        if seconds > 99 * 3600 {
            return String::new();
        }
        let h = seconds / 3600;
        let m = (seconds % 3600) / 60;
        let s = seconds % 60;
        if h > 0 {
            self.t("duration.hm", &[("h", self.num(h as f64, 0).into()), ("m", self.num(m as f64, 0).into())])
        } else if m > 0 {
            self.t("duration.ms", &[("m", self.num(m as f64, 0).into()), ("s", self.num(s as f64, 0).into())])
        } else {
            self.t("duration.s", &[("s", self.num(s as f64, 0).into())])
        }
    }

    pub fn clock(seconds: u64) -> String {
        if seconds > 99 * 3600 {
            return String::new();
        }
        let h = seconds / 3600;
        let m = (seconds % 3600) / 60;
        let s = seconds % 60;
        if h > 0 {
            format!("{h}:{m:02}:{s:02}")
        } else {
            format!("{m}:{s:02}")
        }
    }

    /// `percent`: floored, never rounded up. One digit below 10 % and between
    /// 99 and 100 %, whole percent between; above 0 but under 0.1 % reads
    /// "<0.1%" (left-to-right isolated, so the sign keeps its side in Arabic and
    /// Persian). 100 % only for a whole fraction: a download that is not
    /// Completed gets its fraction capped below 1 by `model::fraction`.
    pub fn percent(&self, fraction: f64) -> String {
        if !fraction.is_finite() || fraction <= 0.0 {
            return self.percent_sign(&self.num(0.0, 0));
        }
        if fraction >= 1.0 {
            return self.percent_sign(&self.num(100.0, 0));
        }
        let digits = if fraction < 0.1 || fraction > 0.99 { 1 } else { 0 };
        let steps = 10f64.powi(digits as i32 + 2);
        let shown = ((fraction * steps + 1e-7).floor()).min(steps - 1.0) / steps;
        if shown <= 0.0 {
            return self.ltr(&format!("<{}", self.percent_sign(&self.num(0.1, 1))));
        }
        self.percent_sign(&self.num(shown * 100.0, digits))
    }

    /// The percent sign where Intl puts it, and the space before it.
    fn percent_sign(&self, n: &str) -> String {
        match self.locale {
            "fr" => format!("{n}\u{202F}%"),
            "de" | "cs" | "ru" | "ro" | "es" => format!("{n}\u{00A0}%"),
            "tr" => format!("%{n}"),
            "ar" => format!("{n}\u{200E}%\u{200E}"),
            "ar-EG" => format!("{n}٪\u{061C}"),
            "fa" => format!("{n}٪"),
            _ => format!("{n}%"),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_first_launch_follows_the_installer_then_windows_then_english() {
        let sys = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // locales.ts `firstRunLocale` cases (i18n.test.ts)
        assert_eq!(first_run(&sys(&["ar-EG"]), Some("ar-SA")), ("ar-EG", false));
        assert_eq!(first_run(&sys(&["pl-PL"]), Some("en-US")), ("pl", false));
        // Persian is an installer language now: English picked there was a choice
        assert_eq!(first_run(&sys(&["fa-IR"]), Some("en-US")), ("en", true));
        assert_eq!(first_run(&sys(&["fa-IR"]), Some("fa-IR")), ("fa", false));
        assert_eq!(first_run(&sys(&["de-DE"]), Some("fr-FR")), ("fr", true));
        assert_eq!(first_run(&sys(&["de-DE"]), Some("en-US")), ("en", true));
        assert_eq!(first_run(&sys(&["sv-SE"]), None), ("en", false));
        assert_eq!(first_run(&sys(&["sv-SE", "ja-JP"]), None), ("ja", false));
        // no Windows answer: the installer's, explicit unless English
        assert_eq!(first_run(&[], Some("ar-SA")), ("ar", true));
        assert_eq!(first_run(&[], Some("en-US")), ("en", false));
        assert!(stored_pref_valid("system") && stored_pref_valid("fa") && !stored_pref_valid("xx") && !stored_pref_valid(""));
    }

    use super::*;

    #[test]
    fn every_locale_file_parses_and_has_every_english_key() {
        let en = load("en");
        assert!(en.len() > 2000);
        for l in SUPPORTED {
            let m = load(l);
            assert!(!m.is_empty(), "{l}");
            for (k, v) in &m {
                if v.contains('{') {
                    assert!(parse(v).is_some(), "{l} {k}: {v}");
                }
            }
        }
    }

    /// Linux wording: `K@linux` in the language, then `K` in the language,
    /// then `K@linux` in English, then `K` in English; elsewhere the `@linux`
    /// keys change nothing.
    #[test]
    fn linux_wording_is_looked_up_in_the_language_first_then_in_english() {
        let map = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>();
        let en = map(&[
            ("a", "A"),
            ("a@linux", "A on Linux"),
            ("b", "B"),
            ("b@linux", "B on Linux"),
            ("c", "C"),
            ("d", "D"),
            ("d@linux", "D on Linux"),
        ]);
        let ar = map(&[("a", "a-ar"), ("a@linux", "a-ar on Linux"), ("b", "b-ar")]);
        let linux = I18n::with("ar", ar.clone(), en.clone(), true);
        assert_eq!(linux.s("a"), "a-ar on Linux", "the language's Linux wording first");
        assert_eq!(linux.s("b"), "b-ar", "a translated plain text before English Linux wording");
        assert_eq!(linux.s("d"), "D on Linux", "English Linux wording before English plain text");
        assert_eq!(linux.s("c"), "C", "English plain text last");
        assert_eq!(linux.s("x"), "x", "then the key itself");
        let windows = I18n::with("ar", ar, en.clone(), false);
        assert_eq!((windows.s("a"), windows.s("b"), windows.s("d")), ("a-ar".to_string(), "b-ar".to_string(), "D".to_string()));
        let english = I18n::with("en", HashMap::new(), en, true);
        assert_eq!((english.s("a"), english.s("c")), ("A on Linux".to_string(), "C".to_string()));
        // the shipped catalogs: every Linux wording names a key English has, and parses
        let shipped = load("en");
        for (k, v) in shipped.iter().filter(|(k, _)| k.ends_with(LINUX_SUFFIX)) {
            assert!(shipped.contains_key(k.trim_end_matches(LINUX_SUFFIX)), "{k} has no plain key");
            assert!(!v.contains('{') || parse(v).is_some(), "{k}: {v}");
        }
        for l in SUPPORTED {
            for k in load(l).keys().filter(|k| k.ends_with(LINUX_SUFFIX)) {
                assert!(shipped.contains_key(k), "{l} {k}: no English Linux wording");
            }
        }
    }

    #[test]
    fn plural_select_and_variables() {
        let i = I18n::new("en");
        let mut out = String::new();
        let p = parse("{count, plural, =0 {No downloads} one {# download} other {# downloads}}").unwrap();
        render(&p, &[("count", Val::N(0.0))], "en", None, &mut out);
        assert_eq!(out, "No downloads");
        out.clear();
        render(&p, &[("count", Val::N(1234.0))], "en", None, &mut out);
        assert_eq!(out, "1,234 downloads");
        assert_eq!(i.t("about.version", &[("version", "1.0".into())]), "Version 1.0");
        assert_eq!(i.t("no.such.key", &[]), "no.such.key");
    }

    #[test]
    fn dir_auto_follows_the_first_strong_character() {
        assert!(!first_strong_rtl("sample-file.zip"));
        assert!(first_strong_rtl("ملف.zip"));
        assert!(first_strong_rtl("2024 تقرير"));
        assert!(!first_strong_rtl("۱۲۳ report"));
        assert!(!first_strong_rtl("123 - ()"));
        assert!(first_strong_rtl("קובץ"));
    }

    #[test]
    fn latin_runs_are_isolated_in_rtl_only() {
        assert_eq!(I18n::new("ar").ltr("a.bin"), "\u{2066}a.bin\u{2069}");
        assert_eq!(I18n::new("fa").ltr(" · text/html"), "\u{2066} · text/html\u{2069}");
        assert_eq!(I18n::new("en").ltr("a.bin"), "a.bin");
        assert!(I18n::new("ar-EG").rtl() && !I18n::new("de").rtl());
        // a right-to-left line that starts with a Latin word keeps its right-to-left base
        assert_eq!(I18n::new("fa").rtl_base("VoltGet \u{0647}\u{0631}".into()), "\u{200F}VoltGet \u{0647}\u{0631}");
        assert_eq!(I18n::new("ar").rtl_base("\u{0627} VoltGet".into()), "\u{0627} VoltGet");
        assert_eq!(I18n::new("ar").rtl_base("VoltGet".into()), "VoltGet");
        assert_eq!(I18n::new("en").rtl_base("VoltGet \u{0647}".into()), "VoltGet \u{0647}");
    }

    #[test]
    fn numbers_and_sizes_as_intl_formats_them() {
        assert_eq!(number(1234567.0, "en", 0), "1,234,567");
        assert_eq!(number(1234.5, "de", 1), "1.234,5");
        assert_eq!(number(1234.0, "es", 0), "1234");
        assert_eq!(number(1234567.0, "hi", 0), "12,34,567");
        assert_eq!(number(12.0, "fa", 0), "۱۲");
        // Intl (ICU 78 / CLDR 48, as the WebView2 build shows it): ar in Latin digits, ar-EG and fa in their own
        assert_eq!(number(1234.5, "ar", 2), "1,234.50");
        assert_eq!(number(1234.5, "ar-EG", 2), "١٬٢٣٤٫٥٠");
        assert_eq!(number(1234.5, "fa", 2), "۱٬۲۳۴٫۵۰");
        assert_eq!(I18n::new("ar").percent(1.0), "100\u{200E}%\u{200E}");
        assert_eq!(I18n::new("ar-EG").percent(1.0), "١٠٠٪\u{061C}");
        assert_eq!(I18n::new("fa").percent(1.0), "۱۰۰٪");
        assert_eq!(I18n::new("ar").bytes(2_222_000_000), "2.07 GB");
        assert_eq!(I18n::new("en").bytes(900_000_000), "858 MB");
        assert_eq!(I18n::new("en").bytes(0), "0 B");
        assert_eq!(plural("ru", 21.0), "one");
        assert_eq!(plural("ar", 11.0), "many");
        assert_eq!(match_tag("zh-Hant-HK"), Some("zh-TW"));
        assert_eq!(match_tag("ar-SA"), Some("ar"));
    }

    #[test]
    fn speeds_have_exactly_three_decimals_in_kb_mb_or_gb() {
        let en = I18n::new("en");
        assert_eq!(en.speed(0), "");
        assert_eq!(en.rate(0), "0.000 KB/s");
        assert_eq!(en.rate3(f64::NAN), "0.000 KB/s");
        assert_eq!(en.rate3(-5.0), "0.000 KB/s");
        assert_eq!(en.speed(1), "0.001 KB/s");
        assert_eq!(en.speed(999), "0.976 KB/s");
        assert_eq!(en.speed(1024), "1.000 KB/s");
        assert_eq!(en.speed(131_072), "128.000 KB/s");
        // the unit steps up where the shown value would read 1024
        assert_eq!(en.speed(1_048_575), "1,023.999 KB/s");
        assert_eq!(en.speed(1_048_576), "1.000 MB/s");
        assert_eq!(en.speed(11_055_137), "10.543 MB/s");
        assert_eq!(en.speed(1_073_741_823), "1.000 GB/s");
        assert_eq!(en.speed(1_073_741_824), "1.000 GB/s");
        assert_eq!(en.speed(5 * 1_073_741_824 + 536_870_912), "5.500 GB/s");
        // GB/s is the last unit
        assert_eq!(en.speed(2048 * 1_073_741_824), "2,048.000 GB/s");
        assert_eq!(en.rate3(2000.0), "1.953 KB/s");
        // the locale's digits and separators, units in Latin letters
        assert_eq!(I18n::new("de").speed(11_055_137), "10,543 MB/s");
        assert_eq!(I18n::new("fr").speed(11_055_137), "10,543 MB/s");
        assert_eq!(I18n::new("ar").speed(11_055_137), "10.543 MB/s");
        assert_eq!(I18n::new("ar-EG").speed(11_055_137), "١٠٫٥٤٣ MB/s");
        assert_eq!(I18n::new("fa").speed(11_055_137), "۱۰٫۵۴۳ MB/s");
        assert_eq!(I18n::new("fa").speed(1_048_575), "۱٬۰۲۳٫۹۹۹ KB/s");
        assert_eq!(I18n::new("hi").speed(11_055_137), "10.543 MB/s");
        assert_eq!(I18n::new("fa").rate(0), "۰٫۰۰۰ KB/s");
        // sizes and configured limits are not speeds: they keep their own formats
        assert_eq!(en.bytes(11_055_137), "10.5 MB");
        assert_eq!(en.limit_speed(5 * 1_048_576), "5 MB/s");
        assert_eq!(en.limit_speed(1_572_864), "1.5 MB/s");
    }

    #[test]
    fn percent_shows_small_progress_and_never_rounds_up() {
        let en = I18n::new("en");
        assert_eq!(en.percent(0.0), "0%");
        assert_eq!(en.percent(f64::NAN), "0%");
        assert_eq!(en.percent(-0.2), "0%");
        assert_eq!(en.percent(1.3), "100%");
        assert_eq!(en.percent(1.0), "100%");
        // above 0 but under 0.1 %: a stated bound, not 0
        assert_eq!(en.percent(0.0005), "<0.1%");
        assert_eq!(en.percent(1e-12), "<0.1%");
        assert_eq!(en.percent(0.001), "0.1%");
        // below 10 %: one decimal, floored
        assert_eq!(en.percent(0.0039), "0.3%");
        assert_eq!(en.percent(0.0099), "0.9%");
        assert_eq!(en.percent(0.01), "1.0%");
        assert_eq!(en.percent(0.05), "5.0%");
        assert_eq!(en.percent(0.0999), "9.9%");
        assert_eq!(en.percent(0.1), "10%");
        assert_eq!(en.percent(0.12345), "12%");
        assert_eq!(en.percent(0.99), "99%");
        assert_eq!(en.percent(0.9995), "99.9%");
        assert_eq!(en.percent(0.999_999_9), "99.9%");
        // locale forms
        assert_eq!(I18n::new("de").percent(0.0039), "0,3\u{00A0}%");
        assert_eq!(I18n::new("fr").percent(0.0039), "0,3\u{202F}%");
        assert_eq!(I18n::new("tr").percent(0.0039), "%0,3");
        assert_eq!(I18n::new("ar").percent(0.0039), "0.3\u{200E}%\u{200E}");
        assert_eq!(I18n::new("ar-EG").percent(0.0039), "٠٫٣٪\u{061C}");
        assert_eq!(I18n::new("fa").percent(0.0039), "۰٫۳٪");
        assert_eq!(I18n::new("fa").percent(0.0), "۰٪");
        // the "<" isolated left to right where the line is right to left
        assert_eq!(I18n::new("fa").percent(0.0005), "\u{2066}<۰٫۱٪\u{2069}");
        assert_eq!(I18n::new("ar").percent(0.0005), "\u{2066}<0.1\u{200E}%\u{200E}\u{2069}");
        assert_eq!(I18n::new("de").percent(0.0005), "<0,1\u{00A0}%");
    }
}
