// SPDX-License-Identifier: AGPL-3.0-only
//! Adaptive sizing and link health.
//!
//! # Why work distribution needs almost no explicit weighting
//!
//! Work here is **pulled**, not pushed. Every worker asks the ledger for a
//! chunk when it becomes free, so a link that is twice as fast finishes twice as
//! often and asks twice as often, and ends up with roughly twice the bytes
//! without anyone computing a ratio. This self-corrects continuously: if Wi-Fi
//! degrades mid-download it simply asks less often.
//!
//! Static pre-division — "10 GB over 4 links is 2.5 GB each" — is the design
//! this replaces. It cannot adapt, and it guarantees the download finishes no
//! sooner than its slowest link's share.
//!
//! # What *does* need measurement: chunk size
//!
//! Pull-based balancing fixes *how many* chunks a link gets but not *how big*
//! they are. A 40 Mbps link that grabs a 256 MiB chunk holds it for 50 seconds;
//! if that happens near the end of a download, every fast link goes idle waiting
//! for one straggler. So chunk size is scaled to each link's measured share of
//! aggregate throughput, and shrinks as the file nears completion.

use std::time::{Duration, Instant};

use serde::Serialize;

use super::boost::{ConnectionController, ControllerConfig, RefusalKind};
use crate::error::{Error, LinkFailure};

/// Time-decayed throughput estimate in bytes/sec.
///
/// Uses an exponential decay keyed on *elapsed time* rather than a fixed
/// per-sample alpha, so the estimate is stable whether samples arrive every
/// 50 ms or every 2 s. A per-sample alpha would make a link that reports rarely
/// look artificially steady.
#[derive(Debug, Clone)]
pub struct ThroughputEstimator {
    ewma_bps: f64,
    last_sample: Option<Instant>,
    /// Time for an old observation to lose half its weight.
    half_life: Duration,
    total_bytes: u64,
    samples: u64,
}

impl ThroughputEstimator {
    pub fn new(half_life: Duration) -> Self {
        Self {
            ewma_bps: 0.0,
            last_sample: None,
            half_life,
            total_bytes: 0,
            samples: 0,
        }
    }

    /// Record `bytes` transferred over `elapsed`.
    pub fn record(&mut self, bytes: u64, elapsed: Duration, now: Instant) {
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.samples += 1;
        let secs = elapsed.as_secs_f64();
        if secs <= 0.0 {
            return;
        }
        let instant_bps = bytes as f64 / secs;

        let alpha = match self.last_sample {
            None => 1.0, // first sample defines the estimate
            Some(prev) => {
                let dt = now.saturating_duration_since(prev).as_secs_f64();
                let hl = self.half_life.as_secs_f64().max(1e-6);
                // Weight of the new sample grows with the gap since the last one.
                1.0 - (-dt / hl * std::f64::consts::LN_2).exp()
            }
        };
        let alpha = alpha.clamp(0.0, 1.0);
        self.ewma_bps = alpha * instant_bps + (1.0 - alpha) * self.ewma_bps;
        self.last_sample = Some(now);
    }

    /// Start from a rate measured before this link carried any of the file
    /// (a mirror's verification, through this adapter, from this mirror): the
    /// link has shown its speed and is not warming up. What it then delivers
    /// takes over as it is recorded. No bytes are counted.
    pub fn seed(&mut self, bps: f64, now: Instant) {
        // Before any byte: ticks with nothing to record still count as
        // samples, but they measured no speed.
        if !bps.is_finite() || bps <= 0.0 || self.total_bytes > 0 {
            return;
        }
        self.ewma_bps = bps;
        self.last_sample = Some(now);
        self.samples = 3;
    }

    /// Smoothed throughput, bytes/sec.
    pub fn bps(&self) -> f64 {
        self.ewma_bps
    }

    /// Decay the estimate toward zero when a link has gone quiet.
    ///
    /// Without this an idle link keeps its last good number forever and the
    /// scheduler keeps sizing chunks as if it were still fast.
    pub fn decay_to(&mut self, now: Instant) {
        if let Some(prev) = self.last_sample {
            let dt = now.saturating_duration_since(prev).as_secs_f64();
            let hl = self.half_life.as_secs_f64().max(1e-6);
            if dt > 0.0 {
                self.ewma_bps *= (-dt / hl * std::f64::consts::LN_2).exp();
            }
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// True until we have enough evidence to trust the estimate.
    pub fn is_warming_up(&self) -> bool {
        self.samples < 3
    }
}

/// Which link a network downloads from (see [`crate::source`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    /// The download's own URL, as every network uses it on most servers.
    #[default]
    Shared,
    /// The server turned this network away; a link of its own is being
    /// asked for, through it. Its workers wait.
    Refreshing,
    /// A link was given; whether it serves the same file is being checked.
    /// Its workers still wait: nothing from it is written before this ends.
    Verifying,
    /// A link of its own, proven to serve this file.
    Own,
    /// No usable link of its own: none could be had, or it served another
    /// file. Why is the link's failure.
    Failed,
}

impl SourceState {
    /// A refresh is under way: the network gets no work until it ends.
    pub fn is_pending(self) -> bool {
        matches!(self, SourceState::Refreshing | SourceState::Verifying)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SourceState::Shared => "shared",
            SourceState::Refreshing => "refreshing",
            SourceState::Verifying => "verifying",
            SourceState::Own => "own",
            SourceState::Failed => "failed",
        }
    }
}

/// Lifecycle of one link during a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum LinkHealth {
    /// Connected but without a trustworthy throughput estimate yet.
    Warming,
    Healthy,
    /// Still delivering, but erroring or far below its own baseline.
    Degraded,
    /// Not usable; its work has been recycled.
    Offline,
    /// Was offline, being probed before it gets real work again.
    Recovering,
    /// Taken out of this download: the user excluded the adapter, or it is
    /// no longer one the download may use. Unlike `Offline` it is never
    /// retried; only a new adapter list can let it back in.
    Excluded,
}

impl LinkHealth {
    /// Whether the scheduler may hand this link new chunks.
    ///
    /// `Recovering` counts: a link coming back from offline has to carry real
    /// bytes to prove itself, but [`target_connections`] holds it at a single
    /// connection until it does.
    pub fn accepts_work(self) -> bool {
        matches!(
            self,
            LinkHealth::Warming
                | LinkHealth::Healthy
                | LinkHealth::Degraded
                | LinkHealth::Recovering
        )
    }
}

/// Running health and performance state for one link.
#[derive(Debug, Clone)]
pub struct LinkState {
    pub health: LinkHealth,
    /// Smoothed **useful** throughput of the whole link: bytes committed to
    /// disk per second, summed over all its connections.
    ///
    /// Fed only by [`LinkState::sample`], once per supervisor tick, from the
    /// committed-byte delta. It used to be fed per network frame with
    /// `frame_bytes / time_since_the_request_started`, which shrank toward zero
    /// over a long request and *averaged* per-connection rates instead of
    /// summing them — so a link running eight connections looked no faster
    /// than one. Neither is a number a controller can act on.
    pub throughput: ThroughputEstimator,
    pub active_connections: usize,
    /// The most connections this link ran within [`Self::PEAK_WINDOW`], and
    /// when. `throughput` is an average over seconds; dividing it by the
    /// connections open *now* overstates each one's rate after a shed (see
    /// [`Self::rate_connections`]).
    pub peak_connections: usize,
    pub peak_at: Option<Instant>,
    /// The most responses the origin has been serving this link at once in
    /// this download, no more than were left at the latest refusal
    /// ([`Self::note_granted`], [`Self::note_refused_beside`]).
    pub served_at_once: usize,
    pub consecutive_errors: u32,
    pub total_errors: u64,
    /// Of `total_errors`, responses that broke after delivering a useful
    /// amount. They are shown as errors, but they are not the origin pushing
    /// back, so Volt Boost does not step down for them.
    pub productive_cuts: u64,
    /// Set when the origin rate-limited us (429/503) on this link.
    pub throttled_until: Option<Instant>,
    /// Count of throttling responses, so the supervisor can tell a new one
    /// arrived between ticks even if its deadline has already passed.
    pub throttle_events: u64,
    pub throttle_events_seen: u64,
    /// Whether the refusal that parked this link has already counted as a
    /// failure in a row. Refusals that arrive while it stays parked answer
    /// requests sent before it: they are the same answer.
    pub throttle_counted: bool,
    /// Distinct refusals (429, or 503 with `Retry-After`) this link has had:
    /// a refusal that arrives while an earlier one still parks the link is
    /// the same answer and does not count again. Each one makes the link's
    /// later requests longer ([`LinkState::request_economy`]).
    pub refusals: u32,
    /// An earlier download from this origin, over this kind of link, found
    /// its level and was neither refused nor paced (a start hint with no
    /// ceiling and no pace): its requests may leave room for the climb's
    /// next step (c14, `next_request_size`). Not at first contact, where an
    /// origin that counts requests is not yet known.
    pub remembered_open: bool,
    /// Refusals since the last supervisor tick, by what each said
    /// ([`RefusalKind`]); read and cleared by the tick (`take_refusal`).
    pub pending_rate: u32,
    pub pending_conn: u32,
    pub pending_cooldown: u32,
    /// Of the refusals about connections since the last tick, the most
    /// responses this link was serving at one of them (c16): the tick passes
    /// it to Volt Boost (`LinkSignals::served_at_refusal`) and clears it.
    pub pending_served: Option<usize>,
    /// Of the cooldowns since the last tick that came while the origin was
    /// serving, the most responses it had granted at one of them (77,
    /// requests still awaiting their heads left out): the tick passes it to
    /// Volt Boost as `served_at_refusal` for a cooldown, which reads one that
    /// answers a step up as an unsafe level.
    pub pending_cooldown_served: Option<usize>,
    /// Refusals this link has had, by kind, for the transfer report.
    pub rate_refusals: u64,
    pub conn_refusals: u64,
    pub cooldown_refusals: u64,
    /// Cooldowns this link has honoured: one of a burst of requests refused
    /// with a wait named while the origin served. The first is the origin's
    /// own answer about *when*; refusals inside that wait are the same
    /// answer; a later one is request pressure ([`RefusalKind::Rate`]).
    pub cooldowns: u32,
    pub cooled_until: Option<Instant>,
    /// When this link last got a `206` head: whether the origin served
    /// anything since an honoured wait ended (D-b).
    pub last_granted: Option<Instant>,
    /// Lone requests refused while the origin was paced: the first says the
    /// pace is still too fast; the next says the origin counts connections.
    pub lone_paced_refusals: u32,
    /// Distinct overloads (a `503` with no `Retry-After`) in the window that
    /// began at `overloads_since`; see [`LinkState::on_overload`].
    pub overloads: u32,
    pub overloads_since: Option<Instant>,
    pub last_error: Option<String>,
    /// What kind of failure `last_error` was, for the person looking at the
    /// download (see [`LinkFailure`]). Cleared with it.
    pub last_failure: Option<LinkFailure>,
    /// The HTTP status of that failure, when it was one.
    pub last_status: Option<u16>,
    /// Which link this network downloads from.
    pub source: SourceState,
    /// When its link was last refreshed, for the refresh budget.
    pub source_refreshes: Vec<Instant>,
    /// Refreshes of this network's link begun in this run (for the
    /// telemetry; the window above is the budget).
    pub refreshes: u64,
    /// Why the last refresh could not give this network a link, when the
    /// resolver said: what the download reports if every link fails.
    pub last_resolve: Option<crate::source::ResolveError>,
    /// `bytes_committed` when its own link last joined: what it has carried
    /// since, for [`Self::REFRESH_PROVEN_BY`].
    pub committed_at_join: u64,
    /// Bytes committed to disk from this link. Useful work.
    pub bytes_committed: u64,
    /// Bytes received from the network on this link, committed or not. The
    /// difference from `bytes_committed` is redundant transfer: tails
    /// discarded after a steal, bodies cut off before commit.
    pub bytes_received: u64,
    /// Volt Boost's concurrency decision for this link.
    pub controller: ConnectionController,
    /// How many of the controller's decisions the session has already logged.
    pub decisions_seen: u64,
    /// When the link last went offline, for timing a rejoin attempt.
    pub offline_since: Option<Instant>,
    /// How long an offline link waits before it is tried again. Doubles each
    /// time a rejoin fails, so a link that is really gone costs one probe
    /// every few minutes rather than a steady trickle of errors.
    pub rejoin_after: Duration,
    /// The configured first wait, restored once the link proves healthy.
    rejoin_base: Duration,
    last_sample: Option<(Instant, u64)>,
    /// Bumped whenever the link's workers must be replaced: it was excluded,
    /// let back in, or its address changed. A worker started for an older
    /// epoch stops at its next frame.
    pub epoch: u64,
    /// Times the link went offline (a failover of its work to the others).
    pub failovers: u64,
    /// Times it came back: a rejoin after going offline, or being let back
    /// into the download after an exclusion or an address change.
    pub rejoins: u64,
    /// When this link last committed bytes. A link that did so a moment ago
    /// is delivering, however many of its connections have just been cut.
    last_commit_at: Option<Instant>,
    /// Smoothed time from sending a range request to its response head: a
    /// round trip plus the origin's think time. With the per-connection
    /// rate it estimates what one response has in flight.
    pub response_latency: Option<Duration>,
    /// Requests given back unanswered while the link kept delivering (the
    /// causal pressure rule): pressure for Volt Boost, never a failure of
    /// the link. Under the legacy rule every such request is an error
    /// instead, and this stays zero.
    pub unanswered: u64,
    /// Pressure by the level that issued the request (`Lease::level_epoch`):
    /// (level epoch, hard errors, unanswered requests), oldest first, for
    /// the last [`Self::PRESSURE_EPOCHS`] levels seen.
    pressure_by_epoch: std::collections::VecDeque<(u64, u64, u64)>,
    /// When the origin this link downloads from last delivered bytes to its
    /// network, in any download of the process (`net::deadlines`), as the
    /// session last looked (every supervisor tick): the evidence that a
    /// refusal is the origin being busy, not gone ([`Self::REFUSED_PATH_HOLD`]).
    pub origin_served_at: Option<Instant>,
    /// `bytes_committed` when this link's deliveries were last recorded for
    /// the process.
    pub served_noted: u64,
    /// When the run of refusals this link is in began: the first one counted
    /// since it last committed ([`Self::MAX_REFUSED_PATH_WAIT`]).
    pub refused_since: Option<Instant>,
    /// Range responses this link received over HTTP/1.1, and over a
    /// multiplexed protocol (HTTP/2, HTTP/3): which kind of cut its splits
    /// make ([`Self::trusted_cut_bytes`]).
    pub h1_responses: u64,
    pub multiplexed_responses: u64,
    /// HTTP/2 responses cut short on this link and measured, and the bytes
    /// the origin sent past those cuts (c16): the client's cut meter, as
    /// settled so far, copied in by the supervisor tick.
    pub cut_meter: (u64, u64),
}

