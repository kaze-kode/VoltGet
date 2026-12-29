// SPDX-License-Identifier: AGPL-3.0-only
//! Following a live or event HLS media playlist, or a live DASH MPD.
//!
//! DASH: [`DashLiveTracker`] follows one representation of successive
//! [`crate::dash::parse_mpd_live`] readings with the guarantees below,
//! identifying segments by start time and recording missed media as time
//! ([`DashCaptureRecord`]). Both trackers tolerate failed reloads
//! ([`HlsLiveTracker::reload_failed`], [`DashLiveTracker::refresh_failed`]):
//! the capture backs off and goes on, and ends [`CaptureEnd::Failed`] only
//! once failing has used up the stall budget.
//!
//! A live playlist is a sliding window: each reload drops old segments and
//! adds new ones. [`HlsLiveTracker`] is told about each reload and answers
//! which segments are new, in order, whether each continues the one captured
//! before it, and when to reload next. It fetches nothing and keeps no
//! bytes; the media job does that. It is pure and deterministic, so every
//! edge case below is a unit test rather than a network experiment.
//!
//! What it guarantees:
//!
//! - A segment is handed out at most once, by media sequence number, however
//!   often the window repeats it.
//! - Nothing is invented. Segments that left the window before a reload saw
//!   them are a [`Gap`] in the [`CaptureRecord`], and the next segment is
//!   marked as a discontinuity, because its timestamps do not follow.
//! - An older window (a CDN edge serving a stale copy) is ignored. A window
//!   whose sequence numbers went *back* with segments never seen before is a
//!   restarted stream (an encoder restart): it is followed, and recorded.
//! - `EXT-X-ENDLIST` ends the capture with every remaining segment taken.
//!   A capture also ends at the [`Limits`] on duration and segment count, or
//!   when the playlist stops changing for long enough ([`CaptureEnd::Stalled`]).
//!
//! What a live capture cannot promise, and does not: resuming the same
//! bytes. Segments that left the window while the capture was stopped are
//! gone; a resumed capture is a new capture whose record says where it
//! started. Byte-identical resume belongs to on-demand media only.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, SystemTime};

use crate::dash::{LiveMpd, SegmentWindow};
use crate::error::{unsupported, MediaError};
use crate::hls::{InitMap, MediaPlaylist, PlaylistType, Segment};
use crate::limits::Limits;
use crate::plan::Resource;

/// Where a capture starts in the first window it sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAt {
    /// The oldest segment the window still offers. For an EVENT playlist
    /// that is the whole event so far.
    Earliest,
    /// The live edge: the newest segments covering at least three target
    /// durations, the earliest point RFC 8216 6.3.3 lets a client start
    /// near the end of a live playlist.
    LiveEdge,
}

/// Why a capture ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureEnd {
    /// The playlist ended (`EXT-X-ENDLIST`, or it turned into a VOD).
    EndList,
    /// The user stopped it.
    Stopped,
    /// The playlist stopped changing for longer than
    /// [`STALL_TARGET_DURATIONS`] target durations (and at least
    /// [`STALL_MIN`]).
    Stalled,
    /// [`Limits::max_total_duration`] or
    /// [`Limits::max_segments_per_track`] was reached.
    LimitReached,
    /// It failed; what was captured until then is still recorded.
    Failed,
}

/// Segments that left the live window before any reload saw them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    /// First missed media sequence number.
    pub first_sequence: u64,
    /// Last missed media sequence number (inclusive).
    pub last_sequence: u64,
}

impl Gap {
    /// How many segments were missed.
    pub fn segments(&self) -> u64 {
        self.last_sequence - self.first_sequence + 1
    }
}

