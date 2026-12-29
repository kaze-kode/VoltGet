// SPDX-License-Identifier: AGPL-3.0-only
//! Alternative speed for torrents (Torrent program S12 row 2): a second pair
//! of torrent speed limits, used by hand or at scheduled times.
//!
//! * **Normal**: the usual limits.
//! * **Alternative**: the alternative limits, until changed.
//! * **Scheduled**: the alternative limits inside the scheduled windows, the
//!   usual ones outside. Switching by hand while scheduled holds until the
//!   schedule's next boundary, then the schedule carries on.
//!
//! The alternative limits apply to torrents only: an HTTP download keeps the
//! usual global limit. A window is days of the week and local times, `from`
//! to `to`; one whose `to` is not after its `from` runs past midnight into
//! the next day (and `from == to` is the whole day). Local time follows the
//! Windows time zone, daylight saving included, exactly as the queue
//! scheduler does (`schedule::occurrence`): a start that does not exist that
//! day (spring forward) happens at the first minute after; one that happens
//! twice (fall back), at the first. A clock moved by hand, or the PC waking
//! from sleep, is simply a new "now": the state is decided again from it,
//! never replayed. Pure, so every boundary is tested with a given clock.

use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};

use crate::schedule::{local_date, occurrence};

pub const MAX_WINDOWS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedMode {
    #[default]
    Normal,
    Alternative,
    Scheduled,
}

/// When the alternative limits apply, on a schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedWindow {
    /// Monday first.
    pub days: [bool; 7],
    /// Minutes after local midnight, 0..=1439.
    pub from: u16,
    pub to: u16,
}

/// The alternative limits and when they apply. Kept in the settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AltSpeed {
    #[serde(default)]
    pub mode: SpeedMode,
    /// Bytes per second; `None` is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<SpeedWindow>,
    /// A switch by hand while scheduled: alternative or not, until this
    /// moment (Unix seconds, the schedule's next boundary when it was made).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_until: Option<(bool, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpeedError {
    #[error("a time must be between 00:00 and 23:59")]
    InvalidTime,
    #[error("choose at least one day")]
    NoDays,
    #[error("VoltGet keeps at most {MAX_WINDOWS} windows")]
    TooMany,
}

impl AltSpeed {
    pub fn validated(self) -> Result<Self, SpeedError> {
        if self.windows.len() > MAX_WINDOWS {
            return Err(SpeedError::TooMany);
        }
        for w in &self.windows {
            if w.from > 1439 || w.to > 1439 {
                return Err(SpeedError::InvalidTime);
            }
            if !w.days.iter().any(|d| *d) {
                return Err(SpeedError::NoDays);
            }
        }
        Ok(self)
    }

    /// Whether the alternative limits apply at `now`, and the next moment
    /// that can change (a window's start or end), if any. A switch by hand
    /// that has run out is dropped.
    pub fn active<Tz: TimeZone>(&mut self, now: i64, tz: &Tz) -> (bool, Option<i64>) {
        match self.mode {
            SpeedMode::Normal => (false, None),
            SpeedMode::Alternative => (true, None),
            SpeedMode::Scheduled => {
                let (scheduled, next) = scheduled_at(&self.windows, now, tz);
                match self.override_until {
                    Some((state, until)) if now < until => (state, Some(until)),
                    Some(_) => {
                        self.override_until = None;
                        (scheduled, next)
                    }
                    None => (scheduled, next),
                }
            }
        }
    }

    /// Switch by hand to `alternative` (or back). Normal and Alternative
    /// simply become that mode; on a schedule the switch holds until the
    /// schedule's next boundary.
    pub fn switch<Tz: TimeZone>(&mut self, alternative: bool, now: i64, tz: &Tz) {
        match self.mode {
            SpeedMode::Scheduled => {
                let (scheduled, next) = scheduled_at(&self.windows, now, tz);
                self.override_until = match next {
                    Some(until) if scheduled != alternative => Some((alternative, until)),
                    _ => None,
                };
            }
            _ => self.mode = if alternative { SpeedMode::Alternative } else { SpeedMode::Normal },
        }
    }
}

/// Every window's spans `[start, end)` that touch `day` (a window that starts
/// the day before and runs past midnight included).
fn spans<Tz: TimeZone>(windows: &[SpeedWindow], day: NaiveDate, tz: &Tz) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for d in [day - ChronoDuration::days(1), day, day + ChronoDuration::days(1)] {
        let weekday = d.weekday().num_days_from_monday() as usize;
        for w in windows.iter().filter(|w| w.days[weekday]) {
            let start = occurrence(d, w.from, tz);
            let end = if w.to > w.from { occurrence(d, w.to, tz) } else { occurrence(d + ChronoDuration::days(1), w.to, tz) };
            if let (Some(s), Some(e)) = (start, end) {
                if e > s {
                    out.push((s, e));
                }
            }
        }
    }
    out
}

