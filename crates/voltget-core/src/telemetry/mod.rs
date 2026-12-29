// SPDX-License-Identifier: AGPL-3.0-only
//! Aggregated progress reporting.
//!
//! Two rules shape this module.
//!
//! **Report reality.** The per-interface numbers come from bytes that were
//! committed to disk by a connection whose binding was verified, never from an
//! assumption about which adapter a worker was "assigned" to. If only one link
//! is transferring, the snapshot says so, and the UI must not claim otherwise.
//!
//! **Do not flood the UI.** Progress is aggregated in Rust and emitted on a
//! fixed cadence. The engine this replaces pushed a full state snapshot on
//! every change and sampled its speed graph per event, so the graph's time axis
//! moved when the user opened a settings dialog.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::interfaces::InterfaceId;
use crate::scheduler::boost::{BoostMode, ChangeReason, DiskPressure};
use crate::scheduler::policy::LinkHealth;
use crate::scheduler::RangeSet;

/// How many equal slices a [`RangeMap`] divides a file into.
pub const RANGE_BUCKETS: usize = 96;

/// Added to a slice's value when a connection is writing into it now.
pub const RANGE_ACTIVE: u8 = 0x80;

/// The file at a glance, for a segmented progress bar: [`RANGE_BUCKETS`]
/// equal slices of it, each saying how much of it is on disk (0 to 100, a
/// percentage, never rounded up to 100 before it is whole) and whether a
/// connection is writing into it at this moment ([`RANGE_ACTIVE`], added).
///
/// Only what the ledger knows: the ranges committed to disk and where each
/// lease is writing. No offsets or sizes leave the engine, and a slice is
/// never shown fuller than it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RangeMap(pub Vec<u8>);

impl RangeMap {
    /// The map of a `total`-byte file with `written` on disk and a
    /// connection writing at each of `cursors`. `None` for a file of no
    /// known length.
    pub fn of(total: u64, written: &RangeSet, cursors: impl IntoIterator<Item = u64>) -> Option<Self> {
        if total == 0 {
            return None;
        }
        let n = RANGE_BUCKETS as u128;
        let edge = |i: usize| -> u64 { ((total as u128 * i as u128) / n) as u64 };
        // The slice holding byte `at`: the last whose edge is at or before
        // it, by the same arithmetic as `edge`.
        let bucket = |at: u64| -> usize {
            let at = at.min(total - 1) as u128 + 1;
            (((at * n).div_ceil(total as u128)) as usize).saturating_sub(1).min(RANGE_BUCKETS - 1)
        };
        let mut filled = vec![0u64; RANGE_BUCKETS];
        for r in written.iter() {
            let (start, end) = (r.start.min(total), r.end.min(total));
            if start >= end {
                continue;
            }
            for (i, f) in filled.iter_mut().enumerate().take(bucket(end - 1) + 1).skip(bucket(start)) {
                *f += end.min(edge(i + 1)).saturating_sub(start.max(edge(i)));
            }
        }
        // A file smaller than the map has slices holding no byte: each reads
        // as the next slice that holds one, so a tiny file is not drawn full
        // of holes.
        const EMPTY: u8 = u8::MAX;
        let mut out: Vec<u8> = filled
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let size = edge(i + 1) - edge(i);
                match size {
                    0 => EMPTY,
                    _ if *f >= size => 100,
                    _ => ((*f as u128 * 100) / size as u128).min(99) as u8,
                }
            })
            .collect();
        let mut next = EMPTY;
        for v in out.iter_mut().rev() {
            if *v == EMPTY {
                *v = next;
            } else {
                next = *v;
            }
        }
        let mut last = 0;
        for v in out.iter_mut() {
            if *v == EMPTY {
                *v = last;
            } else {
                last = *v;
            }
        }
        for c in cursors {
            if c < total {
                out[bucket(c)] |= RANGE_ACTIVE;
            }
        }
        Some(Self(out))
    }
}

