// SPDX-License-Identifier: AGPL-3.0-only
//! The scheduler: start, stop, pause or resume a queue at a time of day, on
//! chosen days of the week or once on a date.
//!
//! * **Start** lets the queue run its downloads; **Stop** stops it, and what
//!   was running goes back to waiting in it.
//! * **Pause** pauses the queue's downloads, running and waiting, and leaves
//!   the queue open: a download added later still starts. **Resume** resumes
//!   the queue's paused downloads; a stopped queue keeps them waiting.
//!   (Start also starts paused downloads, as the Start button does.)
//! * A **one-time** rule has a date instead of days. It happens once, and is
//!   then switched off (kept, so the user sees it ran).
//!
//! # Time
//!
//! A rule says "at 01:30 local time on Mon, Tue, Wed". Local time is the
//! Windows time zone at the moment a rule is evaluated, including daylight
//! saving:
//!
//! * a time that does not exist that day (skipped by a spring-forward change)
//!   happens at the first valid minute after it;
//! * a time that happens twice (repeated by a fall-back change) happens once,
//!   at its first occurrence.
//!
//! Changing the PC's time zone moves future events with it.
//!
//! # When VoltGet was not running — missed events
//!
//! VoltGet evaluates rules at each rule's time, and at least every 15 seconds,
//! and remembers the last moment it evaluated. When it starts, wakes from sleep, or finds the clock has jumped
//! forward, it looks at the events between that moment and now, **at most 24
//! hours back**, and for each queue applies **only the latest one**. So:
//!
//! * closed at 23:00 with a Start at 01:00 and a Stop at 07:00, opened at
//!   06:00: the queue is started (the latest missed event is the Start);
//! * opened at 08:00 instead: the queue is stopped;
//! * closed for three days: nothing older than 24 hours is applied.
//!
//! Events are never replayed one by one, and the same event is never applied
//! twice. If the clock moves backwards, VoltGet does not re-run the events it
//! already passed; it continues from the new time.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

use crate::queues::QueueId;

pub const MAX_RULES: usize = 64;
/// How far back missed events are considered.
pub const CATCH_UP_WINDOW_SECS: i64 = 24 * 60 * 60;
/// How often rules are evaluated at the least.
pub const TICK_SECS: u64 = 15;
/// How far past a boundary the tick wakes, so the whole-second clock the
/// rules are evaluated with has reached it.
const BOUNDARY_MARGIN_MS: u64 = 20;

/// How long the tick sleeps after `now_ms` (Unix milliseconds): until the
/// earliest of `boundaries` (Unix seconds) still ahead, so a rule's time or a
/// limit window's start or end is applied as it passes, and never longer than
/// [`TICK_SECS`], so a clock change, a wake from sleep or a changed rule is
/// still noticed.
pub fn tick_delay(now_ms: u64, boundaries: impl IntoIterator<Item = i64>) -> std::time::Duration {
    let most = TICK_SECS * 1000;
    let next = boundaries
        .into_iter()
        .filter_map(|b| u64::try_from(b).ok())
        .map(|b| b.saturating_mul(1000))
        .filter(|b| *b > now_ms)
        .min();
    let ms = next.map_or(most, |b| (b - now_ms + BOUNDARY_MARGIN_MS).min(most));
    std::time::Duration::from_millis(ms)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleAction {
    StartQueue,
    StopQueue,
    PauseQueue,
    ResumeQueue,
}

/// One rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRule {
    pub id: u32,
    pub queue: QueueId,
    pub action: ScheduleAction,
    /// Days the rule applies, Monday first.
    pub days: [bool; 7],
    /// Minutes after local midnight, 0..=1439.
    pub minute: u16,
    pub enabled: bool,
    /// A one-time rule's local date; `days` is then not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<NaiveDate>,
}

/// A rule as the user submits it (no id yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRuleInput {
    pub queue: QueueId,
    pub action: ScheduleAction,
    pub days: [bool; 7],
    pub minute: u16,
    pub enabled: bool,
    /// Once, on this local date, instead of on `days`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<NaiveDate>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    #[error("a scheduled time must be between 00:00 and 23:59")]
    InvalidTime,
    #[error("choose at least one day")]
    NoDays,
    #[error("VoltGet keeps at most {MAX_RULES} scheduled actions")]
    TooMany,
    #[error("there is no such scheduled action")]
    Unknown,
    #[error("there is no such queue")]
    UnknownQueue,
}