/// Exactly what a capture took, for the user and for the details view.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureRecord {
    /// Media sequence number of the first captured segment.
    pub first_sequence: Option<u64>,
    /// Media sequence number of the last captured segment.
    pub last_sequence: Option<u64>,
    /// Segments captured.
    pub segments: u64,
    /// Sum of the captured segments' `EXTINF` durations, in seconds.
    pub duration_secs: f64,
    /// Missed stretches, oldest first. At most [`MAX_RECORDED_GAPS`] are
    /// kept; [`CaptureRecord::missed_segments`] counts all of them.
    pub gaps: Vec<Gap>,
    /// Segments missed in total.
    pub missed_segments: u64,
    /// Points where the captured timestamps do not continue: discontinuity
    /// tags crossed, gaps and restarts.
    pub discontinuities: u64,
    /// The stream restarted with lower sequence numbers.
    pub restarts: u32,
    /// Segments the server marked as missing (`EXT-X-GAP`, or a `GAP=YES`
    /// part) and that were therefore passed over, not fetched.
    pub gap_segments: u64,
    /// Reloads observed.
    pub reloads: u64,
    /// Reloads that brought nothing new (unchanged or older windows).
    pub idle_reloads: u64,
    /// Reloads that failed (network error, refused, unreadable playlist)
    /// and were retried, as reported by [`HlsLiveTracker::reload_failed`].
    pub failed_reloads: u64,
    /// Why it ended, once it has.
    pub end: Option<CaptureEnd>,
}

impl CaptureRecord {
    /// Captured duration.
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.duration_secs.max(0.0))
    }

    /// No segment missed and no restart: the capture is one unbroken span
    /// of the stream from its first to its last segment.
    pub fn is_contiguous(&self) -> bool {
        self.missed_segments == 0 && self.restarts == 0
    }
}

/// A segment to fetch, in capture order.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSegment {
    /// The segment, as the playlist gave it (URL, range, key, init map).
    pub segment: Segment,
    /// Its timestamps do not continue the previously captured segment's: a
    /// discontinuity tag, a gap or a restart lies between them. The first
    /// segment of a capture is never one.
    pub discontinuity: bool,
    /// Its initialization section differs from the previous captured
    /// segment's (or it is the first one with an `EXT-X-MAP`).
    pub new_init: bool,
}

/// The answer to one reload.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveStep {
    /// New segments, oldest first.
    pub segments: Vec<LiveSegment>,
    /// The capture has ended (see [`CaptureRecord::end`]); do not reload.
    pub finished: bool,
    /// When to reload, measured from when this reload began (RFC 8216
    /// 6.3.4: the target duration after a change, half of it otherwise).
    pub reload_after: Duration,
}

/// At most this many gaps are listed in a record.
pub const MAX_RECORDED_GAPS: usize = 256;
/// A playlist unchanged for this many target durations has stalled...
pub const STALL_TARGET_DURATIONS: u32 = 6;
/// ...and for at least this long.
pub const STALL_MIN: Duration = Duration::from_secs(60);
/// Reload waits are capped here whatever the target duration claims: a
/// hostile playlist must not park a capture for days.
pub const MAX_RELOAD_WAIT: Duration = Duration::from_secs(30);
/// How many offered segment URLs are remembered to tell a stale window
/// from a restarted stream.
const REMEMBERED_URLS: usize = 4096;

/// Follows one live or event media playlist across reloads.
#[derive(Debug)]
pub struct HlsLiveTracker {
    start: StartAt,
    limits: Limits,
    /// The next media sequence number to take.
    next: Option<u64>,
    last_dsn: Option<u64>,
    /// The previous captured segment's initialization section, as
    /// [`map_key`] names it.
    last_map: Option<Option<String>>,
    target: Duration,
    /// Suggested waiting accumulated over reloads that brought nothing.
    idle_for: Duration,
    /// Reloads that failed since the last one that succeeded.
    failures_in_row: u32,
    /// Recently offered URLs without their query (tokens rotate).
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    record: CaptureRecord,
}

/// How long to wait after the `n`th failed reload in a row (from 1): one
/// second, doubling, at most [`MAX_RELOAD_WAIT`].
fn failure_backoff(n: u32) -> Duration {
    let doublings = n.saturating_sub(1).min(5);
    (Duration::from_secs(1) * (1u32 << doublings)).min(MAX_RELOAD_WAIT)
}

/// How long a playlist may bring nothing new (or fail to load) before the
/// capture gives up: [`STALL_TARGET_DURATIONS`] segment durations, at least
/// [`STALL_MIN`].
fn stall_budget(segment: Duration) -> Duration {
    segment.saturating_mul(STALL_TARGET_DURATIONS).max(STALL_MIN)
}

/// An initialization section by URL without its query (tokens rotate
/// between reloads of the same window) and range.
fn map_key(map: Option<&InitMap>) -> Option<String> {
    map.map(|m| {
        let mut u = m.uri.clone();
        u.set_query(None);
        format!("{u}#{:?}", m.byte_range)
    })
}

