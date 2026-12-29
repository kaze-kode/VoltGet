// SPDX-License-Identifier: AGPL-3.0-only
//! A download's recent throughput: what its Progress window's graph draws.
//!
//! The graph shows the last minute. A window opened a minute into a transfer
//! should show that minute, not start empty at the right edge, and a window
//! cannot have been listening before it existed — so the record is kept
//! here, beside the job, from the same progress callback that feeds every
//! other number: one point a second, the total useful speed and each
//! adapter's, for the last [`KEEP`]. Live and in memory only; a paused
//! transfer adds nothing (the gap is the pause, not invented zeros), and a
//! restart of the app starts it again.

use std::collections::VecDeque;

use crate::dto::{InterfaceContribution, LinkRate, ThroughputPoint};

/// How much history is kept: the graph's minute, with room to spare.
pub const KEEP_MS: u64 = 120_000;
/// One point a second: the cadence of the speeds themselves (a three-second
/// average), so more would only repeat them.
pub const EVERY_MS: u64 = 1_000;

#[derive(Debug, Clone, Default)]
pub struct Throughput {
    points: VecDeque<ThroughputPoint>,
}

impl Throughput {
    /// The transfer reported `speed_bps` in total, and each adapter's, at
    /// `at_ms` (Unix milliseconds). Kept if a second has passed since the
    /// last point.
    pub fn record(&mut self, at_ms: u64, speed_bps: u64, links: &[InterfaceContribution]) {
        if self.points.back().is_some_and(|p| at_ms < p.at_unix_ms + EVERY_MS - 50) {
            return;
        }
        self.points.push_back(ThroughputPoint {
            at_unix_ms: at_ms,
            speed_bps,
            links: links.iter().map(|l| LinkRate { interface_id: l.interface_id, speed_bps: l.speed_bps }).collect(),
        });
        while self.points.front().is_some_and(|p| p.at_unix_ms + KEEP_MS < at_ms) {
            self.points.pop_front();
        }
    }

    pub fn points(&self) -> Vec<ThroughputPoint> {
        self.points.iter().cloned().collect()
    }
}

/// The run going on now (RC2 issue 04): when it began, and the bytes it has
/// moved from the network so far. `moved` is `None` for a kind of run that
/// cannot tell them from what was already on disk (a stream's segments
/// found from an earlier attempt, a debrid service's own progress): its
/// time is counted and its bytes are not known, so no average is claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRun {
    pub started_unix_ms: u64,
    pub moved: Option<u64>,
    /// When its finishing work began (RC2 issue 11): its last byte arrived,
    /// and the final save to disk, the checks and the publish (or a media
    /// file's combining, converting and checking) run. From then on its
    /// time is finishing, not transfer. `None` while it transfers.
    pub finishing_since_unix_ms: Option<u64>,
    /// Time it waited, every byte in, for an Add window's Download Now
    /// (RC2 issue 12, [`Self::gate_opened`]): neither transfer nor
    /// finishing. 0 for every other run.
    pub held_ms: u64,
}

impl LiveRun {
    /// A run that began at `started_unix_ms`, transferring.
    pub fn new(started_unix_ms: u64, moved: Option<u64>) -> Self {
        Self { started_unix_ms, moved, finishing_since_unix_ms: None, held_ms: 0 }
    }

    /// Download Now opened its publish gate at `now_unix_ms` (review D3):
    /// the time since its finishing began was the user's wait, held, and its
    /// finishing starts again now. A run still transferring is unchanged.
    pub fn gate_opened(&mut self, now_unix_ms: u64) {
        if let Some(f) = self.finishing_since_unix_ms {
            let now = now_unix_ms.max(f);
            self.held_ms = self.held_ms.saturating_add(now - f);
            self.finishing_since_unix_ms = Some(now);
        }
    }

