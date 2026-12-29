// SPDX-License-Identifier: AGPL-3.0-only
//! Dates as format.ts writes them (`Intl.DateTimeFormat`): through Windows'
//! own ICU (icu.dll, Windows 10 1903 and later), the CLDR data Chromium's
//! Intl uses, so a date reads the same in every language — its calendar
//! (Persian, Buddhist), digits and day periods included.
//!
//! Linux has no ICU of its own to rely on (each distribution ships another
//! release under another name), so there the same CLDR data comes compiled
//! in, through ICU4X ([`linux`]), and the PC's wall clock from the C
//! library's zone rules (`localtime_r`).

#[cfg(windows)]
use windows_sys::Win32::Globalization::{udat_close, udat_format, udat_open, udat_toPattern, UDAT_MEDIUM, UDAT_NONE, UDAT_PATTERN, UDAT_SHORT, U_ZERO_ERROR};

#[cfg(windows)]
type Fmt = *mut *mut core::ffi::c_void;

/// Open an ICU date formatter (by styles, or by `pattern`), use it, close it.
/// `tz`: None for the PC's time zone.
#[cfg(windows)]
fn with_formatter<T>(locale: &str, time: i32, date: i32, tz: Option<&str>, pattern: Option<&str>, f: impl FnOnce(Fmt) -> Option<T>) -> Option<T> {
    // "zh-CN" → "zh_CN"; a NUL-terminated C string for ICU
    let loc: Vec<u8> = locale.replace('-', "_").bytes().chain(std::iter::once(0)).collect();
    let zone: Vec<u16> = tz.map(|z| z.encode_utf16().collect()).unwrap_or_default();
    let pat: Vec<u16> = pattern.map(|p| p.encode_utf16().collect()).unwrap_or_default();
    let mut status = U_ZERO_ERROR;
    // SAFETY: a NUL-terminated locale, a zone and a pattern with their lengths
    // (or none); the formatter is closed below and never used after.
    unsafe {
        let (zp, zn) = if zone.is_empty() { (std::ptr::null(), -1) } else { (zone.as_ptr(), zone.len() as i32) };
        let (pp, pn, ts, ds) = if pattern.is_some() { (pat.as_ptr(), pat.len() as i32, UDAT_PATTERN, UDAT_PATTERN) } else { (std::ptr::null(), 0, time, date) };
        let fmt = udat_open(ts, ds, loc.as_ptr(), zp, zn, pp, pn, &mut status);
        if fmt.is_null() || status > 0 {
            return None;
        }
        let out = f(fmt);
        udat_close(fmt);
        out
    }
}

#[cfg(windows)]
fn fmt_with(f: Fmt, ms: i64) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut st = U_ZERO_ERROR;
    // SAFETY: an open formatter, a buffer with its length
    let n = unsafe { udat_format(f as *const *const core::ffi::c_void, ms as f64, buf.as_mut_ptr(), buf.len() as i32, std::ptr::null_mut(), &mut st) };
    (st <= 0 && n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

#[cfg(windows)]
fn pattern_of(f: Fmt) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut st = U_ZERO_ERROR;
    // SAFETY: an open formatter, a buffer with its length
    let n = unsafe { udat_toPattern(f as *const *const core::ffi::c_void, 0, buf.as_mut_ptr(), buf.len() as i32, &mut st) };
    (st <= 0 && n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

/// `ms` (UTC) as the PC's wall clock, still counted as UTC: what Windows' own
/// zone rules say, dynamic DST included. The system icu.dll carries older
/// zone data than Windows and Chromium (Egypt's DST since 2023, for one), so
/// its idea of the PC's zone can be an hour off.
#[cfg(windows)]
fn local_wall_ms(ms: i64) -> Option<i64> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, GetDynamicTimeZoneInformation, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx, DYNAMIC_TIME_ZONE_INFORMATION};
    // 100 ns ticks since 1601-01-01
    let ticks = (ms.checked_add(11_644_473_600_000)?).checked_mul(10_000)?;
    if ticks < 0 {
        return None;
    }
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    // SAFETY: plain structs filled by the calls; nothing is kept
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        let mut tz: DYNAMIC_TIME_ZONE_INFORMATION = std::mem::zeroed();
        let mut out: FILETIME = std::mem::zeroed();
        if GetDynamicTimeZoneInformation(&mut tz) == u32::MAX
            || FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTimeEx(&tz, &utc, &mut local) == 0
            || SystemTimeToFileTime(&local, &mut out) == 0
        {
            return None;
        }
        let t = ((out.dwHighDateTime as i64) << 32) | out.dwLowDateTime as i64;
        Some(t / 10_000 - 11_644_473_600_000)
    }
}