/// Every rule, and where evaluation last got to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    rules: Vec<ScheduleRule>,
    /// Unix seconds of the last evaluation. `None` before the first one.
    #[serde(default)]
    last_evaluated: Option<i64>,
}

fn validate(input: &ScheduleRuleInput) -> Result<(), ScheduleError> {
    if input.minute > 1439 {
        return Err(ScheduleError::InvalidTime);
    }
    if input.date.is_none() && !input.days.iter().any(|d| *d) {
        return Err(ScheduleError::NoDays);
    }
    Ok(())
}

impl Schedule {
    pub fn rules(&self) -> &[ScheduleRule] {
        &self.rules
    }

    pub fn add(&mut self, input: ScheduleRuleInput) -> Result<u32, ScheduleError> {
        validate(&input)?;
        if self.rules.len() >= MAX_RULES {
            return Err(ScheduleError::TooMany);
        }
        let id = self.rules.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        self.rules.push(ScheduleRule {
            id,
            queue: input.queue,
            action: input.action,
            days: input.days,
            minute: input.minute,
            enabled: input.enabled,
            date: input.date,
        });
        Ok(id)
    }

    pub fn update(&mut self, id: u32, input: ScheduleRuleInput) -> Result<(), ScheduleError> {
        validate(&input)?;
        let rule = self.rules.iter_mut().find(|r| r.id == id).ok_or(ScheduleError::Unknown)?;
        *rule = ScheduleRule {
            id,
            queue: input.queue,
            action: input.action,
            days: input.days,
            minute: input.minute,
            enabled: input.enabled,
            date: input.date,
        };
        Ok(())
    }

    pub fn remove(&mut self, id: u32) -> Result<(), ScheduleError> {
        let before = self.rules.len();
        self.rules.retain(|r| r.id != id);
        if self.rules.len() == before {
            return Err(ScheduleError::Unknown);
        }
        Ok(())
    }

    /// Drop the rules of a deleted queue.
    pub fn forget_queue(&mut self, queue: QueueId) {
        self.rules.retain(|r| r.queue != queue);
    }