/// Whether `now` is inside a window, and the next moment after `now` at
/// which that changes (a start or end where the answer flips: one window
/// ending as the next begins changes nothing).
pub fn scheduled_at<Tz: TimeZone>(windows: &[SpeedWindow], now: i64, tz: &Tz) -> (bool, Option<i64>) {
    let Some(today) = local_date(now, tz) else { return (false, None) };
    let mut all: Vec<(i64, i64)> = Vec::new();
    for offset in -1..9 {
        all.extend(spans(windows, today + ChronoDuration::days(offset), tz));
    }
    let inside_at = |t: i64| all.iter().any(|(s, e)| *s <= t && t < *e);
    let inside = inside_at(now);
    let mut bounds: Vec<i64> = all.iter().flat_map(|(s, e)| [*s, *e]).filter(|b| *b > now).collect();
    bounds.sort_unstable();
    bounds.dedup();
    let next = bounds.into_iter().find(|b| inside_at(*b) != inside);
    (inside, next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDateTime, Utc};
    use chrono_tz::Europe::Berlin;

    const EVERY_DAY: [bool; 7] = [true; 7];
    const WEEKDAYS: [bool; 7] = [true, true, true, true, true, false, false];

    fn at(tz: &chrono_tz::Tz, y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        let local = NaiveDateTime::new(NaiveDate::from_ymd_opt(y, mo, d).unwrap(), chrono::NaiveTime::from_hms_opt(h, mi, 0).unwrap());
        tz.from_local_datetime(&local).earliest().unwrap().timestamp()
    }

    fn sched(windows: Vec<SpeedWindow>) -> AltSpeed {
        AltSpeed { mode: SpeedMode::Scheduled, download_bps: Some(100_000), upload_bps: Some(10_000), windows, override_until: None }
    }

    #[test]
    fn a_window_applies_from_its_first_minute_to_before_its_last() {
        let tz = Berlin;
        let mut s = sched(vec![SpeedWindow { days: EVERY_DAY, from: 9 * 60, to: 17 * 60 }]);
        // 2026-10-07 is a Wednesday.
        assert_eq!(s.active(at(&tz, 2026, 10, 7, 8, 59), &tz), (false, Some(at(&tz, 2026, 10, 7, 9, 0))));
        assert_eq!(s.active(at(&tz, 2026, 10, 7, 9, 0), &tz), (true, Some(at(&tz, 2026, 10, 7, 17, 0))));
        assert!(s.active(at(&tz, 2026, 10, 7, 16, 59), &tz).0);
        assert_eq!(s.active(at(&tz, 2026, 10, 7, 17, 0), &tz), (false, Some(at(&tz, 2026, 10, 8, 9, 0))));
    }

    #[test]
    fn an_overnight_window_runs_past_midnight_on_the_days_it_starts() {
        let tz = Berlin;
        // Weekdays 22:00 to 06:00: Friday night runs into Saturday morning;
        // Saturday night (not a start day) does not.
        let mut s = sched(vec![SpeedWindow { days: WEEKDAYS, from: 22 * 60, to: 6 * 60 }]);
        assert!(s.active(at(&tz, 2026, 10, 9, 23, 0), &tz).0, "Friday 23:00");
        assert!(s.active(at(&tz, 2026, 10, 10, 0, 0), &tz).0, "Saturday 00:00 (midnight, from Friday's window)");
        assert!(s.active(at(&tz, 2026, 10, 10, 5, 59), &tz).0);
        assert!(!s.active(at(&tz, 2026, 10, 10, 6, 0), &tz).0, "it ends at 06:00");
        assert!(!s.active(at(&tz, 2026, 10, 10, 23, 0), &tz).0, "Saturday is not a start day");
        assert!(!s.active(at(&tz, 2026, 10, 11, 1, 0), &tz).0, "nor Sunday morning");
        assert!(!s.active(at(&tz, 2026, 10, 12, 0, 30), &tz).0, "Monday 00:30: Sunday night is not a start day");
        assert!(s.active(at(&tz, 2026, 10, 12, 22, 0), &tz).0, "Monday 22:00");
        // A window of the whole day.
        let mut all = sched(vec![SpeedWindow { days: EVERY_DAY, from: 0, to: 0 }]);
        assert!(all.active(at(&tz, 2026, 10, 7, 0, 0), &tz).0);
        assert!(all.active(at(&tz, 2026, 10, 7, 23, 59), &tz).0);
    }

    #[test]
    fn daylight_saving_is_followed_both_ways() {
        let tz = Berlin;
        // Spring forward 2026-03-29: 02:00 does not exist. A window from
        // 02:30 starts at 03:00 that day.
        let mut s = sched(vec![SpeedWindow { days: EVERY_DAY, from: 2 * 60 + 30, to: 5 * 60 }]);
        let three = at(&tz, 2026, 3, 29, 3, 0);
        assert!(!s.active(three - 60, &tz).0, "01:59 (the hour before the jump)");
        assert!(s.active(three, &tz).0, "03:00, the first minute after the skipped start");
        // Fall back 2026-10-25: 02:00-03:00 happens twice. A window 01:00 to
        // 02:30 ends at the first 02:30.
        let mut f = sched(vec![SpeedWindow { days: EVERY_DAY, from: 60, to: 2 * 60 + 30 }]);
        let first_230 = at(&tz, 2026, 10, 25, 2, 30);
        assert!(f.active(first_230 - 60, &tz).0);
        assert!(!f.active(first_230, &tz).0);
        assert!(!f.active(first_230 + 3600, &tz).0, "the repeated 02:30 does not start it again");
    }

    #[test]
    fn a_clock_jump_or_a_wake_decides_again_from_the_new_time_and_a_restart_changes_nothing() {
        let tz = Berlin;
        let mut s = sched(vec![SpeedWindow { days: EVERY_DAY, from: 9 * 60, to: 17 * 60 }]);
        assert!(s.active(at(&tz, 2026, 10, 7, 10, 0), &tz).0);
        // Jump forward past the end, and back before the start.
        assert!(!s.active(at(&tz, 2026, 10, 7, 18, 0), &tz).0);
        assert!(!s.active(at(&tz, 2026, 10, 7, 8, 0), &tz).0);
        assert!(s.active(at(&tz, 2026, 10, 7, 9, 30), &tz).0);
        // Kept and read back (a restart): the same answer.
        let back: AltSpeed = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        let mut back = back;
        assert!(back.active(at(&tz, 2026, 10, 7, 9, 30), &tz).0);
    }

    #[test]
    fn a_switch_by_hand_on_a_schedule_holds_until_the_next_boundary() {
        let tz = Berlin;
        let mut s = sched(vec![SpeedWindow { days: EVERY_DAY, from: 9 * 60, to: 17 * 60 }]);
        let ten = at(&tz, 2026, 10, 7, 10, 0);
        s.switch(false, ten, &tz);
        assert_eq!(s.active(ten, &tz), (false, Some(at(&tz, 2026, 10, 7, 17, 0))), "off by hand until 17:00");
        assert!(!s.active(at(&tz, 2026, 10, 7, 16, 59), &tz).0);
        assert!(!s.active(at(&tz, 2026, 10, 7, 17, 0), &tz).0, "the schedule's own answer then");
        assert_eq!(s.override_until, None, "and the switch is gone");
        assert!(s.active(at(&tz, 2026, 10, 8, 9, 0), &tz).0, "the next window applies as usual");
        // Off the schedule, a switch is the mode.
        let mut n = AltSpeed::default();
        n.switch(true, ten, &tz);
        assert_eq!((n.mode, n.active(ten, &tz).0), (SpeedMode::Alternative, true));
        n.switch(false, ten, &tz);
        assert_eq!((n.mode, n.active(ten, &tz).0), (SpeedMode::Normal, false));
    }

    #[test]
    fn back_to_back_windows_have_no_gap_and_bad_input_is_refused() {
        let tz = Berlin;
        let mut s = sched(vec![SpeedWindow { days: EVERY_DAY, from: 9 * 60, to: 12 * 60 }, SpeedWindow { days: EVERY_DAY, from: 12 * 60, to: 14 * 60 }]);
        assert_eq!(s.active(at(&tz, 2026, 10, 7, 11, 0), &tz), (true, Some(at(&tz, 2026, 10, 7, 14, 0))), "12:00 changes nothing");
        assert!(s.active(at(&tz, 2026, 10, 7, 12, 0), &tz).0);
        assert_eq!(AltSpeed { windows: vec![SpeedWindow { days: EVERY_DAY, from: 1440, to: 0 }], ..Default::default() }.validated(), Err(SpeedError::InvalidTime));
        assert_eq!(AltSpeed { windows: vec![SpeedWindow { days: [false; 7], from: 0, to: 60 }], ..Default::default() }.validated(), Err(SpeedError::NoDays));
        let _ = Utc::now();
    }
}