fn url_key(segment: &Segment) -> String {
    let mut u = segment.uri.clone();
    u.set_query(None);
    match segment.byte_range {
        Some((a, b)) => format!("{u}#{a}-{b}"),
        None => u.to_string(),
    }
}

/// Where an HLS capture had got to, so that a later run continues after it
/// rather than taking the same segments again. Only a number: nothing of a
/// segment's (possibly signed) address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlsPosition {
    /// The next media sequence number to take.
    pub next_sequence: u64,
}

impl HlsLiveTracker {
    /// Where the capture has got to; `None` before its first segment.
    pub fn position(&self) -> Option<HlsPosition> {
        self.next.map(|next_sequence| HlsPosition { next_sequence })
    }

    /// A tracker that continues a capture an earlier run stopped at
    /// `position`: it takes nothing before `next_sequence`, and what left the
    /// window meanwhile is a [`Gap`] in its record. Its record covers this
    /// run only; it does not know whether the window it first sees is stale,
    /// since it saw none of the earlier ones.
    pub fn resume(position: HlsPosition, limits: &Limits) -> Self {
        let mut tracker = HlsLiveTracker::new(StartAt::Earliest, limits);
        tracker.next = Some(position.next_sequence);
        tracker
    }

    /// A tracker that starts at `start` and stops at `limits`.
    pub fn new(start: StartAt, limits: &Limits) -> Self {
        HlsLiveTracker {
            start,
            limits: limits.clone(),
            next: None,
            last_dsn: None,
            last_map: None,
            target: Duration::from_secs(1),
            idle_for: Duration::ZERO,
            failures_in_row: 0,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            record: CaptureRecord::default(),
        }
    }

    /// A reload failed (the request failed or was refused, or the playlist
    /// could not be read). The capture goes on: the answer says when to try
    /// again, backing off from one second up to [`MAX_RELOAD_WAIT`]. Time
    /// spent failing counts towards the stall budget; once that is spent
    /// the capture ends [`CaptureEnd::Failed`] with what it has. Segments
    /// that left the window meanwhile become a [`Gap`] at the next good
    /// reload, never a silent jump.
    pub fn reload_failed(&mut self) -> LiveStep {
        if self.record.end.is_some() {
            return LiveStep {
                segments: Vec::new(),
                finished: true,
                reload_after: Duration::ZERO,
            };
        }
        self.record.failed_reloads = self.record.failed_reloads.saturating_add(1);
        self.failures_in_row = self.failures_in_row.saturating_add(1);
        let wait = failure_backoff(self.failures_in_row);
        self.idle_for = self.idle_for.saturating_add(wait);
        if self.idle_for >= stall_budget(self.target) {
            return self.finish(CaptureEnd::Failed);
        }
        LiveStep {
            segments: Vec::new(),
            finished: false,
            reload_after: wait,
        }
    }

    /// What has been captured so far.
    pub fn record(&self) -> &CaptureRecord {
        &self.record
    }

    /// The capture has ended.
    pub fn is_finished(&self) -> bool {
        self.record.end.is_some()
    }

    /// The user stopped the capture. Segments already handed out remain
    /// part of it; the record says it was stopped.
    pub fn stop(&mut self) -> &CaptureRecord {
        self.record.end.get_or_insert(CaptureEnd::Stopped);
        &self.record
    }

    /// The capture failed (the job gave up on reloads or segments).
    pub fn fail(&mut self) -> &CaptureRecord {
        self.record.end.get_or_insert(CaptureEnd::Failed);
        &self.record
    }

    fn reload_wait(&self, changed: bool) -> Duration {
        let wait = if changed { self.target } else { self.target / 2 };
        wait.clamp(Duration::from_millis(500), MAX_RELOAD_WAIT)
    }

    fn finish(&mut self, end: CaptureEnd) -> LiveStep {
        self.record.end.get_or_insert(end);
        LiveStep {
            segments: Vec::new(),
            finished: true,
            reload_after: Duration::ZERO,
        }
    }

    fn remember(&mut self, key: String) {
        if self.seen.insert(key.clone()) {
            self.seen_order.push_back(key);
            if self.seen_order.len() > REMEMBERED_URLS {
                if let Some(old) = self.seen_order.pop_front() {
                    self.seen.remove(&old);
                }
            }
        }
    }

