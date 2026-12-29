// SPDX-License-Identifier: AGPL-3.0-only
//! The live speed the windows show (RC2 issue 11): the list's Speed column,
//! the status bar and tray, and the Progress window's figure, rail, legend and
//! graph.
//!
//! The Core's `speed_bps` for an HTTP download is a 3 s boxcar of committed
//! bytes, sampled every 250 ms: every burst or stall moves it twice, once as
//! it enters the window and again 3 s later as it leaves, whatever happens
//! then. The figure shown is instead made here from the committed byte count
//! itself, by this rule:
//!
//! 1. A *measurement* is the bytes committed since the last one divided by
//!    the time they took, formed once at least [`MIN_SPAN`] has passed (a
//!    burst of late events after a disk sync adds to one measurement instead
//!    of making a rate out of a few milliseconds).
//! 2. The *average* is a time-keyed exponentially weighted average of the
//!    measurements with time constant [`TAU`]: decayed bytes over decayed
//!    seconds. Each measurement weighs by the time it covers, older ones fade
//!    by `e^(-age/TAU)`, and nothing is assumed before the first one (no
//!    start-up bias, no extrapolation). A change shows at once and has no
//!    echo when it is [`TAU`] old.
//! 3. The figure is the average, but never more than the fastest measurement
//!    of the last [`RECENT`] seconds. So it never shows a speed nothing
//!    recent reached, and a stall reads 0 (the windows' dash) once it has
//!    lasted [`RECENT`]; a shorter stall shows as a drop (a 1 s stall takes
//!    about 40 % off).
//! 4. A gap of more than [`RESET_GAP`] between events (a pause, a restart) or
//!    a count that goes back starts afresh: an old run never drags a new one.
//! 5. Events may stop altogether: the engine's single-stream path (an origin
//!    without ranges, or of unknown length) reports only when data comes. So
//!    the windows also ask, every [`QUIET_TICK`], for the figure of any
//!    transfer that has sent nothing for [`QUIET`] ([`Smoother::at`]): the
//!    silent time is a measurement of nothing, and the figure falls and reads
//!    0 after [`RECENT`] exactly as it would with events.
//!
//! Only an HTTP transfer (the events with Volt Boost telemetry) is averaged
//! here: its committed count moves in small writes. A torrent's verified
//! bytes move a piece at a time and its rate is libtorrent's own, so it, a
//! stream and anything else keep the Core's figure.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use voltget_app_api::{DownloadProgress, DownloadState};

/// The average's time constant, in seconds.
pub const TAU: f64 = 2.0;
/// The shortest time one measurement covers, in seconds.
pub const MIN_SPAN: f64 = 0.2;
/// The figure never exceeds the fastest measurement of this many last
/// seconds; a stall this long reads 0.
pub const RECENT: f64 = 2.0;
/// Past this many seconds without an event, the average starts afresh.
pub const RESET_GAP: f64 = 5.0;
/// A transfer that has sent no event for this many seconds (three of the
/// Core's 250 ms intervals) is quiet: its figure is made from the time alone.
pub const QUIET: f64 = 0.75;
/// How often the windows look for quiet transfers.
pub const QUIET_TICK: std::time::Duration = std::time::Duration::from_millis(250);

thread_local! {
    static EPOCH: Instant = Instant::now();
}

/// Seconds on the UI thread's clock (the same for every window).
pub fn now() -> f64 {
    EPOCH.with(|e| e.elapsed().as_secs_f64())
}

/// One transfer's (or one network's) shown speed, from its committed bytes.
#[derive(Debug, Default, Clone)]
pub struct Smoother {
    /// When the last measurement ended, and the count then.
    last: Option<(f64, u64)>,
    /// The decayed bytes and seconds of every measurement so far.
    bytes: f64,
    secs: f64,
    /// The measurements of the last [`RECENT`] seconds: (when it ended, bytes a second).
    recent: VecDeque<(f64, f64)>,
    /// When the last event came, and its count (it may not be measured yet).
    seen: Option<(f64, u64)>,
}