    /// Its time up to `now_unix_ms`, split: (transferring, finishing). The
    /// finishing part is `None` while it transfers. A wait held at a publish
    /// gate is in neither. A clock that went back never makes either
    /// negative.
    pub fn split(&self, now_unix_ms: u64) -> (u64, Option<u64>) {
        match self.finishing_since_unix_ms {
            Some(f) => {
                let f = f.clamp(self.started_unix_ms, now_unix_ms.max(self.started_unix_ms));
                ((f - self.started_unix_ms).saturating_sub(self.held_ms), Some(now_unix_ms.saturating_sub(f)))
            }
            None => (now_unix_ms.saturating_sub(self.started_unix_ms).saturating_sub(self.held_ms), None),
        }
    }
}

/// The bytes the counted runs moved, from what the earlier ones moved
/// (`earlier`, over `earlier_millis`) and a run that moved `run`. One run
/// that could not tell makes the sum unknown for good: an average over
/// part of the time would not be the download's.
pub fn bytes_after_run(earlier: Option<u64>, earlier_millis: u64, run: Option<u64>) -> Option<u64> {
    counted(earlier, earlier_millis).zip(run).map(|(a, b)| a.saturating_add(b))
}

/// What the download has transferred so far, the run going on now included
/// up to `now_unix_ms` (up to its last byte, once it is finishing): its time
/// in milliseconds and the bytes moved in that time. Both `None` before any
/// run; the bytes `None` when not known.
pub fn transferred(active_millis: u64, active_bytes: Option<u64>, live: Option<LiveRun>, now_unix_ms: u64) -> (Option<u64>, Option<u64>) {
    let live_millis = live.map(|r| r.split(now_unix_ms).0);
    let millis = active_millis.saturating_add(live_millis.unwrap_or(0));
    if millis == 0 && live.is_none() {
        return (None, None);
    }
    let bytes = match live {
        Some(r) => bytes_after_run(active_bytes, active_millis, r.moved),
        None => counted(active_bytes, active_millis),
    };
    (Some(millis), bytes)
}

/// The time its finishing work has taken (RC2 issue 11): what the ended runs
/// measured (`finishing_millis`) and, while the run going on now is
/// finishing, its part up to `now_unix_ms`. `None` when no finishing was
/// ever measured: unknown, never 0.
pub fn finishing(finishing_millis: Option<u64>, live: Option<LiveRun>, now_unix_ms: u64) -> Option<u64> {
    let live = live.and_then(|r| r.split(now_unix_ms).1);
    match (finishing_millis, live) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
    }
}