    fn add_gap(&mut self, first: u64, last: u64) {
        let gap = Gap {
            first_sequence: first,
            last_sequence: last,
        };
        self.record.missed_segments = self.record.missed_segments.saturating_add(gap.segments());
        if self.record.gaps.len() < MAX_RECORDED_GAPS {
            self.record.gaps.push(gap);
        }
    }

    /// Index of the first segment to take from the first window.
    fn first_index(&self, playlist: &MediaPlaylist) -> usize {
        let segments = &playlist.segments;
        if self.start == StartAt::Earliest || playlist.end_list {
            return 0;
        }
        let want = 3.0 * self.target.as_secs_f64();
        let mut covered = 0.0;
        for (i, s) in segments.iter().enumerate().rev() {
            covered += s.duration;
            if covered >= want {
                return i;
            }
        }
        0
    }

    /// Takes in one reload of the playlist and returns what is new.
    pub fn observe(&mut self, playlist: &MediaPlaylist) -> LiveStep {
        if self.record.end.is_some() {
            return LiveStep {
                segments: Vec::new(),
                finished: true,
                reload_after: Duration::ZERO,
            };
        }
        self.record.reloads = self.record.reloads.saturating_add(1);
        self.failures_in_row = 0;
        self.target = Duration::from_secs(playlist.target_duration.max(1));
        let ended = playlist.end_list || playlist.playlist_type == Some(PlaylistType::Vod);

        let window_first = playlist.media_sequence;
        let take_from: Option<(usize, bool)> = match self.next {
            None => (!playlist.segments.is_empty()).then(|| (self.first_index(playlist), false)),
            Some(next) => {
                let window_end = window_first.saturating_add(playlist.segments.len() as u64);
                if window_end > next {
                    // Something new. Anything between `next` and the window
                    // start left before we saw it.
                    if window_first > next {
                        self.add_gap(next, window_first - 1);
                        Some((0, true))
                    } else {
                        let skip = usize::try_from(next - window_first).unwrap_or(usize::MAX);
                        Some((skip, false))
                    }
                } else if !playlist.segments.is_empty()
                    && window_end < next
                    && playlist
                        .segments
                        .iter()
                        .all(|s| !self.seen.contains(&url_key(s)))
                {
                    // Lower numbers and nothing we have seen: it restarted.
                    self.record.restarts = self.record.restarts.saturating_add(1);
                    Some((0, true))
                } else {
                    // The same window, or an older copy of it.
                    None
                }
            }
        };

        let mut out = Vec::new();
        if let Some((from, broken)) = take_from {
            let mut broken = broken;
            for segment in playlist.segments.iter().skip(from) {
                if segment.gap {
                    // Passed over, never fetched, and never asked for again.
                    self.record.gap_segments = self.record.gap_segments.saturating_add(1);
                    self.next = Some(segment.sequence.saturating_add(1));
                    continue;
                }
                let next_segments = self.record.segments.saturating_add(1);
                let next_secs = self.record.duration_secs + segment.duration;
                if next_segments > self.limits.max_segments_per_track
                    || next_secs > self.limits.max_total_duration.as_secs_f64()
                {
                    self.record.end = Some(CaptureEnd::LimitReached);
                    break;
                }
                let discontinuity = self.record.segments > 0
                    && (broken || self.last_dsn != Some(segment.discontinuity_sequence));
                broken = false;
                let map = map_key(segment.map.as_ref());
                let new_init = map.is_some() && self.last_map.as_ref() != Some(&map);
                if discontinuity {
                    self.record.discontinuities = self.record.discontinuities.saturating_add(1);
                }
                self.record.first_sequence.get_or_insert(segment.sequence);
                self.record.last_sequence = Some(segment.sequence);
                self.record.segments = next_segments;
                self.record.duration_secs = next_secs;
                self.last_dsn = Some(segment.discontinuity_sequence);
                self.last_map = Some(map);
                self.next = Some(segment.sequence.saturating_add(1));
                out.push(LiveSegment {
                    segment: segment.clone(),
                    discontinuity,
                    new_init,
                });
            }
        }

        // Every segment a window offered, taken or not, so that an older copy
        // of a window is recognised as stale rather than as a restart.
        let offered: Vec<String> = playlist
            .segments
            .iter()
            .rev()
            .take(REMEMBERED_URLS)
            .map(url_key)
            .collect();
        for key in offered.into_iter().rev() {
            self.remember(key);
        }

        if self.record.end == Some(CaptureEnd::LimitReached) {
            return LiveStep {
                segments: out,
                finished: true,
                reload_after: Duration::ZERO,
            };
        }
        if ended {
            self.record.end = Some(CaptureEnd::EndList);
            return LiveStep {
                segments: out,
                finished: true,
                reload_after: Duration::ZERO,
            };
        }
        let changed = !out.is_empty();
        let reload_after = self.reload_wait(changed);
        if changed {
            self.idle_for = Duration::ZERO;
        } else {
            self.record.idle_reloads = self.record.idle_reloads.saturating_add(1);
            self.idle_for = self.idle_for.saturating_add(reload_after);
            if self.idle_for >= stall_budget(self.target) {
                return self.finish(CaptureEnd::Stalled);
            }
        }
        LiveStep {
            segments: out,
            finished: false,
            reload_after,
        }
    }
}