impl LinkState {
    pub fn new(half_life: Duration) -> Self {
        Self {
            health: LinkHealth::Warming,
            throughput: ThroughputEstimator::new(half_life),
            active_connections: 0,
            peak_connections: 0,
            peak_at: None,
            served_at_once: 0,
            consecutive_errors: 0,
            total_errors: 0,
            productive_cuts: 0,
            throttled_until: None,
            throttle_events: 0,
            throttle_events_seen: 0,
            throttle_counted: false,
            refusals: 0,
            remembered_open: false,
            pending_rate: 0,
            pending_conn: 0,
            pending_cooldown: 0,
            pending_served: None,
            pending_cooldown_served: None,
            rate_refusals: 0,
            conn_refusals: 0,
            cooldown_refusals: 0,
            cooldowns: 0,
            cooled_until: None,
            last_granted: None,
            lone_paced_refusals: 0,
            overloads: 0,
            overloads_since: None,
            last_error: None,
            last_failure: None,
            last_status: None,
            source: SourceState::Shared,
            source_refreshes: Vec::new(),
            refreshes: 0,
            last_resolve: None,
            committed_at_join: 0,
            bytes_committed: 0,
            bytes_received: 0,
            // A placeholder every link replaces; bounded by the engine's own
            // ceiling rather than a second copy of it (ENG-096).
            controller: ConnectionController::new(1, crate::scheduler::boost::ConnectionLimits::HARD_MAX, ControllerConfig::default()),
            decisions_seen: 0,
            offline_since: None,
            rejoin_after: Self::REJOIN_AFTER,
            rejoin_base: Self::REJOIN_AFTER,
            last_sample: None,
            epoch: 0,
            last_commit_at: None,
            failovers: 0,
            rejoins: 0,
            response_latency: None,
            h1_responses: 0,
            multiplexed_responses: 0,
            cut_meter: (0, 0),
            unanswered: 0,
            pressure_by_epoch: std::collections::VecDeque::new(),
            origin_served_at: None,
            served_noted: 0,
            refused_since: None,
        }
    }

    /// How many levels back pressure is remembered by the level that issued
    /// the request.
    pub const PRESSURE_EPOCHS: usize = 16;

    fn pressure_slot(&mut self, epoch: u64) -> &mut (u64, u64, u64) {
        let i = match self.pressure_by_epoch.iter().position(|(e, _, _)| *e == epoch) {
            Some(i) => i,
            None => {
                if self.pressure_by_epoch.len() >= Self::PRESSURE_EPOCHS {
                    self.pressure_by_epoch.pop_front();
                }
                self.pressure_by_epoch.push_back((epoch, 0, 0));
                self.pressure_by_epoch.len() - 1
            }
        };
        &mut self.pressure_by_epoch[i]
    }

    /// A failure already counted by [`Self::on_failure`] was the answer to
    /// a request issued at level `epoch`: attribute it there. Counts
    /// nothing by itself.
    pub fn attribute_hard(&mut self, epoch: u64) {
        self.pressure_slot(epoch).1 += 1;
    }

    /// A request issued at level `epoch` was given back unanswered while
    /// this link kept delivering: pressure on the level, not a failure of
    /// the link. Health, errors and the failure streak are untouched.
    pub fn on_unanswered(&mut self, epoch: u64) {
        self.unanswered += 1;
        self.pressure_slot(epoch).2 += 1;
    }

    /// (hard errors, unanswered requests) attributed to requests issued at
    /// level `epoch`.
    pub fn pressure_at(&self, epoch: u64) -> (u64, u64) {
        self.pressure_by_epoch.iter().find(|(e, _, _)| *e == epoch).map_or((0, 0), |(_, h, u)| (*h, *u))
    }

    /// Whether the link committed bytes within [`Self::PRODUCTIVE_WINDOW`]:
    /// it is delivering now, however many of its requests wait unanswered.
    pub fn delivering(&self) -> bool {
        self.last_commit_at.is_some_and(|t| t.elapsed() < Self::PRODUCTIVE_WINDOW)
    }

    /// A range request on this link got its response head after `took`.
    pub fn observe_latency(&mut self, took: Duration) {
        self.response_latency = Some(match self.response_latency {
            // A quarter weight: one slow handshake does not swing it.
            Some(prev) => (prev * 3 + took) / 4,
            None => took,
        });
    }

    /// Bytes one response on this link is estimated to have in flight: its
    /// per-connection rate over one response latency (the bandwidth-delay
    /// product), never less than one socket read and never more than
    /// [`Self::MAX_IN_FLIGHT`]. `None` until both are measured.
    ///
    /// What a response cut short throws away, and so what a lease split on
    /// this link costs in traffic (`ChunkLedger::reclaim_measured`).
    pub fn in_flight_estimate(&self) -> Option<u64> {
        let latency = self.response_latency?;
        let bps = self.throughput.bps();
        if !bps.is_finite() || bps <= 0.0 {
            return None;
        }
        let per_connection = bps / self.rate_connections(Instant::now()) as f64;
        Some(Self::in_flight_at(per_connection, latency))
    }

    /// A range response arrived on this link over `version`.
    pub fn note_response(&mut self, version: crate::net::HttpVersion) {
        if version == crate::net::HttpVersion::Http1 {
            self.h1_responses += 1;
        } else {
            self.multiplexed_responses += 1;
        }
    }

    /// What one response cut short on this link throws away, where the
    /// estimate can be trusted to price a step up (c15): the bandwidth-delay
    /// product ([`Self::in_flight_estimate`]) on a link whose responses all
    /// ran over HTTP/1.1, where nothing but the connection's own window is in
    /// flight past a cut. Over HTTP/2 a stream's flow-control window lets
    /// the origin send far ahead of that: measured 1.1-1.3 MB a cut on
    /// dl.google.com where the estimate said 0.15-0.5 (c14), so there the
    /// cost is unknown and `None`.
    pub fn trusted_cut_bytes(&self) -> Option<u64> {
        if self.multiplexed_responses > 0 || self.h1_responses == 0 {
            return None;
        }
        self.in_flight_estimate()
    }

    /// What one cut on this link has measurably thrown away, on average,
    /// once [`Self::MEASURED_CUTS`] cuts are measured (c16): the price of a
    /// split here (`SplitTerms::cut_cost`). Only HTTP/2 is metered.
    pub fn measured_cut_bytes(&self) -> Option<u64> {
        let (cuts, bytes) = self.cut_meter;
        (cuts >= Self::MEASURED_CUTS).then(|| bytes / cuts)
    }

    /// Cuts measured before their average prices a split: one cut can land
    /// on a response the origin had barely started.
    pub const MEASURED_CUTS: u64 = 3;

    /// How long a connection count still describes what `throughput` averages.
    pub const PEAK_WINDOW: Duration = Duration::from_secs(3);

    /// A connection opened on this link: `active_connections` is now one more.
    pub fn note_connection_opened(&mut self, now: Instant) {
        let stale = self.peak_at.is_none_or(|t| now.saturating_duration_since(t) >= Self::PEAK_WINDOW);
        if stale || self.active_connections >= self.peak_connections {
            self.peak_connections = self.active_connections;
            self.peak_at = Some(now);
        }
    }

    /// The origin answered a range request with the file, while `awaiting`
    /// of this link's live requests still wait for their answer: the rest are
    /// responses it is serving at once.
    pub fn note_granted(&mut self, awaiting: usize) {
        self.served_at_once = self.served_at_once.max(self.active_connections.saturating_sub(awaiting).max(1));
    }

