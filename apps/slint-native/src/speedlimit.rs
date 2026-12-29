// SPDX-License-Identifier: AGPL-3.0-only
//! Speed limits as people type them: a number and a unit, as
//! `model/speedLimit.ts` reads them for the custom speed-limit dialog.
//!
//! Every size and speed is shown in binary units (1 MB = 1024 KB), so a limit
//! is stored the same way: "5 MB/s" is 5 × 1,048,576 bytes a second and reads
//! back as exactly "5 MB/s".
//!
//! The number may use the locale's decimal separator or a point, and the
//! locale's own digits (Arabic-Indic, Persian): what a keyboard in that
//! language produces is what is accepted. Grouping separators are not: "1,5"
//! in German is one and a half, and guessing otherwise would set the wrong
//! limit.

use crate::i18n;

pub const KB: u64 = 1024;
pub const MB: u64 = 1024 * KB;

/// The smallest and largest limit a person can type.
pub const MIN_LIMIT: u64 = KB;
pub const MAX_LIMIT: u64 = 10 * 1024 * MB;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unit {
    Kb,
    Mb,
}

impl Unit {
    pub fn bytes(self) -> u64 {
        match self {
            Unit::Kb => KB,
            Unit::Mb => MB,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Problem {
    Empty,
    Number,
    Range,
}

/// `parseAmount`: a typed amount as a plain number, or `None` when it is not one.
pub fn parse_amount(text: &str, locale: &str) -> Option<f64> {
    let mut s: String = text.trim().chars().filter(|c| !matches!(c, ' ' | '\u{00A0}' | '\u{202F}')).collect();
    s = s
        .chars()
        .map(|c| match c {
            '\u{0660}'..='\u{0669}' => char::from(b'0' + (c as u32 - 0x0660) as u8),
            '\u{06F0}'..='\u{06F9}' => char::from(b'0' + (c as u32 - 0x06F0) as u8),
            '\u{066B}' => '.',
            other => other,
        })
        .collect();
    let sep = i18n::decimal_separator(locale);
    if sep != '.' {
        s = s.replace(sep, ".");
    }
    s = s.replace(',', ".");
    // ^\d+(\.\d+)?$ or ^\.\d+$
    let (int, frac) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s.as_str(), None),
    };
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let ok = match frac {
        None => digits(int),
        Some(f) => digits(f) && (int.is_empty() || digits(int)),
    };
    if !ok {
        return None;
    }
    s.parse::<f64>().ok()
}

/// `parseLimit`: a typed amount and unit as bytes per second, or why not.
pub fn parse_limit(text: &str, unit: Unit, locale: &str) -> Result<u64, Problem> {
    if text.trim().is_empty() {
        return Err(Problem::Empty);
    }
    let n = match parse_amount(text, locale) {
        Some(n) if n.is_finite() && n > 0.0 => n,
        _ => return Err(Problem::Number),
    };
    let bps = (n * unit.bytes() as f64).round();
    if bps < MIN_LIMIT as f64 || bps > MAX_LIMIT as f64 {
        return Err(Problem::Range);
    }
    Ok(bps as u64)
}

/// `splitLimit`: a stored limit as the dialog's starting value, megabytes
/// where that reads cleanly, kilobytes below one megabyte
/// (`Intl.NumberFormat(locale, { maximumFractionDigits: 2, useGrouping: false })`).
pub fn split_limit(bps: Option<u64>, locale: &str) -> (String, Unit) {
    let bps = match bps {
        Some(b) if b > 0 => b,
        _ => return (String::new(), Unit::Mb),
    };
    let unit = if bps >= MB { Unit::Mb } else { Unit::Kb };
    let v = bps as f64 / unit.bytes() as f64;
    (i18n::number_trimmed(v, locale, 2), unit)
}

// ── the dialog (ui/SpeedLimitDialog.tsx), in the main window ──

struct Open {
    start: String,
    touched: bool,
    focus: i32,
    apply: Box<dyn Fn(u64)>,
}

thread_local! {
    static OPEN: std::cell::RefCell<Option<Open>> = const { std::cell::RefCell::new(None) };
}

fn unit_of(i: i32) -> Unit {
    if i == 0 {
        Unit::Kb
    } else {
        Unit::Mb
    }
}

/// What the dialog shows for `text` in `unit`: the range as a hint, or, once
/// something has been typed, what is wrong with it.
fn view(title: &str, text: &str, unit: Unit, o: &Open) -> crate::SpeedLimitView {
    let t = crate::app::lang();
    let parsed = parse_limit(text, unit, t.locale);
    let range = t.t("speed.customRange", &[("min", t.limit_speed(MIN_LIMIT).into()), ("max", t.limit_speed(MAX_LIMIT).into())]);
    let problem = match parsed {
        Err(p) if o.touched => Some(match p {
            Problem::Range => range.clone(),
            Problem::Number => t.s("speed.customNotNumber"),
            Problem::Empty => t.s("speed.customEmpty"),
        }),
        _ => None,
    };
    crate::SpeedLimitView {
        shown: true,
        title: title.into(),
        text: o.start.clone().into(),
        unit: if unit == Unit::Kb { 0 } else { 1 },
        problem: problem.is_some(),
        hint: problem.unwrap_or(range).into(),
        can_apply: parsed.is_ok(),
        focus: o.focus,
        label: t.s("speed.customLabel").into(),
        unit_label: t.s("speed.customUnit").into(),
        cancel: t.s("common.cancel").into(),
        apply: t.s("common.apply").into(),
    }
}

/// Opens the dialog over the main window, starting from `value`; `apply`
/// gets the limit in bytes a second when one is applied.
pub fn open(win: &crate::MainWindow, title: String, value: Option<u64>, apply: impl Fn(u64) + 'static) {
    let (start, unit) = split_limit(value, crate::app::lang().locale);
    let o = Open { start, touched: false, focus: 0, apply: Box::new(apply) };
    win.set_speed(view(&title, &o.start.clone(), unit, &o));
    OPEN.with(|x| *x.borrow_mut() = Some(o));
}

/// The box or the unit changed: the hint and Apply follow it.
pub fn changed(win: &crate::MainWindow, text: &str, unit: i32, typed: bool) {
    let title = win.get_speed().title;
    OPEN.with(|x| {
        if let Some(o) = x.borrow_mut().as_mut() {
            o.touched |= typed;
            win.set_speed(view(&title, text, unit_of(unit), o));
        }
    });
}

/// Apply or Cancel (Escape, the backdrop). An Apply that is not valid yet
/// says why and gives the box the keyboard again, as the reference does.
pub fn answer(win: &crate::MainWindow, a: &str, text: &str, unit: i32) {
    if a == "apply" {
        let t = crate::app::lang();
        match parse_limit(text, unit_of(unit), t.locale) {
            Ok(bps) => {
                win.set_speed(Default::default());
                if let Some(o) = OPEN.with(|x| x.borrow_mut().take()) {
                    (o.apply)(bps);
                }
            }
            Err(_) => {
                let title = win.get_speed().title;
                OPEN.with(|x| {
                    if let Some(o) = x.borrow_mut().as_mut() {
                        o.touched = true;
                        o.focus += 1;
                        win.set_speed(view(&title, text, unit_of(unit), o));
                    }
                });
            }
        }
        return;
    }
    win.set_speed(Default::default());
    OPEN.with(|x| x.borrow_mut().take());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_read_as_the_locale_types_them() {
        assert_eq!(parse_amount("7.5", "en"), Some(7.5));
        assert_eq!(parse_amount("7,5", "de"), Some(7.5));
        assert_eq!(parse_amount("7,5", "fr"), Some(7.5));
        assert_eq!(parse_amount(" 12 ", "en"), Some(12.0));
        assert_eq!(parse_amount("٧٫٥", "ar"), Some(7.5));
        assert_eq!(parse_amount("۱۲", "fa"), Some(12.0));
        assert_eq!(parse_amount("۷٫۵", "fa"), Some(7.5));
        assert_eq!(parse_amount(".5", "en"), Some(0.5));
        for bad in ["abc", "1.2.3", "-4", "1e3", "5 MB", "", "5.", "+3"] {
            assert_eq!(parse_amount(bad, "en"), None, "{bad:?}");
        }
    }

    #[test]
    fn a_limit_is_checked_for_emptiness_number_and_range() {
        assert_eq!(parse_limit("7.5", Unit::Mb, "en"), Ok(7 * MB + MB / 2));
        assert_eq!(parse_limit("512", Unit::Kb, "en"), Ok(512 * KB));
        assert_eq!(parse_limit("", Unit::Mb, "en"), Err(Problem::Empty));
        assert_eq!(parse_limit("   ", Unit::Mb, "en"), Err(Problem::Empty));
        assert_eq!(parse_limit("0", Unit::Mb, "en"), Err(Problem::Number));
        assert_eq!(parse_limit("x", Unit::Mb, "en"), Err(Problem::Number));
        assert_eq!(parse_limit("0.5", Unit::Kb, "en"), Err(Problem::Range));
        assert_eq!(parse_limit("20000", Unit::Mb, "en"), Err(Problem::Range));
        assert_eq!(parse_limit("10240", Unit::Mb, "en"), Ok(MAX_LIMIT));
        assert_eq!(parse_limit("1", Unit::Kb, "en"), Ok(MIN_LIMIT));
    }

    #[test]
    fn a_stored_limit_starts_the_dialog_in_its_readable_unit() {
        assert_eq!(split_limit(Some(7 * MB + MB / 2), "en"), ("7.5".to_string(), Unit::Mb));
        assert_eq!(split_limit(Some(512 * KB), "en"), ("512".to_string(), Unit::Kb));
        assert_eq!(split_limit(None, "en"), (String::new(), Unit::Mb));
        assert_eq!(split_limit(Some(0), "en"), (String::new(), Unit::Mb));
        assert_eq!(split_limit(Some(7 * MB + MB / 2), "de"), ("7,5".to_string(), Unit::Mb));
        assert_eq!(split_limit(Some(2048 * MB), "en"), ("2048".to_string(), Unit::Mb));
        assert_eq!(split_limit(Some(7 * MB + MB / 2), "fa"), ("۷٫۵".to_string(), Unit::Mb));
        // what the dialog shows reads back as the same limit
        for (bps, loc) in [(7 * MB + MB / 2, "de"), (512 * KB, "fa"), (3 * MB, "ar")] {
            let (text, unit) = split_limit(Some(bps), loc);
            assert_eq!(parse_limit(&text, unit, loc), Ok(bps), "{loc}");
        }
    }
}