// ---------------------------------------------------------------------------
// DASH
// ---------------------------------------------------------------------------

/// Media time a DASH capture did not get: `[start, end)` in the
/// representation's timescale ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeGap {
    /// Where the missing stretch starts.
    pub start: u64,
    /// Where it ends (exclusive): the start of the next captured segment.
    pub end: u64,
}

/// Exactly what a DASH capture took. Segments are identified by their
/// start time, which is exact in a DASH window; missed media is therefore
/// recorded as time, not guessed as a segment count.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DashCaptureRecord {
    /// The representation followed.
    pub representation_id: String,
    /// Ticks per second of every time below (0 before the first reading).
    pub timescale: u64,
    /// Start of the first captured segment.
    pub first_time: Option<u64>,
    /// End of the last captured segment.
    pub end_time: Option<u64>,
    /// `$Number$` of the first captured segment, as the MPD numbered it.
    pub first_number: Option<u64>,
    /// `$Number$` of the last captured segment.
    pub last_number: Option<u64>,
    /// Segments captured.
    pub segments: u64,
    /// Their total duration, in seconds.
    pub duration_secs: f64,
    /// Missed stretches, oldest first: media that left the time-shift
    /// window before a reading saw it, or that the timeline skipped. At
    /// most [`MAX_RECORDED_GAPS`] are listed; `missed_secs` counts all.
    pub gaps: Vec<TimeGap>,
    /// Media time missed in total, in seconds.
    pub missed_secs: f64,
    /// Points where captured timestamps do not continue: gaps and restarts.
    pub discontinuities: u64,
    /// The stream restarted (new availability start, new timescale, or a
    /// timeline that went back with segments never offered before).
    pub restarts: u32,
    /// MPD readings observed.
    pub reloads: u64,
    /// Readings that brought nothing new.
    pub idle_reloads: u64,
    /// Readings that failed and were retried
    /// ([`DashLiveTracker::refresh_failed`]).
    pub failed_reloads: u64,
    /// Why it ended, once it has.
    pub end: Option<CaptureEnd>,
}

impl DashCaptureRecord {
    /// Captured duration.
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.duration_secs.max(0.0))
    }

    /// Nothing missed and no restart: one unbroken span of the stream.
    pub fn is_contiguous(&self) -> bool {
        self.gaps.is_empty() && self.missed_secs == 0.0 && self.restarts == 0
    }
}

/// A DASH segment to fetch, in capture order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashLiveSegment {
    /// Where to fetch it.
    pub resource: Resource,
    /// The representation's initialization section, if any.
    pub init: Option<Resource>,
    /// `$Number$`.
    pub number: u64,
    /// Start, in timescale ticks.
    pub time: u64,
    /// Duration, in timescale ticks.
    pub duration: u64,
    /// Its timestamps do not continue the previous captured segment's (a
    /// gap or a restart lies between). Never true for the first segment.
    pub discontinuity: bool,
    /// Its initialization section differs from the previous captured
    /// segment's (or it is the first one with one).
    pub new_init: bool,
}

/// The answer to one MPD reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashLiveStep {
    /// New segments, oldest first.
    pub segments: Vec<DashLiveSegment>,
    /// The capture has ended (see [`DashCaptureRecord::end`]); stop reading.
    pub finished: bool,
    /// When to read the MPD again, from when this reading began:
    /// `minimumUpdatePeriod` after a change (the longest segment duration
    /// when the MPD gives none or zero), half of it otherwise, kept between
    /// half a second and [`MAX_RELOAD_WAIT`].
    pub reload_after: Duration,
}