impl Smoother {
    /// The committed count is `committed` at `at` (seconds): the figure now,
    /// or `None` while nothing has been measured yet.
    pub fn feed(&mut self, at: f64, committed: u64) -> Option<u64> {
        let Some((t0, b0)) = self.last else {
            self.last = Some((at, committed));
            self.seen = Some((at, committed));
            return None;
        };
        let dt = at - t0;
        if committed < b0 || !(0.0..=RESET_GAP).contains(&dt) {
            *self = Self { last: Some((at, committed)), seen: Some((at, committed)), ..Self::default() };
            return None;
        }
        self.seen = Some((at, committed));
        if dt >= MIN_SPAN {
            let moved = (committed - b0) as f64;
            let keep = (-dt / TAU).exp();
            self.bytes = self.bytes * keep + moved;
            self.secs = self.secs * keep + dt;
            self.recent.push_back((at, moved / dt));
            self.last = Some((at, committed));
        }
        while self.recent.front().is_some_and(|(t, _)| at - t >= RECENT) {
            self.recent.pop_front();
        }
        self.shown()
    }

    /// The figure: the average, capped by the fastest recent measurement;
    /// 0 when none is recent (a stall of [`RECENT`] or more).
    pub fn shown(&self) -> Option<u64> {
        if self.secs <= 0.0 {
            return None;
        }
        let cap = self.recent.iter().map(|(_, r)| *r).fold(0.0, f64::max);
        Some((self.bytes / self.secs).min(cap).max(0.0).floor() as u64)
    }

    /// The figure at `at` of a transfer that has sent no event for [`QUIET`]
    /// or more (module note 5): the time since the last measurement is one
    /// more measurement, of what the last events added to it (usually
    /// nothing), so the figure falls as a stall's does with events and reads
    /// 0 once nothing recent is left. `None` while events come (their figure
    /// stands) and before the first event. Nothing is kept: the next event
    /// measures the whole span itself.
    pub fn at(&self, at: f64) -> Option<u64> {
        let (seen, count) = self.seen?;
        let (t0, b0) = self.last?;
        let dt = at - t0;
        if at - seen < QUIET || dt <= 0.0 {
            return None;
        }
        let moved = count.saturating_sub(b0) as f64;
        let keep = (-dt / TAU).exp();
        let average = (self.bytes * keep + moved) / (self.secs * keep + dt);
        let cap = self.recent.iter().filter(|(t, _)| at - t < RECENT).map(|(_, r)| *r).fold(moved / dt, f64::max);
        Some(average.min(cap).max(0.0).floor() as u64)
    }
}

/// The transfers in `all` that have gone quiet at `at`, each with its figure
/// now ([`Smoother::at`]).
pub fn quiet<K: Copy>(all: &HashMap<K, Smoother>, at: f64) -> Vec<(K, u64)> {
    all.iter().filter_map(|(k, s)| s.at(at).map(|v| (*k, v))).collect()
}

/// Whether a progress event's speed is averaged here (see the module notes).
pub fn averaged(p: &DownloadProgress) -> bool {
    p.volt_boost.is_some() && p.state == DownloadState::Downloading
}