/// Live state of one link, as shown in the UI.
#[derive(Debug, Clone, Serialize)]
pub struct LinkTelemetry {
    pub interface_id: u32,
    pub name: String,
    /// Source address connections on this link are actually bound to.
    pub local_ip: Option<String>,
    pub kind: String,
    pub health: LinkHealth,
    pub active_connections: usize,
    /// Connections Volt Boost currently allows on this link.
    pub target_connections: usize,
    /// Bytes this link committed to disk. Duplicated or discarded bytes are
    /// deliberately excluded — this is useful work, not traffic.
    pub bytes_committed: u64,
    /// Bytes this link received, committed or not.
    pub bytes_received: u64,
    /// Smoothed throughput, bytes/sec.
    pub smoothed_bps: u64,
    /// Throughput over the last emit interval, bytes/sec. Raw: for
    /// diagnostics, not for display.
    pub instant_bps: u64,
    /// This link's current speed: useful bytes over the last
    /// [`SPEED_WINDOW`] (see [`RateWindow`]). What the UI shows per adapter;
    /// the links' rates add up to the download's.
    #[serde(default)]
    pub rate_bps: u64,
    pub errors: u64,
    pub last_error: Option<String>,
    /// What kind of failure the last one was, while it stands: why a
    /// benched link is benched, in words a person can act on.
    #[serde(default)]
    pub failure: Option<crate::error::LinkFailure>,
    /// The HTTP status of that failure, when it was one.
    #[serde(default)]
    pub http_status: Option<u16>,
    /// Failed requests in a row on this link.
    #[serde(default)]
    pub consecutive_errors: u32,
    /// Which link it downloads from, when not the download's own URL: its
    /// own being fetched, checked, in use, or not to be had.
    #[serde(default)]
    pub source: Option<crate::scheduler::policy::SourceState>,
    /// Bytes currently leased to this link but not yet committed.
    pub assigned_bytes: u64,
    /// Times this link went offline and its work moved to the others.
    #[serde(default)]
    pub failovers: u64,
    /// Times it came back: after going offline, after an exclusion ended, or
    /// on a new address.
    #[serde(default)]
    pub rejoins: u64,
    /// Refreshes of this link's source begun in this run (a count; the link
    /// itself is never in the telemetry).
    pub refreshes: u64,
}

/// One aggregated progress update.
#[derive(Debug, Clone, Serialize)]
pub struct ProgressSnapshot {
    /// The resource's length; meaningful only when `length_known`.
    pub total_bytes: u64,
    /// Whether the origin said how long the resource is. A stream without a
    /// length has a byte count and a speed, but no total, no percentage and
    /// no time remaining.
    pub length_known: bool,
    /// Bytes written to the file. Equal to `total_bytes` (with
    /// `length_known`): every byte is in and the transfer is over (RC2 issue
    /// 11). A segmented download and one on a single HTTP stream report
    /// this the moment it happens, and nothing after it but a damaged block
    /// fetched again: what follows until the summary is the run's finishing
    /// work (the final sync, the checks, the publish), which
    /// `DownloadSummary::finishing_ms` times and which the app shows as
    /// finishing, never as a transfer with its last speed.
    pub committed_bytes: u64,
    /// The download's current speed: useful (committed) bytes over the last
    /// [`SPEED_WINDOW`], the sum of the links' `rate_bps`. The one speed every
    /// surface shows and the ETA is based on.
    pub aggregate_bps: u64,
    /// Bytes read from the network over the same window, kept or not.
    /// `aggregate_bps / wire_bps` is the transfer's efficiency.
    #[serde(default)]
    pub wire_bps: u64,
    /// Useful bytes over the last emit interval alone. Raw: for diagnostics.
    #[serde(default)]
    pub instant_bps: u64,
    pub links: Vec<LinkTelemetry>,
    /// True only when more than one link committed bytes in this interval.
    ///
    /// This is what the UI should gate a "bonded" label on. A link that is
    /// connected but delivering nothing does not count.
    pub multi_link_active: bool,
    /// Why multi-link is not in use, when it is not.
    pub multi_link_reason: Option<String>,
    pub elapsed: Duration,
    pub eta: Option<Duration>,
    pub boost: BoostSnapshot,
    /// Where the file is on disk and being written, in slices. `None` for a
    /// file of unknown length or a single stream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_map: Option<RangeMap>,
    /// Each source's part, when the download has mirrors: source 0 is its
    /// own address, `k` its `k`th mirror, each over every adapter. Empty
    /// otherwise. No address is ever here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<SourceTelemetry>,
    /// Each request in flight, one row per segment (lease), in file order and
    /// at most [`MAX_REQUEST_ROWS`] (RC2 issue 10). Empty unless a window
    /// asked for them ([`crate::session::SessionHandle::set_request_rows`]):
    /// nothing is collected for a download nobody looks at. Requests, not
    /// sockets (over HTTP/2 several share one; `boost.transport` counts
    /// sockets).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<RequestTelemetry>,
}