    /// The origin refused a request while serving `granted` others: that many
    /// is what it has shown it takes, whatever it served at once before.
    pub fn note_refused_beside(&mut self, granted: usize) {
        self.served_at_once = self.served_at_once.min(granted.max(1));
    }

    /// The connections to divide the link's averaged rate by: the most it ran
    /// within [`Self::PEAK_WINDOW`], never fewer than are open now
    /// (perf/v2-speed-recovery). Volt Boost's Tail sheds a link from 16-24
    /// connections to 1-3 in about a second while the average still holds
    /// what they all carried: divided by the few left, a response was priced
    /// at 1.5-4 MiB in flight on dl.google.com (~1 MB/s a connection), every
    /// split needed 8-16 MiB and was refused, and the last part of the file
    /// ran on a few connections (GUI trace, 2026-10-23).
    pub fn rate_connections(&self, now: Instant) -> usize {
        let peak = self
            .peak_at
            .filter(|t| now.saturating_duration_since(*t) < Self::PEAK_WINDOW)
            .map_or(0, |_| self.peak_connections);
        self.active_connections.max(peak).max(1)
    }

    /// Bytes one response delivering `bps` has in flight over `latency`,
    /// clamped to [`Self::MIN_IN_FLIGHT`], [`Self::MAX_IN_FLIGHT`].
    ///
    /// With a request's own measured rate this is what cutting *that*
    /// response throws away (`Lease::in_flight`). The link's estimate above
    /// divides an average with a 3 s half-life by the connections running
    /// now, so just after Volt Boost's Tail sheds a link to one connection
    /// it still counts what 8–16 carried: 8–16× too much for a flow
    /// trickling at 10 KB/s, which kept a 16 KiB cut priced at about 1 MB
    /// for 10 s (RC2 tail stall, F1).
    pub fn in_flight_at(bps: f64, latency: Duration) -> u64 {
        let bps = if bps.is_finite() { bps.max(0.0) } else { 0.0 };
        ((bps * latency.as_secs_f64()) as u64).clamp(Self::MIN_IN_FLIGHT, Self::MAX_IN_FLIGHT)
    }

    /// Floor of [`Self::in_flight_estimate`]: a socket read is always ahead.
    pub const MIN_IN_FLIGHT: u64 = 16 * 1024;
    /// Ceiling of [`Self::in_flight_estimate`]: a receive window this large
    /// is rare, and a longer estimate would stop the tail from being shared.
    pub const MAX_IN_FLIGHT: u64 = 4 * 1024 * 1024;

    /// Take the link out of this download. In-flight work stands down at its
    /// next frame (see `epoch`) and nothing new is handed to it.
    pub fn exclude(&mut self, why: impl Into<String>) {
        if self.health != LinkHealth::Excluded {
            self.epoch += 1;
        }
        self.health = LinkHealth::Excluded;
        self.last_error = Some(why.into());
        self.offline_since = None;
    }

    /// Let the link (back) in with new workers: after an exclusion ends, or
    /// when its address changed and the old sockets are worthless. It starts
    /// warming, like a link that just joined.
    pub fn readmit(&mut self) {
        self.epoch += 1;
        self.rejoins += 1;
        self.health = LinkHealth::Warming;
        self.consecutive_errors = 0;
        self.refused_since = None;
        self.offline_since = None;
        self.last_error = None;
        self.last_failure = None;
        self.last_status = None;
        self.rejoin_after = self.rejoin_base;
    }

    /// First wait before an offline link is tried again.
    pub const REJOIN_AFTER: Duration = Duration::from_secs(15);
    /// Longest wait between rejoin attempts.
    pub const MAX_REJOIN_AFTER: Duration = Duration::from_secs(240);
    /// A link that committed bytes this recently is not taken offline by an
    /// error streak: an origin that cuts every response partway gives errors
    /// from several connections at once between commits, and benching the
    /// link for its rejoin wait then stops a download that was progressing.
    pub const PRODUCTIVE_WINDOW: Duration = Duration::from_secs(1);

    /// Bytes were written and committed by a connection on this link.
    /// `true` when this delivery brought a link on probation back into the
    /// download.
    pub fn on_commit(&mut self, bytes: u64) -> bool {
        self.bytes_committed = self.bytes_committed.saturating_add(bytes);
        // A chunk in flight when the link was excluded or benched can still
        // land. Its bytes count, but it must not erase why the link is out:
        // that reason is what an incomplete download reports. An offline
        // link earns its way back through probation, not a late chunk.
        if matches!(self.health, LinkHealth::Excluded | LinkHealth::Offline) {
            return false;
        }
        self.last_commit_at = Some(Instant::now());
        self.consecutive_errors = 0;
        self.refused_since = None;
        self.last_error = None;
        self.last_failure = None;
        self.last_status = None;
        // A refreshed link that has carried real bytes since it joined
        // worked: its refreshes were not the kind the budget is for (links
        // that do not work), so a provider whose working links expire every
        // few minutes is refreshed for as long as they keep working (N-RES-B1).
        if self.source == SourceState::Own
            && !self.source_refreshes.is_empty()
            && self.bytes_committed.saturating_sub(self.committed_at_join) >= Self::REFRESH_PROVEN_BY
        {
            self.source_refreshes.clear();
        }
        let rejoined = self.health == LinkHealth::Recovering;
        // Degraded and Recovering links earn their way back by delivering.
        if matches!(self.health, LinkHealth::Degraded | LinkHealth::Recovering) {
            self.health = LinkHealth::Warming;
        }
        rejoined
    }

    /// Bytes arrived from the network, before any decision to keep them.
    pub fn on_receive(&mut self, bytes: u64) {
        self.bytes_received = self.bytes_received.saturating_add(bytes);
    }

    /// Fold the committed bytes since the previous sample into the throughput
    /// estimate. Called once per supervisor tick.
    pub fn sample(&mut self, now: Instant) {
        let Some((t, b)) = self.last_sample else {
            self.last_sample = Some((now, self.bytes_committed));
            return;
        };
        let dt = now.saturating_duration_since(t);
        if dt.is_zero() {
            return;
        }
        let delta = self.bytes_committed.saturating_sub(b);
        self.throughput.record(delta, dt, now);
        self.last_sample = Some((now, self.bytes_committed));
        if delta > 0 && self.health == LinkHealth::Warming && !self.throughput.is_warming_up() {
            self.health = LinkHealth::Healthy;
            // Proven again: the next outage starts from the configured wait.
            // Resetting to the built-in default instead silently discarded
            // any configured value the first time the link became healthy.
            self.rejoin_after = self.rejoin_base;
        }
    }

    /// A throttling response arrived on this link.
    pub fn on_throttle(&mut self, until: Instant) {
        if !self.is_throttled(Instant::now()) {
            // A new refusal, not one more answer to the last: it counts.
            self.throttle_counted = false;
            self.refusals = self.refusals.saturating_add(1);
        }
        self.throttled_until = Some(until);
        self.throttle_events += 1;
    }

    /// What a refusal said, as the session classified it, for the next tick.
    pub fn on_refusal_kind(&mut self, kind: RefusalKind) {
        match kind {
            RefusalKind::Rate => {
                self.pending_rate += 1;
                self.rate_refusals += 1;
            }
            RefusalKind::Connections => {
                self.pending_conn += 1;
                self.conn_refusals += 1;
            }
            RefusalKind::Cooldown => {
                self.pending_cooldown += 1;
                self.cooldown_refusals += 1;
            }
            RefusalKind::None => {}
        }
    }

    /// The strongest answer among the refusals since the last tick, and
    /// clears them: an answer about connections over request pressure over
    /// a cooldown.
    pub fn take_refusal(&mut self) -> RefusalKind {
        let kind = if self.pending_conn > 0 {
            RefusalKind::Connections
        } else if self.pending_rate > 0 {
            RefusalKind::Rate
        } else if self.pending_cooldown > 0 {
            RefusalKind::Cooldown
        } else {
            RefusalKind::None
        };
        self.pending_conn = 0;
        self.pending_rate = 0;
        self.pending_cooldown = 0;
        kind
    }

    /// Distinct overloads within [`Self::OVERLOAD_WINDOW`] that make a
    /// pattern: the origin is counting this client, not briefly overloaded.
    pub const OVERLOADS_ARE_A_REFUSAL: u32 = 3;
    pub const OVERLOAD_WINDOW: Duration = Duration::from_secs(60);

    /// A `503` with no `Retry-After` arrived on this link (ENG-010).
    ///
    /// RFC 9110 §15.6.4: a temporary overload, not an answer to how many
    /// connections this client may use. The link backs off until `until` as
    /// for any throttle (nothing is sent before it passes), but this is no
    /// refusal: Volt Boost's level is not cut for it and the link's requests
    /// do not grow ([`Self::request_economy`]). Some CDNs do signal a request
    /// limit with bare 503s, so a pattern of them —
    /// [`Self::OVERLOADS_ARE_A_REFUSAL`] distinct ones within
    /// [`Self::OVERLOAD_WINDOW`] — is taken as the refusal it then is.
    /// Returns whether this one counted as a refusal.
    pub fn on_overload(&mut self, until: Instant) -> bool {
        let now = Instant::now();
        if !self.is_throttled(now) {
            if self.overloads_since.is_none_or(|t| now.saturating_duration_since(t) > Self::OVERLOAD_WINDOW) {
                self.overloads_since = Some(now);
                self.overloads = 0;
            }
            self.overloads = self.overloads.saturating_add(1);
            self.throttle_counted = false;
        }
        if self.overloads >= Self::OVERLOADS_ARE_A_REFUSAL {
            self.on_throttle(until);
            return true;
        }
        self.throttled_until = Some(until);
        false
    }

    /// Errors that say the origin or the link cannot take this many
    /// connections: every error except a response cut short after it had
    /// delivered. What Volt Boost's error signal counts.
    pub fn pressure_errors(&self) -> u64 {
        self.total_errors.saturating_sub(self.productive_cuts)
    }

    /// Record a failed request on this link: [`Self::on_error`], plus what
    /// kind of failure it was and its HTTP status, for the person looking
    /// at the download and for the log.
    pub fn on_failure(&mut self, e: &Error) -> LinkHealth {
        self.on_failure_alone(e, false)
    }

    /// How long the download's only path may go silent before its link is
    /// benched (N-NET-05): as long as a stalled body is waited for when no
    /// other worker can take it over (`SessionConfig::body_idle_timeout`).
    /// Measured at 15 s, a 15 s silence still ended 3 of 10 HTTP/3 downloads:
    /// QUIC delivers again 0.4-1.2 s after the path returns, by when the
    /// link had gone 15 s without a commit.
    pub const SILENT_PATH_HOLD: Duration = Duration::from_secs(20);

    /// How recently the origin must have delivered to this network (in any
    /// download of the process) for a refusal on the download's only path to
    /// be the origin being busy rather than a strike toward benching the link.
    pub const REFUSED_PATH_HOLD: Duration = Duration::from_secs(60);

    /// The longest the download's only path is held through one unbroken run
    /// of refusals while its origin serves others; after it, a refusal is a
    /// strike again, as it always was.
    pub const MAX_REFUSED_PATH_WAIT: Duration = Duration::from_secs(10 * 60);