/// The speed to show for progress event `p` at `at`, keeping each
/// transfer's average in `all`: the average for an HTTP transfer once it has
/// a measurement, else the Core's own figure.
pub fn shown(all: &mut HashMap<u64, Smoother>, p: &DownloadProgress, at: f64) -> u64 {
    if !averaged(p) {
        all.remove(&p.id.0);
        return p.speed_bps;
    }
    all.entry(p.id.0).or_default().feed(at, p.downloaded_bytes).unwrap_or(p.speed_bps)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: f64 = 1024.0 * 1024.0;

    /// Feeds a committed counter that moves at `rate(t)` bytes a second,
    /// one event every 250 ms from `from` to `to`, and returns the figures.
    fn run(s: &mut Smoother, count: &mut f64, from: f64, to: f64, rate: impl Fn(f64) -> f64) -> Vec<(f64, Option<u64>, f64)> {
        let mut out = Vec::new();
        let mut t = from;
        while t < to - 1e-9 {
            let next = t + 0.25;
            *count += rate(t) * 0.25;
            out.push((next, s.feed(next, *count as u64), rate(t)));
            t = next;
        }
        out
    }

    #[test]
    fn the_figure_never_exceeds_the_fastest_recent_measurement() {
        // a jagged origin: bursts to 90 MB/s, writer stalls to 0, in a repeating pattern
        let pattern = [40.0, 90.0, 0.0, 10.0, 60.0, 0.0, 0.0, 75.0, 20.0, 55.0, 5.0];
        let mut s = Smoother::default();
        let mut count = 0.0;
        s.feed(0.0, 0);
        let figures = run(&mut s, &mut count, 0.0, 60.0, |t| pattern[((t / 0.25).round() as usize) % pattern.len()] * MB);
        let mut window: VecDeque<(f64, f64)> = VecDeque::new();
        for (at, shown, rate) in figures {
            window.push_back((at, rate));
            while window.front().is_some_and(|(t, _)| at - t >= RECENT) {
                window.pop_front();
            }
            let cap = window.iter().map(|(_, r)| *r).fold(0.0, f64::max);
            let shown = shown.expect("measured") as f64;
            // whole bytes: a measurement can read a few bytes a second off the exact rate
            assert!(shown <= cap + 8.0, "at {at}: {shown} above the recent max {cap}");
            assert!(shown >= 0.0);
        }
    }

    #[test]
    fn a_sustained_level_is_reached_within_five_seconds() {
        // a fresh transfer shows its level at the first measurement (nothing assumed before it)
        let mut s = Smoother::default();
        let mut count = 0.0;
        s.feed(0.0, 0);
        let f = run(&mut s, &mut count, 0.0, 1.0, |_| 50.0 * MB);
        assert_eq!(f[0].1, Some((50.0 * MB) as u64));
        // after a long slow stretch, a step up to 80 MB/s is within 10 % after 5 s
        let mut s = Smoother::default();
        let mut count = 0.0;
        s.feed(0.0, 0);
        run(&mut s, &mut count, 0.0, 30.0, |_| 1.0 * MB);
        let f = run(&mut s, &mut count, 30.0, 40.0, |_| 80.0 * MB);
        let at5 = f.iter().find(|(at, _, _)| *at >= 35.0 - 1e-9).unwrap().1.unwrap() as f64;
        assert!(at5 >= 0.9 * 80.0 * MB, "{}", at5 / MB);
        // and it rises without a step back when the change is TAU old (no window echo)
        let shown: Vec<u64> = f.iter().map(|x| x.1.unwrap()).collect();
        assert!(shown.windows(2).all(|w| w[1] >= w[0]), "{shown:?}");
        assert!((shown.last().copied().unwrap() as f64) <= 80.0 * MB);
    }

    #[test]
    fn a_stall_shows_as_a_drop_and_reads_zero_after_two_seconds() {
        let mut s = Smoother::default();
        let mut count = 0.0;
        s.feed(0.0, 0);
        run(&mut s, &mut count, 0.0, 10.0, |_| 100.0 * MB);
        // the disk holds the writer: nothing is committed from t = 10 s
        let f = run(&mut s, &mut count, 10.0, 14.0, |_| 0.0);
        let at = |t: f64| f.iter().find(|(a, _, _)| (*a - t).abs() < 1e-9).unwrap().1.unwrap() as f64;
        // one second in: clearly lower (about e^-0.5 of the level)
        assert!(at(11.0) < 0.7 * 100.0 * MB, "{}", at(11.0) / MB);
        // two seconds in: the stall is shown as what it is
        assert_eq!(at(12.0), 0.0);
        assert_eq!(at(14.0), 0.0);
        // it comes back when bytes do, at once
        let f = run(&mut s, &mut count, 14.0, 15.0, |_| 100.0 * MB);
        assert!(f[0].1.unwrap() > 0);
    }

    #[test]
    fn a_short_stall_shows_once_with_no_second_step_three_seconds_later() {
        let mut s = Smoother::default();
        let mut count = 0.0;
        s.feed(0.0, 0);
        run(&mut s, &mut count, 0.0, 10.0, |_| 100.0 * MB);
        let f = run(&mut s, &mut count, 10.0, 20.0, |t| if (10.0..11.0).contains(&t) { 0.0 } else { 100.0 * MB });
        let shown: Vec<f64> = f.iter().map(|x| x.1.unwrap() as f64).collect();
        // the dip is seen
        assert!(shown.iter().copied().fold(f64::MAX, f64::min) < 0.7 * 100.0 * MB);
        // from the end of the stall the figure only rises: the boxcar's exit step at 13 s does not exist here
        let after: Vec<f64> = f.iter().filter(|x| x.0 > 11.0).map(|x| x.1.unwrap() as f64).collect();
        assert!(after.windows(2).all(|w| w[1] >= w[0]), "{after:?}");
    }

    #[test]
    fn events_that_stop_altogether_read_zero_after_two_seconds() {
        // RC2 issue 11 (review, batch 2): the single-stream path sends no event while its body stalls
        let mut s = Smoother::default();
        let mut count = 0.0;
        s.feed(0.0, 0);
        run(&mut s, &mut count, 0.0, 10.0, |_| 100.0 * MB);
        let fed = s.shown().expect("measured");
        // the last event came at 10 s: while events still come, their figure stands
        assert_eq!(s.at(10.25), None);
        assert_eq!(s.at(10.5), None);
        // quiet from then on: the figure only falls, a second in clearly lower
        let mut prev = fed;
        for i in 0..=13 {
            let at = 10.75 + i as f64 * 0.25;
            let v = s.at(at).expect("quiet");
            assert!(v <= prev, "at {at}: {v} after {prev}");
            prev = v;
        }
        let one = s.at(11.0).unwrap() as f64;
        assert!(one > 0.0 && one < 0.7 * 100.0 * MB, "{}", one / MB);
        // two seconds in it reads 0 (the windows' dash), and three seconds in still
        assert_eq!(s.at(12.0), Some(0));
        assert_eq!(s.at(13.0), Some(0));
        // the bytes come back: the next event measures the whole span, and the transfer is not quiet
        count += 100.0 * MB * 0.25;
        assert!(s.feed(13.25, count as u64).unwrap() > 0);
        assert_eq!(s.at(13.5), None);
    }

    #[test]
    fn only_quiet_transfers_get_a_figure_from_the_time() {
        let mut a = Smoother::default();
        assert_eq!(a.at(5.0), None, "no event yet: nothing to say");
        a.feed(0.0, 0);
        a.feed(0.25, 1_000);
        let mut b = a.clone();
        b.feed(2.0, 2_000);
        let all: HashMap<u64, Smoother> = [(1, a), (2, b)].into_iter().collect();
        // 1 has been silent for 2 s: 0; 2 sent an event 250 ms ago and keeps its own figure
        assert_eq!(quiet(&all, 2.25), vec![(1, 0)]);
        // a first event and then nothing: what arrived since, over the time (here nothing)
        let mut c = Smoother::default();
        c.feed(0.0, 500);
        assert_eq!(c.at(1.0), Some(0));
    }

    #[test]
    fn bunched_events_and_restarts_make_no_false_rates() {
        let mut s = Smoother::default();
        assert_eq!(s.feed(0.0, 0), None);
        assert_eq!(s.feed(0.25, 2_500_000).map(|v| v / 1000), Some(10_000));
        // a catch-up burst after a sync: three events 2 ms apart are one measurement
        let a = s.feed(0.252, 2_600_000);
        let b = s.feed(0.254, 2_700_000);
        assert_eq!(a, b);
        assert!(a.unwrap() <= 10_000_000);
        // a count that goes back (a restart from 0) starts afresh, nothing carried over
        assert_eq!(s.feed(0.5, 0), None);
        // a long gap (paused) starts afresh too
        let mut s = Smoother::default();
        s.feed(0.0, 0);
        s.feed(1.0, 1_000_000);
        assert_eq!(s.feed(30.0, 1_000_000), None);
    }

    #[test]
    fn only_http_transfers_are_averaged() {
        let p: DownloadProgress = serde_json::from_value(serde_json::json!({
            "id": 3, "state": "downloading", "downloaded_bytes": 0, "total_bytes": null, "speed_bps": 777,
            "eta_seconds": null, "multi_link_active": false, "per_interface": []
        }))
        .unwrap();
        let mut all = HashMap::new();
        // a torrent, a stream, an announcement: the Core's figure, unchanged
        assert_eq!(shown(&mut all, &p, 0.0), 777);
        assert!(all.is_empty());
        let mut http = p.clone();
        http.volt_boost = Some(serde_json::from_value(serde_json::json!({
            "mode": "automatic", "state": "active", "active_connections": 1, "active_segments": 1,
            "active_interfaces": 1, "useful_bps": 777, "interfaces": [], "reason": null
        }))
        .unwrap());
        // before its first measurement: the Core's figure; then its own
        assert_eq!(shown(&mut all, &http, 0.0), 777);
        http.downloaded_bytes = 1_000;
        assert_eq!(shown(&mut all, &http, 0.5), 2_000);
        // paused: the average is dropped
        http.state = DownloadState::Paused;
        assert_eq!(shown(&mut all, &http, 1.0), 777);
        assert!(all.is_empty());
    }
}