    /// Repair a schedule loaded from disk: invalid rules and rules for queues
    /// that do not exist are dropped, duplicate ids removed, and a stored
    /// evaluation time in the future (a clock that went back) is ignored.
    pub fn repaired(mut self, queue_exists: impl Fn(QueueId) -> bool, now: i64) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        self.rules.retain(|r| {
            r.id > 0
                && seen.insert(r.id)
                && queue_exists(r.queue)
                && validate(&ScheduleRuleInput {
                    queue: r.queue,
                    action: r.action,
                    days: r.days,
                    minute: r.minute,
                    enabled: r.enabled,
                    date: r.date,
                })
                .is_ok()
        });
        self.rules.truncate(MAX_RULES);
        if self.last_evaluated.is_some_and(|t| t > now) {
            self.last_evaluated = Some(now);
        }
        self
    }

    /// Evaluate at `now` in time zone `tz`: the action to apply to each queue
    /// (the latest due event per queue), and record `now` as evaluated.
    pub fn evaluate<Tz: TimeZone>(&mut self, now: i64, tz: &Tz) -> BTreeMap<QueueId, ScheduleAction> {
        let from = match self.last_evaluated {
            // First evaluation ever: nothing is "missed" from before rules
            // existed.
            None => now,
            // The clock went back: carry on from the new time.
            Some(last) if last > now => now,
            Some(last) => last.max(now - CATCH_UP_WINDOW_SECS),
        };
        self.last_evaluated = Some(now);
        let mut latest: BTreeMap<QueueId, (i64, u32, ScheduleAction)> = BTreeMap::new();
        let mut spent: Vec<u32> = Vec::new();
        for (at, rule) in due_events(&self.rules, from, now, tz) {
            if rule.date.is_some() {
                spent.push(rule.id);
            }
            let entry = latest.entry(rule.queue).or_insert((at, rule.id, rule.action));
            // Later wins; at the same instant, the rule created later wins.
            if (at, rule.id) >= (entry.0, entry.1) {
                *entry = (at, rule.id, rule.action);
            }
        }
        // A one-time rule has happened: it stays, switched off.
        for r in self.rules.iter_mut().filter(|r| spent.contains(&r.id)) {
            r.enabled = false;
        }
        latest.into_iter().map(|(q, (_, _, a))| (q, a)).collect()
    }

    /// The next time each enabled rule fires after `now`, for display.
    pub fn next_runs<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> BTreeMap<u32, i64> {
        let week = 8 * 24 * 60 * 60;
        let mut out = BTreeMap::new();
        for (at, rule) in due_events(&self.rules, now, now + week, tz) {
            out.entry(rule.id).or_insert(at);
        }
        // A one-time rule further off than a week still has a next run.
        for r in self.rules.iter().filter(|r| r.enabled) {
            if let Some(date) = r.date {
                if let Some(at) = occurrence(date, r.minute, tz).filter(|at| *at > now) {
                    out.entry(r.id).or_insert(at);
                }
            }
        }
        out
    }

    /// When the schedule next starts `queue`, if it ever does.
    pub fn next_start<Tz: TimeZone>(&self, queue: QueueId, now: i64, tz: &Tz) -> Option<i64> {
        let starts: Vec<u32> = self
            .rules
            .iter()
            .filter(|r| r.queue == queue && r.action == ScheduleAction::StartQueue)
            .map(|r| r.id)
            .collect();
        self.next_runs(now, tz).into_iter().filter(|(id, _)| starts.contains(id)).map(|(_, at)| at).min()
    }

    /// When VoltGet should next wake the PC for this schedule: the earliest
    /// enabled Start or Resume after `now`. Stop and Pause need no wake.
    pub fn next_wake<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> Option<i64> {
        let wakes: Vec<u32> = self
            .rules
            .iter()
            .filter(|r| matches!(r.action, ScheduleAction::StartQueue | ScheduleAction::ResumeQueue))
            .map(|r| r.id)
            .collect();
        self.next_runs(now, tz).into_iter().filter(|(id, _)| wakes.contains(id)).map(|(_, at)| at).min()
    }
}

/// Every enabled rule occurrence in `(from, to]`, earliest first.
fn due_events<'a, Tz: TimeZone>(rules: &'a [ScheduleRule], from: i64, to: i64, tz: &Tz) -> Vec<(i64, &'a ScheduleRule)> {
    if to <= from {
        return Vec::new();
    }
    let Some(first) = local_date(from, tz) else { return Vec::new() };
    let Some(last) = local_date(to, tz) else { return Vec::new() };
    let mut out = Vec::new();
    let mut day = first - ChronoDuration::days(1);
    while day <= last + ChronoDuration::days(1) {
        let weekday = day.weekday().num_days_from_monday() as usize;
        for rule in rules.iter().filter(|r| r.enabled && r.date.map_or(r.days[weekday], |d| d == day)) {
            if let Some(at) = occurrence(day, rule.minute, tz) {
                if at > from && at <= to {
                    out.push((at, rule));
                }
            }
        }
        day += ChronoDuration::days(1);
    }
    out.sort_by_key(|(at, r)| (*at, r.id));
    out
}

pub(crate) fn local_date<Tz: TimeZone>(unix: i64, tz: &Tz) -> Option<NaiveDate> {
    DateTime::from_timestamp(unix, 0).map(|utc| utc.with_timezone(tz).date_naive())
}