    /// [`Self::on_failure`], saying whether this link is the download's only
    /// path: no other link is in it. Silence on the only path (requests
    /// unanswered, a stalled body) is the path being down, not this link
    /// being worse than another, and benching it ends the download with
    /// nothing left to carry it: measured, a 2 s silence on the only link
    /// ended the download in half the runs. So it stays Degraded and keeps
    /// asking for up to [`Self::SILENT_PATH_HOLD`] since it last delivered.
    /// A silent link beside another is benched as before.
    pub fn on_failure_alone(&mut self, e: &Error, alone: bool) -> LinkHealth {
        // A refusal while the link is parked by an earlier one answers a
        // request sent before it was parked: the same answer, not another
        // failure in a row. It is still pressure for Volt Boost. Counted one
        // by one, the refusals of a single step above an origin's limit (six,
        // from eight connections at a limit of two) benched a link that had
        // not delivered yet, and with it the download (Advanced E).
        if matches!(e.http_status(), Some(429 | 503)) && self.is_throttled(Instant::now()) {
            if self.throttle_counted {
                self.total_errors += 1;
                return self.health;
            }
            self.throttle_counted = true;
        }
        let silent = alone
            && matches!(e, Error::Timeout(_) | Error::Stalled(_))
            && self.last_commit_at.is_some_and(|t| t.elapsed() < Self::SILENT_PATH_HOLD);
        // A refusal on the download's only path while its origin is serving
        // this network — another download of ours, or this one a moment ago
        // — is the origin being busy, not gone: the link waits as told,
        // Degraded, instead of being benched by a run of refusals one back-off
        // apart, which ended the attempt with nothing left to carry it (W2
        // F14: a 30 s 503 outage with `Retry-After: 5` benched the only link
        // at its fifth back-off; F16: downloads waiting their turn at an origin
        // that serves one at a time). Bounded: with nothing served for
        // `REFUSED_PATH_HOLD`, or after `MAX_REFUSED_PATH_WAIT` of refusals, a
        // refusal is a strike as before, so an origin that never comes back
        // still ends the download once its retries are spent.
        let refusal = matches!(e.http_status(), Some(429 | 503));
        let now = Instant::now();
        if refusal && self.refused_since.is_none() {
            self.refused_since = Some(now);
        }
        let busy = alone
            && refusal
            && self.origin_served_at.is_some_and(|t| now.saturating_duration_since(t) < Self::REFUSED_PATH_HOLD)
            && self.refused_since.is_some_and(|t| now.saturating_duration_since(t) < Self::MAX_REFUSED_PATH_WAIT);
        let health = self.on_error_held(e.to_string(), silent || busy);
        if health != LinkHealth::Excluded {
            self.last_failure = Some(e.link_failure());
            self.last_status = e.http_status();
        }
        health
    }

    /// Record a failure. Returns the new health.
    ///
    /// The thresholds are deliberately asymmetric: one error is noise on any
    /// real network, but a link that fails repeatedly is holding up the whole
    /// download and should stop receiving work well before it is declared dead.
    pub fn on_error(&mut self, msg: impl Into<String>) -> LinkHealth {
        self.on_error_held(msg, false)
    }

    /// [`Self::on_error`]; `held`: a run of errors leaves the link Degraded,
    /// not Offline.
    fn on_error_held(&mut self, msg: impl Into<String>, held: bool) -> LinkHealth {
        self.total_errors += 1;
        self.consecutive_errors += 1;
        let was = self.health;
        // A request still in flight when the link was excluded may fail
        // afterwards; that must never bring the link back as Degraded.
        if was == LinkHealth::Excluded {
            return was;
        }
        self.last_error = Some(msg.into());
        let delivering = self.last_commit_at.is_some_and(|t| t.elapsed() < Self::PRODUCTIVE_WINDOW);
        self.health = match (was, self.consecutive_errors) {
            // On probation, one failure is enough: the link was already dead
            // once, and waiting for five more errors before benching it again
            // is five more failed requests the origin sees.
            (LinkHealth::Recovering, _) => LinkHealth::Offline,
            (_, 0..=1) => was,
            (_, 2..=4) => LinkHealth::Degraded,
            _ if delivering || held => LinkHealth::Degraded,
            _ => LinkHealth::Offline,
        };
        if self.health == LinkHealth::Offline && was != LinkHealth::Offline {
            self.failovers += 1;
            if was == LinkHealth::Recovering {
                self.rejoin_after = (self.rejoin_after * 2).min(Self::MAX_REJOIN_AFTER);
            }
            self.offline_since = Some(Instant::now());
        }
        self.health
    }

    pub fn mark_offline(&mut self, why: impl Into<String>) {
        if self.health == LinkHealth::Excluded {
            return;
        }
        self.last_error = Some(why.into());
        if self.health != LinkHealth::Offline {
            self.offline_since = Some(Instant::now());
            self.failovers += 1;
        }
        self.health = LinkHealth::Offline;
        self.active_connections = 0;
    }

    /// Most refreshes of one network's link within [`Self::SOURCE_REFRESH_WINDOW`]:
    /// a provider that keeps handing out links that do not work costs a few
    /// page loads, not a loop.
    pub const MAX_SOURCE_REFRESHES: usize = 3;
    /// What a refreshed link must carry after it joins to have worked.
    pub const REFRESH_PROVEN_BY: u64 = 1024 * 1024;
    pub const SOURCE_REFRESH_WINDOW: Duration = Duration::from_secs(600);

    /// Whether another refresh of this link fits the budget now; if so, it
    /// is counted and the link waits for it.
    pub fn begin_source_refresh(&mut self, now: Instant) -> bool {
        if self.source.is_pending() || self.health == LinkHealth::Excluded {
            return false;
        }
        self.source_refreshes.retain(|t| now.saturating_duration_since(*t) < Self::SOURCE_REFRESH_WINDOW);
        if self.source_refreshes.len() >= Self::MAX_SOURCE_REFRESHES {
            return false;
        }
        self.source_refreshes.push(now);
        self.refreshes += 1;
        self.source = SourceState::Refreshing;
        true
    }

    /// Its own link was proven to serve this file: it is in the download
    /// again, warming like a link that just joined, with nothing to explain.
    pub fn source_joined(&mut self) {
        if self.health == LinkHealth::Excluded {
            return;
        }
        if matches!(self.health, LinkHealth::Offline | LinkHealth::Recovering) {
            self.rejoins += 1;
        }
        self.source = SourceState::Own;
        self.committed_at_join = self.bytes_committed;
        self.health = LinkHealth::Warming;
        self.consecutive_errors = 0;
        self.offline_since = None;
        self.last_error = None;
        self.last_failure = None;
        self.last_status = None;
        self.last_resolve = None;
        self.rejoin_after = self.rejoin_base;
    }

    /// No link of its own it may use: out of the download, saying why,
    /// until probation tries again.
    pub fn source_failed(&mut self, why: LinkFailure, status: Option<u16>) {
        self.source = SourceState::Failed;
        self.mark_offline(why.as_str());
        if self.health == LinkHealth::Offline {
            self.last_failure = Some(why);
            self.last_status = status;
        }
    }

    /// Allow a previously offline link back in, on probation.
    pub fn begin_recovery(&mut self) {
        if self.health == LinkHealth::Offline {
            self.health = LinkHealth::Recovering;
            self.consecutive_errors = 0;
            self.offline_since = None;
            self.rejoins += 1;
        }
    }

    /// Set the first rejoin wait. Later waits double from it.
    pub fn set_rejoin_after(&mut self, wait: Duration) {
        self.rejoin_base = wait;
        self.rejoin_after = wait;
    }

    /// Whether an offline link has waited long enough to be tried again.
    pub fn due_for_rejoin(&self, now: Instant) -> bool {
        self.health == LinkHealth::Offline
            && self
                .offline_since
                .is_some_and(|t| now.saturating_duration_since(t) >= self.rejoin_after)
    }

    pub fn is_throttled(&self, now: Instant) -> bool {
        self.throttled_until.map(|t| now < t).unwrap_or(false)
    }

    /// How much longer than usual this link's requests are made: 1, then 2
    /// after the origin's first refusal and 4 from its second on. An origin
    /// that refuses is counting requests (a CDN edge's rate rule, a
    /// per-client budget); fewer, longer ones carry the same bytes in fewer
    /// of them, so a refusal is not provoked again by the same pattern. The
    /// connection level is Volt Boost's answer to the same refusal; this is
    /// the request rate's.
    pub fn request_economy(&self) -> f64 {
        f64::from(1u32 << self.refusals.min(2))
    }
}

/// Tunables for chunk sizing and concurrency.
#[derive(Debug, Clone)]
pub struct ChunkPolicy {
    pub min_chunk: u64,
    pub max_chunk: u64,
    /// How many chunks each worker should get through in the steady state.
    /// Higher means smaller chunks, finer balancing, more requests.
    pub chunks_per_worker: u64,
    /// How long one chunk should take on the link that holds it.
    ///
    /// This is the knob that equalises *time* rather than bytes: a chunk is
    /// sized so any link finishes it in about this long, so links arrive at the
    /// end of the download together. Lower means finer balancing and more
    /// requests; higher means less overhead and a longer worst-case tail.
    pub target_chunk_duration: Duration,
    /// Below this many bytes remaining, switch to tail mode and shrink hard.
    pub tail_threshold: u64,
}

impl Default for ChunkPolicy {
    fn default() -> Self {
        Self {
            // 1 MiB: small enough that a 40 Mbps link holds one for ~0.2 s,
            // large enough that per-request overhead stays negligible.
            min_chunk: 1024 * 1024,
            // 32 MiB caps how long any single link can hold a block hostage.
            max_chunk: 32 * 1024 * 1024,
            chunks_per_worker: 4,
            // ~2 s per chunk: long enough that request overhead is noise, short
            // enough that losing a chunk to a dead link costs little.
            target_chunk_duration: Duration::from_secs(2),
            // Inside the last 64 MiB, tail latency dominates.
            tail_threshold: 64 * 1024 * 1024,
        }
    }
}