/// Most rows [`ProgressSnapshot::requests`] carries: a download with more
/// segments than this lists its first ones in file order.
pub const MAX_REQUEST_ROWS: usize = 256;

/// One request in flight: the segment (lease) one worker is fetching. Only
/// numbers and the protocol's name: no address, host, path or query is
/// ever here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RequestTelemetry {
    /// The network carrying it (its adapter's index, as in [`LinkTelemetry`]).
    pub interface_id: u32,
    /// Where its segment starts in the file, and where it ends now (a split
    /// gives the end to another request).
    pub range_start: u64,
    pub range_end: u64,
    /// Bytes written from `range_start` on, without a gap.
    pub received_bytes: u64,
    /// Its own useful rate, bytes/sec, over its last measured window. `None`
    /// until it has one.
    pub bps: Option<u64>,
    /// `http/1.1`, `h2` or `h3`, once a response for it arrived while rows
    /// were asked for; `None` before.
    pub http: Option<&'static str>,
    /// Since the segment was given out.
    pub age_ms: u64,
    /// Since it last delivered bytes.
    pub idle_ms: u64,
}

/// One source of a download with mirrors, over every adapter it runs on.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SourceTelemetry {
    /// 0: the download's own address; `k`: its `k`th mirror.
    pub source: u16,
    /// Bytes this source wrote that are the file's: each byte once.
    pub committed_bytes: u64,
    /// Bytes received from it, kept or not.
    pub received_bytes: u64,
    /// Bytes leased to it and not yet committed.
    pub assigned_bytes: u64,
    /// Its smoothed useful rate, bytes/sec.
    pub smoothed_bps: u64,
    pub active_connections: usize,
    /// Whether it may be given work now on at least one adapter.
    pub usable: bool,
    /// Whether it is out of the download for good (it served other bytes).
    pub refused: bool,
}

/// Whether Volt Boost is accelerating this download, stated truthfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BoostState {
    /// The user asked for a single connection for this download.
    SingleConnection,
    /// The origin cannot be downloaded in segments.
    Unavailable,
    /// Adaptive, and one connection on one adapter is what pays right now —
    /// a small file, or an origin that gets no faster with more.
    #[default]
    Standby,
    /// More than one connection or adapter is carrying the download now.
    Active,
}

/// Volt Boost's part of a progress update.
///
/// Every count here is observed, not configured: `active_connections` is how
/// many requests are in flight, not how many the controller would like.
#[derive(Debug, Clone, Default, Serialize)]
pub struct BoostSnapshot {
    pub mode: BoostMode,
    pub state: BoostState,
    pub active_connections: usize,
    /// What the controllers currently allow, summed over links.
    pub target_connections: usize,
    /// Leases outstanding in the ledger.
    pub active_segments: usize,
    /// Adapters that committed bytes in this interval.
    pub contributing_interfaces: usize,
    pub disk_pressure: DiskPressure,
    /// Short, factual explanation when not Active.
    pub reason: Option<String>,
    /// What this attempt has cost on the wire, beyond the useful bytes.
    #[serde(default)]
    pub wire: WireStats,
    /// Time the disk writer has spent writing and syncing.
    #[serde(default)]
    pub disk: crate::disk::DiskTiming,
    /// Volt Boost's most recent change to a link's connections.
    #[serde(default)]
    pub last_change: Option<LevelChange>,
    /// The physical connections under the transfers, which are not the same
    /// thing: `active_connections` counts range transfers in flight, this
    /// counts sockets, including warm ones waiting for the level to rise.
    #[serde(default)]
    pub transport: TransportSnapshot,
}

/// Connections as the transport sees them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TransportSnapshot {
    /// Sockets open now, streaming or warm.
    pub open: u64,
    /// Open, ready and idle: kept for the level to rise again without a new
    /// handshake, and closed after the pool's idle timeout.
    pub warm: u64,
    /// Opened by this attempt so far.
    pub opened: u64,
    /// Requests sent by this attempt so far. `requests / opened` is reuse.
    pub requests: u64,
    /// Warm connections closed for sitting unused.
    pub retired_idle: u64,
    /// Live connections not reused because they reached the client's
    /// connection age limit.
    pub retired_aged: u64,
}

/// One change of a link's connection level, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LevelChange {
    pub from: usize,
    pub to: usize,
    pub reason: ChangeReason,
    /// How long ago, at the snapshot.
    pub ago_ms: u64,
}