/// Follows one representation of a live MPD across readings.
///
/// The DASH counterpart of [`HlsLiveTracker`], with the same guarantees: a
/// segment is handed out at most once (by start time, so a packager that
/// renumbers its timeline cannot make old segments new); nothing is
/// invented, and media that left the time-shift window unseen is a
/// [`TimeGap`]; a stale reading is ignored and a restarted stream is
/// followed and recorded; a reading that comes back static (or reaches the
/// period's announced end) ends the capture with every remaining segment;
/// limits, a stall or persistent refresh failures end it too, with an exact
/// [`DashCaptureRecord`]. DRM appearing in a later reading ends the capture
/// as failed and is refused, never fetched.
#[derive(Debug)]
pub struct DashLiveTracker {
    start: StartAt,
    limits: Limits,
    /// End of the last captured segment, in ticks.
    next: Option<u64>,
    timescale: Option<u64>,
    availability_start: Option<Option<SystemTime>>,
    last_init: Option<Option<String>>,
    /// The longest segment duration seen in the latest window.
    segment: Duration,
    idle_for: Duration,
    failures_in_row: u32,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    record: DashCaptureRecord,
}

fn resource_key(r: &Resource) -> String {
    let mut u = r.url.clone();
    u.set_query(None);
    match r.byte_range {
        Some((a, b)) => format!("{u}#{a}-{b}"),
        None => u.to_string(),
    }
}

fn ticks_to_duration(ticks: u64, timescale: u64) -> Duration {
    let ns = u128::from(ticks) * 1_000_000_000 / u128::from(timescale.max(1));
    Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
}

fn ticks_to_secs(ticks: u64, timescale: u64) -> f64 {
    ticks as f64 / timescale.max(1) as f64
}

/// Where a DASH capture had got to, so that a later run continues after it.
/// Times only, nothing of a segment's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DashPosition {
    /// End of the last captured segment, in `timescale` ticks.
    pub next_time: u64,
    /// The representation's timescale then: a different one later is a
    /// restarted stream.
    pub timescale: u64,
    /// `availabilityStartTime` then: a different one later is a restart too.
    pub availability_start: Option<SystemTime>,
}

impl DashLiveTracker {
    /// Where the capture has got to; `None` before its first segment.
    pub fn position(&self) -> Option<DashPosition> {
        Some(DashPosition {
            next_time: self.next?,
            timescale: self.timescale?,
            availability_start: self.availability_start.flatten(),
        })
    }

    /// A tracker that continues a capture of `representation_id` an earlier
    /// run stopped at `position`: it takes nothing that starts before
    /// `next_time`, media that left the window meanwhile is a [`TimeGap`],
    /// and a new clock (timescale or availability start) is a restart.
    pub fn resume(representation_id: &str, position: DashPosition, limits: &Limits) -> Self {
        let mut tracker = DashLiveTracker::new(representation_id, StartAt::Earliest, limits);
        tracker.next = Some(position.next_time);
        tracker.timescale = Some(position.timescale);
        tracker.availability_start = Some(position.availability_start);
        tracker
    }

    /// A tracker for the representation `representation_id` (from
    /// [`crate::plan::plan_dash_live`]) that starts at `start` and stops at
    /// `limits`.
    pub fn new(representation_id: &str, start: StartAt, limits: &Limits) -> Self {
        DashLiveTracker {
            start,
            limits: limits.clone(),
            next: None,
            timescale: None,
            availability_start: None,
            last_init: None,
            segment: Duration::from_secs(1),
            idle_for: Duration::ZERO,
            failures_in_row: 0,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            record: DashCaptureRecord {
                representation_id: representation_id.to_owned(),
                ..DashCaptureRecord::default()
            },
        }
    }

    /// What has been captured so far.
    pub fn record(&self) -> &DashCaptureRecord {
        &self.record
    }

    /// The capture has ended.
    pub fn is_finished(&self) -> bool {
        self.record.end.is_some()
    }

    /// The user stopped the capture; what was handed out stays part of it.
    pub fn stop(&mut self) -> &DashCaptureRecord {
        self.record.end.get_or_insert(CaptureEnd::Stopped);
        &self.record
    }

    /// The capture failed (the job gave up on segments).
    pub fn fail(&mut self) -> &DashCaptureRecord {
        self.record.end.get_or_insert(CaptureEnd::Failed);
        &self.record
    }