#[cfg(windows)]
fn format(ms: i64, locale: &str, time: i32, date: i32, tz: Option<&str>) -> String {
    if ms == 0 {
        return String::new();
    }
    // the PC's zone: Windows says the wall clock, ICU only writes it out
    let (ms, tz) = match tz {
        None => match local_wall_ms(ms) {
            Some(w) => (w, Some("UTC")),
            None => (ms, None),
        },
        some => (ms, some),
    };
    with_formatter(locale, time, date, tz, None, |f| fmt_with(f, ms)).unwrap_or_default()
}

/// `dateTime(ms, locale)`: { dateStyle: 'short', timeStyle: 'short' }.
#[cfg(windows)]
pub fn date_time(ms: i64, locale: &str) -> String {
    format(ms, locale, UDAT_SHORT, UDAT_SHORT, None)
}

/// `dateOnly(ms, locale)`: { dateStyle: 'medium' }.
#[cfg(windows)]
pub fn date_only(ms: i64, locale: &str) -> String {
    format(ms, locale, UDAT_NONE, UDAT_MEDIUM, None)
}

/// A time of day (minutes after midnight) as `<input type="time">` shows it
/// in the locale: the short time with a two-digit hour — "10:00 PM" and
/// "07:00 AM" in English, "22:00" in German.
#[cfg(windows)]
pub fn time_of_day(minutes: i64, locale: &str) -> String {
    // a day away from 1970-01-01, in UTC, so no zone moves it
    let ms = (86_400 + minutes.clamp(0, 1439) * 60) * 1000;
    let pattern = with_formatter(locale, UDAT_SHORT, UDAT_NONE, Some("UTC"), None, pattern_of).unwrap_or_else(|| "HH:mm".into());
    let two = two_digit_hours(&pattern);
    with_formatter(locale, 0, 0, Some("UTC"), Some(&two), |f| fmt_with(f, ms)).unwrap_or_default()
}

/// A time pattern with its hour always two digits ("h:mm a" -> "hh:mm a"), as
/// an `<input type="time">` shows it. Round 98: not inside a quoted literal
/// (fr-CA's "HH 'h' mm" became "HH 'hh' mm": "22 hh 00").
pub fn two_digit_hours(pattern: &str) -> String {
    let cs: Vec<char> = pattern.chars().collect();
    let mut two = String::new();
    let mut quoted = false;
    for (i, c) in cs.iter().enumerate() {
        two.push(*c);
        if *c == '\'' {
            quoted = !quoted;
            continue;
        }
        let lone = !quoted && matches!(c, 'h' | 'H' | 'k' | 'K') && cs.get(i + 1) != Some(c) && (i == 0 || cs[i - 1] != *c);
        if lone {
            two.push(*c);
        }
    }
    two
}

/// The Windows user's locale ("en-US"): Chromium shows an `<input type="time">`
/// in it whatever the page's language ("10:00 PM" in the Arabic and Persian
/// Options too, measured on the reference).
#[cfg(windows)]
pub fn os_locale() -> String {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    let mut buf = [0u16; 85];
    // SAFETY: a buffer of LOCALE_NAME_MAX_LENGTH (85) wide characters
    let n = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if n > 1 { String::from_utf16_lossy(&buf[..n as usize - 1]) } else { "en-US".into() }
}