/// Traffic of one attempt, useful and not.
///
/// `received_bytes - useful_bytes` is what the engine read and did not keep
/// (`redundant_bytes`). What all of it cost the network is counted apart, at
/// the sockets (`network`, 104): headers, TLS, refused requests and what
/// closed connections still brought included. Of that,
/// `abandoned_estimate_bytes` is what connections closed with a response
/// unfinished (a lease split, a connection Volt Boost stood down, the
/// download stopping) threw away: what the system had received for them, plus
/// an estimate of what was still on its way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct WireStats {
    /// Bytes committed to disk by this attempt.
    pub useful_bytes: u64,
    /// Bytes read from the network by this attempt.
    pub received_bytes: u64,
    /// Read and not committed: `received_bytes - useful_bytes`.
    pub redundant_bytes: u64,
    /// Sent by origins and never read, in part estimated (see above).
    pub abandoned_estimate_bytes: u64,
    /// What the attempt's connections took from the network, measured and
    /// estimated apart ([`crate::net::traffic`]).
    pub network: crate::net::traffic::Traffic,
    /// Responses cut short while they still owed bytes: each threw away what
    /// its origin had already sent past the cut (c14).
    pub cuts: u64,
    /// Of `cuts`, those measured: HTTP/2 responses, whose connection goes on
    /// and receives what the origin had sent of the cut one before anything
    /// else ([`crate::net::InterfaceClient::cut_overshoot`]).
    pub cuts_measured: u64,
    /// What those connections received after each measured cut, up to their
    /// next response's head (or until they were let go, or the report was
    /// made): the bytes thrown away, as the adapter counts them (TLS
    /// included). A lower bound.
    pub cut_measured_bytes: u64,
    /// Live leases split so an idle connection could share them.
    pub lease_splits: u64,
    /// Work taken over without a split: a stalled or silent lease, work a
    /// link gave back.
    pub tail_steals: u64,
}

impl ProgressSnapshot {
    pub fn percent(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.committed_bytes as f64 / self.total_bytes as f64) * 100.0
    }

    /// Number of links that actually moved bytes in this interval.
    pub fn contributing_links(&self) -> usize {
        self.links.iter().filter(|l| l.instant_bps > 0).count()
    }
}

/// How far back a current speed looks.
///
/// Measured (`tests/throughput_timeline.rs`): on an origin whose rate moves by
/// ±35 % every 250 ms, as flows on the Internet do, a raw 250 ms reading of a
/// steady 8 MiB/s transfer swings between 5.8 and 13.1 MiB/s (coefficient of
/// variation 0.32); over 1 s it still spans 6.3 to 10.1; over 3 s, 7.1 to 9.5.
/// On a smooth origin 3 s changes nothing (CV 0.002). Three seconds is short
/// enough that a real change shows fully within three seconds and a stall
/// reads zero three seconds in.
pub const SPEED_WINDOW: Duration = Duration::from_secs(3);

/// A rate over a trailing window, from a monotonic byte counter.
///
/// Rates are differences of the counter over real elapsed time, so a late
/// sample, a pause or a huge counter cannot produce a spike, and a counter
/// that goes backwards (a new attempt) restarts the window rather than
/// producing a negative rate. Until a full window has passed, the rate is
/// over the time there has been, never extrapolated.
#[derive(Debug, Clone)]
pub struct RateWindow {
    window: Duration,
    samples: VecDeque<(Instant, u64)>,
}

impl RateWindow {
    pub fn new(window: Duration) -> Self {
        Self { window: window.max(Duration::from_millis(1)), samples: VecDeque::new() }
    }

    /// Record the counter's value at `now`.
    pub fn push(&mut self, now: Instant, value: u64) {
        if self.samples.back().is_some_and(|(_, v)| value < *v) {
            self.samples.clear();
        }
        self.samples.push_back((now, value));
        // Keep one sample at or beyond the window's start, so the rate spans
        // the whole window rather than a little less.
        while self.samples.len() > 2 && now.saturating_duration_since(self.samples[1].0) >= self.window {
            self.samples.pop_front();
        }
    }

    /// Bytes per second over the window ending at the last sample.
    pub fn rate(&self) -> u64 {
        let (Some(first), Some(last)) = (self.samples.front(), self.samples.back()) else { return 0 };
        let dt = last.0.saturating_duration_since(first.0).as_secs_f64();
        if dt <= 0.0 {
            return 0;
        }
        (last.1.saturating_sub(first.1) as f64 / dt) as u64
    }
}