    fn done() -> DashLiveStep {
        DashLiveStep {
            segments: Vec::new(),
            finished: true,
            reload_after: Duration::ZERO,
        }
    }

    fn end_with(&mut self, end: CaptureEnd, segments: Vec<DashLiveSegment>) -> DashLiveStep {
        self.record.end.get_or_insert(end);
        DashLiveStep {
            segments,
            finished: true,
            reload_after: Duration::ZERO,
        }
    }

    fn reload_wait(&self, live: &LiveMpd, changed: bool) -> Duration {
        let base = live
            .minimum_update_period
            .filter(|d| !d.is_zero())
            .unwrap_or(self.segment);
        let wait = if changed { base } else { base / 2 };
        wait.clamp(Duration::from_millis(500), MAX_RELOAD_WAIT)
    }

    /// A reading that brought nothing new: wait, and give up once the
    /// stall budget is spent.
    fn idle(&mut self, live: &LiveMpd) -> DashLiveStep {
        self.record.idle_reloads = self.record.idle_reloads.saturating_add(1);
        let wait = self.reload_wait(live, false);
        self.idle_for = self.idle_for.saturating_add(wait);
        if self.idle_for >= stall_budget(self.segment) {
            return self.end_with(CaptureEnd::Stalled, Vec::new());
        }
        DashLiveStep {
            segments: Vec::new(),
            finished: false,
            reload_after: wait,
        }
    }

    fn remember(&mut self, key: String) {
        if self.seen.insert(key.clone()) {
            self.seen_order.push_back(key);
            if self.seen_order.len() > REMEMBERED_URLS {
                if let Some(old) = self.seen_order.pop_front() {
                    self.seen.remove(&old);
                }
            }
        }
    }

    fn add_gap(&mut self, start: u64, end: u64, timescale: u64) {
        self.record.missed_secs += ticks_to_secs(end - start, timescale);
        if self.record.gaps.len() < MAX_RECORDED_GAPS {
            self.record.gaps.push(TimeGap { start, end });
        }
    }

    /// Index of the first segment to take from the first window: the
    /// oldest for [`StartAt::Earliest`] or an ended stream; otherwise the
    /// newest segments covering `suggestedPresentationDelay` (three of the
    /// longest segments when the MPD suggests none).
    fn first_index(&self, live: &LiveMpd, window: &SegmentWindow) -> usize {
        if self.start == StartAt::Earliest || !live.dynamic {
            return 0;
        }
        let want = live
            .suggested_presentation_delay
            .unwrap_or_else(|| self.segment.saturating_mul(3));
        let mut covered = Duration::ZERO;
        for (i, s) in window.segments.iter().enumerate().rev() {
            covered += ticks_to_duration(s.duration, window.timescale);
            if covered >= want {
                return i;
            }
        }
        0
    }

    /// A reading of the MPD failed (request failed or refused, or the MPD
    /// could not be read). As [`HlsLiveTracker::reload_failed`]: retry
    /// with a backoff from one second up to [`MAX_RELOAD_WAIT`]; once the
    /// stall budget is spent failing, the capture ends
    /// [`CaptureEnd::Failed`] with what it has.
    pub fn refresh_failed(&mut self) -> DashLiveStep {
        if self.record.end.is_some() {
            return Self::done();
        }
        self.record.failed_reloads = self.record.failed_reloads.saturating_add(1);
        self.failures_in_row = self.failures_in_row.saturating_add(1);
        let wait = failure_backoff(self.failures_in_row);
        self.idle_for = self.idle_for.saturating_add(wait);
        if self.idle_for >= stall_budget(self.segment) {
            return self.end_with(CaptureEnd::Failed, Vec::new());
        }
        DashLiveStep {
            segments: Vec::new(),
            finished: false,
            reload_after: wait,
        }
    }