/// Choose the next chunk size for a link.
///
/// The governing idea is **equal time, not equal bytes**. A chunk is sized as
/// roughly `link_speed × target_chunk_duration`, so a 200 Mbps link and a
/// 30 Mbps link each finish their chunk in about the same wall-clock time and
/// reach the end of the download together. Sizing by bytes instead is what
/// produces the classic straggler: the slow link is still holding a block long
/// after every fast link has gone idle.
///
/// Three corrections are layered on:
///
/// * **Don't over-chunk a small file.** Capped by an equal share of what
///   remains, so a 5 MiB file is not handed out as one chunk to one link.
/// * **Tail shrink.** Inside `tail_threshold`, sizes shrink toward `min_chunk`
///   so the final chunks are small, quick, and cheap to steal.
/// * **Bounds.** Clamped to `[min_chunk, max_chunk]`, then to what is actually
///   left. `max_chunk` is a hard ceiling on how long any one link can hold a
///   block hostage, so a very fast link does saturate it — that is intended.
///
/// `aggregate_bps` is used only to detect the warm-up case, where no link has a
/// measurement yet and none should be favoured.
pub fn chunk_size_for(
    link_bps: f64,
    aggregate_bps: f64,
    remaining: u64,
    total_workers: usize,
    policy: &ChunkPolicy,
) -> u64 {
    let workers = total_workers.max(1) as u64;

    // Ceiling from the file itself: never hand one worker so much that the
    // others have nothing to do.
    let by_remaining = (remaining / workers.saturating_mul(policy.chunks_per_worker).max(1)).max(1);

    let mut size = if link_bps > 0.0 && aggregate_bps > 0.0 {
        // Measured: size for a fixed duration on this link.
        let by_time = link_bps * policy.target_chunk_duration.as_secs_f64();
        (by_time as u64).min(by_remaining)
    } else {
        // Warming up: nobody has evidence, so treat every link the same rather
        // than guessing from link speed advertised by the driver.
        by_remaining
    };

    size = size.clamp(policy.min_chunk, policy.max_chunk);

    // Tail mode: shrink proportionally to how little is left.
    if remaining < policy.tail_threshold {
        let tail_fraction = remaining as f64 / policy.tail_threshold as f64;
        let tail_size = (size as f64 * tail_fraction).max(policy.min_chunk as f64) as u64;
        size = size.min(tail_size);
    }

    // Never lease more than remains, and never lease nothing.
    size.min(remaining.max(1)).max(1)
}

/// Request latencies one stream request should last: each request then pays
/// its turnaround (one request round trip plus the origin's first byte, with
/// the connection idle) for about 3 % of its time. The Stage-1 value, an
/// engineering starting point rather than a tuned one.
pub const HORIZON_LATENCIES: f64 = 32.0;
/// Least a measured stream request asks for.
pub const HORIZON_MIN: u64 = 4 * 1024 * 1024;
/// Most any stream request asks for.
pub const HORIZON_MAX: u64 = 64 * 1024 * 1024;
/// The least time one stream request keeps its connection busy, at that
/// connection's measured rate (RC2 request economy).
///
/// The horizon alone is measured in round trips, so on a fast, near origin a
/// request lasted well under a second: 32 × 20 ms is 0.64 s, and sixteen
/// connections then asked about 25 times a second. An origin that counts
/// requests — a CDN edge's rate rule — answered that with `429` and a 10 s
/// `Retry-After`, which the download then had to wait out (V2 S2,
/// `files.hexaqa.com`: 40–70 requests for 100 MiB, a 429 at the 40th–47th,
/// 8–10 s of nothing in 4 of 5 runs). Four seconds holds a connection to
/// one request in four seconds whatever the path; the turnaround is then
/// noise on any link, and the equal-share and tail rules below still keep
/// the end of the download shared out.
pub const REQUEST_MIN_SECS: f64 = 4.0;
/// In the tail, a request is not shrunk below this much of one connection's
/// time: a smaller one finishes little sooner than its own turnaround and
/// costs a request the origin counts.
pub const TAIL_REQUEST_SECS: f64 = 1.0;
/// On an origin that has never refused, a split of a live request on the
/// thief's own link is worth this many of the link's request turnarounds
/// of the victim's time (c12, audit E2). A split costs the thief one
/// turnaround with its connection idle; above a few of them it saves more
/// than that. Half a second of the connection's time (the c3 rule) refused
/// every split in the last second of each request: on dl.google.com
/// `splittable=1426000 need=2140630` at 91 %, and connections sat idle for
/// the last ~15 % of the file while IDM kept every one busy.
pub const SPLIT_TURNAROUNDS: f64 = 3.0;

/// How a stream request's size was chosen, for the transfer report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RequestSizing {
    /// `per_connection_bps × HORIZON_LATENCIES × latency`, bounded.
    Horizon { per_connection_bps: f64, latency: Duration },
    /// Nothing measured yet: [`chunk_size_for`]'s warm-up size.
    WarmUp,
    /// The connection's share of what is free: one request per connection,
    /// the way IDM asks (c12; before, only once the origin had refused).
    /// `whole`: all of it; otherwise the policy's `max_chunk` of it, and the
    /// connection goes on through the rest request by request.
    Share { whole: bool },
}

/// The size of one stream request: long enough that its turnaround is a small
/// share of the connection's time.
///
/// The larger of `per_connection_bps × HORIZON_LATENCIES × latency` and
/// [`REQUEST_MIN_SECS`] of the connection's rate, both times `economy`
/// ([`LinkState::request_economy`]: 1 until the origin refuses), clamped to
/// [`HORIZON_MIN`, `HORIZON_MAX`] and never above the policy's `max_chunk`
/// (32 MiB by default, so 32 MiB is the effective ceiling). Two existing
/// rules still bound it: no request takes more than an equal share of what
/// remains (never below `min_chunk`), and inside `tail_threshold` sizes
/// shrink as [`chunk_size_for`] shrinks them, down to [`TAIL_REQUEST_SECS`]
/// of the connection's rate (times `economy`), or the share if that is
/// less, and never below `min_chunk`. `None`
/// until both the rate and the latency are measured; the caller then uses
/// [`chunk_size_for`]. The ledger keeps a request inside its free gap, so it
/// never crosses the next reserved byte.
pub fn stream_request_size(
    per_connection_bps: f64,
    latency: Option<Duration>,
    remaining: u64,
    total_workers: usize,
    economy: f64,
    policy: &ChunkPolicy,
) -> Option<u64> {
    let latency = latency.filter(|l| !l.is_zero())?;
    if !(per_connection_bps.is_finite() && per_connection_bps > 0.0) {
        return None;
    }
    let economy = if economy.is_finite() { economy.max(1.0) } else { 1.0 };
    let horizon = per_connection_bps * HORIZON_LATENCIES * latency.as_secs_f64();
    let by_time = per_connection_bps * REQUEST_MIN_SECS;
    // The policy's own ceiling still holds: `max_chunk` is the longest any
    // one request may hold a block (32 MiB by default).
    let floor = HORIZON_MIN.min(policy.max_chunk);
    let ceiling = HORIZON_MAX.min(policy.max_chunk).max(floor);
    let mut size = ((horizon.max(by_time) * economy) as u64).clamp(floor, ceiling);
    // The least the tail may shrink a request to: a second of the
    // connection's time, never under `min_chunk`, never over the ceiling,
    // and never over an equal share of what remains. Above the share there
    // are fewer requests than workers, and the idle ones split live leases,
    // each split re-sending what was in flight (measured: a two-link resume
    // re-sent 2.7-4.2 % with the floor above the share, 0-2.3 % without).
    let share = remaining / total_workers.max(1) as u64;
    let least = ((per_connection_bps * TAIL_REQUEST_SECS * economy) as u64)
        .clamp(policy.min_chunk, ceiling.max(policy.min_chunk))
        .min(share.max(policy.min_chunk));
    size = size.min(share.max(policy.min_chunk));
    if remaining < policy.tail_threshold {
        let tail_fraction = remaining as f64 / policy.tail_threshold as f64;
        let tail_size = (size as f64 * tail_fraction).max(least as f64) as u64;
        size = size.min(tail_size);
    }
    Some(size.min(remaining.max(1)).max(1))
}

/// How many connections a link may run right now.
///
/// The level itself is Volt Boost's ([`ConnectionController`]); this adds the
/// gates that override it whatever was measured.
pub fn target_connections(state: &LinkState, now: Instant) -> usize {
    if !state.health.accepts_work() {
        return 0;
    }
    if state.is_throttled(now) {
        // The origin gave us a deadline, so this link issues *no* requests
        // until it passes — not even one.
        //
        // This used to return `min_connections_per_link`, which meant a link
        // under `Retry-After: 120` carried right on downloading and the only
        // thing standing between us and the origin was the generic retry
        // backoff, measured in seconds. That is exactly the behaviour a
        // `Retry-After` exists to forbid. Zero is what makes the deadline real:
        // every worker on the link parks and re-checks until `now` passes
        // `throttled_until`, so no jitter or backoff can produce an early
        // request.
        return 0;
    }
    match state.health {
        // Probation: one connection until it proves itself.
        LinkHealth::Recovering => 1,
        LinkHealth::Offline => 0,
        _ => state.controller.target().max(1),
    }
}

/// The tail stand-down decision, as a pure function.
///
/// A link stops taking new work when all of these hold:
///
/// * it has finished warming up — a link that has not yet shown its speed has
///   not been measured as slow, only as new;
/// * it delivers under a quarter of the fastest link's useful throughput;
/// * the fastest link could finish everything outstanding by itself within
///   `tail_window`.
///
/// The last condition is deliberately in time, not bytes. A byte threshold
/// makes every download smaller than it "all tail", which would bench a
/// second adapter for an entire medium-sized download.
pub fn tail_standdown(
    fastest_bps: f64,
    my_bps: f64,
    i_am_warming_up: bool,
    remaining_bytes: u64,
    tail_window: Duration,
) -> bool {
    if i_am_warming_up || fastest_bps <= 0.0 || my_bps * 4.0 >= fastest_bps {
        return false;
    }
    (remaining_bytes as f64 / fastest_bps) < tail_window.as_secs_f64()
}

/// Backoff before retrying on the same link.
pub fn retry_backoff(attempt: u32) -> Duration {
    // 250 ms, 500 ms, 1 s, 2 s, 4 s, capped at 8 s.
    let ms = 250u64.saturating_mul(1u64 << attempt.min(5));
    Duration::from_millis(ms.min(8_000))
}

