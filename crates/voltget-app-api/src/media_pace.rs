// SPDX-License-Identifier: AGPL-3.0-only
//! How many stream segments to fetch at once.
//!
//! A stream is many small files, not one large one, so Volt Boost's
//! byte-range controller does not apply; this is its counterpart for
//! segments. It starts low, adds one segment at a time while that measurably
//! pays, steps back and holds when it does not, and halves at once when the
//! server pushes back (429, 503, time-outs). Every segment it allows still
//! takes a connection from the global and per-host caps, so a stream never
//! opens more than the rest of VoltGet may.
//!
//! Pure: it is told about finished segments and push-back, with the time, and
//! answers how many may run. The media job does the fetching.

use std::time::{Duration, Instant};

/// Segments at once when a stream starts.
pub(crate) const START: usize = 2;
/// The most segments at once, unless the user's per-download ceiling is lower.
pub(crate) const MAX_SEGMENTS: usize = 12;
/// A level is judged on at least this much time...
const WINDOW: Duration = Duration::from_secs(2);
/// ...and at least this many finished segments.
const MIN_SEGMENTS: u32 = 3;
/// Another segment at once must raise throughput by this much to stay.
const GAIN: f64 = 1.10;
/// After a step that did not pay, or push-back, hold this long before probing.
const HOLD: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub(crate) struct SegmentPace {
    limit: usize,
    max: usize,
    window_start: Instant,
    /// Sum of each counted segment's own rate (bytes/s).
    window_rates: f64,
    window_segments: u32,
    /// The level judged last, and its throughput.
    last: Option<(usize, f64)>,
    hold_until: Option<Instant>,
}

impl SegmentPace {
    pub(crate) fn new(max: usize, now: Instant) -> Self {
        let max = max.clamp(1, MAX_SEGMENTS);
        Self {
            limit: START.min(max),
            max,
            window_start: now,
            window_rates: 0.0,
            window_segments: 0,
            last: None,
            hold_until: None,
        }
    }

    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// A segment that started at `started` finished with this many bytes.
    /// One that started before the current level was set says nothing about
    /// it, and is not counted.
    pub(crate) fn on_segment(&mut self, bytes: u64, started: Instant, now: Instant) {
        if started < self.window_start {
            return;
        }
        let took = now.saturating_duration_since(started).as_secs_f64().max(0.001);
        self.window_rates += bytes as f64 / took;
        self.window_segments += 1;
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed < WINDOW || self.window_segments < MIN_SEGMENTS {
            return;
        }
        // Throughput at this level: the average segment's own rate, times
        // how many run at once. Unlike bytes over the window, it does not
        // depend on where the window happens to cut through segments.
        let bps = self.window_rates / f64::from(self.window_segments) * self.limit as f64;
        self.judge(bps, now);
        self.reset(now);
    }

    /// The server pushed back: fewer at once, and a pause before probing.
    pub(crate) fn on_throttle(&mut self, now: Instant) {
        self.limit = (self.limit / 2).max(1);
        self.last = None;
        self.hold_until = Some(now + HOLD);
        self.reset(now);
    }

    fn reset(&mut self, now: Instant) {
        self.window_start = now;
        self.window_rates = 0.0;
        self.window_segments = 0;
    }

    fn judge(&mut self, bps: f64, now: Instant) {
        if let Some((prev_limit, prev_bps)) = self.last {
            if prev_limit < self.limit && bps < prev_bps * GAIN {
                // The step up did not pay: back, and hold there.
                self.limit = prev_limit;
                self.hold_until = Some(now + HOLD);
                return;
            }
        }
        self.last = Some((self.limit, bps));
        if self.hold_until.is_some_and(|h| now < h) {
            return;
        }
        self.hold_until = None;
        if self.limit < self.max {
            self.limit += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    /// A server that gives `per` bytes/s to each of up to `cap` segments.
    /// Returns the limits the pace chose over `secs` seconds.
    fn simulate(cap: usize, max: usize, secs: u64) -> Vec<usize> {
        let start = Instant::now();
        let mut now = start;
        let mut pace = SegmentPace::new(max, now);
        let per = 1.0 * MB as f64;
        let mut seen = Vec::new();
        while now.duration_since(start) < Duration::from_secs(secs) {
            let n = pace.limit();
            let total = per * n.min(cap) as f64;
            // n segments of 1 MiB each start together and finish together.
            let began = now;
            now += Duration::from_secs_f64(n as f64 * MB as f64 / total);
            for _ in 0..n {
                pace.on_segment(MB, began, now);
            }
            seen.push(pace.limit());
        }
        seen
    }

    #[test]
    fn it_climbs_to_what_the_server_gives_and_no_further() {
        let seen = simulate(5, MAX_SEGMENTS, 600);
        let late = &seen[seen.len() * 3 / 4..];
        assert!(late.iter().all(|&l| (5..=6).contains(&l)), "{late:?}");
        assert!(seen.iter().all(|&l| l <= 6), "never far past the useful level: {seen:?}");
    }

    #[test]
    fn it_stays_low_when_one_is_all_there_is() {
        let seen = simulate(1, MAX_SEGMENTS, 600);
        // It probes one more now and then, and steps straight back.
        assert!(seen.iter().all(|&l| l <= 3), "{seen:?}");
        let probing = seen.iter().filter(|&&l| l == 3).count();
        assert!(probing * 10 < seen.len(), "{probing} of {}", seen.len());
    }

    #[test]
    fn a_fast_server_reaches_the_ceiling_but_not_past_it() {
        let seen = simulate(100, 8, 600);
        assert_eq!(*seen.last().unwrap(), 8);
        assert!(seen.iter().all(|&l| l <= 8));
        let one = simulate(100, 1, 60);
        assert!(one.iter().all(|&l| l == 1));
    }

    #[test]
    fn push_back_halves_at_once_and_holds() {
        let t0 = Instant::now();
        let mut pace = SegmentPace::new(MAX_SEGMENTS, t0);
        pace.limit = 8;
        pace.on_throttle(t0);
        assert_eq!(pace.limit(), 4);
        pace.on_throttle(t0);
        pace.on_throttle(t0);
        pace.on_throttle(t0);
        assert_eq!(pace.limit(), 1, "never below one");
        // Good windows during the hold do not raise it...
        let mut now = t0;
        for _ in 0..5 {
            let began = now;
            now += Duration::from_secs(3);
            for _ in 0..3 {
                pace.on_segment(MB, began, now);
            }
        }
        assert_eq!(pace.limit(), 1);
        // ...after it, it probes again.
        let began = now;
        now += HOLD;
        for _ in 0..3 {
            pace.on_segment(MB, began, now);
        }
        // A segment that began before the level changed is not counted.
        let before = pace.window_segments;
        pace.on_segment(MB, t0, now);
        assert_eq!(pace.window_segments, before);
        assert_eq!(pace.limit(), 2);
    }
}
