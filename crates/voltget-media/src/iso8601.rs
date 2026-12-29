// SPDX-License-Identifier: AGPL-3.0-only
//! A bounded parser for the `xs:duration` subset used by MPDs.

use crate::error::{malformed, too_large, unsupported, MediaError};

const NS_PER_SEC: u128 = 1_000_000_000;
/// No legitimate duration attribute comes near this length; the cap keeps the
/// parser's work trivially bounded.
const MAX_LEN: usize = 64;
/// Integer components longer than this are refused, which also rules out
/// overflow in the u128 arithmetic below.
const MAX_DIGITS: usize = 12;

fn bad() -> MediaError {
    malformed("invalid ISO 8601 duration")
}

fn integer(digits: &str) -> Result<u128, MediaError> {
    if digits.is_empty() || digits.len() > MAX_DIGITS || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    digits.parse::<u128>().map_err(|_| bad())
}

fn seconds_ns(num: &str) -> Result<u128, MediaError> {
    let (whole, frac) = match num.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (num, None),
    };
    let mut ns = integer(whole)? * NS_PER_SEC;
    if let Some(frac) = frac {
        if frac.is_empty() || frac.len() > 32 || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        // Nanosecond precision is plenty; further digits are truncated.
        let mut scale = NS_PER_SEC / 10;
        for b in frac.bytes().take(9) {
            ns += u128::from(b - b'0') * scale;
            scale /= 10;
        }
    }
    Ok(ns)
}

/// Splits `rest` into (number, unit letter) pairs, e.g. "1H30M" → [("1","H"),("30","M")].
fn components(mut rest: &str) -> Result<Vec<(&str, u8)>, MediaError> {
    let mut out = Vec::new();
    while !rest.is_empty() {
        let pos = rest
            .find(|c: char| c.is_ascii_alphabetic())
            .ok_or_else(bad)?;
        let unit = rest.as_bytes().get(pos).copied().ok_or_else(bad)?;
        out.push((&rest[..pos], unit));
        rest = &rest[pos + 1..];
        if out.len() > 4 {
            return Err(bad());
        }
    }
    Ok(out)
}

/// Parses `PnYnMnDTnHnMnS` into nanoseconds.
///
/// Years and months have no fixed length, so they are accepted only as zero
/// (some packagers emit `P0Y0M0DT…`). Fractions are allowed on seconds only.
/// Negative durations and weeks are rejected.
pub(crate) fn parse_duration_ns(input: &str) -> Result<u64, MediaError> {
    let s = input.trim();
    if s.len() > MAX_LEN {
        return Err(bad());
    }
    let rest = s.strip_prefix('P').ok_or_else(bad)?;
    let (date, time) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };
    let mut total: u128 = 0;
    let mut any = false;

    let mut rank = 0;
    for (num, unit) in components(date)? {
        let r = match unit {
            b'Y' => 1,
            b'M' => 2,
            b'D' => 3,
            _ => return Err(bad()),
        };
        if r <= rank {
            return Err(bad());
        }
        rank = r;
        let value = integer(num)?;
        if r == 3 {
            total += value * 86_400 * NS_PER_SEC;
        } else if value != 0 {
            return Err(unsupported("calendar (year or month) durations"));
        }
        any = true;
    }

    if let Some(time) = time {
        if time.is_empty() {
            return Err(bad());
        }
        let mut rank = 0;
        for (num, unit) in components(time)? {
            let r = match unit {
                b'H' => 1,
                b'M' => 2,
                b'S' => 3,
                _ => return Err(bad()),
            };
            if r <= rank {
                return Err(bad());
            }
            rank = r;
            total += match r {
                1 => integer(num)? * 3600 * NS_PER_SEC,
                2 => integer(num)? * 60 * NS_PER_SEC,
                _ => seconds_ns(num)?,
            };
            any = true;
        }
    }

    if !any {
        return Err(bad());
    }
    u64::try_from(total).map_err(|_| too_large("duration does not fit in 64-bit nanoseconds"))
}