    /// Takes in one reading of the MPD and returns what is new.
    ///
    /// `Err` only when the representation has become DRM-protected, or
    /// its window cannot be built within the URL and size policy; the
    /// capture has then ended [`CaptureEnd::Failed`] and its record stands.
    /// A reading without the representation is an idle reading.
    pub fn observe(&mut self, live: &LiveMpd) -> Result<DashLiveStep, MediaError> {
        if self.record.end.is_some() {
            return Ok(Self::done());
        }
        self.record.reloads = self.record.reloads.saturating_add(1);
        self.failures_in_row = 0;
        let Some((rep, protected)) = live.representation(&self.record.representation_id) else {
            return Ok(self.idle(live));
        };
        if protected {
            self.record.end = Some(CaptureEnd::Failed);
            return Err(unsupported("DRM-protected"));
        }
        // The window is bounded by the limits the MPD was read with; the
        // tracker's own limits bound the capture.
        let window = match rep.segment_window(&live.mpd.limits) {
            Ok(w) => w,
            Err(e) => {
                self.record.end = Some(CaptureEnd::Failed);
                return Err(e);
            }
        };
        let ts = window.timescale;
        if let Some(longest) = window.segments.iter().map(|s| s.duration).max() {
            self.segment = ticks_to_duration(longest, ts).max(Duration::from_millis(1));
        }
        let restarted_clock = matches!(self.availability_start, Some(prev) if prev != live.availability_start_time)
            || matches!(self.timescale, Some(prev) if prev != ts);
        self.availability_start = Some(live.availability_start_time);
        self.timescale = Some(ts);
        self.record.timescale = ts;
        let complete = !live.dynamic
            || window.end_time.is_some_and(|end| {
                window
                    .segments
                    .last()
                    .is_some_and(|s| s.time.saturating_add(s.duration) >= end)
            });

        // (index to take from, the stream restarted)
        let take: Option<(usize, bool)> = match self.next {
            None => (!window.segments.is_empty()).then(|| (self.first_index(live, &window), false)),
            Some(_) if restarted_clock && !window.segments.is_empty() => Some((0, true)),
            Some(next) => match window.segments.iter().position(|s| s.time >= next) {
                Some(i) => Some((i, false)),
                None if !window.segments.is_empty()
                    && window
                        .segments
                        .iter()
                        .all(|s| !self.seen.contains(&resource_key(&s.resource))) =>
                {
                    // Earlier times and nothing offered before: a restart.
                    Some((0, true))
                }
                None => None,
            },
        };

        let mut out = Vec::new();
        let mut limited = false;
        if let Some((from, restarted)) = take {
            if restarted {
                self.record.restarts = self.record.restarts.saturating_add(1);
            }
            let mut cursor = if restarted { None } else { self.next };
            let mut broken = restarted;
            let init_key = window.init.as_ref().map(resource_key);
            for s in window.segments.iter().skip(from) {
                if let Some(next) = cursor {
                    if s.time < next {
                        // Overlaps what was captured: already have it.
                        continue;
                    }
                    if s.time > next {
                        self.add_gap(next, s.time, ts);
                        broken = true;
                    }
                }
                let secs = ticks_to_secs(s.duration, ts);
                if self.record.segments.saturating_add(1) > self.limits.max_segments_per_track
                    || self.record.duration_secs + secs > self.limits.max_total_duration.as_secs_f64()
                {
                    limited = true;
                    break;
                }
                let discontinuity = self.record.segments > 0 && broken;
                broken = false;
                if discontinuity {
                    self.record.discontinuities = self.record.discontinuities.saturating_add(1);
                }
                let new_init = init_key.is_some() && self.last_init.as_ref() != Some(&init_key);
                let end = s.time.saturating_add(s.duration);
                self.record.first_time.get_or_insert(s.time);
                self.record.first_number.get_or_insert(s.number);
                self.record.end_time = Some(end);
                self.record.last_number = Some(s.number);
                self.record.segments += 1;
                self.record.duration_secs += secs;
                self.last_init = Some(init_key.clone());
                self.next = Some(end);
                cursor = Some(end);
                out.push(DashLiveSegment {
                    resource: s.resource.clone(),
                    init: window.init.clone(),
                    number: s.number,
                    time: s.time,
                    duration: s.duration,
                    discontinuity,
                    new_init,
                });
            }
        }

        let offered: Vec<String> = window
            .segments
            .iter()
            .rev()
            .take(REMEMBERED_URLS)
            .map(|s| resource_key(&s.resource))
            .collect();
        for key in offered.into_iter().rev() {
            self.remember(key);
        }

        if limited {
            return Ok(self.end_with(CaptureEnd::LimitReached, out));
        }
        if complete {
            return Ok(self.end_with(CaptureEnd::EndList, out));
        }
        if out.is_empty() {
            return Ok(self.idle(live));
        }
        self.idle_for = Duration::ZERO;
        Ok(DashLiveStep {
            reload_after: self.reload_wait(live, true),
            segments: out,
            finished: false,
        })
    }
}