/// Accumulates per-link counters and turns them into snapshots on a cadence.
pub struct TelemetryCollector {
    started: Instant,
    last_emit: Instant,
    /// Committed bytes per link at the last emit, for the interval rate.
    last_committed: BTreeMap<InterfaceId, u64>,
    /// Each link's useful bytes, for its current speed.
    useful: BTreeMap<InterfaceId, RateWindow>,
    /// Bytes read from the network by all links, for the wire rate.
    wire: RateWindow,
    interval: Duration,
}

impl TelemetryCollector {
    pub fn new(interval: Duration) -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_emit: now,
            last_committed: BTreeMap::new(),
            useful: BTreeMap::new(),
            wire: {
                let mut w = RateWindow::new(SPEED_WINDOW);
                w.push(now, 0);
                w
            },
            interval,
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Whether enough time has passed to emit again.
    pub fn should_emit(&self, now: Instant) -> bool {
        now.duration_since(self.last_emit) >= self.interval
    }

    /// Build a snapshot from the current link states.
    ///
    /// `links` supplies committed totals; interval rates are derived here from
    /// the delta since the previous emit, using measured elapsed time rather
    /// than assuming the timer fired exactly on schedule.
    pub fn snapshot(
        &mut self,
        now: Instant,
        total_bytes: u64,
        committed_bytes: u64,
        mut links: Vec<LinkTelemetry>,
        fallback_reason: Option<String>,
    ) -> ProgressSnapshot {
        let dt = now.duration_since(self.last_emit).as_secs_f64().max(1e-6);

        let started = self.started;
        for link in &mut links {
            let id = InterfaceId::new(link.interface_id);
            let prev = self.last_committed.get(&id).copied().unwrap_or(0);
            let delta = link.bytes_committed.saturating_sub(prev);
            link.instant_bps = (delta as f64 / dt) as u64;
            self.last_committed.insert(id, link.bytes_committed);
            let window = self.useful.entry(id).or_insert_with(|| {
                // A link starts from nothing at the start of the download,
                // so its first reading is a rate, not a spike.
                let mut w = RateWindow::new(SPEED_WINDOW);
                w.push(started, 0);
                w
            });
            window.push(now, link.bytes_committed);
            link.rate_bps = window.rate();
        }
        self.last_emit = now;
        self.wire.push(now, links.iter().map(|l| l.bytes_received).sum());

        let aggregate_bps: u64 = links.iter().map(|l| l.rate_bps).sum();
        let instant_bps: u64 = links.iter().map(|l| l.instant_bps).sum();
        let contributing = links.iter().filter(|l| l.instant_bps > 0).count();

        let remaining = total_bytes.saturating_sub(committed_bytes);
        let eta = if aggregate_bps > 0 && remaining > 0 {
            Some(Duration::from_secs_f64(remaining as f64 / aggregate_bps as f64))
        } else {
            None
        };

        ProgressSnapshot {
            total_bytes,
            length_known: true,
            committed_bytes,
            aggregate_bps,
            wire_bps: self.wire.rate(),
            instant_bps,
            multi_link_active: contributing > 1,
            multi_link_reason: if contributing > 1 { None } else { fallback_reason },
            links,
            elapsed: self.started.elapsed(),
            eta,
            boost: BoostSnapshot::default(),
            range_map: None,
            sources: Vec::new(),
            requests: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(id: u32, committed: u64) -> LinkTelemetry {
        LinkTelemetry {
            interface_id: id,
            name: format!("nic{id}"),
            local_ip: Some("192.168.0.1".into()),
            kind: "ethernet".into(),
            health: LinkHealth::Healthy,
            active_connections: 2,
            target_connections: 2,
            bytes_committed: committed,
            bytes_received: committed,
            smoothed_bps: 0,
            instant_bps: 0,
            rate_bps: 0,
            errors: 0,
            last_error: None,
            failure: None,
            http_status: None,
            consecutive_errors: 0,
            source: None,
            assigned_bytes: 0,
            failovers: 0,
            rejoins: 0,
            refreshes: 0,
        }
    }

    #[test]
    fn interval_rate_is_derived_from_the_committed_delta() {
        let mut c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        // First emit establishes the baseline.
        c.snapshot(t0, 1000, 0, vec![link(3, 0)], None);
        // One second later, 10 MB committed on link 3.
        let s = c.snapshot(
            t0 + Duration::from_secs(1),
            100_000_000,
            10_000_000,
            vec![link(3, 10_000_000)],
            None,
        );
        assert_eq!(s.links[0].instant_bps, 10_000_000);
        assert_eq!(s.instant_bps, 10_000_000);
        // The current speed counts from the download's start, a moment
        // before `t0` here.
        assert!(s.aggregate_bps.abs_diff(10_000_000) < 10_000, "{}", s.aggregate_bps);
    }

    #[test]
    fn aggregate_is_the_sum_of_contributing_links() {
        let mut c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        c.snapshot(t0, 0, 0, vec![link(3, 0), link(12, 0)], None);
        let s = c.snapshot(
            t0 + Duration::from_secs(1),
            1_000_000_000,
            30_000_000,
            vec![link(3, 10_000_000), link(12, 20_000_000)],
            None,
        );
        assert_eq!(s.instant_bps, 30_000_000);
        assert!(s.aggregate_bps.abs_diff(30_000_000) < 30_000, "{}", s.aggregate_bps);
        assert_eq!(s.aggregate_bps, s.links.iter().map(|l| l.rate_bps).sum::<u64>(), "links add up to the download");
        assert_eq!(s.contributing_links(), 2);
    }

    #[test]
    fn multi_link_is_only_claimed_when_two_links_really_move_bytes() {
        let mut c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        c.snapshot(t0, 0, 0, vec![link(3, 0), link(12, 0)], None);

        // Both links connected, but only one is transferring. The UI must not
        // say "2 links bonded".
        let s = c.snapshot(
            t0 + Duration::from_secs(1),
            1_000_000,
            10_000,
            vec![link(3, 10_000), link(12, 0)],
            Some("Wi-Fi connected but idle".into()),
        );
        assert!(!s.multi_link_active);
        assert_eq!(s.contributing_links(), 1);
        assert_eq!(s.multi_link_reason.as_deref(), Some("Wi-Fi connected but idle"));
    }

    #[test]
    fn multi_link_active_suppresses_the_fallback_reason() {
        let mut c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        c.snapshot(t0, 0, 0, vec![link(3, 0), link(12, 0)], None);
        let s = c.snapshot(
            t0 + Duration::from_secs(1),
            1_000_000,
            30_000,
            vec![link(3, 10_000), link(12, 20_000)],
            Some("stale reason".into()),
        );
        assert!(s.multi_link_active);
        assert!(s.multi_link_reason.is_none());
    }

    #[test]
    fn eta_is_absent_when_nothing_is_moving() {
        let mut c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        c.snapshot(t0, 0, 0, vec![link(3, 0)], None);
        let s = c.snapshot(t0 + Duration::from_secs(1), 1_000_000, 0, vec![link(3, 0)], None);
        assert!(s.eta.is_none(), "a stalled download must not show a countdown");
    }

    #[test]
    fn eta_reflects_remaining_over_current_rate() {
        let mut c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        c.snapshot(t0, 0, 0, vec![link(3, 0)], None);
        let s = c.snapshot(
            t0 + Duration::from_secs(1),
            100_000_000,
            10_000_000,
            vec![link(3, 10_000_000)],
            None,
        );
        // 90 MB left at 10 MB/s.
        assert_eq!(s.eta.unwrap().as_secs(), 9);
    }

    #[test]
    fn percent_is_based_on_committed_not_received() {
        let s = ProgressSnapshot {
            total_bytes: 1000,
            length_known: true,
            committed_bytes: 250,
            aggregate_bps: 0,
            wire_bps: 0,
            instant_bps: 0,
            links: vec![],
            multi_link_active: false,
            multi_link_reason: None,
            elapsed: Duration::ZERO,
            eta: None,
            boost: BoostSnapshot::default(),
            range_map: None,
            sources: Vec::new(),
            requests: Vec::new(),
        };
        assert!((s.percent() - 25.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_range_map_shows_what_is_on_disk_and_where_it_is_being_written() {
        use crate::scheduler::ByteRange;
        let total = 96 * 1000;
        let mut on_disk = RangeSet::new();
        // The first ten slices whole, half of the twentieth, and one byte of
        // the last: never rounded up to whole.
        on_disk.insert(ByteRange::new(0, 10_000));
        on_disk.insert(ByteRange::new(19_000, 19_500));
        on_disk.insert(ByteRange::new(total - 1, total));
        let m = RangeMap::of(total, &on_disk, [10_000, 50_123]).unwrap();
        assert_eq!(m.0.len(), RANGE_BUCKETS);
        assert!(m.0[..10].iter().all(|&v| v == 100));
        assert_eq!(m.0[10], RANGE_ACTIVE, "empty, and being written");
        assert_eq!(m.0[19], 50);
        assert_eq!(m.0[50], RANGE_ACTIVE);
        assert_eq!(m.0[95], 0, "one byte of a thousand is not a visible share");
        assert!(m.0[11..19].iter().all(|&v| v == 0));
        // A whole file is all full; a file of no length has no map.
        let mut whole = RangeSet::new();
        whole.insert(ByteRange::new(0, total));
        assert!(RangeMap::of(total, &whole, []).unwrap().0.iter().all(|&v| v == 100));
        assert!(RangeMap::of(0, &whole, []).is_none());
        // Smaller than the map: no holes where slices are empty.
        let mut tiny = RangeSet::new();
        tiny.insert(ByteRange::new(0, 10));
        assert!(RangeMap::of(10, &tiny, []).unwrap().0.iter().all(|&v| v == 100));
        assert_eq!(serde_json::to_string(&RangeMap(vec![1, 2])).unwrap(), "[1,2]");
    }

    #[test]
    fn duplicated_and_in_flight_work_adds_nothing_to_the_map() {
        use crate::scheduler::ByteRange;
        let total = 96_000;
        // The same range committed twice, and an overlapping one (a hedge or
        // a re-fetch after a refresh): the map counts their union once.
        let mut twice = RangeSet::new();
        twice.insert(ByteRange::new(0, 30_000));
        twice.insert(ByteRange::new(0, 30_000));
        twice.insert(ByteRange::new(20_000, 45_000));
        let mut union = RangeSet::new();
        union.insert(ByteRange::new(0, 45_000));
        assert_eq!(RangeMap::of(total, &twice, []), RangeMap::of(total, &union, []));
        // Connections writing anywhere (leases, in flight) only add the flag:
        // the committed share is unchanged slice by slice.
        let busy = RangeMap::of(total, &union, [10_000, 50_000, 95_999]).unwrap();
        let idle = RangeMap::of(total, &union, []).unwrap();
        for (b, i) in busy.0.iter().zip(&idle.0) {
            assert_eq!(b & !RANGE_ACTIVE, *i);
        }
        let committed: u32 = idle.0.iter().map(|&v| v as u32).sum();
        assert_eq!(committed, 45 * 100, "45 of 96 slices whole, nothing else");
    }

    #[test]
    fn emit_cadence_is_respected() {
        let c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        assert!(!c.should_emit(t0));
        assert!(!c.should_emit(t0 + Duration::from_millis(100)));
        assert!(c.should_emit(t0 + Duration::from_millis(250)));
    }

    const MB: u64 = 1_000_000;

    /// A counter advancing at `bps`, pushed every 250 ms for `secs`.
    fn steady(w: &mut RateWindow, t0: Instant, from: u64, bps: u64, secs: u64) -> (Instant, u64) {
        let mut t = t0;
        let mut v = from;
        for _ in 0..secs * 4 {
            t += Duration::from_millis(250);
            v += bps / 4;
            w.push(t, v);
        }
        (t, v)
    }

    #[test]
    fn a_steady_transfer_reads_its_rate_exactly() {
        let mut w = RateWindow::new(SPEED_WINDOW);
        let t0 = Instant::now();
        w.push(t0, 0);
        steady(&mut w, t0, 0, 8 * MB, 10);
        assert_eq!(w.rate(), 8 * MB);
    }

    /// Bytes arrive steadily but are committed in bursts (a slow disk, a
    /// write that waited behind a flush): the current speed stays at the
    /// arrival rate instead of swinging between zero and a spike.
    #[test]
    fn bursty_commits_do_not_make_a_bursty_speed() {
        let mut w = RateWindow::new(SPEED_WINDOW);
        let t0 = Instant::now();
        w.push(t0, 0);
        let mut v = 0u64;
        let mut readings = Vec::new();
        for tick in 1..=80u64 {
            // 9 MB/s arriving; committed only every fourth tick, all at once.
            if tick % 4 == 0 {
                v += 9 * MB;
            }
            w.push(t0 + Duration::from_millis(250 * tick), v);
            if tick > 16 {
                readings.push(w.rate());
            }
        }
        let (lo, hi) = (*readings.iter().min().unwrap(), *readings.iter().max().unwrap());
        assert!(lo >= 7 * MB && hi <= 11 * MB, "{lo}..{hi}");
    }

    /// Nothing moves for a while (paused, waiting): the speed falls to zero
    /// within the window and does not jump when bytes flow again.
    #[test]
    fn a_pause_reads_zero_and_resuming_does_not_spike() {
        let mut w = RateWindow::new(SPEED_WINDOW);
        let t0 = Instant::now();
        w.push(t0, 0);
        let (t, v) = steady(&mut w, t0, 0, 8 * MB, 10);
        // 20 s with nothing, sampled once a second.
        let mut t = t;
        for _ in 0..20 {
            t += Duration::from_secs(1);
            w.push(t, v);
        }
        assert_eq!(w.rate(), 0);
        // Flowing again at 8 MB/s: never above it.
        for _ in 0..12 {
            t += Duration::from_millis(250);
            w.push(t, v + 2 * MB);
            assert!(w.rate() <= 8 * MB, "{}", w.rate());
        }
    }

    /// A counter that goes backwards is a new attempt: the window restarts,
    /// and no negative or wrapped rate appears.
    #[test]
    fn a_counter_that_restarts_restarts_the_window() {
        let mut w = RateWindow::new(SPEED_WINDOW);
        let t0 = Instant::now();
        w.push(t0, 0);
        let (t, _) = steady(&mut w, t0, 0, 8 * MB, 5);
        w.push(t + Duration::from_millis(250), 0);
        assert_eq!(w.rate(), 0);
        steady(&mut w, t + Duration::from_millis(250), 0, 2 * MB, 4);
        assert_eq!(w.rate(), 2 * MB);
    }

    #[test]
    fn huge_counters_empty_windows_and_repeated_instants_are_safe() {
        let mut w = RateWindow::new(SPEED_WINDOW);
        assert_eq!(w.rate(), 0, "no samples");
        let t0 = Instant::now();
        w.push(t0, u64::MAX - 10 * MB);
        assert_eq!(w.rate(), 0, "one sample");
        w.push(t0, u64::MAX - 10 * MB);
        assert_eq!(w.rate(), 0, "no time has passed");
        w.push(t0 + Duration::from_secs(1), u64::MAX - 2 * MB);
        assert_eq!(w.rate(), 8 * MB);
    }

    /// Until a full window has passed, the rate is over the time there has
    /// been: a download two seconds old at 8 MB/s reads 8 MB/s, not a
    /// fraction or a multiple of it.
    #[test]
    fn a_young_download_reads_its_real_rate() {
        let mut w = RateWindow::new(SPEED_WINDOW);
        let t0 = Instant::now();
        w.push(t0, 0);
        steady(&mut w, t0, 0, 8 * MB, 2);
        assert_eq!(w.rate(), 8 * MB);
    }

    /// The window is bounded: hours of samples keep a few seconds of them.
    #[test]
    fn the_window_keeps_only_a_few_seconds() {
        let mut w = RateWindow::new(SPEED_WINDOW);
        let t0 = Instant::now();
        w.push(t0, 0);
        steady(&mut w, t0, 0, MB, 3600);
        assert!(w.samples.len() <= 14, "{} samples kept", w.samples.len());
    }

    /// Two links' current speeds add up to the download's.
    #[test]
    fn per_link_speeds_reconcile_with_the_total() {
        let mut c = TelemetryCollector::new(Duration::from_millis(250));
        let t0 = Instant::now();
        let mut s = c.snapshot(t0, GIB, 0, vec![link(3, 0), link(12, 0)], None);
        for i in 1..=24u64 {
            s = c.snapshot(
                t0 + Duration::from_millis(250 * i),
                GIB,
                i * 3 * MB,
                vec![link(3, i * 2 * MB), link(12, i * MB)],
                None,
            );
        }
        assert_eq!(s.aggregate_bps, s.links.iter().map(|l| l.rate_bps).sum::<u64>());
        assert!(s.links[0].rate_bps.abs_diff(8 * MB) < 80_000 && s.links[1].rate_bps.abs_diff(4 * MB) < 40_000, "{:?}", s.links.iter().map(|l| l.rate_bps).collect::<Vec<_>>());
    }

    const GIB: u64 = 1 << 30;
}