/// No run counted yet: none moved anything, whatever a record from before
/// the bytes were kept says.
fn counted(earlier: Option<u64>, earlier_millis: u64) -> Option<u64> {
    if earlier_millis == 0 {
        earlier.or(Some(0))
    } else {
        earlier
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(id: u32, bps: u64) -> InterfaceContribution {
        InterfaceContribution { interface_id: id, interface_name: format!("n{id}"), bytes: 0, speed_bps: bps, received_bytes: 0 }
    }

    #[test]
    fn one_point_a_second_of_what_was_measured_for_the_last_two_minutes() {
        let mut t = Throughput::default();
        // Progress arrives several times a second; one point a second is kept.
        for i in 0..40u64 {
            t.record(1_000_000 + i * 250, 1000 + i, &[link(1, 600), link(2, 400 + i)]);
        }
        let p = t.points();
        assert_eq!(p.len(), 10);
        assert!(p.windows(2).all(|w| w[1].at_unix_ms - w[0].at_unix_ms >= 950));
        // Exactly what was reported, per adapter too.
        assert_eq!(p[0].speed_bps, 1000);
        assert_eq!(p[0].links, vec![LinkRate { interface_id: 1, speed_bps: 600 }, LinkRate { interface_id: 2, speed_bps: 400 }]);
        // A pause adds nothing: the next point comes when progress does.
        t.record(1_100_000, 5, &[link(1, 5)]);
        assert_eq!(t.points().len(), 11);
        // Older than two minutes goes.
        t.record(1_000_000 + KEEP_MS + 60_000, 7, &[]);
        assert!(t.points().iter().all(|p| p.at_unix_ms + KEEP_MS >= 1_000_000 + KEEP_MS + 60_000));
    }

    #[test]
    fn transferred_bytes_and_time_cover_the_same_runs() {
        // Never run: nothing to say, not 0.
        assert_eq!(transferred(0, None, None, 5_000), (None, None));
        // The first run, live: its time grows as it goes, with its bytes.
        let live = LiveRun::new(10_000, Some(300));
        assert_eq!(transferred(0, None, Some(live), 12_500), (Some(2_500), Some(300)));
        // It ended after 3 s having moved 400: kept.
        let after = bytes_after_run(None, 0, Some(400));
        assert_eq!(after, Some(400));
        assert_eq!(transferred(3_000, after, None, 99_000), (Some(3_000), Some(400)));
        // A second run adds both, live and once it ends.
        let live = LiveRun::new(50_000, Some(100));
        assert_eq!(transferred(3_000, after, Some(live), 51_000), (Some(4_000), Some(500)));
        assert_eq!(bytes_after_run(after, 3_000, Some(100)), Some(500));
        // A run that cannot tell its bytes: the time counts, the sum is unknown.
        assert_eq!(bytes_after_run(after, 3_000, None), None);
        let unknown = LiveRun::new(50_000, None);
        assert_eq!(transferred(3_000, after, Some(unknown), 52_000), (Some(5_000), None));
        // A record from before the bytes were kept, with time already counted:
        // its average is not known, and stays unknown.
        assert_eq!(transferred(8_000, None, None, 0), (Some(8_000), None));
        assert_eq!(bytes_after_run(None, 8_000, Some(10)), None);
        // A clock that went back never makes the time negative.
        assert_eq!(transferred(1_000, Some(10), Some(LiveRun::new(9_000, Some(0))), 5_000), (Some(1_000), Some(10)));
    }

    #[test]
    fn a_runs_finishing_is_not_its_transfer() {
        // RC2 issue 11: the last byte at 12 s into a run begun at 10 s; at
        // 21 s it has transferred 2 s and finished for 9 s.
        let mut live = LiveRun::new(10_000, Some(300));
        assert_eq!(live.split(12_000), (2_000, None), "transferring: no finishing yet");
        assert_eq!(finishing(None, Some(live), 12_000), None, "unknown, never 0");
        live.finishing_since_unix_ms = Some(12_000);
        assert_eq!(live.split(21_000), (2_000, Some(9_000)));
        assert_eq!(transferred(3_000, Some(100), Some(live), 21_000), (Some(5_000), Some(400)), "the transfer stops at the last byte");
        assert_eq!(finishing(None, Some(live), 21_000), Some(9_000));
        assert_eq!(finishing(Some(1_500), Some(live), 21_000), Some(10_500), "earlier runs' finishing adds");
        assert_eq!(finishing(Some(1_500), None, 21_000), Some(1_500));
        // A clock that went back never makes either negative.
        assert_eq!(live.split(11_000), (1_000, Some(0)));
        assert_eq!(live.split(9_000), (0, Some(0)));
    }

    #[test]
    fn a_wait_at_the_publish_gate_is_neither_transfer_nor_finishing() {
        // Review D3: an Add window's download, its last byte at 12 s, waits
        // at its gate until Download Now at 30 s, then finishes by 31 s.
        let mut live = LiveRun::new(10_000, Some(300));
        live.finishing_since_unix_ms = Some(12_000);
        live.gate_opened(30_000);
        assert_eq!((live.held_ms, live.finishing_since_unix_ms), (18_000, Some(30_000)));
        assert_eq!(live.split(31_000), (2_000, Some(1_000)), "2 s of transfer, 1 s of finishing, the wait in neither");
        assert_eq!(transferred(0, Some(0), Some(live), 31_000).0, Some(2_000));
        assert_eq!(finishing(None, Some(live), 31_000), Some(1_000));
        // Download Now while it still transfers: nothing was held.
        let mut live = LiveRun::new(10_000, None);
        live.gate_opened(11_000);
        assert_eq!((live.held_ms, live.finishing_since_unix_ms), (0, None));
        assert_eq!(live.split(12_000), (2_000, None));
    }
}