/// A weekday's short name (0 Monday … 6 Sunday), as `toLocaleDateString(locale, { weekday: 'short' })`.
#[cfg(windows)]
pub fn weekday_short(day: i64, locale: &str) -> String {
    // 2024-01-01 was a Monday
    let ms = (19_723 + day.clamp(0, 6)) * 86_400_000;
    with_formatter(locale, 0, 0, Some("UTC"), Some("EEE"), |f| fmt_with(f, ms)).unwrap_or_default()
}

#[cfg(not(windows))]
pub use linux::{date_only, date_time, os_locale, time_of_day, weekday_short};

/// The same five functions through ICU4X's compiled CLDR data.
#[cfg(not(windows))]
mod linux {
    use icu_datetime::fieldsets::{E, T, YMD};
    use icu_datetime::input::{Date, DateTime, Time};
    use icu_datetime::DateTimeFormatter;
    use icu_locale_core::Locale;

    /// A locale ICU4X reads ("pt-BR", "zh-CN"); English for one it does not.
    fn locale(tag: &str) -> Locale {
        tag.replace('_', "-").parse().unwrap_or_else(|_| "en".parse().expect("a valid tag"))
    }

    /// (year, month, day, hour, minute, second) of `secs` since 1970: the
    /// PC's wall clock (its zone rules, summer time included) or UTC.
    pub(super) fn broken_down(secs: i64, local: bool) -> Option<(i32, u8, u8, u8, u8, u8)> {
        let t: libc::time_t = secs.try_into().ok()?;
        // SAFETY: a zeroed `tm` filled by the call, which is given both
        // pointers for its duration only; a null result is checked.
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            let done = if local { libc::localtime_r(&t, &mut tm) } else { libc::gmtime_r(&t, &mut tm) };
            if done.is_null() {
                return None;
            }
            tm
        };
        Some((tm.tm_year + 1900, (tm.tm_mon + 1) as u8, tm.tm_mday as u8, tm.tm_hour as u8, tm.tm_min as u8, tm.tm_sec.min(59) as u8))
    }

    fn date_time_of(secs: i64, local: bool) -> Option<DateTime<icu_calendar::Iso>> {
        let (y, mo, d, h, mi, s) = broken_down(secs, local)?;
        Some(DateTime { date: Date::try_new_iso(y, mo, d).ok()?, time: Time::try_new(h, mi, s, 0).ok()? })
    }

    /// { dateStyle: 'short', timeStyle: 'short' } of `ms`, in the PC's zone or UTC.
    pub(super) fn short_date_time(ms: i64, tag: &str, local: bool) -> String {
        let Some(dt) = date_time_of(ms.div_euclid(1000), local) else { return String::new() };
        match DateTimeFormatter::try_new((&locale(tag)).into(), YMD::short().with_time_hm()) {
            Ok(f) => f.format(&dt).to_string(),
            Err(_) => String::new(),
        }
    }

    /// `dateTime(ms, locale)`: { dateStyle: 'short', timeStyle: 'short' }.
    pub fn date_time(ms: i64, tag: &str) -> String {
        if ms == 0 {
            return String::new();
        }
        short_date_time(ms, tag, true)
    }

    /// `dateOnly(ms, locale)`: { dateStyle: 'medium' }.
    pub fn date_only(ms: i64, tag: &str) -> String {
        if ms == 0 {
            return String::new();
        }
        let Some(dt) = date_time_of(ms.div_euclid(1000), true) else { return String::new() };
        match DateTimeFormatter::try_new((&locale(tag)).into(), YMD::medium()) {
            Ok(f) => f.format(&dt.date).to_string(),
            Err(_) => String::new(),
        }
    }

    /// The zero of the digits `c` belongs to, for the scripts VoltGet's
    /// languages write a clock in: ASCII, Arabic-Indic, Persian.
    fn zero_of(c: char) -> Option<char> {
        match c {
            '0'..='9' => Some('0'),
            '\u{0660}'..='\u{0669}' => Some('\u{0660}'),
            '\u{06F0}'..='\u{06F9}' => Some('\u{06F0}'),
            _ => None,
        }
    }

    /// A time with its hour always two digits ("7:00 AM" -> "07:00 AM"), as
    /// an `<input type="time">` shows it: the first number, when it is one digit.
    pub(super) fn two_digit_hour(time: &str) -> String {
        let cs: Vec<char> = time.chars().collect();
        let Some(i) = cs.iter().position(|c| zero_of(*c).is_some()) else { return time.to_string() };
        let lone = cs.get(i + 1).is_none_or(|n| zero_of(*n).is_none());
        if !lone {
            return time.to_string();
        }
        let mut out: String = cs[..i].iter().collect();
        out.extend(zero_of(cs[i]));
        out.extend(&cs[i..]);
        out
    }

    /// A time of day (minutes after midnight) as `<input type="time">` shows it
    /// in the locale: the short time with a two-digit hour.
    pub fn time_of_day(minutes: i64, tag: &str) -> String {
        let m = minutes.clamp(0, 1439);
        let Ok(time) = Time::try_new((m / 60) as u8, (m % 60) as u8, 0, 0) else { return String::new() };
        match DateTimeFormatter::try_new((&locale(tag)).into(), T::hm()) {
            Ok(f) => two_digit_hour(&f.format(&time).to_string()),
            Err(_) => format!("{:02}:{:02}", m / 60, m % 60),
        }
    }

    /// A locale name as the C library writes it ("de_DE.UTF-8", "sr_RS@latin")
    /// as a language tag ("de-DE"); `None` for none ("C", "POSIX", empty).
    pub(super) fn tag_of(posix: &str) -> Option<String> {
        let name = posix.split(['.', '@']).next().unwrap_or_default();
        (!name.is_empty() && name != "C" && name != "POSIX").then(|| name.replace('_', "-"))
    }

    /// The user's locale for times ("en-US"): `LC_ALL`, `LC_TIME`, then
    /// `LANG`, as the C library reads them. Chromium shows an
    /// `<input type="time">` in it whatever the page's language.
    pub fn os_locale() -> String {
        ["LC_ALL", "LC_TIME", "LANG"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .find_map(|v| tag_of(&v))
            .unwrap_or_else(|| "en-US".into())
    }

    /// A weekday's short name (0 Monday … 6 Sunday).
    pub fn weekday_short(day: i64, tag: &str) -> String {
        // 2024-01-01 was a Monday
        let Ok(date) = Date::try_new_iso(2024, 1, 1 + day.clamp(0, 6) as u8) else { return String::new() };
        match DateTimeFormatter::try_new((&locale(tag)).into(), E::short()) {
            Ok(f) => f.format(&date).to_string(),
            Err(_) => String::new(),
        }
    }
}