/// When `minute` happens on local `day`, as unix seconds.
pub(crate) fn occurrence<Tz: TimeZone>(day: NaiveDate, minute: u16, tz: &Tz) -> Option<i64> {
    let time = NaiveTime::from_hms_opt(u32::from(minute / 60), u32::from(minute % 60), 0)?;
    let mut local = NaiveDateTime::new(day, time);
    // A skipped local time happens at the first minute that exists after it.
    for _ in 0..=4 * 60 {
        match tz.from_local_datetime(&local) {
            LocalResult::Single(t) => return Some(t.timestamp()),
            LocalResult::Ambiguous(first, _) => return Some(first.timestamp()),
            LocalResult::None => local += ChronoDuration::minutes(1),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use chrono_tz::Europe::Berlin;

    const EVERY_DAY: [bool; 7] = [true; 7];

    fn rule(queue: u32, action: ScheduleAction, hh: u16, mm: u16) -> ScheduleRuleInput {
        ScheduleRuleInput {
            queue: QueueId(queue),
            action,
            days: EVERY_DAY,
            minute: hh * 60 + mm,
            enabled: true,
            date: None,
        }
    }

    fn at<Tz: TimeZone>(tz: &Tz, y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        tz.with_ymd_and_hms(y, mo, d, h, mi, 0).earliest().unwrap().timestamp()
    }

    #[test]
    fn the_tick_wakes_at_the_next_boundary_and_never_later_than_its_interval() {
        let ms = |s: i64| s as u64 * 1000;
        let now = 1_800_000_000_i64;
        // No boundary ahead: the plain interval.
        assert_eq!(tick_delay(ms(now), []), std::time::Duration::from_secs(TICK_SECS));
        assert_eq!(tick_delay(ms(now), [now - 60, now]), std::time::Duration::from_secs(TICK_SECS));
        // A boundary 4 s ahead (ENG-027.2: a limit window starting): just past it.
        assert_eq!(tick_delay(ms(now) + 250, [now + 60, now + 4]), std::time::Duration::from_millis(3_750 + 20));
        // The earliest one counts; one further off than the interval waits for the interval.
        assert_eq!(tick_delay(ms(now), [now + 9, now + 2, now + 600]), std::time::Duration::from_millis(2_020));
        assert_eq!(tick_delay(ms(now), [now + 600]), std::time::Duration::from_secs(TICK_SECS));
        // Woken just past a boundary, the next one is the next to wait for.
        assert_eq!(tick_delay(ms(now) + 20, [now, now + 15]), std::time::Duration::from_millis(15_000));
        assert_eq!(tick_delay(0, [-5]), std::time::Duration::from_secs(TICK_SECS));
    }

    #[test]
    fn rules_are_validated() {
        let mut s = Schedule::default();
        assert_eq!(s.add(ScheduleRuleInput { minute: 1440, ..rule(1, ScheduleAction::StartQueue, 0, 0) }), Err(ScheduleError::InvalidTime));
        assert_eq!(s.add(ScheduleRuleInput { days: [false; 7], ..rule(1, ScheduleAction::StartQueue, 1, 0) }), Err(ScheduleError::NoDays));
        let id = s.add(rule(1, ScheduleAction::StartQueue, 1, 0)).unwrap();
        assert_eq!(s.update(id + 5, rule(1, ScheduleAction::StopQueue, 2, 0)), Err(ScheduleError::Unknown));
        s.update(id, rule(1, ScheduleAction::StopQueue, 2, 0)).unwrap();
        assert_eq!(s.rules()[0].action, ScheduleAction::StopQueue);
        s.remove(id).unwrap();
        assert_eq!(s.remove(id), Err(ScheduleError::Unknown));
        for _ in 0..MAX_RULES {
            s.add(rule(1, ScheduleAction::StartQueue, 1, 0)).unwrap();
        }
        assert_eq!(s.add(rule(1, ScheduleAction::StartQueue, 1, 0)), Err(ScheduleError::TooMany));
    }

    #[test]
    fn an_event_fires_once_when_its_time_passes_and_only_on_its_days() {
        let tz = FixedOffset::east_opt(3 * 3600).unwrap();
        let mut s = Schedule::default();
        // Weekdays only.
        s.add(ScheduleRuleInput { days: [true, true, true, true, true, false, false], ..rule(1, ScheduleAction::StartQueue, 1, 30) }).unwrap();
        // 2026-09-17 is a Thursday.
        let t0 = at(&tz, 2026, 9, 17, 1, 0);
        assert!(s.evaluate(t0, &tz).is_empty(), "first evaluation replays nothing");
        assert!(s.evaluate(t0 + 20 * 60, &tz).is_empty());
        let fired = s.evaluate(t0 + 31 * 60, &tz);
        assert_eq!(fired.get(&QueueId(1)), Some(&ScheduleAction::StartQueue));
        assert!(s.evaluate(t0 + 32 * 60, &tz).is_empty(), "never twice");
        // Saturday 01:30 passes without an event.
        let sat = at(&tz, 2026, 9, 19, 1, 0);
        s.evaluate(sat, &tz);
        assert!(s.evaluate(sat + 60 * 60, &tz).is_empty());
    }

    #[test]
    fn missed_events_apply_the_latest_per_queue_within_a_day() {
        let tz = FixedOffset::east_opt(0).unwrap();
        let mut s = Schedule::default();
        s.add(rule(1, ScheduleAction::StartQueue, 1, 0)).unwrap();
        s.add(rule(1, ScheduleAction::StopQueue, 7, 0)).unwrap();
        s.add(rule(2, ScheduleAction::StartQueue, 3, 0)).unwrap();

        // Closed at 23:00, opened at 06:00: Start for queue 1, Start for 2.
        let mut a = s.clone();
        a.evaluate(at(&tz, 2026, 9, 16, 23, 0), &tz);
        let got = a.evaluate(at(&tz, 2026, 9, 17, 6, 0), &tz);
        assert_eq!(got.get(&QueueId(1)), Some(&ScheduleAction::StartQueue));
        assert_eq!(got.get(&QueueId(2)), Some(&ScheduleAction::StartQueue));

        // Opened at 08:00 instead: the latest for queue 1 is the Stop.
        let mut b = s.clone();
        b.evaluate(at(&tz, 2026, 9, 16, 23, 0), &tz);
        assert_eq!(b.evaluate(at(&tz, 2026, 9, 17, 8, 0), &tz).get(&QueueId(1)), Some(&ScheduleAction::StopQueue));

        // Closed for three days, opened at 00:30: the last 24 h hold a Stop
        // (07:00 yesterday) as the latest for queue 1; nothing older counts.
        let mut c = s.clone();
        c.evaluate(at(&tz, 2026, 9, 14, 0, 0), &tz);
        let got = c.evaluate(at(&tz, 2026, 9, 17, 0, 30), &tz);
        assert_eq!(got.get(&QueueId(1)), Some(&ScheduleAction::StopQueue));
    }

    #[test]
    fn a_clock_moved_back_replays_nothing_and_a_future_stored_time_is_repaired() {
        let tz = FixedOffset::east_opt(0).unwrap();
        let mut s = Schedule::default();
        s.add(rule(1, ScheduleAction::StartQueue, 12, 0)).unwrap();
        let noon = at(&tz, 2026, 9, 17, 12, 0);
        s.evaluate(noon - 60, &tz);
        assert_eq!(s.evaluate(noon + 60, &tz).len(), 1);
        // Clock back an hour, then forward past noon again.
        assert!(s.evaluate(noon - 3600, &tz).is_empty());
        assert_eq!(s.evaluate(noon + 120, &tz).len(), 1, "the 12:00 passed again after a clock change applies once more");
        let s2 = s.clone().repaired(|_| true, noon - 7200);
        assert_eq!(s2.last_evaluated, Some(noon - 7200));
    }

    #[test]
    fn daylight_saving_gaps_and_repeats_are_handled() {
        let mut s = Schedule::default();
        // 02:30 does not exist in Berlin on 2026-03-29 and exists twice on
        // 2026-10-25.
        s.add(rule(1, ScheduleAction::StartQueue, 2, 30)).unwrap();
        let before = Berlin.with_ymd_and_hms(2026, 3, 29, 1, 0, 0).single().unwrap().timestamp();
        s.evaluate(before, &Berlin);
        let after = Berlin.with_ymd_and_hms(2026, 3, 29, 4, 0, 0).single().unwrap().timestamp();
        assert_eq!(s.evaluate(after, &Berlin).len(), 1, "a skipped time still happens");
        let next = s.next_runs(before, &Berlin);
        let fired = Berlin.timestamp_opt(next[&1], 0).single().unwrap();
        assert_eq!((fired.format("%H:%M").to_string()), "03:00", "at the first valid minute after the gap");

        let mut s = Schedule::default();
        s.add(rule(1, ScheduleAction::StartQueue, 2, 30)).unwrap();
        let start = Berlin.with_ymd_and_hms(2026, 10, 25, 1, 0, 0).single().unwrap().timestamp();
        s.evaluate(start, &Berlin);
        let mut count = 0;
        for step in 1..=24 {
            count += s.evaluate(start + step * 15 * 60, &Berlin).len();
        }
        assert_eq!(count, 1, "a repeated local time happens once");
    }

    #[test]
    fn a_one_time_rule_fires_once_on_its_date_and_switches_off() {
        let tz = FixedOffset::east_opt(3600).unwrap();
        let mut s = Schedule::default();
        let date = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        // No days needed when there is a date.
        let id = s.add(ScheduleRuleInput { days: [false; 7], date: Some(date), ..rule(1, ScheduleAction::ResumeQueue, 6, 0) }).unwrap();
        let start = at(&tz, 2026, 11, 1, 0, 0);
        s.evaluate(start, &tz);
        // Its next run is shown even though it is weeks away, and it is a wake.
        let want = at(&tz, 2026, 11, 20, 6, 0);
        assert_eq!(s.next_runs(start, &tz).get(&id), Some(&want));
        assert_eq!(s.next_wake(start, &tz), Some(want));
        // Not on the same weekday of other weeks.
        assert!(s.evaluate(at(&tz, 2026, 11, 13, 7, 0), &tz).is_empty());
        assert_eq!(s.evaluate(at(&tz, 2026, 11, 20, 6, 1), &tz), BTreeMap::from([(QueueId(1), ScheduleAction::ResumeQueue)]));
        assert!(!s.rules()[0].enabled, "kept, switched off");
        assert_eq!(s.next_wake(want, &tz), None);
        assert!(s.evaluate(at(&tz, 2026, 11, 27, 6, 1), &tz).is_empty());
    }

    #[test]
    fn pause_and_stop_are_not_wakes() {
        let tz = FixedOffset::east_opt(0).unwrap();
        let mut s = Schedule::default();
        s.add(rule(1, ScheduleAction::PauseQueue, 1, 0)).unwrap();
        s.add(rule(1, ScheduleAction::StopQueue, 2, 0)).unwrap();
        let now = at(&tz, 2026, 11, 2, 0, 0);
        assert_eq!(s.next_wake(now, &tz), None);
        s.add(rule(1, ScheduleAction::StartQueue, 3, 0)).unwrap();
        assert_eq!(s.next_wake(now, &tz), Some(at(&tz, 2026, 11, 2, 3, 0)));
        // Pause and Resume read and write as their own words.
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("pause_queue"));
        assert!(!json.contains("\"date\""), "a weekly rule carries no date: {json}");
    }

    #[test]
    fn a_tampered_schedule_drops_invalid_rules() {
        let json = r#"{"rules":[
            {"id":1,"queue":1,"action":"start_queue","days":[true,false,false,false,false,false,false],"minute":60,"enabled":true},
            {"id":1,"queue":1,"action":"stop_queue","days":[true,true,true,true,true,true,true],"minute":61,"enabled":true},
            {"id":2,"queue":9,"action":"stop_queue","days":[true,true,true,true,true,true,true],"minute":61,"enabled":true},
            {"id":3,"queue":1,"action":"stop_queue","days":[true,true,true,true,true,true,true],"minute":9999,"enabled":true},
            {"id":4,"queue":1,"action":"stop_queue","days":[false,false,false,false,false,false,false],"minute":5,"enabled":true}
        ],"last_evaluated":99999999999}"#;
        let s: Schedule = serde_json::from_str(json).unwrap();
        let s = s.repaired(|q| q == QueueId(1), 1_000);
        assert_eq!(s.rules().iter().map(|r| r.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(s.last_evaluated, Some(1_000));
        assert!(serde_json::from_str::<Schedule>(r#"{"rules":[{"id":1,"queue":1,"action":"reboot","days":[true,true,true,true,true,true,true],"minute":1,"enabled":true}]}"#).is_err());
    }
}