fn bad_time() -> MediaError {
    malformed("invalid xs:dateTime")
}

/// Exactly `n` ASCII digits as a number.
fn fixed_digits(s: &str, n: usize) -> Result<u32, MediaError> {
    if s.len() != n || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad_time());
    }
    s.parse().map_err(|_| bad_time())
}

/// Days from 1970-01-01 to a proleptic Gregorian date (H. Hinnant's
/// `days_from_civil`), for years 1970 to 9999 only.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Parses an MPD `xs:dateTime` (`2026-10-03T12:00:00Z`, optional fraction,
/// `Z` or `±hh:mm`; no zone is read as UTC, as players do) into nanoseconds
/// since the Unix epoch. Years 1970 to 9999 only; anything else, including a
/// leap second, is refused rather than guessed.
pub(crate) fn parse_datetime_ns(input: &str) -> Result<u64, MediaError> {
    let s = input.trim();
    if s.len() > MAX_LEN {
        return Err(bad_time());
    }
    let (date, time) = s.split_once('T').ok_or_else(bad_time)?;
    let mut date_parts = date.split('-');
    let (Some(y), Some(mo), Some(d), None) = (
        date_parts.next(),
        date_parts.next(),
        date_parts.next(),
        date_parts.next(),
    ) else {
        return Err(bad_time());
    };
    let year = i64::from(fixed_digits(y, 4)?);
    let month = fixed_digits(mo, 2)?;
    let day = fixed_digits(d, 2)?;
    if year < 1970 || !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(bad_time());
    }
    // Split the zone off the clock time.
    let (clock, offset_secs): (&str, i64) = if let Some(c) = time.strip_suffix('Z') {
        (c, 0)
    } else if let Some(pos) = time.rfind(['+', '-']) {
        let (c, zone) = time.split_at(pos);
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let (zh, zm) = zone[1..].split_once(':').ok_or_else(bad_time)?;
        let (zh, zm) = (fixed_digits(zh, 2)?, fixed_digits(zm, 2)?);
        if zh > 14 || zm > 59 {
            return Err(bad_time());
        }
        (c, sign * (i64::from(zh) * 3600 + i64::from(zm) * 60))
    } else {
        (time, 0)
    };
    let (hms, frac) = match clock.split_once('.') {
        Some((h, f)) => (h, Some(f)),
        None => (clock, None),
    };
    let mut hms_parts = hms.split(':');
    let (Some(h), Some(mi), Some(se), None) = (
        hms_parts.next(),
        hms_parts.next(),
        hms_parts.next(),
        hms_parts.next(),
    ) else {
        return Err(bad_time());
    };
    let (hour, minute, second) = (fixed_digits(h, 2)?, fixed_digits(mi, 2)?, fixed_digits(se, 2)?);
    if hour > 23 || minute > 59 || second > 59 {
        return Err(bad_time());
    }
    let mut frac_ns: u64 = 0;
    if let Some(f) = frac {
        if f.is_empty() || f.len() > 32 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad_time());
        }
        let mut scale = 100_000_000;
        for b in f.bytes().take(9) {
            frac_ns += u64::from(b - b'0') * scale;
            scale /= 10;
        }
    }
    let secs = days_from_civil(year, month, day) * 86_400
        + i64::from(hour) * 3600
        + i64::from(minute) * 60
        + i64::from(second)
        - offset_secs;
    let secs = u64::try_from(secs).map_err(|_| bad_time())?;
    secs.checked_mul(1_000_000_000)
        .and_then(|ns| ns.checked_add(frac_ns))
        .ok_or_else(bad_time)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    #[test]
    fn parses_mpd_date_times() {
        assert_eq!(parse_datetime_ns("1970-01-01T00:00:00Z"), Ok(0));
        assert_eq!(parse_datetime_ns("1970-01-02T00:00:01Z"), Ok(86_401 * S));
        // 2026-10-03T12:00:00Z, cross-checked with `date -u -d ... +%s`.
        assert_eq!(parse_datetime_ns("2026-10-03T12:00:00Z"), Ok(1_791_028_800 * S));
        assert_eq!(parse_datetime_ns("2026-10-03T12:00:00"), Ok(1_791_028_800 * S));
        assert_eq!(parse_datetime_ns("2026-10-03T14:00:00+02:00"), Ok(1_791_028_800 * S));
        assert_eq!(parse_datetime_ns("2026-10-03T11:30:00-00:30"), Ok(1_791_028_800 * S));
        assert_eq!(parse_datetime_ns("2026-10-03T12:00:00.25Z"), Ok(1_791_028_800 * S + S / 4));
        assert_eq!(parse_datetime_ns("2024-02-29T00:00:00Z"), Ok(1_709_164_800 * S));
        assert_eq!(parse_datetime_ns("2000-03-01T00:00:00Z"), Ok(951_868_800 * S));
    }

    #[test]
    fn refuses_bad_date_times() {
        for s in [
            "", "2026-10-03", "2026-10-03T", "26-10-03T12:00:00Z", "2026-13-01T00:00:00Z",
            "2026-02-29T00:00:00Z", "2026-04-31T00:00:00Z", "2026-10-00T00:00:00Z",
            "2026-10-03T24:00:00Z", "2026-10-03T12:60:00Z", "2026-10-03T12:00:60Z",
            "2026-10-03T12:00Z", "2026-10-03T12:00:00.Z", "2026-10-03T12:00:00+2:00",
            "2026-10-03T12:00:00+15:00", "1969-12-31T23:59:59Z", "1970-01-01T00:00:00+01:00",
            "+2026-10-03T12:00:00Z", "2026-10-03T12:00:00ZZ", "2026-10-03 12:00:00Z",
        ] {
            assert!(matches!(parse_datetime_ns(s), Err(MediaError::Malformed(_))), "{s:?}");
        }
    }

    #[test]
    fn parses_common_forms() {
        assert_eq!(parse_duration_ns("PT0H10M54.00S"), Ok(654 * S));
        assert_eq!(parse_duration_ns("PT1H"), Ok(3600 * S));
        assert_eq!(parse_duration_ns("PT30S"), Ok(30 * S));
        assert_eq!(parse_duration_ns(" PT30S "), Ok(30 * S));
        assert_eq!(parse_duration_ns("PT1.5S"), Ok(S + S / 2));
        assert_eq!(parse_duration_ns("PT0.000000001S"), Ok(1));
        assert_eq!(parse_duration_ns("PT0.1234567899S"), Ok(123_456_789));
        assert_eq!(parse_duration_ns("P1DT1S"), Ok(86_401 * S));
        assert_eq!(parse_duration_ns("P2D"), Ok(2 * 86_400 * S));
        assert_eq!(parse_duration_ns("P0Y0M0DT0H3M30.000S"), Ok(210 * S));
    }

    #[test]
    fn rejects_invalid_forms() {
        for s in [
            "", "P", "PT", "T1S", "-PT1S", "PT1.S", "PT.5S", "PT1S2S", "PT1M1H", "P1W", "PT1X",
            "PT1,5S", "PTS", "P1.5D", "PT1.5M", "PT1e3S", "PTinfS", "PT1S1", "P1DT",
        ] {
            let r = parse_duration_ns(s);
            assert!(
                matches!(r, Err(MediaError::Malformed(_))),
                "{s:?} gave {r:?}"
            );
        }
        assert!(matches!(
            parse_duration_ns("P1Y"),
            Err(MediaError::Unsupported(_))
        ));
        assert!(matches!(
            parse_duration_ns("P1M"),
            Err(MediaError::Unsupported(_))
        ));
    }

    #[test]
    fn is_bounded() {
        assert!(parse_duration_ns(&format!("PT{}S", "9".repeat(13))).is_err());
        assert!(parse_duration_ns(&format!("PT1.{}S", "0".repeat(70))).is_err());
        // The largest accepted components parse without overflow, then fail to fit.
        assert!(matches!(
            parse_duration_ns("P999999999999DT999999999999H"),
            Err(MediaError::TooLarge(_))
        ));
    }
}