/// What was typed into a time box: "22:00", "7:05", "10:00 PM", "10 pm".
pub fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim().replace('\u{202f}', " ").to_lowercase();
    let (body, pm, am) = if let Some(b) = s.strip_suffix("pm") {
        (b.trim().to_string(), true, false)
    } else if let Some(b) = s.strip_suffix("am") {
        (b.trim().to_string(), false, true)
    } else {
        (s, false, false)
    };
    let (h, m) = match body.split_once([':', '.']) {
        Some((h, m)) => (h.trim().parse::<i64>().ok()?, m.trim().parse::<i64>().ok()?),
        None => (body.trim().parse::<i64>().ok()?, 0),
    };
    if !(0..60).contains(&m) {
        return None;
    }
    let h = match (am, pm) {
        (true, _) if (1..=12).contains(&h) => h % 12,
        (_, true) if (1..=12).contains(&h) => h % 12 + 12,
        (false, false) if (0..24).contains(&h) => h,
        _ => return None,
    };
    Some(h * 60 + m)
}

#[cfg(test)]
mod tests {
    fn plain(s: String) -> String {
        s.replace('\u{202f}', " ")
    }

    #[test]
    fn short_dates_read_as_intl_writes_them() {
        // 2026-11-01 00:05 UTC
        let ms = 1_793_491_500_000;
        #[cfg(windows)]
        let at = |l: &str| plain(super::format(ms, l, super::UDAT_SHORT, super::UDAT_SHORT, Some("UTC")));
        #[cfg(not(windows))]
        let at = |l: &str| plain(super::linux::short_date_time(ms, l, false));
        assert_eq!(at("en"), "11/1/26, 12:05 AM");
        assert_eq!(at("de"), "01.11.26, 00:05");
        assert_eq!(at("ja"), "2026/11/01 0:05");
        assert!(super::date_time(0, "en").is_empty());
    }