/// [`retry_backoff`] spread by a quarter either way, drawn from `seed`
/// (ENG-011): workers that failed together do not all ask again in the same
/// instant. The mean stays the base; the bounds are 0.75× and 1.25×.
pub fn retry_backoff_jittered(attempt: u32, seed: u64) -> Duration {
    // SplitMix64: a seed spread over its whole range.
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // 0.75 + [0, 0.5) in thousandths.
    let factor = 750 + z % 501;
    retry_backoff(attempt).mul_f64(factor as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What lets a parked worker take a collapsed request over before any
    /// level is proven (RC3): responses, not requests still unanswered, and
    /// no more than a refusal left.
    #[test]
    fn what_the_origin_served_at_once_counts_answers_and_yields_to_a_refusal() {
        let mut l = LinkState::new(Duration::from_secs(3));
        assert_eq!(l.served_at_once, 0);
        l.active_connections = 4;
        l.note_granted(3);
        assert_eq!(l.served_at_once, 1, "three of the four still await their answer");
        l.note_granted(1);
        assert_eq!(l.served_at_once, 3);
        l.active_connections = 1;
        l.note_granted(0);
        assert_eq!(l.served_at_once, 3, "the most at once, not the latest");
        l.note_refused_beside(2);
        assert_eq!(l.served_at_once, 2, "refused beside two");
        l.note_refused_beside(0);
        assert_eq!(l.served_at_once, 1, "refused with nothing served: one at a time");
        l.active_connections = 0;
        l.note_granted(2);
        assert_eq!(l.served_at_once, 1, "other downloads' requests are never counted as this link's");
    }

    #[test]
    fn pressure_is_attributed_to_the_level_that_issued_the_request() {
        let mut s = LinkState::new(Duration::from_secs(1));
        s.attribute_hard(3);
        s.attribute_hard(3);
        s.on_unanswered(3);
        s.on_unanswered(4);
        assert_eq!(s.pressure_at(3), (2, 1));
        assert_eq!(s.pressure_at(4), (0, 1));
        assert_eq!(s.pressure_at(5), (0, 0));
        assert_eq!(s.unanswered, 2);
        assert_eq!((s.total_errors, s.consecutive_errors), (0, 0), "attribution and unanswered requests count no error");
        assert_eq!(s.health, LinkHealth::Warming, "and touch no health");
        // Only the last PRESSURE_EPOCHS levels are remembered.
        for e in 10..(10 + LinkState::PRESSURE_EPOCHS as u64) {
            s.on_unanswered(e);
        }
        assert_eq!(s.pressure_at(3), (0, 0));
        assert_eq!(s.pressure_at(4), (0, 0));
        assert_eq!(s.pressure_at(10), (0, 1));
    }

    #[test]
    fn a_link_is_delivering_only_while_it_commits() {
        let mut s = LinkState::new(Duration::from_secs(1));
        assert!(!s.delivering());
        s.on_commit(1024);
        assert!(s.delivering());
    }

    #[test]
    fn a_refreshed_link_that_works_does_not_spend_the_refresh_budget() {
        let mut s = LinkState::new(Duration::from_secs(1));
        let now = Instant::now();
        // Each refresh joins and carries real bytes: the budget never runs out.
        for round in 0..10 {
            assert!(s.begin_source_refresh(now), "refresh {round} refused");
            s.source_joined();
            s.on_commit(LinkState::REFRESH_PROVEN_BY);
        }
        // Refreshes that never carry enough still run out at the budget.
        let mut t = LinkState::new(Duration::from_secs(1));
        for _ in 0..LinkState::MAX_SOURCE_REFRESHES {
            assert!(t.begin_source_refresh(now));
            t.source_joined();
            t.on_commit(LinkState::REFRESH_PROVEN_BY - 1);
        }
        assert!(!t.begin_source_refresh(now), "links that do not work are not refreshed for ever");
    }

    const MIB: u64 = 1024 * 1024;

    fn policy() -> ChunkPolicy {
        ChunkPolicy::default()
    }

    #[test]
    fn estimator_starts_at_the_first_observation() {
        let now = Instant::now();
        let mut e = ThroughputEstimator::new(Duration::from_secs(2));
        e.record(10_000_000, Duration::from_secs(1), now);
        assert!((e.bps() - 10_000_000.0).abs() < 1.0);
    }

    #[test]
    fn estimator_converges_toward_a_changed_rate() {
        let mut now = Instant::now();
        let mut e = ThroughputEstimator::new(Duration::from_secs(1));
        // Steady 10 MB/s.
        for _ in 0..5 {
            e.record(10_000_000, Duration::from_secs(1), now);
            now += Duration::from_secs(1);
        }
        assert!((e.bps() - 10_000_000.0).abs() < 500_000.0);

        // Link drops to 1 MB/s; estimate must follow, not stay optimistic.
        for _ in 0..6 {
            e.record(1_000_000, Duration::from_secs(1), now);
            now += Duration::from_secs(1);
        }
        assert!(
            e.bps() < 2_000_000.0,
            "estimate {} did not follow the drop",
            e.bps()
        );
    }

    #[test]
    fn idle_link_estimate_decays_instead_of_staying_stale() {
        let start = Instant::now();
        let mut e = ThroughputEstimator::new(Duration::from_secs(1));
        e.record(10_000_000, Duration::from_secs(1), start);
        let before = e.bps();
        // Four half-lives of silence.
        e.decay_to(start + Duration::from_secs(4));
        assert!(
            e.bps() < before * 0.1,
            "stale estimate {} should have decayed from {before}",
            e.bps()
        );
    }

    #[test]
    fn chunk_size_targets_equal_time_not_equal_bytes() {
        let p = policy();
        let remaining = 4096 * MIB;
        // Aggregate 330 Mbps: Wi-Fi 200, Ethernet 100, LTE 30. All three land
        // under max_chunk at a 2 s target, so proportionality is observable.
        let agg = (330.0 * 1_000_000.0) / 8.0;
        let wifi = chunk_size_for(200e6 / 8.0, agg, remaining, 3, &p);
        let eth = chunk_size_for(100e6 / 8.0, agg, remaining, 3, &p);
        let lte = chunk_size_for(30e6 / 8.0, agg, remaining, 3, &p);

        assert!(wifi > eth, "faster link must take bigger chunks ({wifi} vs {eth})");
        assert!(eth > lte, "faster link must take bigger chunks ({eth} vs {lte})");

        // The point of the model: every link spends about the same time on a
        // chunk, which is what makes them finish together.
        for (bps, size) in [(200e6 / 8.0, wifi), (100e6 / 8.0, eth), (30e6 / 8.0, lte)] {
            let seconds = size as f64 / bps;
            assert!(
                (0.5..=4.0).contains(&seconds),
                "chunk of {size} B at {bps} B/s takes {seconds:.2}s, far off the 2s target"
            );
        }
    }

    #[test]
    fn a_very_fast_link_saturates_the_cap_rather_than_hogging() {
        // max_chunk is a hard ceiling on how long one link can hold a block.
        // A 10 Gbps link would otherwise ask for 2.5 GB at a time.
        let p = policy();
        let agg = 10e9 / 8.0;
        let size = chunk_size_for(agg, agg, 1024 * 1024 * MIB, 2, &p);
        assert_eq!(size, p.max_chunk);
    }

    #[test]
    fn a_slow_link_never_grabs_a_block_it_cannot_finish_quickly() {
        // The straggler scenario: one 5 Mbps link among fast ones. It must take
        // a small chunk so it cannot stall the tail of the download.
        let p = policy();
        let agg = 1e9 / 8.0;
        let slow = chunk_size_for(5e6 / 8.0, agg, 8192 * MIB, 4, &p);
        let seconds = slow as f64 / (5e6 / 8.0);
        assert!(
            seconds <= 4.0,
            "slow link would hold its chunk for {seconds:.1}s"
        );
        assert!(slow < p.max_chunk / 8);
    }

    #[test]
    fn chunks_shrink_near_the_end_to_limit_tail_latency() {
        let p = policy();
        let agg = 100e6 / 8.0;
        let early = chunk_size_for(agg, agg, 8192 * MIB, 2, &p);
        let late = chunk_size_for(agg, agg, 4 * MIB, 2, &p);
        assert!(late < early, "tail chunks must be smaller ({late} vs {early})");
        assert!(late <= 4 * MIB);
    }

    #[test]
    fn chunk_size_never_exceeds_what_remains() {
        let p = policy();
        let agg = 1e9;
        let size = chunk_size_for(agg, agg, 1000, 1, &p);
        assert!(size <= 1000, "leased {size} bytes but only 1000 remain");
        assert!(size >= 1);
    }

    #[test]
    fn chunk_size_respects_the_configured_bounds() {
        let p = policy();
        let agg = 1e9;
        // Huge file, one worker: must not exceed max_chunk.
        let big = chunk_size_for(agg, agg, 1024 * 1024 * MIB, 1, &p);
        assert!(big <= p.max_chunk, "{big} exceeds max_chunk");
        // Tiny share of a huge file: must not fall under min_chunk.
        let small = chunk_size_for(1.0, 1e12, 1024 * MIB, 8, &p);
        assert!(small >= p.min_chunk, "{small} below min_chunk");
    }

    #[test]
    fn unmeasured_links_get_an_equal_share() {
        let p = policy();
        // Before any measurement, no link should be favoured.
        let a = chunk_size_for(0.0, 0.0, 1024 * MIB, 3, &p);
        let b = chunk_size_for(0.0, 0.0, 1024 * MIB, 3, &p);
        assert_eq!(a, b);
    }

    #[test]
    fn health_degrades_then_goes_offline_on_repeated_errors() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.health = LinkHealth::Healthy;
        // One error is noise.
        assert_eq!(s.on_error("reset"), LinkHealth::Healthy);
        assert_eq!(s.on_error("reset"), LinkHealth::Degraded);
        assert!(s.health.accepts_work(), "degraded links still take work");
        s.on_error("reset");
        s.on_error("reset");
        assert_eq!(s.on_error("reset"), LinkHealth::Offline);
        assert!(!s.health.accepts_work());
    }

    #[test]
    fn a_link_that_is_still_committing_is_degraded_not_benched() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.health = LinkHealth::Healthy;
        s.on_commit(200 * 1024);
        // Six connections cut at once, between two commits.
        for _ in 0..6 {
            s.on_error("connection reset");
        }
        assert_eq!(s.health, LinkHealth::Degraded, "it delivered a moment ago");
        assert!(s.health.accepts_work());
        // Once it has delivered nothing for the window, the same streak benches it.
        s.last_commit_at = Some(Instant::now() - LinkState::PRODUCTIVE_WINDOW - Duration::from_millis(1));
        assert_eq!(s.on_error("connection reset"), LinkHealth::Offline);
    }

    #[test]
    fn silence_on_the_only_path_holds_the_link_for_a_while_and_only_then() {
        let silent = Error::Timeout(Duration::from_secs(1));
        let quiet_for = |s: &mut LinkState, d: Duration| {
            s.last_commit_at = Some(Instant::now() - d);
        };
        let fresh = || {
            let mut s = LinkState::new(Duration::from_secs(2));
            s.health = LinkHealth::Healthy;
            s.on_commit(1024 * 1024);
            s
        };

        // The only path, silent for 5 s: a long run of timeouts leaves it asking.
        let mut s = fresh();
        quiet_for(&mut s, Duration::from_secs(5));
        for _ in 0..20 {
            s.on_failure_alone(&silent, true);
        }
        assert_eq!(s.health, LinkHealth::Degraded, "the only path is held through a short silence");
        assert!(s.health.accepts_work());
        // Past the hold, the next one benches it.
        quiet_for(&mut s, LinkState::SILENT_PATH_HOLD + Duration::from_millis(1));
        assert_eq!(s.on_failure_alone(&silent, true), LinkHealth::Offline);

        // Beside another link, the same silence benches it as before.
        let mut s = fresh();
        quiet_for(&mut s, Duration::from_secs(5));
        for _ in 0..5 {
            s.on_failure_alone(&silent, false);
        }
        assert_eq!(s.health, LinkHealth::Offline, "a silent link beside another is benched");

        // Alone, but refused rather than silent: benched as before.
        let mut s = fresh();
        quiet_for(&mut s, Duration::from_secs(5));
        for _ in 0..5 {
            s.on_failure_alone(&Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)), true);
        }
        assert_eq!(s.health, LinkHealth::Offline, "a path that answers with refusals is not silent");

        // Alone and silent, but it never delivered: nothing says the path worked.
        let mut s = LinkState::new(Duration::from_secs(2));
        for _ in 0..5 {
            s.on_failure_alone(&silent, true);
        }
        assert_eq!(s.health, LinkHealth::Offline);
    }

    #[test]
    fn a_success_clears_the_error_streak() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.on_error("a");
        s.on_error("b");
        assert_eq!(s.health, LinkHealth::Degraded);
        let mut now = Instant::now();
        s.sample(now);
        for _ in 0..4 {
            s.on_commit(1_000_000);
            now += Duration::from_millis(100);
            s.sample(now);
        }
        assert_eq!(s.health, LinkHealth::Healthy);
        assert_eq!(s.consecutive_errors, 0);
        assert!(s.last_error.is_none());
    }

    #[test]
    fn a_commit_after_exclusion_keeps_the_reason() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.health = LinkHealth::Healthy;
        s.exclude("not allowed for this download any more");
        // A chunk that was in flight lands after the exclusion: its bytes
        // count, but the link stays out and the reason stays with it.
        s.on_commit(65_536);
        assert_eq!(s.bytes_committed, 65_536);
        assert_eq!(s.health, LinkHealth::Excluded);
        assert_eq!(s.last_error.as_deref(), Some("not allowed for this download any more"));
    }

    /// Every request in flight refused at once is one answer: it does not
    /// bench a link that has not delivered yet. A refusal after the back-off
    /// is a new answer, and a run of those still does.
    #[test]
    fn refusals_while_parked_are_one_answer_not_a_run_of_failures() {
        let refused = Error::Status { status: 429, context: "origin asked us to back off for 1s".into() };
        let mut s = LinkState::new(Duration::from_secs(2));
        for _ in 0..6 {
            s.on_throttle(Instant::now() + Duration::from_secs(1));
            s.on_failure(&refused);
        }
        assert_eq!(s.consecutive_errors, 1);
        assert_ne!(s.health, LinkHealth::Offline);
        assert_eq!(s.total_errors, 6, "each is still pressure for Volt Boost");

        // An origin that refuses every request, back-off after back-off.
        for _ in 0..4 {
            s.throttled_until = Some(Instant::now() - Duration::from_millis(1));
            s.on_throttle(Instant::now() + Duration::from_secs(1));
            s.on_failure(&refused);
        }
        assert_eq!(s.consecutive_errors, 5);
        assert_eq!(s.health, LinkHealth::Offline);

        // Not a refusal: every failure counts, parked or not.
        let mut t = LinkState::new(Duration::from_secs(2));
        t.on_throttle(Instant::now() + Duration::from_secs(1));
        for _ in 0..5 {
            t.on_failure(&Error::Timeout(Duration::from_secs(20)));
        }
        assert_eq!(t.health, LinkHealth::Offline);
    }

    /// One distinct refusal (the previous park over) on a link, `alone` or not.
    fn refuse_again(s: &mut LinkState, alone: bool) -> LinkHealth {
        let refused = Error::Status { status: 503, context: "origin asked us to back off for 5s".into() };
        s.throttled_until = Some(Instant::now() - Duration::from_millis(1));
        s.on_throttle(Instant::now() + Duration::from_secs(5));
        s.on_failure_alone(&refused, alone)
    }

    /// W2 F14/F16: on the download's only path, refusals from an origin that
    /// is serving this network (here: it delivered a moment ago) are the
    /// origin being busy. However many back-offs, the link waits, Degraded,
    /// and is never benched — which ended the attempt with nothing to carry it.
    #[test]
    fn the_only_path_waits_out_refusals_while_its_origin_is_serving() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.origin_served_at = Some(Instant::now());
        for _ in 0..12 {
            assert_ne!(refuse_again(&mut s, true), LinkHealth::Offline);
        }
        assert_eq!(s.consecutive_errors, 12, "each back-off is still counted");
        assert_eq!(s.health, LinkHealth::Degraded);
        assert_eq!(s.failovers, 0);
        assert!(s.refused_since.is_some());

        // A commit ends the run of refusals.
        s.on_commit(1);
        assert_eq!(s.refused_since, None);
        assert_eq!(s.consecutive_errors, 0);
    }

    /// What the hold does not change: an origin that has delivered nothing to
    /// this network for `REFUSED_PATH_HOLD` (or ever) still benches the only
    /// path one back-off at a time; so does one refused for longer than
    /// `MAX_REFUSED_PATH_WAIT`; and a link beside another is benched as before.
    #[test]
    fn refusals_still_bench_without_a_serving_origin_or_beyond_the_bound() {
        let mut never = LinkState::new(Duration::from_secs(2));
        for _ in 0..4 {
            refuse_again(&mut never, true);
        }
        assert_eq!(refuse_again(&mut never, true), LinkHealth::Offline, "nothing served: benched at the fifth");

        // An `Instant` that far back exists only once the machine has been up
        // for longer than the hold.
        if let Some(long_ago) = Instant::now().checked_sub(LinkState::REFUSED_PATH_HOLD + Duration::from_secs(1)) {
            let mut stale = LinkState::new(Duration::from_secs(2));
            stale.origin_served_at = Some(long_ago);
            for _ in 0..4 {
                refuse_again(&mut stale, true);
            }
            assert_eq!(refuse_again(&mut stale, true), LinkHealth::Offline, "served too long ago");
        }

        // An `Instant` that far back exists only once the machine has been up
        // for longer than the bound.
        if let Some(began) = Instant::now().checked_sub(LinkState::MAX_REFUSED_PATH_WAIT + Duration::from_secs(1)) {
            let mut long = LinkState::new(Duration::from_secs(2));
            long.origin_served_at = Some(Instant::now());
            long.refused_since = Some(began);
            for _ in 0..4 {
                refuse_again(&mut long, true);
            }
            assert_eq!(refuse_again(&mut long, true), LinkHealth::Offline, "refused beyond the bound");
        }

        let mut beside = LinkState::new(Duration::from_secs(2));
        beside.origin_served_at = Some(Instant::now());
        for _ in 0..4 {
            refuse_again(&mut beside, false);
        }
        assert_eq!(refuse_again(&mut beside, false), LinkHealth::Offline, "another link carries the download");

        // Not a refusal: the hold is for refusals only.
        let mut cut = LinkState::new(Duration::from_secs(2));
        cut.origin_served_at = Some(Instant::now());
        for _ in 0..5 {
            cut.on_failure_alone(&Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)), true);
        }
        assert_eq!(cut.health, LinkHealth::Offline);
    }

    /// ENG-010: a 503 without `Retry-After` parks the link for the backoff,
    /// but is not a refusal: no new throttle event for Volt Boost, no longer
    /// requests. Only a pattern of them is.
    #[test]
    fn a_bare_503_is_an_overload_and_only_a_pattern_is_a_refusal() {
        let mut s = LinkState::new(Duration::from_secs(2));
        let economy = s.request_economy();
        assert!(!s.on_overload(Instant::now() + Duration::from_secs(2)));
        assert!(s.is_throttled(Instant::now()), "it still backs off");
        assert_eq!((s.refusals, s.throttle_events), (0, 0), "not a refusal");
        assert_eq!(s.request_economy(), economy, "requests are not made longer");
        // More of them while parked: the same overload.
        assert!(!s.on_overload(Instant::now() + Duration::from_secs(2)));
        assert_eq!(s.overloads, 1);

        // A second, distinct one: still not a pattern.
        s.throttled_until = Some(Instant::now() - Duration::from_millis(1));
        assert!(!s.on_overload(Instant::now() + Duration::from_secs(2)));
        assert_eq!((s.refusals, s.throttle_events), (0, 0));

        // A third within the window: the origin is counting this client.
        s.throttled_until = Some(Instant::now() - Duration::from_millis(1));
        assert!(s.on_overload(Instant::now() + Duration::from_secs(2)));
        assert_eq!((s.refusals, s.throttle_events), (1, 1), "now a refusal");
        assert!(s.request_economy() > economy);

        // Spread out past the window, three are three overloads.
        let mut t = LinkState::new(Duration::from_secs(2));
        for _ in 0..3 {
            t.overloads_since = t.overloads_since.map(|at| at - LinkState::OVERLOAD_WINDOW - Duration::from_secs(1));
            t.throttled_until = Some(Instant::now() - Duration::from_millis(1));
            assert!(!t.on_overload(Instant::now() + Duration::from_secs(2)));
        }
        assert_eq!((t.refusals, t.throttle_events), (0, 0));

        // A 429 is a refusal at once, as before.
        let mut u = LinkState::new(Duration::from_secs(2));
        u.on_throttle(Instant::now() + Duration::from_secs(1));
        assert_eq!((u.refusals, u.throttle_events), (1, 1));
    }

    /// ENG-096: the controller a link starts with (every real link replaces
    /// it) is bounded by the engine's own ceiling, not a second copy of it.
    #[test]
    fn the_placeholder_controller_is_bounded_by_the_hard_max() {
        let s = LinkState::new(Duration::from_secs(2));
        assert_eq!(s.controller.flight().max, crate::scheduler::boost::ConnectionLimits::HARD_MAX);
    }

    #[test]
    fn a_commit_after_going_offline_keeps_the_reason() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.mark_offline("HTTP 429: origin asked us to back off");
        s.on_commit(65_536);
        assert_eq!(s.bytes_committed, 65_536);
        assert_eq!(s.health, LinkHealth::Offline, "a late chunk is not a way back");
        assert_eq!(s.last_error.as_deref(), Some("HTTP 429: origin asked us to back off"));
    }

    #[test]
    fn offline_link_can_return_on_probation() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.mark_offline("cable unplugged");
        assert_eq!(s.health, LinkHealth::Offline);
        assert_eq!(target_connections(&s, Instant::now()), 0);

        s.begin_recovery();
        assert_eq!(s.health, LinkHealth::Recovering);
        // One connection only until it proves itself.
        assert_eq!(target_connections(&s, Instant::now()), 1);
    }

    #[test]
    fn the_link_runs_what_volt_boost_decided() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.health = LinkHealth::Healthy;
        s.controller = ConnectionController::new(6, 32, ControllerConfig::default());
        assert_eq!(target_connections(&s, Instant::now()), 6);

        // Health gates override the controller.
        s.health = LinkHealth::Recovering;
        assert_eq!(target_connections(&s, Instant::now()), 1);
        s.health = LinkHealth::Offline;
        assert_eq!(target_connections(&s, Instant::now()), 0);
    }

    #[test]
    fn link_throughput_is_the_sum_of_its_connections_not_their_average() {
        // Eight connections each committing 1 MB in a 1 s tick is an 8 MB/s
        // link. The previous per-frame estimator reported roughly 1 MB/s here.
        let mut s = LinkState::new(Duration::from_secs(1));
        let mut now = Instant::now();
        s.sample(now);
        for _ in 0..5 {
            for _ in 0..8 {
                s.on_commit(1_000_000);
            }
            now += Duration::from_secs(1);
            s.sample(now);
        }
        let bps = s.throughput.bps();
        assert!((bps - 8_000_000.0).abs() < 100_000.0, "got {bps}");
    }

    #[test]
    fn a_throttled_link_issues_no_requests_until_the_deadline() {
        let now = Instant::now();
        let mut s = LinkState::new(Duration::from_secs(2));
        s.health = LinkHealth::Healthy;
        s.controller = ConnectionController::new(8, 32, ControllerConfig::default());
        assert!(target_connections(&s, now) > 1);

        // Origin said 429 with `Retry-After: 5`.
        s.on_throttle(now + Duration::from_secs(5));

        // Zero, not "fewer". `Retry-After` is an instruction not to come back
        // before the deadline, and only a target of zero expresses that: every
        // worker parks and re-checks.
        assert_eq!(
            target_connections(&s, now),
            0,
            "a rate-limited origin must not be contacted at all until the deadline"
        );
        assert_eq!(target_connections(&s, now + Duration::from_secs(4)), 0);
        assert!(
            target_connections(&s, now + Duration::from_secs(6)) > 0,
            "work must resume once the deadline passes"
        );
    }

    #[test]
    fn retry_backoff_is_spread_within_a_quarter_and_deterministic() {
        for attempt in [0u32, 1, 3, 10] {
            let base = retry_backoff(attempt);
            let draws: Vec<Duration> = (0..400u64).map(|seed| retry_backoff_jittered(attempt, seed)).collect();
            assert!(draws.iter().all(|d| *d >= base.mul_f64(0.75) && *d <= base.mul_f64(1.25)), "attempt {attempt}");
            let distinct: std::collections::BTreeSet<_> = draws.iter().collect();
            assert!(distinct.len() > 100, "spread, not one value: {}", distinct.len());
            let mean = draws.iter().map(Duration::as_secs_f64).sum::<f64>() / draws.len() as f64;
            assert!((mean / base.as_secs_f64() - 1.0).abs() < 0.05, "the mean stays the base: {mean}");
            assert_eq!(retry_backoff_jittered(attempt, 7), retry_backoff_jittered(attempt, 7), "deterministic for a seed");
        }
    }

    #[test]
    fn backoff_grows_then_caps() {
        assert_eq!(retry_backoff(0), Duration::from_millis(250));
        assert_eq!(retry_backoff(1), Duration::from_millis(500));
        assert_eq!(retry_backoff(2), Duration::from_secs(1));
        assert_eq!(retry_backoff(10), Duration::from_secs(8), "must not grow without bound");
    }

    #[test]
    fn a_link_still_warming_up_never_stands_down() {
        // The regression this guards: with a byte-based tail, a second adapter
        // whose throughput was still 0 because it had only just started was
        // "slower than a quarter of the fastest" and inside a 64 MiB tail for
        // any file under 64 MiB — so it was benched for the whole download.
        assert!(!tail_standdown(
            10_000_000.0,
            0.0,
            true,
            1024 * 1024,
            Duration::from_secs(8)
        ));
    }

    #[test]
    fn the_tail_is_measured_in_time_not_bytes() {
        let window = Duration::from_secs(8);
        // 40 MiB left on a 10 MB/s link is ~4 s of work: tail.
        assert!(tail_standdown(10_000_000.0, 1_000_000.0, false, 40 * MIB, window));
        // The same 40 MiB on a 1 MB/s fastest link is ~40 s: not the tail,
        // however few bytes that may sound like.
        assert!(!tail_standdown(1_000_000.0, 100_000.0, false, 40 * MIB, window));
    }

    #[test]
    fn only_a_much_slower_link_stands_down() {
        let window = Duration::from_secs(8);
        // A third of the fastest: still worth its bytes.
        assert!(!tail_standdown(9_000_000.0, 3_000_000.0, false, MIB, window));
        // Exactly a quarter: kept.
        assert!(!tail_standdown(8_000_000.0, 2_000_000.0, false, MIB, window));
        // Under a quarter, in the tail: stands down.
        assert!(tail_standdown(8_000_000.0, 1_900_000.0, false, MIB, window));
        // Nothing measured anywhere: nobody is benched.
        assert!(!tail_standdown(0.0, 0.0, false, MIB, window));
    }

    #[test]
    fn an_offline_link_is_due_for_rejoin_after_its_wait_and_waits_longer_each_failure() {
        let mut s = LinkState::new(Duration::from_secs(2));
        s.rejoin_after = Duration::from_secs(10);
        for _ in 0..5 {
            s.on_error("reset");
        }
        assert_eq!(s.health, LinkHealth::Offline);
        let went_offline = s.offline_since.unwrap();
        assert!(!s.due_for_rejoin(went_offline + Duration::from_secs(9)));
        assert!(s.due_for_rejoin(went_offline + Duration::from_secs(10)));

        s.begin_recovery();
        assert_eq!(s.health, LinkHealth::Recovering);
        // A single failure on probation benches it again, for twice as long.
        assert_eq!(s.on_error("still dead"), LinkHealth::Offline);
        assert_eq!(s.rejoin_after, Duration::from_secs(20));
    }

    #[test]
    fn a_configured_rejoin_wait_survives_the_link_becoming_healthy() {
        let mut s = LinkState::new(Duration::from_secs(1));
        s.set_rejoin_after(Duration::from_secs(2));
        let mut now = Instant::now();
        s.sample(now);
        for _ in 0..5 {
            s.on_commit(1_000_000);
            now += Duration::from_millis(250);
            s.sample(now);
        }
        assert_eq!(s.health, LinkHealth::Healthy);
        assert_eq!(s.rejoin_after, Duration::from_secs(2));
    }
    // ── continuous streams: the request horizon ─────────────────────────

    const MB: f64 = 1_000_000.0;
    const MIB_: u64 = 1024 * 1024;

    #[test]
    fn nothing_measured_means_no_horizon() {
        let p = ChunkPolicy::default();
        assert_eq!(stream_request_size(0.0, Some(Duration::from_millis(320)), 300 * MIB_, 16, 1.0, &p), None);
        assert_eq!(stream_request_size(0.65 * MB, None, 300 * MIB_, 16, 1.0, &p), None);
        assert_eq!(stream_request_size(0.65 * MB, Some(Duration::ZERO), 300 * MIB_, 16, 1.0, &p), None);
        assert_eq!(stream_request_size(f64::NAN, Some(Duration::from_millis(320)), 300 * MIB_, 16, 1.0, &p), None);
    }

    #[test]
    fn the_horizon_is_rate_times_thirty_two_latencies() {
        let p = ChunkPolicy::default();
        // 0.65 MB/s per connection, 320 ms to the first byte: 6.656 MB,
        // more than four seconds of the connection's rate.
        let size = stream_request_size(0.65 * MB, Some(Duration::from_millis(320)), 300 * MIB_, 16, 1.0, &p).unwrap();
        assert_eq!(size, (0.65 * MB * 32.0 * 0.32) as u64);
    }

    #[test]
    fn a_request_lasts_at_least_four_seconds_of_its_connection() {
        let p = ChunkPolicy::default();
        // 2 MB/s per connection 20 ms away: the horizon is 1.28 MB, a
        // request every 0.64 s; four seconds is 8 MB, a request every 4 s.
        let size = stream_request_size(2.0 * MB, Some(Duration::from_millis(20)), 1024 * MIB_, 8, 1.0, &p).unwrap();
        assert_eq!(size, (2.0 * MB * REQUEST_MIN_SECS) as u64);
        // A refusal doubles it, a second one doubles it again, held to the
        // policy's ceiling.
        let once = stream_request_size(2.0 * MB, Some(Duration::from_millis(20)), 1024 * MIB_, 8, 2.0, &p).unwrap();
        assert_eq!(once, 2 * size);
        let twice = stream_request_size(2.0 * MB, Some(Duration::from_millis(20)), 1024 * MIB_, 8, 4.0, &p).unwrap();
        assert_eq!(twice, 4 * size);
        let thrice = stream_request_size(4.0 * MB, Some(Duration::from_millis(20)), 1024 * MIB_, 8, 4.0, &p).unwrap();
        assert_eq!(thrice, p.max_chunk, "held to the policy's ceiling");
    }

    #[test]
    fn the_tail_shrinks_to_a_second_of_the_connection_never_past_the_share() {
        let p = ChunkPolicy::default();
        // 40 MiB left over 4 workers at 2 MB/s: the 8 MB the time floor asks
        // (under the 10 MiB share) shrinks in the tail to 40/64 of itself,
        // 5 MB, still above a second of the connection.
        let size = stream_request_size(2.0 * MB, Some(Duration::from_millis(20)), 40 * MIB_, 4, 1.0, &p).unwrap();
        assert_eq!(size, (8_000_000.0 * 40.0 / 64.0) as u64);
        // 8 MiB left over 4 workers at 2 MB/s: the tail would shrink the
        // 2 MiB share to 256 KiB; held at a second of the connection, 2 MB.
        let size = stream_request_size(2.0 * MB, Some(Duration::from_millis(20)), 8 * MIB_, 4, 1.0, &p).unwrap();
        assert_eq!(size, (2.0 * MB * TAIL_REQUEST_SECS) as u64);
        // But never past an equal share: 23 MiB over 4 workers at 8 MB/s
        // gets the 5.75 MiB share, not the 8 MB a second would be, or a
        // worker is left with nothing and splits a live lease.
        let size = stream_request_size(8.0 * MB, Some(Duration::from_millis(20)), 23 * MIB_, 4, 1.0, &p).unwrap();
        assert!(size <= 23 * MIB_ / 4, "{size}");
        // On a slow connection the floor is `min_chunk`, and never more than
        // remains.
        let slow = stream_request_size(0.1 * MB, Some(Duration::from_millis(20)), 6 * MIB_, 16, 1.0, &p).unwrap();
        assert_eq!(slow, p.min_chunk);
        assert_eq!(stream_request_size(2.0 * MB, Some(Duration::from_millis(20)), 1000, 16, 1.0, &p).unwrap(), 1000);
    }

    #[test]
    fn the_horizon_is_clamped_to_its_bounds_and_the_policy_ceiling() {
        let p = ChunkPolicy::default();
        let low = stream_request_size(0.1 * MB, Some(Duration::from_millis(10)), 1024 * MIB_, 1, 1.0, &p).unwrap();
        assert_eq!(low, HORIZON_MIN, "a tiny horizon is raised to the floor");
        let high = stream_request_size(100.0 * MB, Some(Duration::from_secs(2)), 4096 * MIB_, 1, 1.0, &p).unwrap();
        assert_eq!(high, p.max_chunk.min(HORIZON_MAX), "and a huge one held to the policy's ceiling");
        let small = ChunkPolicy { max_chunk: 64 * 1024, ..ChunkPolicy::default() };
        let capped = stream_request_size(0.1 * MB, Some(Duration::from_millis(10)), 1024 * MIB_, 1, 1.0, &small).unwrap();
        assert_eq!(capped, 64 * 1024, "the floor never exceeds a smaller configured ceiling");
    }

    #[test]
    fn a_stream_request_takes_no_more_than_an_equal_share() {
        let p = ChunkPolicy::default();
        // 100 MiB left over 50 workers: 2 MiB each, under the 4 MiB floor
        // and over a second of a 1 MB/s connection.
        let size = stream_request_size(1.0 * MB, Some(Duration::from_secs(1)), 100 * MIB_, 50, 1.0, &p).unwrap();
        assert_eq!(size, 2 * MIB_);
    }

    #[test]
    fn stream_requests_shrink_in_the_tail_as_leases_do() {
        let p = ChunkPolicy::default();
        let mid = stream_request_size(0.65 * MB, Some(Duration::from_millis(320)), 300 * MIB_, 16, 1.0, &p).unwrap();
        let tail = stream_request_size(0.65 * MB, Some(Duration::from_millis(320)), 8 * MIB_, 16, 1.0, &p).unwrap();
        assert!(tail < mid);
        assert!(tail >= p.min_chunk.min(8 * MIB_ / 16), "{tail}");
        assert!(stream_request_size(0.65 * MB, Some(Duration::from_millis(320)), 1000, 16, 1.0, &p).unwrap() <= 1000);
    }
}