    #[test]
    fn times_of_day_and_weekdays() {
        assert_eq!(plain(super::time_of_day(22 * 60, "en")), "10:00 PM");
        assert_eq!(plain(super::time_of_day(7 * 60, "en")), "07:00 AM");
        assert_eq!(super::time_of_day(7 * 60, "de"), "07:00");
        assert_eq!(super::weekday_short(0, "en"), "Mon");
        assert_eq!(super::parse_time("10:00 PM"), Some(22 * 60));
        assert_eq!(super::parse_time("12:30 am"), Some(30));
        assert_eq!(super::parse_time("07:05"), Some(7 * 60 + 5));
        assert_eq!(super::parse_time("25:00"), None);
        assert_eq!(super::parse_time("x"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn the_first_number_of_a_time_gets_two_digits_in_its_own_script() {
        use super::linux::two_digit_hour;
        assert_eq!(two_digit_hour("7:00 AM"), "07:00 AM");
        assert_eq!(two_digit_hour("10:00 PM"), "10:00 PM");
        assert_eq!(two_digit_hour("07:00"), "07:00");
        assert_eq!(two_digit_hour("\u{0667}:\u{0660}\u{0660} \u{0635}"), "\u{0660}\u{0667}:\u{0660}\u{0660} \u{0635}");
        assert_eq!(two_digit_hour("\u{06F7}:\u{06F0}\u{06F0}"), "\u{06F0}\u{06F7}:\u{06F0}\u{06F0}");
        assert_eq!(two_digit_hour("\u{5348}\u{5F8C}7:00"), "\u{5348}\u{5F8C}07:00");
        assert_eq!(two_digit_hour("noon"), "noon");
    }

    #[cfg(not(windows))]
    #[test]
    fn a_c_library_locale_is_read_as_a_language_tag() {
        use super::linux::{broken_down, tag_of};
        assert_eq!(tag_of("de_DE.UTF-8").as_deref(), Some("de-DE"));
        assert_eq!(tag_of("sr_RS@latin").as_deref(), Some("sr-RS"));
        assert_eq!(tag_of("fa").as_deref(), Some("fa"));
        assert_eq!(tag_of("C"), None);
        assert_eq!(tag_of("C.UTF-8"), None);
        assert_eq!(tag_of("POSIX"), None);
        assert_eq!(tag_of(""), None);
        // 2026-11-01 00:05:00 UTC
        assert_eq!(broken_down(1_793_491_500, false), Some((2026, 11, 1, 0, 5, 0)));
    }

    /// Round 98: the hour is doubled, a quoted letter is not.
    #[test]
    fn a_quoted_letter_is_not_an_hour() {
        use super::two_digit_hours;
        assert_eq!(two_digit_hours("h:mm a"), "hh:mm a");
        assert_eq!(two_digit_hours("HH:mm"), "HH:mm");
        assert_eq!(two_digit_hours("H:mm"), "HH:mm");
        assert_eq!(two_digit_hours("HH 'h' mm"), "HH 'h' mm");
        assert_eq!(two_digit_hours("H 'h' mm"), "HH 'h' mm");
        assert_eq!(two_digit_hours("a h:mm"), "a hh:mm");
    }
}
