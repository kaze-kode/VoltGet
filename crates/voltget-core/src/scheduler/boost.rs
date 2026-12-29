// SPDX-License-Identifier: AGPL-3.0-only
//! Volt Boost: adaptive connection concurrency.
//!
//! # What this decides
//!
//! How many connections one link should run *right now*. Nothing else: which
//! bytes they fetch is the ledger's job, and how big each lease is belongs to
//! [`chunk_size_for`](super::policy::chunk_size_for).
//!
//! # How it decides
//!
//! More connections is a hypothesis, not a default. The controller is a
//! hill-climber over one measurement — **useful throughput**, meaning bytes
//! committed to disk per second on this link. Retried, discarded and
//! duplicated bytes never enter it, so a storm of retries cannot make a level
//! look productive.
//!
//! 1. Start small, sized to the file ([`initial_connections`]).
//! 2. Hold a level for an **observation window**. The first part of the window
//!    is a **settle** period that is ignored, because new connections spend it
//!    on TCP/TLS setup and would make every increase look like a loss. The
//!    measurement then starts only once the link is really running that many
//!    connections ([`LinkSignals::active_connections`]) — otherwise a lowered
//!    level is judged on the throughput of the connections still draining from
//!    the level before it.
//! 3. Judge the level by its **mean** useful throughput over the rest of the
//!    window — a plain average of committed bytes over elapsed time, not the
//!    EWMA. An EWMA with a useful half-life still carries half of the previous
//!    level's throughput after one window, which is exactly the signal the
//!    controller needs to be free of. A window that committed nothing is
//!    not judged at all: a link that is not delivering — its connections
//!    hanging on a network that cannot reach the origin — says nothing
//!    about how many connections would help, and is held where it is.
//! 4. After an increase: keep it only if it bought at least `min_gain` more.
//!    Flat or worse reverts to the previous level and records a **ceiling**.
//!    Levels follow a ladder: doubling to 16, then +50 % — steps coarse
//!    enough that a real gain clears `min_gain` in one window.
//!
//! # Ramp fast, hold hard, back off slowly
//!
//! Adaptive means *finding* the fastest stable level and then protecting
//! it, not changing it continuously. Each link's controller is in one of
//! five states ([`ControlState`]):
//!
//! * **Discovery.** Climb while every step pays (the ramp doubles on 1 s
//!   windows while gains stay near proportional). Below a level nothing has
//!   vouched for yet — the size-based start, or a hint from an earlier
//!   download — the search may also go down: a step that costs nothing is
//!   kept (at equal throughput fewer connections win), a step up that
//!   *hurts* jumps to half and bisects back toward the level it left, and a
//!   level fallen back to that then measures clearly worse than the one
//!   below it hands over to that one ([`Why::Remeasured`]).
//! * **Hold.** A level is **proven** once a step up earned it, a failed
//!   step down confirmed it, or pressure chose it. A proven level is never
//!   probed downward. A dip with no pressure signal is logged as ignored
//!   ([`Why::IgnoreDip`]) — noise or the path, not the level, and removing
//!   connections would not undo it; two materially lower windows move only
//!   what counts as normal ([`Why::ReAnchor`]). The only probe is a
//!   **headroom** step up, once the ceiling's hold expires (30 s, doubling
//!   to 4 min as the answer repeats); if it buys nothing the link returns to
//!   the proven level.
//! * **Recovery.** After pressure has passed (the freeze and ceiling
//!   expired), the highest proven level ([`ConnectionController::high_water`])
//!   comes back in one step, and is kept unless it costs.
//! * **Backoff.** Pressure overrides everything, immediately, and only ever
//!   downward, always in steps: throttling (429/503, an active `Retry-After`)
//!   a quarter fewer per event with a ceiling and a freeze on growth; rising
//!   errors within a level (resets, timeouts, stalls) a quarter fewer; a
//!   saturated disk one fewer (an elevated write queue blocks growth). The
//!   origin said "fewer", not "half".
//! * **Paced.** A refusal of one request among several started together,
//!   while the origin kept serving ([`RefusalKind::Rate`]), is pressure on
//!   the origin's request budget, not an answer about connections: the level
//!   is held at what is being served, nothing is cut, no refusal level is
//!   remembered, and the climb goes on one connection per step after a short
//!   hold, each new request spaced by the session (`net::pacing`). A lone,
//!   spaced request refused while others are served
//!   ([`RefusalKind::Connections`]) is the answer about connections, handled
//!   as Backoff above.
//! * **Tail.** Fewer connections only when too little remains for each to
//!   get a [`TAIL_SEGMENT`]: the end is shared out instead of being left to
//!   one slow connection.
//!
//! How connections above a lowered level leave ([`StandDown`]) follows the
//! reason: a failed headroom probe, the tail, a budget and an origin's
//! refusal let them finish their response, so the connection goes back to
//! the pool warm and the level can rise again without a handshake (a refusal
//! answers new requests: the link parks for its `Retry-After`, and the
//! responses already granted are not thrown away); errors, disk pressure and
//! a step down that is about to be measured cut them at once.
//!
//! Every decision is logged with its state, reason, the mean it was based
//! on, the best a held level has shown and the high-water level
//! ([`ConnectionController::decisions`]).
//!
//! # Why this cannot oscillate quickly
//!
//! Every move starts a fresh observation window, so no two changes are closer
//! than `observation_window` (except pressure responses, which only go down).
//! A held level is left upward at most once per ceiling hold, which doubles
//! each time the same answer repeats, and never downward without evidence.
//!
//! This module is pure: no clocks, no I/O. Time comes in through
//! [`LinkSignals::now`], which is what makes the controller testable with
//! virtual time rather than sleeps.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How a download is fetched.
///
/// `Auto` *is* the download engine: every download runs it unless the user
/// deliberately asked for one connection. It is not a turbo layered over a
/// plain downloader — there is no other scheduler — and it is not "as many
/// connections as allowed": the limits are ceilings the controller may stay
/// far below.
///
/// Serialised in snake_case because it crosses the app API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoostMode {
    /// Adapt connection count, segment size and link allocation to measured
    /// throughput, within [`ConnectionLimits`].
    #[default]
    Auto,
    /// A deliberate compatibility choice: one connection on one adapter,
    /// fetching the file as a single range from start to end.
    ///
    /// This is the baseline a normal browser download is equivalent to, and
    /// deliberately *not* "the Auto machinery pinned at 1": a single lease
    /// means no segmentation, no work stealing, no second adapter. It is still
    /// a ranged request against the ledger, so resume, identity validation
    /// and every Phase A durability guarantee apply unchanged.
    #[serde(alias = "off")]
    SingleConnection,
}

/// Hard connection limits. Every level the controller chooses is clamped by
/// all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionLimits {
    /// Across the whole application, all downloads, all origins.
    pub global: usize,
    /// Across all downloads to one origin (scheme, host, port).
    pub per_origin: usize,
    /// Within one download, across all its adapters.
    pub per_download: usize,
    /// Within one download, on one adapter.
    pub per_interface: usize,
}

impl Default for ConnectionLimits {
    /// 64 is a ceiling, not a target. One healthy link may climb to all of it
    /// when every step up measurably pays (a single WAN is not held at 32
    /// because older code was); with several links the per-download budget is
    /// shared by measured useful throughput ([`allocate_budget`]). Every level
    /// is still earned: the controller only climbs on a `min_gain` improvement.
    fn default() -> Self {
        Self {
            global: 64,
            per_origin: 64,
            per_download: 64,
            per_interface: 64,
        }
    }
}

impl ConnectionLimits {
    /// The absolute maximum any configuration may request.
    pub const HARD_MAX: usize = 64;

    /// Clamp every field into `1..=HARD_MAX`, so a misconfigured caller cannot
    /// talk the engine into 64 connections *per adapter*.
    pub fn sanitised(self) -> Self {
        let c = |n: usize| n.clamp(1, Self::HARD_MAX);
        let global = c(self.global);
        let per_origin = c(self.per_origin).min(global);
        let per_download = c(self.per_download).min(per_origin);
        let per_interface = c(self.per_interface).min(per_download);
        Self {
            global,
            per_origin,
            per_download,
            per_interface,
        }
    }
}

/// How the controller answers pressure (errors and requests given back
/// unanswered). See [`ControllerConfig::pressure_rule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureRule {
    /// The MP3 rule: `error_threshold` pressure events since the level
    /// started cut the level by a quarter and hold the ceiling for
    /// `ceiling_hold`, whatever the level carries and whichever level
    /// issued the requests behind them. The rollback.
    Legacy,
    /// The causal rule (Phase G): a request given back unanswered while the
    /// link keeps delivering is pressure only with a corroborating loss of
    /// throughput; hard errors cut at once the first time and need the same
    /// corroboration to cut again; a cut driven by unanswered requests holds
    /// `throttle_hold`, not `ceiling_hold`; and a pressure ceiling is lifted
    /// early once a whole window passes with no new pressure and every
    /// connection back at its full rate. The default since Phase G.
    #[default]
    Causal,
}

/// Controller tunables. Defaults are documented where they are set.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerConfig {
    /// Minimum time at a level before judging it.
    pub observation_window: Duration,
    /// Start of the window that is ignored while new connections are set up.
    pub settle: Duration,
    /// An increase must buy at least this fraction more useful throughput.
    pub min_gain: f64,
    /// How long a failed level blocks further probing, before doubling.
    pub ceiling_hold: Duration,
    /// Longest a ceiling can be held after repeated failures.
    pub max_ceiling_hold: Duration,
    /// No upward movement for this long after throttling.
    pub throttle_hold: Duration,
    /// No upward movement for this long after a refusal of request pressure
    /// ([`RefusalKind::Rate`]): the level was not the question, so it is
    /// asked again one connection at a time, each request spaced by the
    /// origin's pace, after this short hold rather than the throttle hold.
    pub rate_hold: Duration,
    /// No step up (ramp or headroom probe) with less than this much of the
    /// transfer left at the level's own rate: it could not pay for itself.
    pub probe_payback: Duration,
    /// The least time left a step up needs whatever it costs (c15): its
    /// connections must start, be judged and still have time to carry. A
    /// step whose cuts are known to be cheap ([`LinkSignals::cut_bytes`])
    /// needs only time in proportion to them, between this and
    /// `probe_payback`.
    pub probe_payback_floor: Duration,
    /// A step above a held learned level ([`ConnectionController::seed_learned`])
    /// is taken only with this much of the transfer left: the origin refused
    /// an earlier download, and a refusal here parks the link for its
    /// `Retry-After` (10 s on hexaqa, B2).
    pub learned_probe_left: Duration,
    /// Errors within one level that force a step down.
    pub error_threshold: u64,
    /// Smallest lease worth giving a connection. A download with less than
    /// `n × min_segment` outstanding gains nothing from an n-th connection.
    pub min_segment: u64,
    /// Levels double while below this (1 → 2 → 4 → 8 → 16); above it they
    /// grow by half (16 → 24 → 36 …, capped by the limits).
    ///
    /// The step and `min_gain` have to fit each other. With +25 % steps judged
    /// against a +10 % bar, a link whose throughput rises 30 % from 8 to 16
    /// connections — but only ~7 % from 8 to 10 — could never be climbed:
    /// every individual step looked like noise. Coarser steps keep the bar
    /// meaningful and make a real gain visible in one window.
    pub slow_start_until: usize,
    /// While a link is still **ramping** (nothing has yet said "enough": no
    /// failed probe, no throttling, no errors, no shedding) a level is judged
    /// on this shorter window, as soon as `ramp_min_bytes` have been committed
    /// in it. A link too slow to commit that much is judged on the normal
    /// window as before, so only links fast enough to measure quickly move
    /// quickly.
    pub ramp_window: Duration,
    pub ramp_settle: Duration,
    pub ramp_min_bytes: u64,
    /// While ramping, a probe that bought at least this share of the ideal
    /// (proportional) gain keeps doubling, past `slow_start_until` too. A
    /// smaller real gain ends the ramp: the link is nearing its knee, and
    /// from there the ladder and the full window apply.
    pub ramp_linearity: f64,
    /// How many standard errors a difference must exceed to count as real
    /// rather than noise. A level's throughput is measured in blocks of at
    /// least [`NOISE_BLOCK`]. How much blocks vary is a property of the path,
    /// not of the level, so it is pooled over every window the link has
    /// measured; a window of `k` blocks then has a standard error of
    /// `sqrt(pooled variance / k)`. (The spread of one window's three blocks
    /// alone was measured to be too unsteady: it let noise through as gains.)
    /// On a steady origin the variance is nil and every rule works on the
    /// plain means, exactly as before.
    pub noise_z: f64,
    /// A change that reopens a settled link's search: its throughput moved by
    /// more than this fraction, beyond the noise, while nothing was probed.
    pub material_change: f64,
    /// How pressure is answered: see [`PressureRule`]. `Causal` since
    /// Phase G; `Legacy` reproduces the MP3 engine exactly, as the rollback.
    pub pressure_rule: PressureRule,
}

/// The shortest span a throughput block covers, for the noise estimate. Long
/// enough that TCP's own sub-second bursts do not count as noise, short
/// enough that a 1.5 s measurement has three blocks.
pub const NOISE_BLOCK: Duration = Duration::from_millis(500);

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            // 2 s: long enough to average several telemetry ticks and a CDN
            // edge's burstiness, short enough that exploring a level costs a
            // small fraction of a typical download. The first benchmark ran
            // 3 s windows and a 6 s download spent most of its life exploring.
            observation_window: Duration::from_secs(2),
            // 500 ms of the window is discarded for TCP/TLS setup.
            settle: Duration::from_millis(500),
            // 10 %: below this a gain is indistinguishable from noise and not
            // worth the sockets, the server load or the memory.
            min_gain: 0.10,
            ceiling_hold: Duration::from_secs(30),
            max_ceiling_hold: Duration::from_secs(240),
            // Asked again 8 s after the origin last refused (its own
            // `Retry-After` counts as refusing while it runs), then 16, 32 …
            // up to `max_ceiling_hold` if it answers the same: a limit that
            // was lifted is found again within seconds, one that stays is
            // asked ever more rarely. At 30 s, a download shorter than that
            // never learned the limit had gone (MP3 Phase B: a 429 limit of
            // four lifted after 8 s held the download at four to the end,
            // 0.47 of the path).
            throttle_hold: Duration::from_secs(8),
            // A refusal of request pressure holds the level only this long:
            // the next step is one connection, one request, spaced by the
            // origin's pace, so asking again soon costs one request.
            rate_hold: Duration::from_secs(2),
            // A step up gives its new connections work by cutting live
            // responses short, and a step back cuts more: each cut throws away
            // what the origin had in flight (0.5-1 MB on dl.google.com). It is
            // judged a second or two later. On a transfer with less than this
            // left it cannot pay back: c6 GUI, the 82 MB Go zip, 12 -> 24 and
            // back with 4.6 s left cut 21 responses short, and the file took
            // 8.7-9.4 s where IDM took 7.1-7.4 on one level. A recovery to a
            // proven level after pressure is not a probe and is not held back.
            // Since c14 the first climb's steps on an origin that neither
            // refused nor paces start on room its requests left
            // (`climb_room`); a step back still cuts.
            probe_payback: Duration::from_secs(5),
            // c15: on a link whose cuts are cheap, a step up is held only to
            // time in proportion to them, never below this: a ramp window to
            // judge the step and as long again to use it. At 8 connections
            // of 6 MB/s on a 60 MB/s line (B7, 256 MiB) the first level was
            // judged with ~4.3 s left: under the 5 s, the link held 8 (48
            // MB/s) to the end, where FDM ran 20.
            probe_payback_floor: Duration::from_secs(2),
            // 76: a learned 16 on hexaqa (B2) re-ramped to 32, drew 429s and
            // parked for 11.7 s (n75a: 26.1 s against 7.0 s held). A
            // Retry-After of 10 s and the step's judging need this much left
            // to pay; under it the held level carries the rest.
            learned_probe_left: Duration::from_secs(15),
            error_threshold: 3,
            min_segment: 1024 * 1024,
            slow_start_until: 16,
            // Benchmarked (Volt Boost 2.0): with 2 s per level, a 128 MiB file
            // on an origin that pays per connection finished before Auto got
            // past 8 connections. Measurement starts only once every
            // connection of the level is carrying a request, so handshakes are
            // already out of the sample; 300 ms more covers the first bytes.
            ramp_window: Duration::from_millis(1000),
            ramp_settle: Duration::from_millis(300),
            // Below this a sample is a handful of writes, and the full window
            // is used instead.
            ramp_min_bytes: 1024 * 1024,
            ramp_linearity: 0.6,
            // Two standard errors: a gain this size arises from noise alone
            // about one time in forty.
            noise_z: 2.0,
            material_change: 0.25,
            // Phase G: the causal rule is the engine's rule once the
            // protected gates passed with it (see docs/VOLT-BOOST.md).
            pressure_rule: PressureRule::Causal,
        }
    }
}

/// Below this, a download is one connection's work on one adapter.
///
/// Opening a second TCP (and TLS) connection costs round trips that a file
/// this small finishes inside of, and a second adapter costs its own probe
/// and handshake on top. The controller still grows the level if the file
/// turns out to be slow enough for that to pay; it just does not start there.
pub const SMALL_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Starting level for one link, given what an earlier download to the same
/// origin over the same kind of link found useful (`learned`).
///
/// History is a hint about where to *start*, never a rule: the controller
/// still judges every level from there, probes down as readily as up, and a
/// hint can never exceed what the remaining bytes can use. Without one, or for
/// a small file, the start is [`initial_connections`]. A hint below the
/// size-based start is taken too — an origin that did best with two
/// connections last time should not be opened with eight again.
pub fn initial_connections_learned(total_bytes: u64, interfaces: usize, learned: Option<usize>, min_segment: u64) -> usize {
    let by_size = initial_connections(total_bytes, interfaces);
    let Some(learned) = learned.filter(|l| *l > 0) else {
        return by_size;
    };
    if total_bytes < SMALL_FILE_BYTES {
        return 1;
    }
    let useful = usize::try_from((total_bytes / min_segment.max(1)).max(1)).unwrap_or(usize::MAX);
    learned.clamp(1, ConnectionLimits::HARD_MAX).min(useful)
}

/// The most connections a download starts with before anything is measured.
pub const START_MAX: usize = 8;

/// Starting level for a download, before anything is measured.
///
/// Connection setup and a request round trip are real costs, so a small file
/// starts — and may stay — at one connection. Above [`SMALL_FILE_BYTES`] a
/// download starts at what it can use: one connection per whole 1 MiB
/// minimum segment, up to [`START_MAX`]. Volt Boost judges a level in about
/// 1.5 s, so a short download is over before it has judged one, and on a
/// path that caps each connection the start *is* the download. Measured
/// against the old start (2 under 16 MiB, 4 under 256 MiB), at 650 KB/s per
/// connection on a 10.5 MB/s line 120 ms away (Advanced E): 4 MiB −3.46 s
/// (−48 %), 8 MiB −2.32 s, 64 MiB −1.21 s, 128 MiB −1.09 s; 16 MiB on a fast
/// CDN −0.70 s. The cost is the first download from an origin that refuses
/// above fewer (+0.5 s for 8 MiB at four, `Retry-After: 1`): its refusal is
/// remembered for the next one ([`ConnectionController::seed_ceiling`]).
pub fn initial_connections(total_bytes: u64, interfaces: usize) -> usize {
    const MIB: u64 = 1024 * 1024;
    let total_target = match total_bytes {
        n if n < SMALL_FILE_BYTES => 1,
        n => usize::try_from(n / MIB).unwrap_or(START_MAX).min(START_MAX),
    };
    // Split across adapters, rounding up so each adapter can prove itself.
    total_target.div_ceil(interfaces.max(1)).max(1)
}

/// Pressure from the local disk writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskPressure {
    #[default]
    Normal,
    /// The write queue is filling: do not add connections.
    Elevated,
    /// The write queue is full and network is waiting on disk: shed one.
    Saturated,
}

/// What a refusal (429, or 503 with `Retry-After`) said, as the session read
/// it from the refused request's burst and what else the origin was serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    /// No refusal since the previous tick.
    #[default]
    None,
    /// A lone, well-spaced request refused while other responses on this
    /// link were being served: the origin's answer to how many connections
    /// it takes (the level it was still serving).
    Connections,
    /// A request refused as one of several started within a second, while
    /// the origin went on serving what it had granted: pressure on the
    /// *request* budget, which the session answers by spacing requests
    /// (`net::pacing`). It says nothing about how many connections the
    /// origin takes: the level is held at what is being served and climbs
    /// one connection at a time from there.
    Rate,
    /// A lone request refused while nothing was being served: the origin
    /// refuses everything right now (a cooldown, an outage). Or one of a
    /// burst refused with a wait named (`Retry-After`) while the origin
    /// served, the first time on the link: the origin's own answer about
    /// *when*, honoured as it is (`net::pacing` cools the origin down and
    /// opens it again by acknowledgement), not read as a pace. Waited out;
    /// no verdict on the level.
    Cooldown,
}

/// The share of a window the disk writer must have been busy (writing or
/// syncing, the operation still running included) for the window to be the
/// disk's, not the network's ([`LinkSignals::disk_bound`], RC2 issue 11 F3).
///
/// Half: a writer busy half the time already makes a worker wait about one
/// write for each of its own (one writer, first come first served), and a
/// checkpoint's sync, which holds every write behind it, fills the windows
/// it spans by itself. Below half the disk keeps up with what arrives and
/// the window is judged as before.
pub const DISK_BOUND_BUSY: f64 = 0.5;

/// Everything the controller is told about a link at one tick.
#[derive(Debug, Clone, Copy)]
pub struct LinkSignals {
    pub now: Instant,
    /// Cumulative bytes this link has committed to disk.
    pub committed_bytes: u64,
    /// Cumulative errors on this link.
    pub errors: u64,
    /// Of `errors`, those whose request was issued at the current level:
    /// the level's own evidence, as against answers to requests an earlier
    /// level sent (see `Lease::level_epoch`).
    pub hard_at_level: u64,
    /// Cumulative requests this link gave back unanswered while it kept
    /// delivering (the causal rule): pressure, never a failure. Zero under
    /// the legacy rule, where every such request is an error.
    pub unanswered: u64,
    /// Of `unanswered`, those whose request was issued at the current level.
    pub unanswered_at_level: u64,
    /// The origin rate-limited this link since the previous tick, or a
    /// `Retry-After` deadline is still in force: nothing climbs.
    pub throttled: bool,
    /// What the origin refused on this link since the previous tick, if
    /// anything ([`RefusalKind`]). A deadline still running is not a
    /// refusal; the link sends nothing until it passes.
    pub refusal: RefusalKind,
    pub disk: DiskPressure,
    /// The disk, not the network, held this link's bytes over the window
    /// since the previous tick (RC2 issue 11 F3): the disk writer was busy
    /// for at least [`DISK_BOUND_BUSY`] of it. Nothing measured then says
    /// anything about connections, and the level is held: no step either
    /// way, nothing judged or learned. A refusal, a connection failure and a
    /// `Retry-After` are still answered at once, and so is a saturated write
    /// queue ([`DiskPressure::Saturated`]): its shed is the disk's own step
    /// down, and learns nothing.
    pub disk_bound: bool,
    /// Bytes not yet committed across the whole download.
    pub remaining_bytes: u64,
    /// Whether the link may carry work at all.
    pub usable: bool,
    /// Connections actually carrying a request on this link right now, when
    /// the caller knows. `None` means "assume the target is in effect".
    ///
    /// This is what keeps a measurement honest. Lowering the target does not
    /// close a connection mid-response, and raising it does not open one
    /// instantly, so for a while after every change the link is still running
    /// the *previous* level. Measuring during that time judges the old level
    /// under the new level's name — which is how a download on an origin where
    /// 2 connections were twice as fast as 4 could judge "2" on 4 connections'
    /// throughput and conclude nothing had improved.
    pub active_connections: Option<usize>,
    /// What one response cut short on this link is trusted to throw away,
    /// when the caller knows (c15, `LinkState::trusted_cut_bytes`): what each
    /// connection a step up adds costs, since it takes its work by cutting a
    /// live response. `None` means unknown, and a step up needs the whole
    /// [`ControllerConfig::probe_payback`] left.
    pub cut_bytes: Option<u64>,
    /// How many responses the link was serving when the origin refused one
    /// request about connections ([`RefusalKind::Connections`]) since the
    /// previous tick, the most of them: what the origin was still taking
    /// (c16). By the tick the link may be parked for the refusal's
    /// `Retry-After` with its responses drained, and `active_connections`
    /// then reads 0, which is no answer. `None`: not known, and
    /// `active_connections` stands in.
    pub served_at_refusal: Option<usize>,
}

/// Why a level changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeReason {
    Probe,
    NoGain,
    Loss,
    Throttled,
    Errors,
    DiskPressure,
    LittleRemaining,
    /// The download's or the application's connection budget is exhausted.
    Budget,
}

/// What a tick decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Hold,
    Change {
        from: usize,
        to: usize,
        reason: ChangeReason,
    },
}

/// Where a link's controller is in its life. See the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlState {
    /// Finding the level: climbing while each step pays, and, below a level
    /// nothing has vouched for yet, stepping down while that costs nothing.
    #[default]
    Discovery,
    /// Holding a proven level. Dips are ignored; only rare headroom probes
    /// look above it, and nothing below it is tried without evidence.
    Hold,
    /// Returning to the high-water level after pressure has passed.
    Recovery,
    /// Just stepped down on evidence: throttling, errors, disk pressure or a
    /// budget.
    Backoff,
    /// Fewer connections because little remains, not because of the path.
    Tail,
}

/// Why the controller did what it did, in more detail than
/// [`ChangeReason`] (which is what crosses the app API). For the decision log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// Trying more connections while the climb is still paying.
    RampUp,
    /// The level just tried bought at least `min_gain`: kept.
    MarginalGain,
    /// A step up bought nothing: back to the level below, which is the knee.
    KneeFound,
    /// A step up made things worse: back down (below an unproven start, the
    /// search jumps to half and bisects from there).
    Contention,
    /// Below an unproven level: one step fewer, kept if it costs nothing.
    EfficiencyStep,
    /// Between a level that lost and one that held.
    Bisect,
    /// A step down cost throughput: back to the level above, now proven.
    FloorFound,
    /// The level fallen back to, measured again, did worse than the one below
    /// it that had just been turned down: the lower one is kept after all.
    Remeasured,
    /// Settled on a proven level.
    HoldNearBest,
    /// Throughput fell below the proven best without any pressure signal:
    /// noise, or the path, not the level. Held.
    IgnoreDip,
    /// Throughput stayed materially lower for two windows: what counts as
    /// normal moves down; the level stays.
    ReAnchor,
    /// A proven level's hold expired: one step up to look for new room.
    HeadroomProbe,
    /// That step paid: climbing again.
    HeadroomFound,
    /// It did not: back to the proven level, connections kept warm.
    HeadroomNone,
    /// The level carries materially more than the knee it is held under
    /// was found at: the path got faster, so that knee no longer applies and
    /// the climb opens again (MP3 Phase B).
    PathFaster,
    /// A step up left a level with no measured throughput, so nothing could
    /// be compared: back to that level, to measure it first.
    NoReference,
    /// Straight back to the high-water level once pressure has passed.
    Recover,
    Recovered,
    RecoveryFailed,
    Throttled,
    /// The origin refused request pressure, not the level
    /// ([`RefusalKind::Rate`]): held at the connections it was serving,
    /// requests paced from now, one connection per step after a short hold.
    Paced,
    Errors,
    /// Causal rule: a cut driven by requests given back unanswered, with a
    /// corroborating loss of throughput.
    Unanswered,
    /// Causal rule: pressure reached the threshold, but the level carries
    /// what it did (no loss of throughput beyond the noise), so it was
    /// answers to requests above the served width, or to an earlier
    /// level's requests, not a verdict on this level. Held.
    PressureIgnored,
    /// Causal rule: a whole window at the cut level passed with no new
    /// pressure and every connection back at its own full rate, so the
    /// pressure ceiling was lifted before its hold ran out; the high-water
    /// level is tried again at once.
    PressureLifted,
    DiskPressure,
    LittleRemaining,
    Budget,
}

/// How connections above a lowered level leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StandDown {
    /// At once, mid-response: the origin or the disk needs relief now, or the
    /// lower level is about to be measured and must really be running.
    #[default]
    Immediate,
    /// After their current response: the connection goes back to the pool
    /// warm, ready for the level to rise again without a new handshake.
    AfterResponse,
}

/// One entry of the decision log.
#[derive(Debug, Clone, Copy)]
pub struct ControlRecord {
    pub at: Instant,
    /// The state after the decision.
    pub state: ControlState,
    pub from: usize,
    pub to: usize,
    pub why: Why,
    /// The measured mean the decision was based on, bytes/sec.
    pub mean_bps: Option<f64>,
    /// The best throughput a held level has shown.
    pub best_bps: Option<f64>,
    /// The highest level proven good so far.
    pub high_water: usize,
}

/// How many decisions a controller remembers.
pub const DECISION_LOG_LEN: usize = 64;

/// How many inputs the flight recorder keeps per link: every tick and every
/// outside instruction, about 50 KB. At the default telemetry interval that
/// is the last three minutes of a download.
pub const FLIGHT_LEN: usize = 512;

/// One input to the controller, as the flight recorder saw it. Counts, rates,
/// times and levels only: no address, URL or header can be in it.
#[derive(Debug, Clone, Copy)]
pub enum FlightEvent {
    Tick(LinkSignals),
    SetBudget { budget: Option<usize>, at: Instant },
    ClampTo { to: usize, at: Instant },
    SeedCeiling { level: usize, at: Instant },
    SeedPaced { at: Instant },
    SeedLearned { level: usize, at: Instant },
    SeedUnsafe { level: usize, at: Instant },
}

/// One frame of the flight recorder: what came in, what was decided, and the
/// level after it.
#[derive(Debug, Clone, Copy)]
pub struct FlightFrame {
    pub event: FlightEvent,
    pub decision: Decision,
    pub target: usize,
}

/// A controller's recorded flight: enough to build the same controller and
/// feed it the same inputs, so a decision taken in a real download can be
/// replayed, and judged, in a test.
#[derive(Debug, Clone)]
pub struct FlightTrace {
    /// What the controller started at.
    pub initial: usize,
    pub max: usize,
    pub cfg: ControllerConfig,
    /// Oldest first.
    pub frames: Vec<FlightFrame>,
    /// Frames older than the recorder's length were dropped: the trace does
    /// not start at the controller's birth, and [`Self::replay`] cannot
    /// reproduce it from one.
    pub truncated: bool,
}

/// A frame as a row of numbers and names, for a report or a journal.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct FlightRow {
    /// Since the first frame of the trace.
    pub at_ms: u64,
    /// `tick`, `set_budget`, `clamp_to`, `seed_ceiling` or `seed_paced`.
    pub event: &'static str,
    /// The instruction's level (`set_budget`: the budget, `None` lifting it).
    pub level: Option<usize>,
    pub committed_bytes: u64,
    pub errors: u64,
    pub hard_at_level: u64,
    pub unanswered: u64,
    pub unanswered_at_level: u64,
    pub throttled: bool,
    pub refusal: RefusalKind,
    pub disk: DiskPressure,
    pub disk_bound: bool,
    pub remaining_bytes: u64,
    pub usable: bool,
    pub active_connections: Option<usize>,
    /// The decision: a change's ends and reason, or none for a hold.
    pub from: Option<usize>,
    pub to: Option<usize>,
    pub reason: Option<ChangeReason>,
    /// The level after the decision.
    pub target: usize,
}

impl FlightTrace {
    /// Feed the recorded inputs to a fresh controller built the same way:
    /// the decisions it makes, in order. Meaningful only when the trace is
    /// not [truncated](Self::truncated).
    pub fn replay(&self) -> Vec<Decision> {
        let mut c = ConnectionController::new(self.initial, self.max, self.cfg);
        self.frames
            .iter()
            .map(|f| match f.event {
                FlightEvent::Tick(s) => c.tick(s),
                FlightEvent::SetBudget { budget, at } => c.set_budget(budget, at),
                FlightEvent::ClampTo { to, at } => c.clamp_to(to, at),
                FlightEvent::SeedCeiling { level, at } => {
                    c.seed_ceiling(level, at);
                    Decision::Hold
                }
                FlightEvent::SeedPaced { at } => {
                    c.seed_paced(at);
                    Decision::Hold
                }
                FlightEvent::SeedLearned { level, at } => {
                    c.seed_learned(level, at);
                    Decision::Hold
                }
                FlightEvent::SeedUnsafe { level, at } => {
                    c.seed_unsafe(level, at);
                    Decision::Hold
                }
            })
            .collect()
    }

    /// Whether a fresh controller, fed the recorded inputs, makes exactly the
    /// recorded decisions. `false` for a truncated trace.
    pub fn replays_identically(&self) -> bool {
        !self.truncated && self.replay().iter().zip(&self.frames).all(|(d, f)| *d == f.decision)
    }

    /// The frames as rows.
    pub fn rows(&self) -> Vec<FlightRow> {
        let at = |e: &FlightEvent| match e {
            FlightEvent::Tick(s) => s.now,
            FlightEvent::SetBudget { at, .. } | FlightEvent::ClampTo { at, .. } | FlightEvent::SeedCeiling { at, .. } | FlightEvent::SeedPaced { at }
            | FlightEvent::SeedLearned { at, .. } | FlightEvent::SeedUnsafe { at, .. } => *at,
        };
        let first = self.frames.first().map(|f| at(&f.event));
        self.frames
            .iter()
            .map(|f| {
                let (from, to, reason) = match f.decision {
                    Decision::Hold => (None, None, None),
                    Decision::Change { from, to, reason } => (Some(from), Some(to), Some(reason)),
                };
                let (event, level, s) = match f.event {
                    FlightEvent::Tick(s) => ("tick", None, Some(s)),
                    FlightEvent::SetBudget { budget, .. } => ("set_budget", budget, None),
                    FlightEvent::ClampTo { to, .. } => ("clamp_to", Some(to), None),
                    FlightEvent::SeedCeiling { level, .. } => ("seed_ceiling", Some(level), None),
                    FlightEvent::SeedPaced { .. } => ("seed_paced", None, None),
                    FlightEvent::SeedLearned { level, .. } => ("seed_learned", Some(level), None),
                    FlightEvent::SeedUnsafe { level, .. } => ("seed_unsafe", Some(level), None),
                };
                FlightRow {
                    at_ms: first.map_or(0, |t0| at(&f.event).saturating_duration_since(t0).as_millis() as u64),
                    event,
                    level,
                    committed_bytes: s.map_or(0, |s| s.committed_bytes),
                    errors: s.map_or(0, |s| s.errors),
                    hard_at_level: s.map_or(0, |s| s.hard_at_level),
                    unanswered: s.map_or(0, |s| s.unanswered),
                    unanswered_at_level: s.map_or(0, |s| s.unanswered_at_level),
                    throttled: s.is_some_and(|s| s.throttled),
                    refusal: s.map_or(RefusalKind::None, |s| s.refusal),
                    disk: s.map_or(DiskPressure::Normal, |s| s.disk),
                    disk_bound: s.is_some_and(|s| s.disk_bound),
                    remaining_bytes: s.map_or(0, |s| s.remaining_bytes),
                    usable: s.is_none_or(|s| s.usable),
                    active_connections: s.and_then(|s| s.active_connections),
                    from,
                    to,
                    reason,
                    target: f.target,
                }
            })
            .collect()
    }
}

/// In the tail, a connection is still worth keeping while this much remains
/// per connection: a lease this size is a fraction of a second on any link
/// fast enough to matter, and short enough that the last connections finish
/// together instead of one straggler holding the download open.
pub const TAIL_SEGMENT: u64 = 256 * 1024;

/// Below this loss (a fraction of the reference), a step up from an unproven
/// level that hurt is answered by returning to the level it left, not by a
/// jump to half: the signature of contention is a large loss, not the dip of
/// connections still starting.
pub const SEVERE_CONTENTION_LOSS: f64 = 0.3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastMove {
    /// Nothing yet, or a level we returned to after a failed probe.
    Stable,
    /// Trying more connections.
    ProbeUp,
    /// Trying fewer connections.
    ProbeDown,
    /// Forced down by pressure. Not a probe: never judged against the level
    /// before, because that level is what drew the pressure.
    Shed,
}

/// A time-limited bound on probing in one direction.
#[derive(Debug, Clone, Copy)]
struct Bound {
    /// The known-good level. A ceiling blocks anything above it, a floor
    /// anything below it.
    level: usize,
    until: Instant,
    hold: Duration,
}

impl Bound {
    fn active(&self, now: Instant) -> bool {
        now < self.until
    }
}

/// Where the pressure counters stood when the current level, or its
/// current window, started: pressure since then is what the level is judged
/// on. `errors` and `unanswered` are the link's cumulative counts;
/// `hard_here` and `soft_here` are the counts attributed to the current
/// level, and start from nought at every level change.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Marks {
    errors: u64,
    unanswered: u64,
    hard_here: u64,
    soft_here: u64,
}

impl Marks {
    fn of(s: &LinkSignals) -> Self {
        Self { errors: s.errors, unanswered: s.unanswered, hard_here: s.hard_at_level, soft_here: s.unanswered_at_level }
    }
}

/// How many ticks of committed bytes the short-term rate is kept over.
const RECENT_LEN: usize = 32;

/// Adaptive concurrency for one link of one download.
///
/// While discovering, a hill-climber with a bias toward fewer connections: an
/// increase must *earn* `min_gain`, while a decrease below an unproven level
/// only has to *not cost* more than half of it, because every extra
/// connection costs the origin, the machine and the user's other traffic
/// something even when it buys nothing. Once a level is proven it is held:
/// see the module documentation.
#[derive(Debug, Clone)]
pub struct ConnectionController {
    cfg: ControllerConfig,
    max: usize,
    target: usize,
    previous: usize,
    last_move: LastMove,
    level_since: Option<Instant>,
    /// Committed bytes at the end of the settle period of this level.
    measure_from: Option<(Instant, u64)>,
    /// Mean useful throughput of the stable level the current probe left.
    stable_mean: Option<f64>,
    /// How many noise blocks that mean was measured over.
    stable_blocks: usize,
    /// The link's relative block variance, pooled over its windows (an
    /// exponential average); `None` until a window had two blocks.
    noise_var: Option<f64>,
    /// Consecutive settled windows that moved materially in one direction:
    /// the sign is the direction.
    drift: i32,
    /// Committed bytes at each tick since the measurement started, for the
    /// noise estimate. Bounded; cleared with each level.
    samples: Vec<(Instant, u64)>,
    /// The level a down-probe must fall back to if it fails.
    fallback: usize,
    /// Best throughput seen along a run of accepted down-probes. Judging each
    /// step only against the one before would let five "only 4 % worse" steps
    /// quietly cost 20 %.
    down_reference: Option<f64>,
    ceiling: Option<Bound>,
    /// What the path carried at the knee the ceiling stands for, when the
    /// ceiling is a throughput knee (no gain, a loss, or a down-step that
    /// cost nothing): a measurement materially above it means the path got
    /// faster since. `None` for any other ceiling (a refusal, a budget,
    /// errors, the disk): those are answers the path's speed does not undo.
    knee_mean: Option<f64>,
    /// The level `knee_mean` was measured at. Only a level at or above it
    /// can show the path got faster: below it, on an origin that slows with
    /// more connections, fewer are simply faster, and that is not a change.
    knee_level: usize,
    /// The knee was left by a step down that cost nothing ("do not climb
    /// straight back"), not found by a step up: nothing above it was
    /// measured, so a proportional loss below it can show it is no knee.
    knee_by_down: bool,
    /// A cap owned outside this link (the origin coordinator, shared by the
    /// downloads on one origin): never more connections than this while it
    /// is set. It leaves no ceiling behind when lifted.
    budget: Option<usize>,
    /// The most useful throughput per connection any measured level has
    /// shown: a connection's own rate when nothing shared held it back. At a
    /// knee the line holds every connection below it; connections back at
    /// it say the line no longer does.
    free_rate: f64,
    floor: Option<Bound>,
    frozen_until: Option<Instant>,
    /// The level the origin was still serving at its latest refusal.
    refused_at: Option<usize>,
    /// The origin refused request pressure ([`RefusalKind::Rate`]) in this
    /// download, or an earlier one left a pace: the climb goes one connection
    /// at a time, each new request spaced by the origin's pace. A refusal
    /// about connections ends it: that is the stronger answer.
    paced: bool,
    /// The origin refused this link (any refusal, or a deadline it named),
    /// or an earlier download left a refusal or a pace: a step up there is
    /// held to the whole `probe_payback`, whatever its cuts cost (c15).
    refused_here: bool,
    /// The latest [`LinkSignals::cut_bytes`].
    cut_bytes: Option<u64>,
    /// The pressure counters at the start of this level or window.
    marks: Marks,
    /// Committed bytes at each of the last [`RECENT_LEN`] ticks, across
    /// levels: the short-term rate the causal rule corroborates pressure
    /// with ([`Self::recent_rate`]).
    recent: std::collections::VecDeque<(Instant, u64)>,
    /// Causal rule: what the link carried before the pressure episode began
    /// (the last stable mean), to tell a level that lost throughput from one
    /// that only drew late answers. Set by the episode's first cut; cleared
    /// once its ceiling is gone.
    pressure_reference: Option<f64>,
    /// Causal rule: the pressure counters at the episode's latest cut, so
    /// "no new pressure" for the early lift means none since the cut.
    episode_counts: (u64, u64),
    changes: u64,
    initialised: bool,
    fixed: bool,
    /// Best judged mean per level, for [`Self::learned`].
    judged: std::collections::BTreeMap<usize, f64>,
    /// Of those, the levels judged outside the tail, for
    /// [`LearnedLevel::clean`] (77): a level shed to for the last bytes says
    /// nothing about what the origin serves.
    judged_open: std::collections::BTreeMap<usize, f64>,
    /// The latest step up: the level it left and when (77). A cooldown that
    /// answers it within `throttle_hold` while the origin was serving is the
    /// origin's answer to the step ([`Self::unsafe_at`]).
    climb: Option<(usize, Instant)>,
    /// The levels a refusal answered in this download (77): none of them is
    /// learned as clean, whatever its throughput was. A level judged with no
    /// refusal while it ran is clean, above a refused one too: an origin that
    /// takes twelve refused the step to sixteen and then served twelve, cut
    /// back to, for whole windows (`learning_sequence`).
    refused_levels: std::collections::BTreeSet<usize>,
    /// When the latest of those refusals came: a whole window judged at a
    /// level after it, with none in it, is that level served clean again,
    /// as `mark_proven` forgets a refusal level a proven level stands above.
    refused_last: Option<Instant>,
    /// The lowest level asked when the origin, serving, named a wait in
    /// answer to a step up (a capacity cooldown, 77): learned as unsafe, so
    /// the next download is held below it. Never a level learned as good.
    unsafe_at: Option<usize>,
    /// How many such answers came, the highest level they answered, and the
    /// highest level any refusal answered: one transient wait is not learned
    /// (a CDN edge's single 503 would hold an open origin for a week), and a
    /// level asked and later served clean is not unsafe.
    unsafe_answers: u32,
    unsafe_asked: usize,
    refused_max: usize,
    /// The current window began with the level running (as many connections
    /// active as the level): only such a window says the origin served it.
    measure_full: bool,
    /// Still in the initial climb; see [`ControllerConfig::ramp_window`].
    ramping: bool,
    /// A level of this ramp was still short of proportional at its ramp
    /// window and was measured on (c17): the link's new connections take
    /// longer than a ramp window to earn their speed. From then on the ramp
    /// climbs in half steps above `slow_start_until`, not doubling: judged
    /// against a level whose own connections were still slow, a step can
    /// look like a gain at a knee, and a doubling then asks for twice the
    /// knee (75 h2-knee-ss: 24 -> 48 at a knee of 16).
    ramp_slow: bool,
    /// A learned start held as a knee ([`Self::seed_learned`]): no ramp from
    /// it, steps above it a quarter at a time and only with
    /// [`ControllerConfig::learned_probe_left`] to go.
    learned_knee: Option<usize>,
    state: ControlState,
    /// Whether the current level has been vouched for: earned by a step up,
    /// confirmed by a failed step down, or chosen after pressure. A proven
    /// level is never probed downward; only evidence lowers it.
    proven: bool,
    /// Whether the level a step up left was proven, to know where a failed
    /// step returns to.
    probe_from_proven: bool,
    /// The current step up returns to [`Self::high_water`].
    recovering: bool,
    /// The current step down is between a level that lost and one that held.
    bisecting: bool,
    /// The highest level proven good in this download.
    high_water: usize,
    /// The best throughput a held level has shown, fading slowly so a single
    /// lucky window does not become the standard.
    best_stable: Option<f64>,
    /// The last window at a held level was a dip.
    in_dip: bool,
    /// The level a step down just lost with, its mean and noise blocks: the
    /// level fallen back to is compared with it once more on its next full
    /// window, because the reference it lost against may have been a short,
    /// lucky sample.
    rejected: Option<(usize, f64, usize)>,
    /// The last window at this level committed nothing: the link is not
    /// delivering, and the window it starts again in is not measured.
    silent: bool,
    /// The current measurement ran with more connections than the level
    /// (c13). Since c12 a connection asks once for its whole share, so a
    /// level lowered "after the response" keeps the connections it had until
    /// those responses end, often the end of the download: the level fallen
    /// back to is measured with the rejected level's connections. Such a
    /// window says nothing about this level and nothing for a higher one, so
    /// it never takes a step up, lifts a knee, counts as a rise or sets the
    /// per-connection rate. On a 1 MiB/s link a lucky one of them took the
    /// rejected level back (`Remeasured`) and the next step went higher:
    /// 8 → 16 → 24 → 36 → 54 (TEST-FIXES.md, source_refresh j).
    crowded: bool,
    stand_down: StandDown,
    trace: std::collections::VecDeque<ControlRecord>,
    records: u64,
    /// What the controller started at, for [`Self::flight`].
    initial: usize,
    /// The flight recorder: the last [`FLIGHT_LEN`] inputs and decisions.
    flight: std::collections::VecDeque<FlightFrame>,
    flight_dropped: bool,
}

/// What a link's controller found, for remembering as a start hint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedLevel {
    /// The fewest connections that came within `min_gain` of the best
    /// throughput any judged level reached.
    pub connections: usize,
    /// That best useful throughput, bytes per second.
    pub best_bps: f64,
    /// How many levels were judged. One is a weak answer.
    pub levels_judged: usize,
    /// The level the origin was still serving when it last refused more
    /// (429, or 503 with `Retry-After`): its own answer to how many it takes.
    /// `None` if it never refused.
    pub refused_above: Option<usize>,
    /// The levels the origin served unrefused, measured (77). `None` when no
    /// such level was judged.
    pub clean: Option<CleanLevel>,
    /// The lowest level asked when the origin, while serving, named a wait in
    /// answer to a step up (77): a demonstrated unsafe level. Never part of
    /// [`Self::clean`].
    pub unsafe_at: Option<usize>,
}

/// What a download showed an origin serves with no refusal (77): known good,
/// as against [`LearnedLevel::unsafe_at`].
///
/// One clean level judged is a sound answer of its own: the origin served
/// that many responses for a measured window without refusing. It says
/// nothing about more, so it is a floor (n76a B2 r1: 8 connections clean in
/// 6.97 s, which c18 did not record because only one level was judged).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CleanLevel {
    /// The fewest clean connections within `min_gain` of the best clean
    /// throughput.
    pub useful: usize,
    /// The highest clean level judged.
    pub max: usize,
    /// The best clean throughput, bytes per second.
    pub best_bps: f64,
    /// Clean levels judged.
    pub levels: usize,
}

impl ConnectionController {
    /// A controller starting at `initial`, never exceeding `max`.
    pub fn new(initial: usize, max: usize, cfg: ControllerConfig) -> Self {
        let max = max.clamp(1, ConnectionLimits::HARD_MAX);
        let initial = initial.clamp(1, max);
        Self {
            cfg,
            max,
            target: initial,
            previous: initial,
            last_move: LastMove::Stable,
            level_since: None,
            measure_from: None,
            stable_mean: None,
            stable_blocks: 0,
            noise_var: None,
            drift: 0,
            samples: Vec::new(),
            fallback: initial,
            down_reference: None,
            ceiling: None,
            knee_mean: None,
            knee_level: 0,
            knee_by_down: false,
            budget: None,
            free_rate: 0.0,
            floor: None,
            frozen_until: None,
            refused_at: None,
            paced: false,
            refused_here: false,
            cut_bytes: None,
            marks: Marks::default(),
            recent: std::collections::VecDeque::with_capacity(RECENT_LEN),
            pressure_reference: None,
            episode_counts: (0, 0),
            changes: 0,
            initialised: false,
            fixed: false,
            judged: std::collections::BTreeMap::new(),
            judged_open: std::collections::BTreeMap::new(),
            climb: None,
            refused_levels: std::collections::BTreeSet::new(),
            refused_last: None,
            unsafe_at: None,
            unsafe_answers: 0,
            unsafe_asked: 0,
            refused_max: 0,
            measure_full: false,
            ramping: true,
            ramp_slow: false,
            learned_knee: None,
            state: ControlState::Discovery,
            proven: false,
            probe_from_proven: false,
            recovering: false,
            bisecting: false,
            high_water: 0,
            best_stable: None,
            in_dip: false,
            rejected: None,
            silent: false,
            crowded: false,
            stand_down: StandDown::Immediate,
            trace: std::collections::VecDeque::with_capacity(DECISION_LOG_LEN),
            records: 0,
            initial,
            flight: std::collections::VecDeque::new(),
            flight_dropped: false,
        }
    }

    /// The flight recorder's contents: the last [`FLIGHT_LEN`] inputs and
    /// decisions, with what it takes to replay them ([`FlightTrace`]).
    pub fn flight(&self) -> FlightTrace {
        FlightTrace {
            initial: self.initial,
            max: self.max,
            cfg: self.cfg,
            frames: self.flight.iter().copied().collect(),
            truncated: self.flight_dropped,
        }
    }

    /// How this controller answers pressure.
    pub fn pressure_rule(&self) -> PressureRule {
        self.cfg.pressure_rule
    }

    fn record_flight(&mut self, event: FlightEvent, decision: Decision) {
        if self.flight.len() >= FLIGHT_LEN {
            self.flight.pop_front();
            self.flight_dropped = true;
        }
        self.flight.push_back(FlightFrame { event, decision, target: self.target });
    }

    /// Where the controller is in its life.
    pub fn state(&self) -> ControlState {
        self.state
    }

    /// The highest level proven good so far (0 before any is).
    pub fn high_water(&self) -> usize {
        self.high_water
    }

    /// The level a connection refusal held the link to, while it stands:
    /// the origin took this many and refused one more.
    pub fn refused_at(&self) -> Option<usize> {
        self.refused_at
    }

    /// The level a ceiling holds the link under now (pressure, a refusal, a
    /// clamp from outside), while it stands.
    pub fn ceiling(&self, now: Instant) -> Option<usize> {
        self.ceiling.filter(|c| c.active(now)).map(|c| c.level)
    }

    /// The best throughput a held level has shown, bytes/sec.
    pub fn best_stable_bps(&self) -> Option<f64> {
        self.best_stable
    }

    /// The most useful throughput per connection any measured level has
    /// shown, bytes/sec: a connection's own rate when nothing shared held it
    /// back. Zero before any level was measured.
    pub fn free_rate(&self) -> f64 {
        self.free_rate
    }

    /// How connections above the level set by the latest change should leave.
    pub fn stand_down(&self) -> StandDown {
        self.stand_down
    }

    /// How many connections the climb's next step would add (c14): while
    /// the first climb is on, the level doubles at each step that pays
    /// ([`Self::next_probe`]). A request asked now leaves room for them, so
    /// the step's connections start on free bytes. With one request per
    /// connection (c12) every byte was leased from the first requests on,
    /// and each new connection cut a live response in two: what the origin
    /// had already sent past the cut was thrown away (B5 received 1.09-1.13
    /// times the file, IDM 1.06-1.08). Nothing once the climb is over (a
    /// level held, a knee, any pressure), on a paced origin (one connection
    /// a step, each a request its pace admits), while frozen, after a
    /// refusal, or where the step would not pay: `link_bps` is what the link
    /// carries now where measured (0 before), for the time the transfer has
    /// left before a level is judged.
    pub fn climb_room(&self, remaining: u64, link_bps: f64, now: Instant) -> usize {
        if self.fixed || self.paced || !self.ramping || self.state != ControlState::Discovery || self.refused_at.is_some() {
            return 0;
        }
        if self.frozen_until.is_some_and(|t| now < t) {
            return 0;
        }
        let rate = self.stable_mean.unwrap_or(0.0).max(if link_bps.is_finite() { link_bps } else { 0.0 });
        let time_left = (rate > 0.0).then(|| remaining as f64 / rate);
        let mut limit = self.useful_max(remaining);
        if let Some(c) = self.ceiling.filter(|c| c.active(now)) {
            limit = limit.min(c.level);
        }
        if let Some(b) = self.budget {
            limit = limit.min(b);
        }
        let step = self.target.saturating_mul(2).min(limit).saturating_sub(self.target);
        if time_left.is_some_and(|t| t < self.up_payback(step, rate)) {
            return 0;
        }
        step
    }

    /// The least time left, in seconds, a step up adding `step` connections
    /// at `rate` bytes/s needs to pay for itself (c15). Each new connection
    /// takes its work by cutting a live response, which throws away what the
    /// origin had in flight past the cut, and a step that fails can cut as
    /// many again going back. A step that is kept earns at least `min_gain`,
    /// about an eleventh of the time left at 10 %, so the time left must be
    /// at least `2 (1 + g) / g` (22) times what the step's cuts cost, and
    /// never less than `probe_payback_floor`. Where that cost is unknown (no
    /// [`LinkSignals::cut_bytes`]: over HTTP/2, or before a response priced
    /// it) or the origin has refused or paces, the whole `probe_payback`, as
    /// before c15.
    fn up_payback(&self, step: usize, rate: f64) -> f64 {
        let full = self.cfg.probe_payback.as_secs_f64();
        let cut = match self.cut_bytes {
            Some(c) if !self.paced && !self.refused_here && rate.is_finite() && rate > 0.0 => c,
            _ => return full,
        };
        let cost = step as f64 * cut as f64 / rate;
        let worth = 2.0 * (1.0 + self.cfg.min_gain) / self.cfg.min_gain.max(f64::EPSILON);
        (cost * worth).clamp(self.cfg.probe_payback_floor.as_secs_f64().min(full), full)
    }

    /// The most recent decisions, oldest first (at most
    /// [`DECISION_LOG_LEN`]).
    pub fn decisions(&self) -> impl Iterator<Item = &ControlRecord> {
        self.trace.iter()
    }

    /// How many decisions have been logged in all, so a reader can tell which
    /// entries of [`Self::decisions`] are new to it.
    pub fn decisions_logged(&self) -> u64 {
        self.records
    }

    /// The useful level this controller found, once it has judged at least
    /// one level. `None` for a fixed controller: nothing was learned.
    ///
    /// The fewest connections within `min_gain` of the best level: a level is
    /// learned as more useful only by the gain a step up must earn. Within
    /// half of it, a higher level that won by the line's noise became the
    /// next download's start, and that one's probe went higher again
    /// (perf/v2-speed-recovery, c5 GUI on dl.google.com: 16, then 32, then
    /// 48 connections; the bytes thrown away by cut responses rose from 13 %
    /// to 29 % of the file, and the transfer slowed with them).
    pub fn learned(&self) -> Option<LearnedLevel> {
        if self.fixed {
            return None;
        }
        let clean = self.clean();
        // Learned only when the origin answered so at least twice in this
        // download. Served clean at the level a step asked, it is no longer
        // unsafe; under a level served clean later it was read low (what was
        // served at a burst's refusal), and is raised above that level only
        // when a refusal came above it.
        let unsafe_at = self.unsafe_at.filter(|_| self.unsafe_answers >= 2).and_then(|u| match clean {
            Some(c) if c.max >= self.unsafe_asked => None,
            Some(c) if c.max >= u => (self.refused_max > c.max).then_some(c.max + 1),
            _ => Some(u),
        });
        let best = self.judged.values().copied().fold(0.0_f64, f64::max);
        if best <= 0.0 {
            // Nothing judged, but a refusal is an answer of its own.
            let refused = self.refused_at.or(unsafe_at.map(|u| u.saturating_sub(1).max(1)))?;
            return Some(LearnedLevel {
                connections: refused,
                best_bps: 0.0,
                levels_judged: 0,
                refused_above: self.refused_at,
                clean,
                unsafe_at,
            });
        }
        let bar = best * (1.0 - self.cfg.min_gain);
        let connections = self.judged.iter().find(|(_, m)| **m >= bar).map(|(l, _)| *l)?;
        Some(LearnedLevel {
            connections,
            best_bps: best,
            levels_judged: self.judged.len(),
            refused_above: self.refused_at,
            clean,
            unsafe_at,
        })
    }

    /// The levels judged outside the tail that no refusal answered, as
    /// [`LearnedLevel::clean`].
    fn clean(&self) -> Option<CleanLevel> {
        let levels: Vec<(usize, f64)> =
            self.judged_open.iter().filter(|(l, m)| !self.refused_levels.contains(l) && **m > 0.0).map(|(l, m)| (*l, *m)).collect();
        let best = levels.iter().map(|(_, m)| *m).fold(0.0_f64, f64::max);
        let bar = best * (1.0 - self.cfg.min_gain);
        let useful = levels.iter().find(|(_, m)| *m >= bar)?.0;
        Some(CleanLevel { useful, max: levels.last()?.0, best_bps: best, levels: levels.len() })
    }

    /// Whether the controller answered a refusal of capacity, as
    /// [`LearnedLevel::unsafe_at`], for tests and reports.
    pub fn unsafe_at(&self) -> Option<usize> {
        self.unsafe_at
    }

    /// Start under a level an earlier download from this origin was refused
    /// above, and hold there as a refusal in this download would: no step
    /// above it for [`ControllerConfig::throttle_hold`], then one at a time,
    /// each refusal doubling the hold. A remembered refusal costs a whole
    /// `Retry-After` on every link it parks; asking again costs one probe.
    pub fn seed_ceiling(&mut self, level: usize, now: Instant) {
        let level = level.clamp(1, self.max);
        if self.target >= level {
            // Held where the origin last answered, as after a refusal here:
            // chosen on evidence, so never probed further down, and no fast
            // climb once the hold is over.
            self.target = level;
            self.proven = true;
            self.ramping = false;
        }
        self.ceiling = Some(self.bound(None, level, now, self.cfg.throttle_hold));
        self.knee_mean = None;
        self.refused_here = true;
        self.record_flight(FlightEvent::SeedCeiling { level, at: now }, Decision::Hold);
    }

    /// The start is the level an earlier download from this origin found
    /// useful, and that origin refused more (429 or a cooldown) without
    /// leaving a ceiling or a pace. The level is held as a knee, not seeded
    /// into a ramp: doubling it asked hexaqa for 32 and parked the link for a
    /// `Retry-After` (n75a B2: 26.1 s against 7.0 s held at 16). Steps above
    /// it go a quarter at a time, only with
    /// [`ControllerConfig::learned_probe_left`] of the transfer left.
    pub fn seed_learned(&mut self, level: usize, now: Instant) {
        let level = level.clamp(1, self.max);
        if self.target >= level {
            self.ramping = false;
            self.ramp_slow = true;
            self.learned_knee = Some(level);
        }
        self.record_flight(FlightEvent::SeedLearned { level, at: now }, Decision::Hold);
    }

    /// An earlier download from this origin asked `level` connections and the
    /// origin, while serving, answered the step with a wait (77,
    /// [`LearnedLevel::unsafe_at`]): this one is held below it for the whole
    /// download, as its most connections, so no ceiling, budget or re-search
    /// lifts it (a remembered connection ceiling seeded after it replaced its
    /// bound with an 8 s one, and the link climbed back into the waits).
    /// Asking again one connection at a time re-asks the level that drew the
    /// wait, and each answer parks the link for the origin's `Retry-After`.
    pub fn seed_unsafe(&mut self, level: usize, now: Instant) {
        let below = level.saturating_sub(1).clamp(1, self.max);
        self.max = below;
        if self.target >= below {
            self.target = below;
            self.proven = true;
            self.ramping = false;
        }
        self.ceiling = Some(self.bound(None, below, now, self.cfg.max_ceiling_hold));
        self.knee_mean = None;
        self.record_flight(FlightEvent::SeedUnsafe { level, at: now }, Decision::Hold);
    }

    /// A cooldown (the origin named a wait) in this tick's refusals. While
    /// the origin was serving (`served_at_refusal`: responses granted, not
    /// requests still awaiting their heads), and in answer to a step up taken
    /// less than `throttle_hold` before, it says the step asked more than the
    /// origin gives: the level asked, or one above what it served if that is
    /// lower, and above the level the step left, is unsafe (77). n76a B2 r2:
    /// 8 -> 16 -> 32 drew eight cooldowns, and c18 recorded only "refused
    /// before" at 32, so the next download would have started held where the
    /// cooldowns came. A cooldown with nothing served (the door shut, an
    /// outage), at the opening level, or at a level held longer than that is
    /// waited out and teaches nothing. The level the step left, when it
    /// answered one.
    fn note_capacity_cooldown(&mut self, asked: usize, s: LinkSignals) -> Option<usize> {
        let served = s.served_at_refusal.filter(|n| *n >= 1)?;
        let (left, _) = self.climb.filter(|(left, at)| *left < asked && s.now.saturating_duration_since(*at) < self.cfg.throttle_hold)?;
        let level = (served + 1).min(asked).max(left + 1);
        self.unsafe_at = Some(self.unsafe_at.map_or(level, |u| u.min(level)));
        self.unsafe_answers += 1;
        self.unsafe_asked = self.unsafe_asked.max(asked);
        self.refused_levels.insert(asked);
        self.refused_last = Some(s.now);
        Some(left)
    }

    /// An earlier download found this origin paces requests: the climb goes
    /// one connection at a time from the start, each request spaced by the
    /// remembered pace, as after a refusal of request pressure here.
    pub fn seed_paced(&mut self, now: Instant) {
        self.paced = true;
        self.refused_here = true;
        self.record_flight(FlightEvent::SeedPaced { at: now }, Decision::Hold);
    }

    /// Whether the climb goes one connection at a time because the origin
    /// paces requests (a refusal of request pressure here, or remembered).
    pub fn is_paced(&self) -> bool {
        self.paced
    }

    /// A controller that never adapts: `Off` mode.
    pub fn fixed(level: usize) -> Self {
        let mut c = Self::new(level, level, ControllerConfig::default());
        c.fixed = true;
        c.ramping = false;
        c
    }

    pub fn target(&self) -> usize {
        self.target
    }

    /// How many times the level has changed. Used by tests and telemetry to
    /// detect oscillation.
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// Apply the origin coordinator's share of an origin's connections
    /// ([`crate::scheduler::coordinator`]): `None` lifts it. Unlike
    /// [`Self::clamp_to`] it leaves no ceiling behind, because the share
    /// moves with the other downloads (one finishing gives its connections
    /// back at once) and the coordinator, not a hold, decides when the
    /// origin is asked for more. Connections above it finish their response
    /// and go back to the pool.
    pub fn set_budget(&mut self, budget: Option<usize>, now: Instant) -> Decision {
        let d = self.apply_budget(budget, now);
        self.record_flight(FlightEvent::SetBudget { budget, at: now }, d);
        d
    }

    fn apply_budget(&mut self, budget: Option<usize>, now: Instant) -> Decision {
        self.budget = budget.map(|b| b.clamp(1, self.max));
        let Some(b) = self.budget else { return Decision::Hold };
        if self.fixed || self.target <= b {
            return Decision::Hold;
        }
        let from = self.target;
        self.move_to(b, LastMove::Shed, now, 0, self.marks);
        self.stand_down = StandDown::AfterResponse;
        self.recovering = false;
        self.bisecting = false;
        self.rejected = None;
        self.record(now, from, b, Why::Budget, None);
        Decision::Change { from, to: b, reason: ChangeReason::Budget }
    }

    /// The coordinator's share this link is held to, if any.
    pub fn budget(&self) -> Option<usize> {
        self.budget
    }

    /// Apply a budget imposed from outside — the per-download or global limit
    /// handing this link fewer connections than it earned. Never raises.
    ///
    /// The budget is also held as a ceiling for `ceiling_hold`: without it the
    /// next window would probe straight back above the budget, be clamped
    /// again, and do so every window.
    pub fn clamp_to(&mut self, budget: usize, now: Instant) -> Decision {
        let d = self.apply_clamp(budget, now);
        self.record_flight(FlightEvent::ClampTo { to: budget, at: now }, d);
        d
    }

    fn apply_clamp(&mut self, budget: usize, now: Instant) -> Decision {
        let budget = budget.max(1);
        if self.target <= budget {
            return Decision::Hold;
        }
        let from = self.target;
        self.ceiling = Some(self.bound(self.ceiling, budget, now, self.cfg.ceiling_hold));
        self.knee_mean = None;
        self.move_to(budget, LastMove::Shed, now, 0, self.marks);
        self.stand_down = StandDown::AfterResponse;
        self.recovering = false;
        self.bisecting = false;
        self.rejected = None;
        self.record(now, from, budget, Why::Budget, None);
        Decision::Change {
            from,
            to: budget,
            reason: ChangeReason::Budget,
        }
    }

    /// Advance one tick.
    pub fn tick(&mut self, s: LinkSignals) -> Decision {
        let d = self.decide(s);
        self.record_flight(FlightEvent::Tick(s), d);
        d
    }

    fn decide(&mut self, s: LinkSignals) -> Decision {
        if !self.initialised {
            self.initialised = true;
            self.start_level(s.now, Marks::of(&s));
        }
        self.note_recent(s.now, s.committed_bytes);
        self.cut_bytes = s.cut_bytes;
        if self.fixed || !s.usable {
            return Decision::Hold;
        }

        // ── Tail: fewer connections only when there is too little left to
        // give each one a worthwhile lease. Not pressure, and not a verdict on
        // the level: the connections finish what they are fetching.
        let tail_max = self.tail_max(s.remaining_bytes);
        if self.target > tail_max {
            self.state = ControlState::Tail;
            return self.shed(tail_max, ChangeReason::LittleRemaining, Why::LittleRemaining, StandDown::AfterResponse, s);
        }

        // ── Pressure: always wins, only ever downward ──────────────────────
        // A refusal (429, or 503 with `Retry-After`) is the origin's answer to
        // how many connections it takes:
        //   * answering a step up, the level the step left (it was served);
        //   * otherwise, as many as it is still serving, and at least a
        //     quarter fewer;
        //   * at most one cut per settle period: refusals in the moment after
        //     a cut are requests already sent at the old level. A deadline
        //     still running is not an answer at all: the link sends nothing.
        // Measured on an origin that takes four: a quarter at a time per
        // tick went 8 -> 6 -> 5 -> 4 -> 3.
        if s.throttled {
            self.refused_here = true;
            let from = self.target;
            if s.refusal != RefusalKind::None {
                self.refused_max = self.refused_max.max(from);
            }
            match s.refusal {
                RefusalKind::None | RefusalKind::Cooldown => {
                    // A deadline running, or an origin refusing everything
                    // for now: nothing climbs, and the level is not cut (but
                    // for a step the origin answered so, below). A paced
                    // link's hold is the short one.
                    let step_left = if s.refusal == RefusalKind::Cooldown { self.note_capacity_cooldown(from, s) } else { None };
                    let hold = if self.paced { self.cfg.rate_hold } else { self.cfg.throttle_hold };
                    self.frozen_until = Some(s.now + hold);
                    // A cooldown answering a step up while the origin served
                    // (84, K5) is answered as a refusal answering a step is:
                    // back to the level the step left, held there, and that
                    // level kept as the one refused above. An origin that
                    // takes ten, asked sixteen at once while serving eight,
                    // served two and refused six, and whether this was read
                    // as a cooldown or as the answer about connections hung
                    // on which of the eight it served (the first of a burst
                    // counts as a lone request). Read as a cooldown, the
                    // level reopened in full after the wait and met the door
                    // again (a second lockout and an extra 429 burst in
                    // about one download in seven); held but not kept, the
                    // next download asked it again. The hold is a refusal's
                    // (`throttle_hold`), as the other reading's.
                    if let Some(left) = step_left {
                        self.refused_at = Some(left);
                        self.ceiling = Some(self.bound(self.ceiling, left, s.now, self.cfg.throttle_hold));
                        self.knee_mean = None;
                        return self.shed(left, ChangeReason::Throttled, Why::Throttled, StandDown::AfterResponse, s);
                    }
                    return Decision::Hold;
                }
                RefusalKind::Rate => {
                    // Request pressure is answered by a pace, not a level: a
                    // cooldown read as unsafe in this download was the same
                    // limiter's first answer (n75a B2: a cooldown, then rate).
                    self.refused_levels.insert(from);
                    self.refused_last = Some(s.now);
                    self.unsafe_at = None;
                    // Request pressure: the origin went on serving what it
                    // had granted and refused one of several new requests.
                    // Held at what it serves (nothing is cut, and no refusal
                    // level is remembered), and from here one connection per
                    // step, each request spaced by the session's pace.
                    self.paced = true;
                    self.frozen_until = Some(s.now + self.cfg.rate_hold);
                    let to = s.active_connections.map_or(from, |a| a.clamp(1, from));
                    self.ceiling = Some(self.bound(None, to, s.now, self.cfg.rate_hold));
                    self.knee_mean = None;
                    if to < from {
                        return self.shed(to, ChangeReason::Throttled, Why::Paced, StandDown::AfterResponse, s);
                    }
                    self.record(s.now, from, from, Why::Paced, None);
                    return Decision::Hold;
                }
                RefusalKind::Connections => {}
            }
            // A lone request refused while others were served: the origin's
            // answer to how many connections it takes, and stronger than a
            // pace.
            self.refused_levels.insert(from);
            self.refused_last = Some(s.now);
            self.paced = false;
            self.frozen_until = Some(s.now + self.cfg.throttle_hold);
            // What it was serving is counted at the refusal, not at this
            // tick: a link parked for the refusal's wait has drained by now,
            // and reading its 0 as the answer cut 8 to 1 and held 1 to the
            // end (c16: an origin taking ten, its door shut 2 s after each
            // refusal, 18.1 s for a 4.5 s file; the shape of 69's refusal
            // race and of B2's one connection after its cooldowns).
            let to = if self.last_move == LastMove::ProbeUp && self.previous < from {
                self.previous
            } else {
                let quarter = from - (from / 4).max(1);
                s.served_at_refusal.or(s.active_connections).map_or(quarter, |served| quarter.min(served))
            }
            .max(1);
            self.refused_at = Some(to);
            self.ceiling = Some(self.bound(self.ceiling, to, s.now, self.cfg.throttle_hold));
            self.knee_mean = None;
            let settled = self
                .level_since
                .map(|t| s.now.saturating_duration_since(t) >= self.cfg.settle)
                .unwrap_or(true);
            // The connections above the new level finish the response they
            // are reading. The refusal answered a *new* request; the responses
            // already flowing were granted, and the origin counts requests,
            // not bytes: cutting them sends nothing less to it, throws away
            // what was on the wire, and leaves their bytes to be asked for
            // again only once the `Retry-After` has passed (RC1 cut them at
            // once; on V2's S2 edge that left nothing in flight for the whole
            // 10 s back-off).
            if from > 1 && (settled || self.last_move != LastMove::Shed) {
                return self.shed(to, ChangeReason::Throttled, Why::Throttled, StandDown::AfterResponse, s);
            }
            return Decision::Hold;
        }

        match self.cfg.pressure_rule {
            PressureRule::Legacy => {
                if s.errors.saturating_sub(self.marks.errors) >= self.cfg.error_threshold {
                    let from = self.target;
                    if from > 1 {
                        let to = from - (from / 4).max(1);
                        self.ceiling = Some(self.bound(self.ceiling, to, s.now, self.cfg.ceiling_hold));
                        self.knee_mean = None;
                        return self.shed(to, ChangeReason::Errors, Why::Errors, StandDown::Immediate, s);
                    }
                    // Already at one: the errors are priced in; do not re-judge them.
                    self.marks.errors = s.errors;
                    return Decision::Hold;
                }
            }
            PressureRule::Causal => {
                if let Some(d) = self.causal_pressure(s) {
                    return d;
                }
            }
        }

        // ── The disk held the bytes (RC2 issue 11 F3) ──────────────────────
        // A window in which the disk writer was busy most of the time (a
        // checkpoint's sync on a slow disk, writes queued behind it) says
        // how fast the disk is, not what the link carries at this level:
        // judged, it read as a level that gained nothing, a knee, a clean or
        // a best level the next download would start from. The level is
        // held, and the measurement it was part of is dropped, to start
        // again at the next window the network had to itself. The level's
        // own start and its pressure marks stay: refusals, failures and
        // `Retry-After`, above, are answered as they always are, and so is a
        // saturated write queue, first: its shed is the disk's own answer,
        // the only step down a slow disk has (it judges nothing and saves
        // nothing: no measured level, no knee, no clean, unsafe or refused
        // level). Taken after the hold, it could never happen, since a
        // saturated queue all but always comes with a busy writer: on the
        // 5,400 rpm disk every DiskPressure shed (32 to 29) fell on a window
        // with the writer 97-100 % busy (ab-d1, cdn1g).
        if s.disk == DiskPressure::Saturated {
            let observed = self
                .level_since
                .map(|t| s.now.saturating_duration_since(t) >= self.cfg.observation_window)
                .unwrap_or(false);
            if observed && self.target > 1 {
                let to = self.target - 1;
                // Held, so the disk is not asked the same question every window.
                self.ceiling = Some(self.bound(self.ceiling, to, s.now, self.cfg.ceiling_hold));
                self.knee_mean = None;
                return self.shed(to, ChangeReason::DiskPressure, Why::DiskPressure, StandDown::Immediate, s);
            }
            if !s.disk_bound {
                return Decision::Hold;
            }
        }
        if s.disk_bound {
            self.measure_from = None;
            self.samples.clear();
            self.crowded = false;
            return Decision::Hold;
        }

        // ── Measurement ────────────────────────────────────────────────────
        let Some(level_since) = self.level_since else {
            return Decision::Hold;
        };
        let at_level = s.now.saturating_duration_since(level_since);
        let settle = if self.ramping { self.cfg.ramp_settle } else { self.cfg.settle };
        // The measurement starts once the level is really running: settle has
        // passed *and* the link has the number of connections it was told to
        // have. A level that cannot get there — too few permits, too little
        // work, connections still finishing a response after a soft stand-down
        // — is measured anyway after a full extra window, so the controller
        // can never be frozen by it.
        let in_effect = s.active_connections.is_none_or(|a| a == self.target)
            || at_level >= self.cfg.settle + self.cfg.observation_window;
        if self.measure_from.is_none() && at_level >= settle && in_effect {
            self.measure_from = Some((s.now, s.committed_bytes));
            self.measure_full = s.active_connections.is_none_or(|a| a >= self.target);
        }
        if self.measure_from.is_some() && self.samples.len() < 256 {
            self.samples.push((s.now, s.committed_bytes));
        }
        if self.measure_from.is_some() && s.active_connections.is_some_and(|a| a > self.target) {
            self.crowded = true;
        }
        // Judge after a full measured span, whenever it started, so a level
        // that took longer to come into effect is not judged on a shorter,
        // noisier sample than one that did not. While ramping, a shorter span
        // is enough when it carried enough bytes to mean something.
        let span = self.cfg.observation_window.saturating_sub(self.cfg.settle);
        let ramp_span = self.cfg.ramp_window.saturating_sub(self.cfg.ramp_settle);
        match self.measure_from {
            Some((t0, _)) if s.now.saturating_duration_since(t0) >= span => {}
            Some((t0, b0))
                if self.ramping
                    && s.now.saturating_duration_since(t0) >= ramp_span
                    && s.committed_bytes.saturating_sub(b0) >= self.cfg.ramp_min_bytes => {}
            _ => return Decision::Hold,
        }
        // Nothing committed over a whole window is not a measurement of this
        // level: the link is not delivering at all — connections hanging in
        // connect on a network that cannot reach the origin, or an origin
        // that stopped — and how many connections would help is unknown.
        // Accepting it as the level's throughput made it the reference every
        // later step was judged against, and against 0 any step "gains"
        // (`0 >= 0 × 1.1`): such a link doubled every ramp window. Held and
        // measured again instead, and so is the window in which it starts
        // delivering again: part silence, part transfer, it is neither the
        // level's throughput nor its noise. A probe that leaves a level which
        // did deliver is still judged: there, nothing is the loss it looks like.
        if matches!(self.last_move, LastMove::Stable | LastMove::Shed) {
            let delivered = self.measure_from.is_some_and(|(_, b0)| s.committed_bytes > b0);
            if !delivered || self.silent {
                self.silent = !delivered;
                self.start_level(s.now, Marks::of(&s));
                return Decision::Hold;
            }
        }
        let Some((mean, blocks)) = self.mean_bps(s) else {
            return Decision::Hold;
        };
        // A pressure episode ends with its ceiling: what follows is judged
        // against what the link carries now, not against what it carried
        // before the pressure.
        if self.pressure_reference.is_some() && !self.ceiling.is_some_and(|c| c.active(s.now)) {
            self.pressure_reference = None;
        }
        // A measurement may run to twice the normal span when its answer is
        // lost in noise, before the cautious choice is taken.
        let measured = self.measure_from.map(|(t0, _)| s.now.saturating_duration_since(t0)).unwrap_or_default();
        let can_extend = measured < span * 2;
        let best = self.judged.entry(self.target).or_insert(0.0);
        *best = best.max(mean);
        if self.state != ControlState::Tail && self.measure_full {
            let open = self.judged_open.entry(self.target).or_insert(0.0);
            *open = open.max(mean);
            // Judged on a window that began after the latest refusal: the
            // origin served this level clean since. (An origin that takes
            // twelve refused a request at twelve as a burst reopened, then
            // served twelve for whole windows; kept unclean, the next
            // download started at 8 and climbed into the refusals again,
            // `learning_sequence` ls4.)
            if self.measure_from.is_some_and(|(t0, _)| self.refused_last.is_none_or(|r| t0 > r)) {
                self.refused_levels.remove(&self.target);
            }
        }
        let per_connection = mean / self.target.max(1) as f64;

        // ── The path got faster than the knee it is held under ─────────────
        // A knee is a fact about the path when it was found. The level now
        // carrying materially more than the knee ever did (beyond the noise)
        // says the path has more room than then: other traffic stopped, a
        // server sped up, capacity rose. Held under the old knee, the link
        // would only find out when the hold expired (30 s and doubling), long
        // after (measured: a line going from 10 to 36 MB/s held at 18 for the
        // rest of the download). The knee is dropped and the climb reopens
        // from here. Refusals, budgets, errors and the disk are not knees
        // (`knee_mean` is `None` under them) and are never lifted this way.
        //
        // A level held tight at its knee can show only one connection's worth
        // more when the line widens (four connections at 3 MB/s on a 10 MB/s
        // line: 12 MB/s, +20 %). So the rise also counts when every connection
        // is back at its own full rate, which a line that still binds never
        // gives them, and the gain still stands out from the noise.
        if let Some(knee) = self.knee_mean.filter(|k| *k > 0.0) {
            let held = self.ceiling.is_some_and(|c| c.active(s.now));
            let gain = mean / knee - 1.0;
            let unbound = self.free_rate > 0.0 && per_connection >= 0.95 * self.free_rate;
            // Every connection back at its full rate is itself the evidence
            // (a line that still binds holds each one below it), so that
            // branch needs only a real gain over the knee, not to stand out
            // from noise the capacity change itself just raised.
            let faster = !self.crowded
                && self.target >= self.knee_level
                && ((gain > self.cfg.material_change && gain > self.noise(blocks, self.stable_blocks))
                    || (unbound && gain > self.cfg.min_gain / 2.0));
            if !held {
                self.knee_mean = None;
            } else if faster {
                let from = self.target;
                self.ceiling = None;
                self.floor = None;
                self.knee_mean = None;
                self.down_reference = None;
                self.recovering = false;
                self.bisecting = false;
                self.rejected = None;
                self.drift = 0;
                self.accept(mean, blocks);
                self.mark_proven();
                self.state = ControlState::Discovery;
                self.record(s.now, from, from, Why::PathFaster, Some(mean));
                self.free_rate = self.free_rate.max(per_connection);
                return self.next_probe(s);
            }
        }
        if !self.crowded {
            self.free_rate = self.free_rate.max(per_connection);
        }

        // ── Judge the level that was just observed ─────────────────────────
        match self.last_move {
            LastMove::ProbeUp => {
                // Against a reference of nothing, a ratio is not infinite but
                // undefined: the step is neither a gain nor a loss. It used to
                // count as an infinite gain, and a link delivering nothing
                // "earned" every step. Back to the level it left, measured
                // before anything else is tried.
                let Some(before) = self.stable_mean.filter(|b| *b > 0.0) else {
                    self.recovering = false;
                    let left = self.previous;
                    return self.revert(left, false, ChangeReason::NoGain, Why::NoReference, StandDown::AfterResponse, Some(mean), s);
                };
                let noise = self.noise(blocks, self.stable_blocks);
                let gain = mean / before - 1.0;
                // A step that added no connection (more were still running
                // than it asked for) cannot have bought anything.
                let earned = !self.crowded && mean >= before * (1.0 + self.cfg.min_gain) && gain > noise;
                let hurt = mean < before * (1.0 - self.cfg.min_gain) && -gain > noise;

                if self.recovering {
                    // Back to a level this link already proved. It does not
                    // have to earn its place again, only not to cost.
                    let lossy = mean < before * (1.0 - self.cfg.min_gain);
                    if lossy && !hurt && can_extend {
                        return Decision::Hold;
                    }
                    self.recovering = false;
                    if !hurt {
                        self.accept(mean, blocks);
                        self.mark_proven();
                        self.state = ControlState::Hold;
                        self.record(s.now, self.previous, self.target, Why::Recovered, Some(mean));
                        return self.next_probe(s);
                    }
                    let good = self.previous;
                    self.ceiling = Some(self.bound(self.ceiling, good, s.now, self.cfg.ceiling_hold));
                    self.knee_mean = Some(before);
                    self.knee_level = good;
                    self.knee_by_down = false;
                    return self.revert(good, true, ChangeReason::Loss, Why::RecoveryFailed, StandDown::Immediate, Some(mean), s);
                }

                if !earned && !hurt && !self.crowded && noise >= self.cfg.min_gain / 2.0 && can_extend {
                    // Neither a gain nor a loss stands out from the noise yet.
                    return Decision::Hold;
                }
                if !earned && !hurt && self.ramping && can_extend && self.still_rising(s.now) {
                    // The step's new connections are still earning their
                    // speed (c17): measured on before it is judged.
                    return Decision::Hold;
                }
                if earned {
                    // Earned. This is the new stable level; keep climbing.
                    // Still close to proportional: keep ramping. A real but
                    // smaller gain says the knee is near.
                    let ideal = self.target as f64 / self.previous.max(1) as f64 - 1.0;
                    let near_knee = mean < before * (1.0 + self.cfg.ramp_linearity * ideal);
                    if near_knee && self.ramping && (measured < span || (can_extend && self.still_rising(s.now))) {
                        // Near the knee on a short ramp window, too short to
                        // estimate the path's noise (on a jittery line a
                        // saturated level can look 10 % better than the one
                        // before by chance), or still speeding up: measured
                        // on to the full window, up to twice it while it
                        // rises, before it is kept. Still ramping (c17): a
                        // step whose new connections were in their slow start
                        // at the ramp window and proportional at the full one
                        // used to end the ramp here anyway, and climbed on in
                        // half steps (16, 24, 36: 12.4 s against 9.2 s on the
                        // 75 slow-start fixture; n74b B2 held 16, IDM 25-31).
                        self.ramp_slow = true;
                        return Decision::Hold;
                    }
                    if near_knee {
                        self.ramping = false;
                    }
                    let found = self.state == ControlState::Hold;
                    self.accept(mean, blocks);
                    self.down_reference = None;
                    self.mark_proven();
                    self.state = ControlState::Discovery;
                    let why = if found { Why::HeadroomFound } else { Why::MarginalGain };
                    self.record(s.now, self.previous, self.target, why, Some(mean));
                    if near_knee && !found {
                        // The step earned its place but not in proportion:
                        // each connection now carries less, so the line (not
                        // the connection count) binds, and this level is the
                        // knee (perf/v2-speed-recovery). Climbing on by half
                        // again bought nothing on either CDN traced and cost
                        // dearly: dl.google.com at 24 fell to 7.5 MB/s, and
                        // files.hexaqa.com at 24 answered 429 with a 10 s
                        // Retry-After (18.5 s against 8.7 s). Held as a knee:
                        // a headroom probe once the hold expires, and lifted
                        // at once if the path itself gets faster.
                        self.ceiling = Some(self.bound(self.ceiling, self.target, s.now, self.cfg.ceiling_hold));
                        self.knee_mean = Some(mean);
                        self.knee_level = self.target;
                        self.knee_by_down = false;
                        self.state = ControlState::Hold;
                        self.record(s.now, self.target, self.target, Why::HoldNearBest, Some(mean));
                        self.start_level(s.now, Marks::of(&s));
                        return Decision::Hold;
                    }
                    return self.next_probe(s);
                }
                self.ramping = false;
                let good = self.previous;
                let from_hold = self.state == ControlState::Hold;
                self.ceiling = Some(self.bound(self.ceiling, good, s.now, self.cfg.ceiling_hold));
                self.knee_mean = Some(before.max(mean));
                self.knee_level = good;
                self.knee_by_down = false;
                // Only a severe loss is taken for contention (perf/v2-speed-
                // recovery). On a path already at its line rate, 8 -> 16 is
                // judged while the new connections are still in their
                // handshakes and slow start, and measured 7-20 % "worse":
                // halving to 4 then ran Cloudflare (files.hexaqa.com, ~11
                // MB/s line) on four connections for 3.5 s in two of three
                // GUI runs. A milder loss returns to the level it left, where
                // a later step down still finds real contention.
                if hurt && !self.probe_from_proven && gain <= -SEVERE_CONTENTION_LOSS {
                    // Adding connections made things *worse*, from a level
                    // nothing had vouched for (the size-based start, or a hint
                    // from an earlier download). On an origin with
                    // per-connection limits that never happens; it is the
                    // signature of contention, and it says the optimum is at
                    // or below that level. Stepping back one level at a time
                    // costs a full window per step, which the first benchmark
                    // showed can take longer than the download, so the search
                    // jumps to half and, if that is worse too, bisects back
                    // toward the level it left (see `ProbeDown`). A proven
                    // level is never left this way: from there a hurting step
                    // up simply returns.
                    let to = (good / 2).max(1);
                    if to < good {
                        let from = self.target;
                        self.stand_down = StandDown::Immediate;
                        self.move_to(to, LastMove::ProbeDown, s.now, s.committed_bytes, Marks::of(&s));
                        self.proven = false;
                        self.down_reference = None;
                        self.state = ControlState::Discovery;
                        self.record(s.now, from, to, Why::Contention, Some(mean));
                        return Decision::Change {
                            from,
                            to,
                            reason: ChangeReason::Loss,
                        };
                    }
                }
                // A step that bought something, beyond the noise, though not
                // enough to keep: the level it left is at or below the knee,
                // so fewer connections there could only lose. That level is
                // proven, and no efficiency step goes below it (MP3 Phase B:
                // at 150 ms, 8 → 16 bought +7 %, and the step down to 6 that
                // followed cost a quarter of the line for 3 s).
                let proven = self.probe_from_proven || (gain > 0.0 && gain > noise);
                if !from_hold {
                    self.state = ControlState::Discovery;
                }
                if hurt {
                    return self.revert(good, proven, ChangeReason::Loss, Why::Contention, StandDown::Immediate, Some(mean), s);
                }
                // Bought nothing: back to the level below, and let the extra
                // connections finish their responses and wait in the pool.
                // The level turned down is kept, with its measurement: the
                // reference it lost against may have been a short, lucky
                // sample, and the level fallen back to is measured again.
                self.rejected = Some((self.target, mean, blocks));
                let why = if from_hold { Why::HeadroomNone } else { Why::KneeFound };
                self.revert(good, proven, ChangeReason::NoGain, why, StandDown::AfterResponse, Some(mean), s)
            }
            LastMove::ProbeDown => {
                let reference = self
                    .down_reference
                    .unwrap_or(0.0)
                    .max(self.stable_mean.unwrap_or(0.0));
                let noise = self.noise(blocks, self.stable_blocks);
                let loss = if reference > 0.0 { 1.0 - mean / reference } else { 0.0 };
                // Kept only when the loss is small *and* certainly under the
                // bar: a real loss hidden by noise must not cost the transfer
                // until the next probe.
                let kept = mean >= reference * (1.0 - self.cfg.min_gain / 2.0) && loss + noise <= self.cfg.min_gain;
                if !kept && noise >= self.cfg.min_gain / 2.0 && can_extend {
                    return Decision::Hold;
                }
                if kept {
                    // Fewer connections, same work: keep the saving, and do
                    // not climb straight back to the level just left.
                    self.down_reference = Some(reference.max(mean));
                    self.ceiling = Some(self.bound(None, self.target, s.now, self.cfg.ceiling_hold));
                    // The level kept, and what it carries itself: the
                    // reference above it may be lower only because that
                    // level was too many (contention).
                    self.knee_mean = Some(mean);
                    self.knee_level = self.target;
                    self.knee_by_down = true;
                    self.accept(mean, blocks);
                    if self.bisecting {
                        // Between a level that lost below and one that held
                        // above: this is the answer.
                        self.bisecting = false;
                        self.floor = Some(self.bound(self.floor, self.target, s.now, self.cfg.ceiling_hold));
                        self.mark_proven();
                        self.state = ControlState::Hold;
                        self.record(s.now, self.target, self.target, Why::HoldNearBest, Some(mean));
                    }
                    return self.next_probe(s);
                }
                let good = self.fallback;
                let failed = self.target;
                self.down_reference = None;
                // Every connection the step removed was pulling its full share:
                // the loss is at least proportional to them, within the noise.
                // Then the level above is on the line, nothing below it does
                // better, and it is the answer; bisecting would only measure
                // that again, below the knee (measured: 3.5 s at 7 after
                // 8 -> 6 had lost 27 %, on a knee at 8). A smaller loss means
                // the level above was itself held back (contention), and a
                // better level may lie between: that gap is searched.
                let proportional = (good - failed) as f64 / good as f64;
                let on_the_line = loss + noise >= proportional;
                if !self.bisecting && good > failed + 1 && !on_the_line {
                    // The step skipped levels (a jump to half, or a quarter of
                    // a large level): the best may lie in the gap between the
                    // level that lost and the one that held.
                    let mid = (failed + good).div_ceil(2);
                    if mid > failed && mid < good {
                        self.bisecting = true;
                        let from = self.target;
                        self.stand_down = StandDown::Immediate;
                        self.move_to(mid, LastMove::ProbeDown, s.now, s.committed_bytes, Marks::of(&s));
                        self.fallback = good;
                        self.proven = false;
                        self.record(s.now, from, mid, Why::Bisect, Some(mean));
                        return Decision::Change {
                            from,
                            to: mid,
                            reason: ChangeReason::Probe,
                        };
                    }
                }
                self.bisecting = false;
                self.rejected = Some((failed, mean, blocks));
                self.floor = Some(self.bound(self.floor, good, s.now, self.cfg.ceiling_hold));
                // A loss in proportion to the connections removed: each was
                // carrying its own full rate, so at `good` the connections
                // bind, not the line. A throughput knee held at or below that
                // level is no knee (MP3 Phase B: a line widening during the
                // walk down left a "knee" at 6 recorded after the rise, and
                // 6 → 5 lost exactly a connection's share; the link sat at 18
                // of 36 MB/s to the end). Dropped, so the next window may
                // climb; a real knee is found again by its first step up.
                // Only a knee left by a step down: one found by a step up
                // measured the level above it, and that stands.
                if on_the_line && self.knee_by_down && self.knee_mean.is_some() && self.ceiling.is_some_and(|c| c.active(s.now) && c.level <= good) {
                    self.ceiling = None;
                    self.knee_mean = None;
                }
                self.revert(good, true, ChangeReason::Loss, Why::FloorFound, StandDown::Immediate, Some(mean), s)
            }
            LastMove::Stable | LastMove::Shed => {
                // Causal rule: a pressure ceiling is lifted early once a
                // whole window at the cut level passed with no new pressure
                // and every connection back at its own full rate. The
                // pressure has passed, and the hold has nothing left to
                // protect: the high-water level comes back now, not when the
                // hold (30 s, doubling) runs out. A line that still binds
                // holds each connection below its full rate, and the hold
                // stands.
                if self.cfg.pressure_rule == PressureRule::Causal && self.pressure_reference.is_some() {
                    let held = self.ceiling.is_some_and(|c| c.active(s.now));
                    let quiet = (s.errors, s.unanswered) == self.episode_counts;
                    let unbound = self.free_rate > 0.0 && per_connection >= 0.95 * self.free_rate;
                    if held && quiet && unbound && !self.crowded {
                        self.ceiling = None;
                        self.pressure_reference = None;
                        self.record(s.now, self.target, self.target, Why::PressureLifted, Some(mean));
                    }
                }
                // The level just fallen back to, measured on a full window:
                // if it did clearly worse than the level below it that lost
                // against an earlier sample of it, that sample was the luck,
                // and the lower level is the better one.
                if let Some((lower, lower_mean, lower_blocks)) = self.rejected.take() {
                    let noise = self.noise(blocks, lower_blocks);
                    let better = lower_mean / mean.max(1.0) - 1.0;
                    if lower < self.target && lower_mean >= mean * (1.0 + self.cfg.min_gain / 2.0) && better > noise {
                        let from = self.target;
                        self.ceiling = Some(self.bound(self.ceiling, lower, s.now, self.cfg.ceiling_hold));
                        self.floor = Some(self.bound(self.floor, lower, s.now, self.cfg.ceiling_hold));
                        self.stand_down = StandDown::Immediate;
                        self.move_to(lower, LastMove::Stable, s.now, s.committed_bytes, Marks::of(&s));
                        self.stable_mean = Some(lower_mean);
                        self.stable_blocks = lower_blocks;
                        self.mark_proven();
                        self.record(s.now, from, lower, Why::Remeasured, Some(mean));
                        return Decision::Change {
                            from,
                            to: lower,
                            reason: ChangeReason::Loss,
                        };
                    }
                    // A step up turned down against a reference that, on a
                    // full window, is not there: the level above beat this
                    // one by the minimum gain after all (MP3 Phase B: the
                    // ramp's short window at 8 caught a start-up burst, 38
                    // MB/s where 8 carry 32, and 16 at 40 was turned down;
                    // the link sat at 80 % of the path for a 30 s hold).
                    // Not from a crowded window: there the level above was
                    // compared with its own connections again, and only the
                    // noise between the two samples could decide (c13).
                    if lower > self.target && !self.crowded && lower_mean >= mean * (1.0 + self.cfg.min_gain) && better > noise {
                        let from = self.target;
                        self.ceiling = None;
                        self.knee_mean = None;
                        self.stand_down = StandDown::AfterResponse;
                        self.move_to(lower, LastMove::Stable, s.now, s.committed_bytes, Marks::of(&s));
                        self.stable_mean = Some(lower_mean);
                        self.stable_blocks = lower_blocks;
                        self.mark_proven();
                        self.record(s.now, from, lower, Why::Remeasured, Some(mean));
                        return Decision::Change {
                            from,
                            to: lower,
                            reason: ChangeReason::Probe,
                        };
                    }
                }
                // A settled link whose throughput moved materially, beyond
                // the noise, two windows in a row the same way (one window can
                // be noise).
                let mut reanchor = false;
                if let Some(before) = self.stable_mean.filter(|b| *b > 0.0) {
                    let change = mean / before - 1.0;
                    // A crowded window's rise is the extra connections', not
                    // the path's.
                    let rise_counts = change < 0.0 || !self.crowded;
                    let dir = if rise_counts && change.abs() > self.cfg.material_change && change.abs() > self.noise(blocks, self.stable_blocks) {
                        change.signum() as i32
                    } else {
                        0
                    };
                    self.drift = if dir != 0 && dir == self.drift.signum() { self.drift + dir } else { dir };
                    if self.drift.abs() >= 2 {
                        if self.drift > 0 || !self.proven {
                            // More than this level ever carried (or a level
                            // still being searched for): the old bounds say
                            // nothing any more, so the search opens again.
                            self.ceiling = None;
                            self.floor = None;
                        } else {
                            // Less, twice, with no pressure signal: the path
                            // changed under the download (other traffic, the
                            // provider). Fewer connections would not bring it
                            // back; the proven level stays, and only what
                            // counts as normal moves.
                            reanchor = true;
                        }
                        self.drift = 0;
                    } else if self.drift != 0 {
                        if self.drift < 0 && self.proven && !self.in_dip {
                            self.in_dip = true;
                            self.record(s.now, self.target, self.target, Why::IgnoreDip, Some(mean));
                        }
                        // Keep the old mean as the reference for the second
                        // window rather than the moved one.
                        self.start_level(s.now, Marks::of(&s));
                        return Decision::Hold;
                    }
                }
                self.accept(mean, blocks);
                if self.proven {
                    // What a held level has shown, fading 1 % a window so one
                    // lucky window does not become the standard for ever.
                    let best = match self.best_stable {
                        Some(b) if !reanchor => (b * 0.99).max(mean),
                        _ => mean,
                    };
                    self.best_stable = Some(best);
                    let dip = mean < best * (1.0 - self.cfg.min_gain);
                    if reanchor {
                        self.record(s.now, self.target, self.target, Why::ReAnchor, Some(mean));
                    } else if dip && !self.in_dip {
                        // Noise, or the path: a proven level is not the cause
                        // of a dip nothing else explains, and removing
                        // connections would not undo it.
                        self.record(s.now, self.target, self.target, Why::IgnoreDip, Some(mean));
                    }
                    self.in_dip = dip;
                }
                self.next_probe(s)
            }
        }
    }

    /// Most connections worth *adding*: each must be able to get a lease of
    /// at least `min_segment`.
    fn useful_max(&self, remaining: u64) -> usize {
        let by_bytes = (remaining / self.cfg.min_segment.max(1)).max(1);
        self.max.min(usize::try_from(by_bytes).unwrap_or(usize::MAX))
    }

    /// Most connections worth *keeping* as the download ends: fewer bytes
    /// each than a new one would be opened for ([`TAIL_SEGMENT`]), so the
    /// tail is shared out rather than left to a last slow connection.
    fn tail_max(&self, remaining: u64) -> usize {
        let by_bytes = (remaining / TAIL_SEGMENT).max(1);
        self.max.min(usize::try_from(by_bytes).unwrap_or(usize::MAX)).max(self.useful_max(remaining))
    }

    /// Choose what follows a freshly measured level.
    fn next_probe(&mut self, s: LinkSignals) -> Decision {
        let from = self.target;

        // Up, if nothing forbids it.
        let frozen = self.frozen_until.is_some_and(|t| s.now < t);
        // Above a level the origin refused more than, a step up asks it again,
        // and a refusal parks the whole link for its `Retry-After`: about two
        // seconds of the transfer. Asked only while the transfer has at least
        // a hold's worth of time left to use the answer (MP3 Phase B: asked
        // with three seconds to go, a lasting limit of six cost 0.95 → 0.87).
        let reasks = self.refused_at.is_some_and(|r| from >= r);
        let time_left = self.stable_mean.filter(|m| *m > 0.0).map(|m| s.remaining_bytes as f64 / m);
        let worth_asking = !reasks || time_left.is_none_or(|t| t >= self.cfg.throttle_hold.as_secs_f64());
        // A probe either way must have time to pay for the cuts it makes: a
        // step down the whole `probe_payback` (it buys no time), a step up
        // time in proportion to what its cuts cost where that is known
        // ([`Self::up_payback`]).
        let pays = time_left.is_none_or(|t| t >= self.cfg.probe_payback.as_secs_f64());
        if !frozen && worth_asking && s.disk == DiskPressure::Normal {
            let mut limit = self.useful_max(s.remaining_bytes);
            if let Some(c) = self.ceiling.filter(|c| c.active(s.now)) {
                limit = limit.min(c.level);
            }
            if let Some(b) = self.budget {
                limit = limit.min(b);
            }
            // A proven level lost to pressure comes back in one step, not by
            // climbing the ladder again.
            if self.proven && self.high_water > from && !self.paced {
                let to = self.high_water.min(limit);
                if to > from {
                    self.recovering = true;
                    self.state = ControlState::Recovery;
                    return self.probe(to, LastMove::ProbeUp, Why::Recover, s);
                }
            }
            let step = if self.paced {
                // Each step is one request the origin's pace must admit.
                1
            } else if self.learned_knee.is_some_and(|k| from >= k) {
                // Above a held learned level: a quarter at a time, and only
                // with time left to repay a refusal (76 b2-rate fixture: 31.7
                // -> 20.8 s; b2-cap24 18.3 -> 15.7 s, where quarter steps late
                // in the transfer drew a 429 that parked the tail).
                if time_left.is_some_and(|t| t < self.cfg.learned_probe_left.as_secs_f64()) {
                    0
                } else {
                    (from / 4).max(1)
                }
            } else if from < self.cfg.slow_start_until || (self.ramping && !self.ramp_slow) {
                // A ramp that has shown slow start (`ramp_slow`) climbs on by
                // half: doubling asked an origin capped at 20 for 32 and drew
                // 429s with a 10 s Retry-After (75 h2-cap-ss, +16 %), where
                // the half step's 24 asks for four too many.
                from
            } else {
                (from / 2).max(2)
            };
            let mut to = (from + step).min(limit);
            // A climb from under a held learned level (after a budget, or a
            // kept step down) stops at it: past it, the quarter step and
            // `learned_probe_left` apply. A doubling from 12 would ask a
            // refused origin for 24.
            if let Some(k) = self.learned_knee.filter(|k| from < *k) {
                to = to.min(k);
            }
            let rate = self.stable_mean.unwrap_or(0.0);
            if time_left.is_some_and(|t| t < self.up_payback(to.saturating_sub(from), rate)) {
                to = from;
            }
            if to > from {
                let why = if self.state == ControlState::Discovery { Why::RampUp } else { Why::HeadroomProbe };
                return self.probe(to, LastMove::ProbeUp, why, s);
            }
        }

        // Down only below a level nothing has vouched for: the start, or a
        // hint. A proven level is lowered by evidence, never by a probe, and
        // so is a held learned level: the earlier download that found it
        // vouches for it, and with too little time left to step above it the
        // level carries the rest rather than a step down to 3/4.
        if !self.proven && from > 1 && pays && !self.learned_knee.is_some_and(|k| from >= k) {
            let mut to = from - (from / 4).max(1);
            if let Some(f) = self.floor.filter(|f| f.active(s.now)) {
                to = to.max(f.level);
            }
            if to < from {
                return self.probe(to, LastMove::ProbeDown, Why::EfficiencyStep, s);
            }
        }

        // Nothing left to try: this level is the answer, and is held.
        if !self.proven {
            self.mark_proven();
        }
        if self.state != ControlState::Hold {
            self.state = ControlState::Hold;
            self.record(s.now, from, from, Why::HoldNearBest, self.stable_mean);
        }
        self.start_level(s.now, Marks::of(&s));
        Decision::Hold
    }

    /// Whether the level being measured is still speeding up (c17): the
    /// second half of its window carried clearly more per second than the
    /// first, beyond `min_gain` and twice the path's noise. A step's new
    /// connections earn their speed over their first round trips (TCP slow
    /// start); judged before they have, a step that would pay in proportion
    /// looks like a knee. A level at a real knee does not keep rising.
    fn still_rising(&self, now: Instant) -> bool {
        let Some((t0, b0)) = self.measure_from else { return false };
        let dt = now.saturating_duration_since(t0);
        if dt < Duration::from_millis(600) {
            return false;
        }
        let mid = t0 + dt / 2;
        let (Some(&(tm, bm)), Some(&(t1, b1))) = (self.samples.iter().rev().find(|(t, _)| *t <= mid), self.samples.last()) else {
            return false;
        };
        let (a, b) = (tm.saturating_duration_since(t0).as_secs_f64(), t1.saturating_duration_since(tm).as_secs_f64());
        if a <= 0.0 || b <= 0.0 {
            return false;
        }
        let first = bm.saturating_sub(b0) as f64 / a;
        let second = b1.saturating_sub(bm) as f64 / b;
        let bar = self.cfg.min_gain.max(2.0 * self.noise_var.unwrap_or(0.0).sqrt());
        first > 0.0 && second > first * (1.0 + bar)
    }

    fn accept(&mut self, mean: f64, blocks: usize) {
        self.stable_mean = Some(mean);
        self.stable_blocks = blocks;
        self.last_move = LastMove::Stable;
    }

    fn mark_proven(&mut self) {
        self.proven = true;
        self.high_water = self.high_water.max(self.target);
        // A level above the latest refusal, proven without one: the refusal
        // is no longer the origin's answer, and is not remembered as one.
        if self.refused_at.is_some_and(|r| self.target > r) {
            self.refused_at = None;
        }
    }

    fn record(&mut self, at: Instant, from: usize, to: usize, why: Why, mean_bps: Option<f64>) {
        if self.trace.len() == DECISION_LOG_LEN {
            self.trace.pop_front();
        }
        self.trace.push_back(ControlRecord {
            at,
            state: self.state,
            from,
            to,
            why,
            mean_bps,
            best_bps: self.best_stable,
            high_water: self.high_water,
        });
        self.records += 1;
    }

    /// How large a relative difference between two means, measured over `a`
    /// and `b` noise blocks, has to be to stand out from the link's noise:
    /// `noise_z` combined standard errors.
    fn noise(&self, a: usize, b: usize) -> f64 {
        let Some(var) = self.noise_var else { return 0.0 };
        let (a, b) = (a.max(1) as f64, b.max(1) as f64);
        self.cfg.noise_z * (var / a + var / b).sqrt()
    }

    fn probe(&mut self, to: usize, dir: LastMove, why: Why, s: LinkSignals) -> Decision {
        let from = self.target;
        self.stand_down = if dir == LastMove::ProbeDown { StandDown::Immediate } else { StandDown::AfterResponse };
        if dir == LastMove::ProbeUp {
            self.probe_from_proven = self.proven;
            self.climb = Some((from, s.now));
        }
        self.move_to(to, dir, s.now, s.committed_bytes, Marks::of(&s));
        self.proven = false;
        self.in_dip = false;
        self.rejected = None;
        self.record(s.now, from, to, why, self.stable_mean);
        Decision::Change {
            from,
            to,
            reason: ChangeReason::Probe,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn revert(&mut self, to: usize, proven: bool, reason: ChangeReason, why: Why, stand_down: StandDown, mean: Option<f64>, s: LinkSignals) -> Decision {
        let from = self.target;
        self.climb = None;
        // Back to a known level. It is re-measured before anything else is
        // tried, because conditions may have moved while we were away.
        self.stand_down = stand_down;
        self.move_to(to, LastMove::Stable, s.now, s.committed_bytes, Marks::of(&s));
        if proven {
            self.mark_proven();
        } else {
            self.proven = false;
        }
        self.record(s.now, from, to, why, mean);
        Decision::Change { from, to, reason }
    }

    fn shed(&mut self, to: usize, reason: ChangeReason, why: Why, stand_down: StandDown, s: LinkSignals) -> Decision {
        let from = self.target;
        self.climb = None;
        let to = to.clamp(1, self.max);
        if to >= from {
            return Decision::Hold;
        }
        let pressure = reason != ChangeReason::LittleRemaining;
        // Pressure of any kind ends the fast climb: from here every level is
        // judged on the full window. (Running out of work is not pressure.)
        if pressure {
            self.ramping = false;
        }
        self.stable_mean = None;
        self.stable_blocks = 0;
        self.down_reference = None;
        self.recovering = false;
        self.bisecting = false;
        self.rejected = None;
        self.stand_down = stand_down;
        self.move_to(to, LastMove::Shed, s.now, s.committed_bytes, Marks::of(&s));
        if pressure {
            // Chosen on evidence: held, and never probed further down. The
            // high-water level is restored once the pressure has passed.
            self.proven = true;
            self.state = ControlState::Backoff;
        }
        self.record(s.now, from, to, why, None);
        Decision::Change { from, to, reason }
    }

    /// The level's mean useful throughput since the measurement started, and
    /// how many [`NOISE_BLOCK`]-long blocks it covers. The blocks' spread
    /// feeds the link's pooled noise.
    fn mean_bps(&mut self, s: LinkSignals) -> Option<(f64, usize)> {
        let (t0, b0) = self.measure_from?;
        let dt = s.now.saturating_duration_since(t0).as_secs_f64();
        if dt <= 0.0 {
            return None;
        }
        let mean = s.committed_bytes.saturating_sub(b0) as f64 / dt;
        let mut blocks = Vec::new();
        let mut start = (t0, b0);
        for &(t, b) in &self.samples {
            let span = t.saturating_duration_since(start.0);
            if span >= NOISE_BLOCK {
                blocks.push(b.saturating_sub(start.1) as f64 / span.as_secs_f64());
                start = (t, b);
            }
        }
        if blocks.len() >= 2 {
            let m = blocks.iter().sum::<f64>() / blocks.len() as f64;
            if m > 0.0 {
                let var = blocks.iter().map(|x| (x / m - 1.0).powi(2)).sum::<f64>() / (blocks.len() - 1) as f64;
                // A quarter weight per window: steady within a few windows,
                // still following a path whose noise changes.
                self.noise_var = Some(match self.noise_var {
                    Some(v) => v * 0.75 + var * 0.25,
                    None => var,
                });
            }
        }
        Some((mean, blocks.len()))
    }

    /// A bound at `level`. If the previous bound in this direction held the
    /// same level, its hold doubles: the same answer twice is stronger evidence
    /// than once, and re-asking every 30 s forever is its own oscillation.
    fn bound(&self, prev: Option<Bound>, level: usize, now: Instant, base: Duration) -> Bound {
        let hold = match prev {
            Some(p) if p.level == level => (p.hold * 2).min(self.cfg.max_ceiling_hold),
            _ => base,
        };
        Bound {
            level,
            until: now + hold,
            hold,
        }
    }

    fn move_to(&mut self, to: usize, dir: LastMove, now: Instant, _bytes: u64, marks: Marks) {
        // A down-probe falls back to the last level known to be good: the one
        // it left, unless it left a level that had itself just failed.
        if dir == LastMove::ProbeDown {
            self.fallback = if self.last_move == LastMove::ProbeUp {
                self.previous
            } else {
                self.target
            };
        }
        self.previous = self.target;
        self.target = to.clamp(1, self.max);
        self.last_move = dir;
        self.changes += 1;
        // A new level: nothing has been attributed to it yet.
        self.start_level(now, Marks { hard_here: 0, soft_here: 0, ..marks });
    }

    fn start_level(&mut self, now: Instant, marks: Marks) {
        self.level_since = Some(now);
        self.measure_from = None;
        self.samples.clear();
        self.crowded = false;
        self.marks = marks;
    }

    fn note_recent(&mut self, now: Instant, committed: u64) {
        if self.recent.len() >= RECENT_LEN {
            self.recent.pop_front();
        }
        self.recent.push_back((now, committed));
    }

    /// Useful throughput over the last [`NOISE_BLOCK`] or more, across
    /// levels: what the link carries now, whatever level it is at and
    /// however recently it got there. `None` until that much has been seen.
    fn recent_rate(&self, _now: Instant) -> Option<f64> {
        let (t_new, b_new) = *self.recent.back()?;
        let (t0, b0) = self.recent.iter().rev().find(|(t, _)| t_new.saturating_duration_since(*t) >= NOISE_BLOCK).copied()?;
        let dt = t_new.saturating_duration_since(t0).as_secs_f64();
        (dt > 0.0).then(|| b_new.saturating_sub(b0) as f64 / dt)
    }

    /// The causal pressure rule ([`PressureRule::Causal`]). `Some` when the
    /// tick is answered here: a cut, or a hold while pressure is waited out.
    /// `None` when the measurement goes on as usual.
    ///
    /// Pressure is `error_threshold` events since the level, or its window,
    /// started: hard errors (`errors`, as the legacy rule counts them) and
    /// requests given back unanswered while the link delivered
    /// (`unanswered`). What it means depends on who drew it and on what the
    /// link carries now:
    ///
    /// * Hard errors that the current level's own requests drew, with no
    ///   pressure ceiling standing, cut at once, as the legacy rule does: an
    ///   origin resetting connections is not waited out.
    /// * Any other pressure cuts only with a corroborating loss: the link's
    ///   short-term useful rate ([`Self::recent_rate`]) is materially below
    ///   what it carried before the pressure began (`pressure_reference`,
    ///   else the last stable mean), beyond the noise. Late answers to an
    ///   earlier level's requests, and requests waiting above an origin's
    ///   served width while the width is served in full, never cut on their
    ///   own; a level that really lost its throughput is cut as fast as
    ///   before, whichever level's requests said so.
    /// * A second cut needs the same corroboration: no cascade on stale
    ///   evidence, and one failing connection among healthy ones costs one
    ///   cut, not one every few seconds.
    /// * Pressure that is not corroborated is absorbed and logged
    ///   (`Why::PressureIgnored`); hard errors with nothing measured yet to
    ///   judge them against cut as before.
    /// * A cut driven by unanswered requests holds `throttle_hold` (8 s,
    ///   doubling if the same answer repeats), not `ceiling_hold` (30 s):
    ///   the width is asked again soon. A cut driven by hard errors holds
    ///   `ceiling_hold`, and either is lifted early when a whole window
    ///   passes with no pressure and every connection at its full rate.
    fn causal_pressure(&mut self, s: LinkSignals) -> Option<Decision> {
        let threshold = self.cfg.error_threshold;
        let hard = s.errors.saturating_sub(self.marks.errors);
        let soft = s.unanswered.saturating_sub(self.marks.unanswered);
        if hard + soft < threshold {
            return None;
        }
        let from = self.target;
        if from <= 1 {
            // Already at one: priced in, not re-judged (as the legacy rule).
            self.absorb_pressure(s);
            return Some(Decision::Hold);
        }
        let hard_here = s.hard_at_level.saturating_sub(self.marks.hard_here);
        let under_ceiling = self.pressure_reference.is_some() && self.ceiling.is_some_and(|c| c.active(s.now));
        let immediate = hard_here >= threshold && !under_ceiling;
        let reference = self.pressure_reference.or(self.stable_mean).or(self.best_stable).filter(|r| *r > 0.0);
        let corroborated = match (self.recent_rate(s.now), reference) {
            (Some(rate), Some(reference)) => {
                let loss = 1.0 - rate / reference;
                Some(loss > self.cfg.material_change && loss > self.noise(1, self.stable_blocks))
            }
            _ => None,
        };
        let cut = match (immediate, corroborated) {
            (true, _) => true,
            (false, Some(corroborated)) => corroborated,
            // Nothing measured, or nothing to measure against: hard errors
            // cut as before (a link failing before it ever measured a
            // window); unanswered requests wait for a measurement, which the
            // window under way gives.
            (false, None) => hard >= threshold,
        };
        if !cut {
            if corroborated == Some(false) {
                let rate = self.recent_rate(s.now);
                self.absorb_pressure(s);
                self.record(s.now, from, from, Why::PressureIgnored, rate);
            }
            return None;
        }
        let to = from - (from / 4).max(1);
        let by_errors = hard >= soft;
        let hold = if by_errors { self.cfg.ceiling_hold } else { self.cfg.throttle_hold };
        if self.pressure_reference.is_none() {
            self.pressure_reference = reference;
        }
        self.episode_counts = (s.errors, s.unanswered);
        self.ceiling = Some(self.bound(self.ceiling, to, s.now, hold));
        self.knee_mean = None;
        let why = if by_errors { Why::Errors } else { Why::Unanswered };
        Some(self.shed(to, ChangeReason::Errors, why, StandDown::Immediate, s))
    }

    /// Pressure judged not to be a verdict on the level: counted as seen, so
    /// the same events are not judged again.
    fn absorb_pressure(&mut self, s: LinkSignals) {
        self.marks = Marks::of(&s);
    }
}

/// Divide a connection budget among links that each want some.
///
/// Used when the links of one download together ask for more than the
/// per-download (or remaining global) budget allows. Each usable link keeps at
/// least one connection — starving a link entirely would stop it producing the
/// measurements that could earn it more — and the rest is shared in proportion
/// to measured useful throughput. With no measurements yet, it is shared
/// evenly. No link is ever given more than it asked for.
pub fn allocate_budget(wants: &[(usize, f64)], budget: usize) -> Vec<usize> {
    let asked: usize = wants.iter().map(|(w, _)| *w).sum();
    if asked <= budget {
        return wants.iter().map(|(w, _)| *w).collect();
    }
    let n = wants.iter().filter(|(w, _)| *w > 0).count();
    if n == 0 {
        return vec![0; wants.len()];
    }
    let mut out: Vec<usize> = wants.iter().map(|(w, _)| usize::from(*w > 0)).collect();
    let mut left = budget.saturating_sub(n);

    let total_bps: f64 = wants
        .iter()
        .filter(|(w, _)| *w > 0)
        .map(|(_, b)| b.max(0.0))
        .sum();
    // Proportional shares, floored.
    for (i, (w, bps)) in wants.iter().enumerate() {
        if *w == 0 || left == 0 {
            continue;
        }
        let share = if total_bps > 0.0 {
            bps.max(0.0) / total_bps
        } else {
            1.0 / n as f64
        };
        let extra = ((budget.saturating_sub(n)) as f64 * share).floor() as usize;
        let extra = extra.min(w - out[i]).min(left);
        out[i] += extra;
        left -= extra;
    }
    // Hand out any remainder to the fastest links that still want more.
    let mut order: Vec<usize> = (0..wants.len()).collect();
    order.sort_by(|a, b| wants[*b].1.partial_cmp(&wants[*a].1).unwrap_or(std::cmp::Ordering::Equal));
    while left > 0 {
        let mut gave = false;
        for &i in &order {
            if left == 0 {
                break;
            }
            if out[i] < wants[i].0 {
                out[i] += 1;
                left -= 1;
                gave = true;
            }
        }
        if !gave {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    /// A synthetic origin/link: useful throughput as a function of how many
    /// connections are open. Deterministic, so every test is exact.
    struct Sim {
        now: Instant,
        committed: u64,
        errors: u64,
        remaining: u64,
    }

    impl Sim {
        fn new(remaining: u64) -> Self {
            Self {
                now: Instant::now(),
                committed: 0,
                errors: 0,
                remaining,
            }
        }

        /// Run `secs` of virtual time in 250 ms ticks.
        fn run(
            &mut self,
            c: &mut ConnectionController,
            secs: u64,
            model: impl Fn(usize) -> f64,
            mut throttled: impl FnMut(usize) -> bool,
            trace: &mut Vec<usize>,
        ) {
            let dt = Duration::from_millis(250);
            for _ in 0..(secs * 4) {
                let bps = model(c.target());
                let bytes = (bps * dt.as_secs_f64()) as u64;
                self.committed += bytes;
                self.remaining = self.remaining.saturating_sub(bytes).max(GIB); // stay "large"
                self.now += dt;
                let refused = throttled(c.target());
                c.tick(LinkSignals {
                    now: self.now,
                    committed_bytes: self.committed,
                    errors: self.errors,
                    hard_at_level: self.errors,
                    unanswered: 0,
                    unanswered_at_level: 0,
                    throttled: refused,
                    refusal: if refused { RefusalKind::Connections } else { RefusalKind::None },
                    disk: DiskPressure::Normal,
                    disk_bound: false,
                    remaining_bytes: self.remaining,
                    usable: true,
                    active_connections: None,
                    cut_bytes: None,
                    served_at_refusal: None,
                });
                trace.push(c.target());
            }
        }
    }

    fn controller(initial: usize) -> ConnectionController {
        ConnectionController::new(initial, 32, ControllerConfig::default())
    }

    fn never(_: usize) -> bool {
        false
    }

    /// Count level changes that reverse the previous change's direction.
    fn reversals(trace: &[usize]) -> usize {
        let moves: Vec<i64> = trace
            .windows(2)
            .filter(|w| w[0] != w[1])
            .map(|w| (w[1] as i64 - w[0] as i64).signum())
            .collect();
        moves.windows(2).filter(|m| m[0] != m[1]).count()
    }

    #[test]
    fn a_scales_up_while_connections_keep_helping() {
        // Linear gain up to 24 connections: every increase pays.
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 60, |n| n.min(24) as f64 * 2_000_000.0, never, &mut trace);
        assert!(
            c.target() >= 16,
            "should have climbed well past the start, ended at {}",
            c.target()
        );
        assert!(c.target() <= 32, "must respect the per-interface cap");
    }

    #[test]
    fn b_stabilises_when_connections_stop_helping() {
        // Saturates at 8: beyond that, no gain at all.
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, |n| n.min(8) as f64 * 5_000_000.0, never, &mut trace);

        // Over the last minute the link spends nearly all its time at the
        // saturation point. Brief re-probes are allowed; living elsewhere is not.
        let last_minute = &trace[trace.len() - 240..];
        let at_eight = last_minute.iter().filter(|&&n| n == 8).count();
        assert!(
            at_eight * 100 / last_minute.len() >= 80,
            "should sit at the saturation point, was at 8 for {at_eight}/240 ticks: {last_minute:?}"
        );
        // No fast 8 → 16 → 8 → 16 flapping: a saturated link may be re-probed
        // a few times a minute at most, and less as the answer repeats.
        let changes_last_minute = last_minute.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(
            changes_last_minute <= 4,
            "{changes_last_minute} changes in the last minute: {last_minute:?}"
        );
        assert!(
            reversals(&trace) <= 12,
            "{} direction changes in two minutes: {trace:?}",
            reversals(&trace)
        );
    }

    #[test]
    fn c_scales_down_when_more_connections_hurt() {
        // Peaks at 6 and then *loses* throughput as connections are added —
        // an origin that penalises parallelism.
        let model = |n: usize| {
            let n = n as f64;
            if n <= 6.0 {
                n * 4_000_000.0
            } else {
                24_000_000.0 / (1.0 + 0.25 * (n - 6.0))
            }
        };
        let mut c = controller(16);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, model, never, &mut trace);
        assert!(
            c.target() <= 8,
            "should have retreated toward the peak, ended at {} ({trace:?})",
            c.target()
        );
    }

    /// A ceiling is a guess about an origin at one moment, not a verdict: an
    /// origin that was busy earlier may have room later, so the level is tried
    /// again once the hold expires. Virtual time, so the answer is the same on
    /// a loaded machine as on an idle one.
    #[test]
    fn a_held_ceiling_is_probed_again_once_the_hold_expires() {
        // Throughput peaks at two connections and falls above it.
        let model = |n: usize| {
            let n = n as f64;
            if n <= 2.0 {
                n * 4_000_000.0
            } else {
                8_000_000.0 / (1.0 + 0.5 * (n - 2.0))
            }
        };
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];

        // Long enough to find the peak and hold a ceiling above it.
        sim.run(&mut c, 40, model, never, &mut trace);
        let settled = c.target();
        assert!(settled <= 2, "should have settled at the peak: {trace:?}");

        // Past `ceiling_hold` (30 s by default), the held level is tried again.
        let settled_at = trace.len();
        sim.run(&mut c, 120, model, never, &mut trace);
        assert!(
            trace[settled_at..].iter().any(|&n| n > settled),
            "a held ceiling was never re-probed: {:?}",
            &trace[settled_at..]
        );
        // And the penalising level is still not where it ends up.
        assert!(c.target() <= 2, "ended above the peak: {trace:?}");
    }

    #[test]
    fn d_backs_off_when_the_origin_throttles() {
        let mut c = controller(16);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        // Anything above 4 connections draws a 429.
        sim.run(
            &mut c,
            90,
            |n| n.min(32) as f64 * 1_000_000.0,
            |n| n > 4,
            &mut trace,
        );
        let tail = &trace[trace.len() - 40..];
        assert!(
            tail.iter().all(|&n| n <= 4),
            "must stay at or below the throttle threshold, got {tail:?}"
        );
        // And the first response to a 429 is to go down, not up.
        let first_change = trace.windows(2).find(|w| w[0] != w[1]).unwrap();
        assert!(first_change[1] < first_change[0], "first move was {first_change:?}");
    }

    #[test]
    fn a_refusal_answering_a_step_up_returns_straight_to_the_level_it_left() {
        // Four connections work; the climb to eight draws 429s. Four is the
        // answer: straight back to it, not a quarter at a time through 6 and 5,
        // and never below it.
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 40, |n| n as f64 * 3_000_000.0, |n| n > 4, &mut trace);
        let refused = trace.iter().position(|&n| n == 8).expect("the climb reached 8");
        // Only 4, and the rare re-probe of 8 once the throttle hold expires,
        // each answered by going straight back to 4.
        let after = &trace[refused..];
        assert!(after.iter().all(|&n| n == 4 || n == 8), "never through 6 or 5, never below 4: {trace:?}");
        assert!(after.windows(2).all(|w| w[0] != 8 || w[1] == 4 || w[1] == 8), "8 goes straight to 4: {trace:?}");
        assert!(after.iter().filter(|&&n| n == 4).count() * 100 / after.len() >= 90, "held at 4: {trace:?}");
        assert!(c.decisions().any(|d| d.why == Why::Throttled && d.from == 8 && d.to == 4), "one move, 8 to 4");
    }

    #[test]
    fn throttling_is_never_answered_with_more_connections() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 40, |n| n as f64 * 1_000_000.0, |_| true, &mut trace);
        assert!(
            trace.windows(2).all(|w| w[1] <= w[0]),
            "a continuously throttled link must never scale up: {trace:?}"
        );
        assert_eq!(c.target(), 1);
    }

    #[test]
    fn h_small_files_start_small_and_stay_small() {
        assert_eq!(initial_connections(512 * 1024, 1), 1);
        assert_eq!(initial_connections(SMALL_FILE_BYTES - 1, 1), 1);
        // Above that, one per whole 1 MiB segment, up to eight.
        assert_eq!(initial_connections(SMALL_FILE_BYTES, 1), 2);
        assert_eq!(initial_connections(4 * MIB, 1), 4);
        assert_eq!(initial_connections(5 * MIB - 1, 1), 4);
        assert_eq!(initial_connections(8 * MIB, 1), START_MAX);
        assert_eq!(initial_connections(100 * MIB, 1), START_MAX);
        assert_eq!(initial_connections(4 * GIB, 1), START_MAX);
        // Split across adapters, rounding up.
        assert_eq!(initial_connections(4 * GIB, 2), 4);
        assert_eq!(initial_connections(100 * MIB, 3), 3);
        assert_eq!(initial_connections(3 * MIB, 2), 2);

        // Even if more connections "would help", a 3 MiB remainder cannot use
        // more than three 1 MiB segments.
        let mut c = controller(1);
        let now = Instant::now();
        let mut committed = 0;
        for i in 0..200u64 {
            committed += 1_000_000;
            c.tick(LinkSignals {
                now: now + Duration::from_millis(250 * i),
                committed_bytes: committed,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 3 * MIB,
                usable: true,
                active_connections: None,
                cut_bytes: None,
                served_at_refusal: None,
            });
            assert!(c.target() <= 3, "tick {i}: {}", c.target());
        }
    }

    #[test]
    fn rising_errors_step_down() {
        let mut c = controller(16);
        let now = Instant::now();
        let d = c.tick(LinkSignals {
            now,
            committed_bytes: 0,
            errors: 0,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: false,
            refusal: RefusalKind::None,
            disk: DiskPressure::Normal,
            disk_bound: false,
            remaining_bytes: GIB,
            usable: true,
            active_connections: None,
            cut_bytes: None,
            served_at_refusal: None,
        });
        assert_eq!(d, Decision::Hold);
        let d = c.tick(LinkSignals {
            now: now + Duration::from_millis(500),
            committed_bytes: 1_000,
            errors: 3,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: false,
            refusal: RefusalKind::None,
            disk: DiskPressure::Normal,
            disk_bound: false,
            remaining_bytes: GIB,
            usable: true,
            active_connections: None,
            cut_bytes: None,
            served_at_refusal: None,
        });
        assert!(
            matches!(d, Decision::Change { to: 12, reason: ChangeReason::Errors, .. }),
            "{d:?}"
        );
    }

    #[test]
    fn disk_pressure_blocks_growth_and_saturation_sheds() {
        // Throughput proportional to connections, so only disk pressure can
        // explain the controller not climbing.
        let signals = |now, committed, disk| LinkSignals {
            now,
            committed_bytes: committed,
            errors: 0,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: false,
            refusal: RefusalKind::None,
            disk,
            disk_bound: false,
            remaining_bytes: GIB,
            usable: true,
            active_connections: None,
            cut_bytes: None,
            served_at_refusal: None,
        };

        let mut c = controller(4);
        let mut now = Instant::now();
        let mut committed = 0u64;
        for _ in 0..240 {
            now += Duration::from_millis(250);
            committed += c.target() as u64 * 500_000;
            c.tick(signals(now, committed, DiskPressure::Elevated));
            assert!(c.target() <= 4, "elevated disk pressure must block increases");
        }

        let mut c = controller(4);
        let mut now = Instant::now();
        let mut committed = 0u64;
        for _ in 0..40 {
            now += Duration::from_millis(250);
            committed += c.target() as u64 * 500_000;
            c.tick(signals(now, committed, DiskPressure::Saturated));
        }
        assert!(c.target() < 4, "a saturated disk must shed connections");
    }

    /// RC2 issue 11 F3: windows the disk held are not judged. A link whose
    /// throughput grows with every connection climbs when the disk keeps up;
    /// told the disk held each window, it holds its level, judges nothing
    /// and has nothing to save for the next download. A refusal in such a
    /// window is still answered at once.
    #[test]
    fn a_disk_bound_window_is_not_judged_and_a_refusal_in_it_still_acts() {
        let signals = |now, committed, disk_bound, refusal: RefusalKind| LinkSignals {
            now,
            committed_bytes: committed,
            errors: 0,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: refusal != RefusalKind::None,
            refusal,
            disk: DiskPressure::Normal,
            disk_bound,
            remaining_bytes: 10 * GIB,
            usable: true,
            active_connections: None,
            cut_bytes: None,
            served_at_refusal: None,
        };
        let run = |bound: bool| {
            let mut c = controller(4);
            let mut now = Instant::now();
            let mut committed = 0u64;
            for i in 0..120 {
                now += Duration::from_millis(250);
                committed += c.target() as u64 * 500_000;
                let d = c.tick(signals(now, committed, bound, RefusalKind::None));
                if bound {
                    assert_eq!(d, Decision::Hold, "tick {i}: a disk-bound window decided {d:?}");
                }
            }
            (c, now, committed)
        };

        let (free, _, _) = run(false);
        assert!(free.target() > 4, "the disk kept up: the link climbs ({})", free.target());
        assert!(free.learned().is_some_and(|l| l.levels_judged > 0));

        let (mut held, now, committed) = run(true);
        assert_eq!(held.target(), 4, "the disk held every window: the level is held");
        assert!(held.learned().is_none(), "nothing judged, nothing to save: {:?}", held.learned());
        assert_eq!(held.decisions().count(), 0, "no decision on a disk-bound window");

        // A refusal about connections, in a window the disk also held: the
        // origin's answer is taken as ever.
        let d = held.tick(signals(now + Duration::from_millis(250), committed, true, RefusalKind::Connections));
        assert!(matches!(d, Decision::Change { from: 4, to: 3, reason: ChangeReason::Throttled }), "{d:?}");
        assert_eq!(held.learned().map(|l| (l.connections, l.refused_above)), Some((3, Some(3))));
    }

    /// RC2 issue 11 F3 review: a saturated write queue is the disk's own
    /// answer, and its shed (the only step down a slow disk has) is still
    /// taken in a window the disk held. It judges and saves nothing.
    #[test]
    fn a_saturated_queue_still_sheds_in_a_disk_bound_window() {
        let signals = |now, committed| LinkSignals {
            now,
            committed_bytes: committed,
            errors: 0,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: false,
            refusal: RefusalKind::None,
            disk: DiskPressure::Saturated,
            disk_bound: true,
            remaining_bytes: 10 * GIB,
            usable: true,
            active_connections: None,
            cut_bytes: None,
            served_at_refusal: None,
        };
        let mut c = controller(8);
        let mut now = Instant::now();
        let mut committed = 0u64;
        for _ in 0..40 {
            now += Duration::from_millis(250);
            committed += c.target() as u64 * 500_000;
            let d = c.tick(signals(now, committed));
            assert!(
                matches!(d, Decision::Hold | Decision::Change { reason: ChangeReason::DiskPressure, .. }),
                "only the disk's shed: {d:?}"
            );
        }
        assert!(c.target() < 8, "a saturated queue sheds even when the disk held the window ({})", c.target());
        assert!(c.decisions().all(|r| r.why == Why::DiskPressure && r.to < r.from));
        assert!(c.learned().is_none(), "the disk's shed learns nothing: {:?}", c.learned());
    }

    /// RC2 issue 11 F3 review: a disk-bound stretch in the middle of a
    /// measurement (a checkpoint's sync starting while a level is measured,
    /// nothing committed while it lasts) is dropped with the measurement it
    /// fell in. The level is measured again from the next free window, and
    /// judged on what it carries. Not dropped, the stretch averaged into the
    /// level's mean read as a quarter of its throughput (the unmarked run,
    /// below), a loss and a knee.
    #[test]
    fn a_disk_bound_stretch_inside_a_measurement_is_dropped() {
        let signals = |now, committed, disk_bound| LinkSignals {
            now,
            committed_bytes: committed,
            errors: 0,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: false,
            refusal: RefusalKind::None,
            disk: DiskPressure::Normal,
            disk_bound,
            remaining_bytes: 10 * GIB,
            usable: true,
            active_connections: None,
            cut_bytes: None,
            served_at_refusal: None,
        };
        // Every connection carries 2 MB/s. `stall`: none, or three ticks with
        // nothing committed, from the first tick a measurement is open above
        // the start level, told disk-bound (`Some(true)`) or not.
        // Returns the controller, the stall's first and last tick, the
        // highest level reached and the lowest share of its real throughput
        // any level was ever judged at.
        let run = |stall: Option<bool>| {
            let mut c = controller(4);
            let mut now = Instant::now();
            let mut committed = 0u64;
            let mut stalled = 0usize;
            let mut stall_at: Option<(Instant, Instant)> = None;
            let mut top = c.target();
            let mut worst = f64::INFINITY;
            for _ in 0..200 {
                now += Duration::from_millis(250);
                let stalls = stall.is_some() && stalled < 3 && (stalled > 0 || (c.target() > 4 && c.measure_from.is_some()));
                if stalls {
                    stalled += 1;
                    stall_at = Some((stall_at.map_or(now, |(first, _)| first), now));
                } else {
                    committed += c.target() as u64 * 500_000;
                }
                let d = c.tick(signals(now, committed, stalls && stall == Some(true)));
                if stalls && stall == Some(true) {
                    assert_eq!(d, Decision::Hold, "a disk-bound tick decided {d:?}");
                }
                top = top.max(c.target());
                for (&level, &bps) in &c.judged {
                    worst = worst.min(bps / (level as f64 * 2_000_000.0));
                }
            }
            (c, stall_at, top, worst)
        };

        let (_, _, free_top, free_worst) = run(None);
        assert!(free_top > 4, "the disk kept up: the link climbs ({free_top})");
        assert!(free_worst > 0.9, "every level judged at what it carries: {free_worst}");

        // The same stall, not told: averaged in, it is judged as the level's.
        let (_, unmarked_stall, _, unmarked_worst) = run(Some(false));
        assert!(unmarked_stall.is_some(), "the stall happened");
        assert!(unmarked_worst < 0.5, "the stall must matter to the measurement: {unmarked_worst}");

        let (bound, stall_at, bound_top, bound_worst) = run(Some(true));
        let (first, last) = stall_at.expect("a measurement was open above the start level");
        assert!(bound_worst > 0.9, "no level judged from the disk-bound stretch: {bound_worst}");
        assert_eq!(bound_top, free_top, "the level climbs as when the disk kept up");
        // Measured again from the first free window: nothing is decided before
        // a whole (ramp) measurement after the stall.
        let span = ControllerConfig::default().ramp_window - ControllerConfig::default().ramp_settle;
        for r in bound.decisions().filter(|r| r.at > first && r.from != r.to) {
            assert!(r.at >= last + span, "decided {r:?} {:?} after the stall", r.at.saturating_duration_since(last));
        }
        assert!(bound.decisions().any(|r| r.at > last), "the climb goes on after the stall");
    }

    #[test]
    fn a_fixed_controller_never_moves() {
        let mut c = ConnectionController::fixed(1);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 30, |n| n as f64 * 10_000_000.0, never, &mut trace);
        assert!(trace.iter().all(|&n| n == 1));
    }

    #[test]
    fn limits_are_sanitised_so_64_cannot_become_per_adapter() {
        let l = ConnectionLimits {
            global: 1000,
            per_origin: 500,
            per_download: 200,
            per_interface: 128,
        }
        .sanitised();
        assert_eq!(l.global, 64);
        assert!(l.per_origin <= l.global);
        assert!(l.per_download <= l.per_origin);
        assert!(l.per_interface <= l.per_download);

        // And the controller itself cannot be built above the hard maximum.
        let c = ConnectionController::new(500, 500, ControllerConfig::default());
        assert!(c.target() <= ConnectionLimits::HARD_MAX);
    }

    #[test]
    fn budget_is_shared_by_measured_throughput_and_never_starves_a_link() {
        // Ethernet 90 Mbps, Wi-Fi 30 Mbps, both want 32, only 16 available.
        let got = allocate_budget(&[(32, 90.0), (32, 30.0)], 16);
        assert_eq!(got.iter().sum::<usize>(), 16);
        assert!(got[0] > got[1], "{got:?}");
        assert!(got[1] >= 1, "the slower link keeps a connection: {got:?}");
        // Roughly 3:1.
        assert!((10..=13).contains(&got[0]), "{got:?}");

        // Conditions change: allocation follows.
        let got = allocate_budget(&[(32, 60.0), (32, 50.0)], 16);
        assert!(got[0].abs_diff(got[1]) <= 2, "{got:?}");

        // A link that wants nothing gets nothing.
        let got = allocate_budget(&[(32, 90.0), (0, 0.0)], 16);
        assert_eq!(got, vec![16, 0]);

        // Under budget: everyone gets what they asked.
        assert_eq!(allocate_budget(&[(4, 1.0), (2, 1.0)], 64), vec![4, 2]);
    }

    #[test]
    fn a_loss_above_the_knee_converges_in_few_windows() {
        // Best at 1–2 connections; more is strictly worse. Starting at 4, the
        // controller must reach ≤ 2 within a handful of observation windows —
        // not walk down one level per window.
        let model = |n: usize| {
            let n = n as f64;
            if n <= 2.0 {
                12_000_000.0
            } else {
                12_000_000.0 / (1.0 + 0.5 * (n - 2.0))
            }
        };
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 12, model, never, &mut trace);
        let first_at_two = trace.iter().position(|&n| n <= 2);
        assert!(
            matches!(first_at_two, Some(i) if i <= 4 * 7),
            "should reach ≤ 2 connections within ~7 s, trace {trace:?}"
        );
        let tail = &trace[trace.len() - 8..];
        assert!(tail.iter().all(|&n| n <= 2), "and stay there: {trace:?}");
    }

    #[test]
    fn a_loss_jump_that_is_also_worse_falls_back_to_the_known_good_level() {
        // Peak exactly at 4: 8 is a loss, and so is 2. The controller must end
        // back at 4, not stranded at 2.
        let model = |n: usize| match n {
            0..=3 => n as f64 * 3_000_000.0,
            4 => 12_000_000.0,
            _ => 12_000_000.0 / (1.0 + 0.5 * (n - 4) as f64),
        };
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 40, model, never, &mut trace);
        // After the first round of exploration (8, then 2), it returns to 4
        // and spends most of its time there. Brief periodic re-probes once a
        // ceiling expires are expected and allowed.
        let settled = &trace[32..];
        let at_four = settled.iter().filter(|&&n| n == 4).count();
        assert!(
            at_four * 100 / settled.len() >= 75,
            "should settle back at 4: {trace:?}"
        );
        // Not stranded at 2. The jump to half lost exactly in proportion to
        // the connections it dropped, so 4 is on the line and 3 below it can
        // only be worse: straight back to 4, without measuring 3.
        assert!(!trace.contains(&3), "3 lies on the line below 4 and need not be measured: {trace:?}");
        assert_eq!(trace[31], 4, "the failed loss-jump must fall back to 4, not strand at 2: {trace:?}");
        assert!(trace[32..].iter().all(|&n| n != 2), "never back at 2: {trace:?}");
    }

    #[test]
    fn a_gap_below_a_level_held_back_by_contention_is_still_searched() {
        // 4 is held back (10 where the line gives 14.7): the jump to 2 loses
        // less than in proportion, so a better level may lie between, and
        // there is one: 3.
        let model = |n: usize| match n {
            0..=3 => n as f64 * 3_666_666.0,
            4 => 10_000_000.0,
            _ => 10_000_000.0 / (1.0 + 0.5 * (n - 4) as f64),
        };
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 40, model, never, &mut trace);
        assert!(trace.contains(&3), "the gap between 2 and 4 must be searched: {trace:?}");
        let settled = &trace[trace.len() / 2..];
        assert!(settled.iter().filter(|&&n| n == 3).count() * 100 / settled.len() >= 75, "settles at 3: {trace:?}");
    }

    #[test]
    fn a_proportional_loss_below_a_knee_returns_without_bisecting() {
        // Per-connection limited up to a line full at 8: the efficiency step
        // below the knee loses in proportion, so 7 is not tried.
        let model = |n: usize| (n.min(8) as f64) * 1_400_000.0;
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 40, model, never, &mut trace);
        assert!(!trace.contains(&7), "7 is on the line below the knee: {trace:?}");
        let settled = &trace[trace.len() / 2..];
        assert!(settled.iter().filter(|&&n| n == 8).count() * 100 / settled.len() >= 75, "settles at 8: {trace:?}");
    }

    /// Megabits per second as bytes per second, so the models below read as the
    /// throughput figures a person would quote.
    fn mbps(n: f64) -> f64 {
        n * 1_000_000.0 / 8.0
    }

    /// How much of the last `secs` seconds was spent at each level.
    fn residency(trace: &[usize], secs: usize) -> Vec<(usize, usize)> {
        let tail = &trace[trace.len().saturating_sub(secs * 4)..];
        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
        for &n in tail {
            *counts.entry(n).or_default() += 1;
        }
        let mut v: Vec<(usize, usize)> = counts.into_iter().collect();
        v.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        v
    }

    /// The level the run spends most of its settled time at.
    fn modal_level(trace: &[usize], secs: usize) -> usize {
        residency(trace, secs).first().map(|(n, _)| *n).unwrap_or(0)
    }

    /// **Scenario B.** Fewer connections are substantially faster.
    ///
    /// The shape the previous phase found and left unfixed: a download that
    /// starts at 4 on an origin where 2 is nearly twice as fast must end up at
    /// 2, and must not sit at 4 waiting for an unrelated up-probe to fail.
    #[test]
    fn b_two_connections_that_beat_four_are_found_and_kept() {
        let model = |n: usize| match n {
            0..=1 => mbps(120.0),
            2 => mbps(200.0),
            3 => mbps(150.0),
            4 => mbps(105.0),
            5..=8 => mbps(60.0),
            _ => mbps(35.0),
        };
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, model, never, &mut trace);

        let modal = modal_level(&trace, 60);
        assert_eq!(
            modal, 2,
            "should live at the fastest level (2), not {modal}: residency {:?}",
            residency(&trace, 60)
        );
        // And it must get there promptly, not after minutes of exploring.
        let reached = trace.iter().position(|&n| n == 2);
        assert!(
            matches!(reached, Some(i) if i <= 4 * 10),
            "should reach 2 within ~10 s, trace {trace:?}"
        );
    }

    /// **Adaptive objective.** A rising-then-falling curve: the engine must
    /// settle at the best sustainable point, not the highest level allowed.
    #[test]
    fn the_best_sustainable_level_is_chosen_not_the_highest_allowed() {
        // 2=170, 4=260, 8=275, 16=240 Mbps — the brief's example. 8 is best,
        // but only 6 % better than 4, so 4 is an acceptable answer too; 16 and
        // 32 are not.
        let model = |n: usize| match n {
            0..=1 => mbps(90.0),
            2..=3 => mbps(170.0),
            4..=7 => mbps(260.0),
            8..=15 => mbps(275.0),
            16..=31 => mbps(240.0),
            _ => mbps(200.0),
        };
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, model, never, &mut trace);

        let modal = modal_level(&trace, 60);
        assert!(
            (4..=8).contains(&modal),
            "should settle at the best sustainable level (4-8), not {modal}: residency {:?}",
            residency(&trace, 60)
        );
        let settled = &trace[trace.len() - 240..];
        assert!(
            settled.iter().filter(|&&n| n >= 16).count() * 100 / settled.len() <= 15,
            "should not live above the knee: residency {:?}",
            residency(&trace, 60)
        );
    }

    /// **Scenario C.** Flat performance: 8 buys nothing over 4, so 4 wins.
    /// Doubling sockets for noise is a cost with no benefit.
    #[test]
    fn c_a_level_that_buys_nothing_is_not_kept() {
        let model = |n: usize| match n {
            0..=1 => mbps(100.0),
            2..=3 => mbps(180.0),
            _ => mbps(200.0), // 4, 8, 16, 32 all identical
        };
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, model, never, &mut trace);

        let modal = modal_level(&trace, 60);
        assert!(
            modal <= 4,
            "flat above 4, so it must not pay for more than 4; sat at {modal}: residency {:?}",
            residency(&trace, 60)
        );
    }

    /// **Scenario D.** The origin gets better half way through: a level that
    /// was a ceiling must be re-tested and adopted once it genuinely wins.
    #[test]
    fn d_a_server_that_improves_later_is_discovered_by_re_probing() {
        let mut c = controller(4);
        let mut sim = Sim::new(100 * GIB);
        let mut trace = vec![];

        // Phase 1: congested. 4 is the best level; 8 is worse.
        sim.run(&mut c, 60, |n| match n {
            0..=1 => mbps(80.0),
            2..=3 => mbps(140.0),
            4..=7 => mbps(200.0),
            _ => mbps(120.0),
        }, never, &mut trace);
        let before = modal_level(&trace, 30);
        assert!(before <= 8, "phase 1 should be at or below 8, was {before}");

        // Phase 2: congestion clears and 16 is now genuinely best.
        let mut trace2 = vec![];
        sim.run(&mut c, 180, |n| match n {
            0..=1 => mbps(80.0),
            2..=3 => mbps(160.0),
            4..=7 => mbps(300.0),
            8..=15 => mbps(500.0),
            _ => mbps(650.0),
        }, never, &mut trace2);

        let after = modal_level(&trace2, 60);
        assert!(
            after >= 16,
            "re-probing should have found the improved origin; still at {after}: residency {:?}",
            residency(&trace2, 60)
        );
    }

    /// MB/s, as bytes per second.
    fn mb(n: f64) -> f64 {
        n * 1_000_000.0
    }

    /// Asking a refusing origin again costs the link its `Retry-After`; with
    /// too little of the transfer left to use a yes, it is not asked.
    #[test]
    fn a_refusal_is_not_asked_again_with_too_little_left_to_gain() {
        let mut c = controller(8);
        let now = Instant::now();
        let mut committed = 0u64;
        let mut trace = vec![];
        // 18 MB/s at six, refused above six, 60 MB left: 3.3 s of transfer.
        for i in 0..(30 * 4) {
            let t = now + Duration::from_millis(250 * (i + 1));
            committed += (mb((3.0 * c.target() as f64).min(18.0)) / 4.0) as u64;
            let refused = c.target() > 6;
            c.tick(LinkSignals {
                now: t,
                committed_bytes: committed,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: refused,
                refusal: if refused { RefusalKind::Connections } else { RefusalKind::None },
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 60_000_000,
                usable: true,
                active_connections: None,
                cut_bytes: None,
                served_at_refusal: None,
            });
            trace.push(c.target());
        }
        let asks = trace.windows(2).filter(|w| w[0] <= 6 && w[1] > 6).count();
        assert_eq!(asks, 0, "asked again {asks} times with seconds to go: {trace:?}");
    }

    /// **Capacity rises (MP3 Phase B).** A path that carried 10 MB/s, each
    /// connection 3 MB/s: the knee is found near four. Then the path widens
    /// to 36 MB/s. The level's own throughput shows it (four connections now
    /// carry 12, more than the knee ever did), so the knee found on the
    /// slower path no longer holds the link back: it climbs within seconds,
    /// not when a 30 s hold happens to expire.
    #[test]
    fn a_faster_path_lifts_a_knee_found_on_the_slower_one() {
        let mut c = controller(8);
        let mut sim = Sim::new(100 * GIB);
        let mut slow = vec![];
        sim.run(&mut c, 12, |n| mb((3.0 * n as f64).min(10.0)), never, &mut slow);
        let knee = c.target();
        assert!(knee <= 8, "on the 10 MB/s path the knee is low, was {knee}");
        let mut fast = vec![];
        sim.run(&mut c, 16, |n| mb((3.0 * n as f64).min(36.0)), never, &mut fast);
        let reached = fast.iter().position(|&n| n >= 10).map(|i| i as f64 / 4.0);
        assert!(reached.is_some_and(|s| s <= 8.0), "36 MB/s needs 12 connections; reached 10 after {reached:?} s: {fast:?}");
        let last = modal_level(&fast[fast.len() - 16..], 4);
        assert!(last >= 11, "held at {last} on a 36 MB/s path: {fast:?}");
    }

    /// **The line widens during the walk down (MP3 Phase B).** Started
    /// at 8 on a 10 MB/s line where each connection takes 3 MB/s, the link
    /// walks down to save connections; the line widens to 36 MB/s in the
    /// middle of it. A step down that then loses exactly a connection's
    /// share shows the connections bind, not the line: the "knee" kept on the
    /// way down is no knee, and the link climbs.
    #[test]
    fn a_line_widening_during_the_walk_down_is_still_climbed() {
        let mut c = controller(8);
        let mut sim = Sim::new(100 * GIB);
        let mut slow = vec![];
        sim.run(&mut c, 8, |n| mb((3.0 * n as f64).min(10.0)), never, &mut slow);
        let mut fast = vec![];
        sim.run(&mut c, 30, |n| mb((3.0 * n as f64).min(36.0)), never, &mut fast);
        let reached = fast.iter().position(|&n| n >= 10).map(|i| i as f64 / 4.0);
        assert!(reached.is_some_and(|s| s <= 15.0), "reached 10 after {reached:?} s: {slow:?} | {fast:?}");
        let last = modal_level(&fast[fast.len() - 20..], 5);
        assert!(last >= 11, "held at {last}: {fast:?}");
    }

    /// **A true knee is not unsettled.** A 4 MB/s line, 1 MB/s a
    /// connection: four is the answer. Dropping a knee on a proportional
    /// loss costs at most one soft step up, then the level holds.
    #[test]
    fn a_true_knee_holds_after_a_proportional_floor() {
        let mut c = controller(8);
        let mut sim = Sim::new(100 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, |n| mb((n as f64).min(4.0)), never, &mut trace);
        let changes_late = trace[trace.len() / 2..].windows(2).filter(|w| w[0] != w[1]).count();
        assert!(changes_late <= 4, "kept moving in the second minute: {changes_late} changes: {trace:?}");
        let settled = modal_level(&trace[trace.len() / 2..], 60);
        assert!((4..=5).contains(&settled), "settled at {settled}");
    }

    /// **A lucky reference does not hide a step up's gain (MP3 Phase B).**
    /// The ramp's short window at 8 caught a burst (38 MB/s on a path where
    /// 8 connections carry 32), so 16 at 40 looked like +5 % and was turned
    /// down. Measured again on a full window, 8 carries 32: the step up had
    /// earned +25 %, and the link goes back up rather than sitting at 80 %
    /// of the path until a 30 s hold runs out.
    #[test]
    fn a_step_up_turned_down_against_a_lucky_sample_is_taken_after_all() {
        let mut c = controller(8);
        let mut sim = Sim::new(100 * GIB);
        let mut trace = vec![];
        // The first two seconds: the start-up burst, over the ramp's window.
        sim.run(&mut c, 2, |n| mb((4.75 * n as f64).min(40.0)), never, &mut trace);
        let mut later = vec![];
        sim.run(&mut c, 30, |n| mb((4.0 * n as f64).min(40.0)), never, &mut later);
        let at_ten = later.iter().position(|&n| n >= 10).map(|i| i as f64 / 4.0);
        let settled = modal_level(&later[later.len() - 40..], 10);
        assert!(settled >= 10, "held at {settled} (80 % of the path): {trace:?} | {later:?}");
        assert!(at_ten.is_some_and(|s| s <= 10.0), "back up only after {at_ten:?} s: {later:?}");
    }

    /// **Contention is not a faster path.** On an origin that slows with
    /// more connections, walking down makes every lower level faster than
    /// the one above it. That is the knee being found, not the path getting
    /// faster: no `PathFaster`, and the link settles low and stays there.
    #[test]
    fn contention_is_not_taken_for_a_faster_path() {
        let mut c = controller(8);
        let mut sim = Sim::new(100 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 90, |n| mb(8.0 / (1.0 + 0.5 * n.saturating_sub(2) as f64)), never, &mut trace);
        let faster = c.decisions().filter(|d| d.why == Why::PathFaster).count();
        assert_eq!(faster, 0, "a lower level being faster is not a faster path");
        let settled = modal_level(&trace[trace.len() / 2..], 45);
        assert!(settled <= 2, "settled at {settled}: {trace:?}");
    }

    /// **A refusal that is lifted (MP3 Phase B).** An origin refusing above
    /// four for a while, then not at all: the download asks again within
    /// seconds of the refusals ending, and climbs to what the path carries.
    #[test]
    fn a_lifted_refusal_is_found_again_within_seconds() {
        let mut c = controller(8);
        let mut sim = Sim::new(100 * GIB);
        let model = |n: usize| mb((3.0 * n as f64).min(30.0));
        let mut held = vec![];
        sim.run(&mut c, 8, model, |n| n > 4, &mut held);
        assert!(c.target() <= 4, "refused above four, at {}", c.target());
        let mut free = vec![];
        sim.run(&mut c, 24, model, never, &mut free);
        let reached = free.iter().position(|&n| n >= 8).map(|i| i as f64 / 4.0);
        assert!(reached.is_some_and(|s| s <= 12.0), "asked again only after {reached:?} s: {free:?}");
        // Earned above the old refusal: the refusal is no longer the origin's
        // answer, and is not remembered for the next download.
        assert_eq!(c.learned().and_then(|l| l.refused_above), None, "a lifted refusal is forgotten");
    }

    /// **A probe must pay for its cuts.** With little of the transfer left, no
    /// step is tried either way, though more connections would carry more:
    /// its new connections' work comes from cutting live responses short.
    /// With plenty left, the same path is climbed as before.
    #[test]
    fn no_probe_with_too_little_left_to_pay_for_it() {
        let run = |remaining: u64| {
            let mut c = controller(8);
            let now = Instant::now();
            let mut committed = 0u64;
            let mut trace = vec![];
            for i in 0..(20 * 4) {
                committed += (mb(1.5 * c.target() as f64) / 4.0) as u64;
                c.tick(LinkSignals {
                    now: now + Duration::from_millis(250 * (i + 1)),
                    committed_bytes: committed,
                    errors: 0,
                    hard_at_level: 0,
                    unanswered: 0,
                    unanswered_at_level: 0,
                    throttled: false,
                    refusal: RefusalKind::None,
                    disk: DiskPressure::Normal,
                    disk_bound: false,
                    remaining_bytes: remaining,
                    usable: true,
                    active_connections: None,
                    cut_bytes: None,
                    served_at_refusal: None,
                });
                trace.push(c.target());
            }
            trace
        };
        // 40 MB left at 12 MB/s: 3.3 s, under the 5 s a probe needs.
        let short = run(40_000_000);
        assert!(short.iter().all(|&n| n == 8), "held where it was: {short:?}");
        // 400 MB left: the climb goes on.
        let long = run(400_000_000);
        assert!(long.iter().any(|&n| n > 8), "climbed: {long:?}");
    }

    /// **c15: a step whose cuts are cheap needs only time in proportion to
    /// them.** B7's line: connections of 6 MB/s on a 60 MB/s line, judged at
    /// 8 with about 3.5 s left, under the 5 s `probe_payback`. A cut priced
    /// at 200 KB (HTTP/1.1, 6 MB/s over 35 ms) makes the step to 16 cost
    /// 0.03 s: it is taken and kept (60 MB/s against 48). With the cost
    /// unknown (HTTP/2), cuts too dear (4 MB each), or a refusal remembered
    /// from an earlier download, the link holds 8 as before.
    #[test]
    fn a_step_with_cheap_cuts_is_taken_with_less_than_the_payback_left() {
        let run = |cut: Option<u64>, seeded_refusal: bool| {
            let mut c = controller(8);
            let now = Instant::now();
            if seeded_refusal {
                c.seed_ceiling(32, now);
            }
            let mut committed = 0u64;
            let mut remaining = 220_000_000u64;
            let mut trace = vec![];
            // 3.5 s: past the step's full-window judgement (a gain short of
            // proportion is measured on to the full window), short of the tail.
            for i in 0..14 {
                let bytes = (mb((6.0 * c.target() as f64).min(60.0)) / 4.0) as u64;
                committed += bytes;
                remaining = remaining.saturating_sub(bytes);
                c.tick(LinkSignals {
                    now: now + Duration::from_millis(250 * (i + 1)),
                    committed_bytes: committed,
                    errors: 0,
                    hard_at_level: 0,
                    unanswered: 0,
                    unanswered_at_level: 0,
                    throttled: false,
                    refusal: RefusalKind::None,
                    disk: DiskPressure::Normal,
                    disk_bound: false,
                    remaining_bytes: remaining,
                    usable: true,
                    active_connections: None,
                    cut_bytes: cut,
                    served_at_refusal: None,
                });
                trace.push(c.target());
            }
            (trace, c)
        };
        let (cheap, c) = run(Some(200_000), false);
        assert_eq!(cheap.last(), Some(&16), "climbed to the line and kept it: {cheap:?}");
        assert_eq!(c.high_water(), 16, "16 earned its place: {cheap:?}");
        for (what, cut, seeded) in [("unknown", None, false), ("dear", Some(4_000_000), false), ("refused", Some(200_000), true)] {
            let (trace, _) = run(cut, seeded);
            assert!(trace.iter().all(|&n| n == 8), "{what}: held where it was: {trace:?}");
        }
    }

    /// **A refusal that stays.** The origin always refuses above six: it is
    /// asked again, each time after twice as long, never every few seconds.
    #[test]
    fn a_lasting_refusal_is_asked_again_ever_more_rarely() {
        let mut c = controller(8);
        let mut sim = Sim::new(100 * GIB);
        let asked = std::cell::RefCell::new(Vec::new());
        let mut trace = vec![];
        let mut t = 0usize;
        sim.run(
            &mut c,
            300,
            |n| mb((3.0 * n as f64).min(40.0)),
            |n| {
                t += 1;
                let refused = n > 6;
                if refused && asked.borrow().last().is_none_or(|&l: &usize| t - l > 4) {
                    asked.borrow_mut().push(t);
                }
                refused
            },
            &mut trace,
        );
        let asked = asked.into_inner();
        let gaps: Vec<f64> = asked.windows(2).map(|w| (w[1] - w[0]) as f64 / 4.0).collect();
        assert!(asked.len() <= 8, "asked {} times in 300 s: gaps {gaps:?}", asked.len());
        assert!(gaps.windows(2).all(|g| g[1] >= g[0] * 1.5), "gaps must grow: {gaps:?}");
        assert!(modal_level(&trace, 300) == 6, "held at the origin's answer");
    }

    /// Run with a real link's lag: when the target drops, connections already
    /// mid-response keep running for `drain`, and throughput follows the
    /// connections actually running, not the target.
    fn run_lagged(
        c: &mut ConnectionController,
        secs: u64,
        drain: Duration,
        report_active: bool,
        model: impl Fn(usize) -> f64,
    ) -> Vec<usize> {
        let dt = Duration::from_millis(250);
        let mut now = Instant::now();
        let mut committed = 0u64;
        let mut active = c.target();
        let mut lowered_at: Option<Instant> = None;
        let mut trace = vec![];
        for _ in 0..(secs * 4) {
            let target = c.target();
            if target > active {
                active = target; // opening is quick
                lowered_at = None;
            } else if target < active {
                let since = *lowered_at.get_or_insert(now);
                if now.saturating_duration_since(since) >= drain {
                    active = target;
                    lowered_at = None;
                }
            }
            committed += (model(active) * dt.as_secs_f64()) as u64;
            now += dt;
            c.tick(LinkSignals {
                now,
                committed_bytes: committed,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 10 * GIB,
                usable: true,
                active_connections: report_active.then_some(active),
                cut_bytes: None,
                served_at_refusal: None,
            });
            trace.push(c.target());
        }
        trace
    }

    /// **The known 2-vs-4 defect, at its root.** Lowering the target does not
    /// close connections that are mid-response, so for a while the link still
    /// runs the old level. A controller that measures during that time judges
    /// "2" on 4 or 8 connections' throughput, finds it no better, records a
    /// floor at 4 and stays there — with 2 nearly twice as fast.
    ///
    /// The drain here is longer than an observation window, which is what the
    /// real session showed before workers learned to stand down mid-lease.
    #[test]
    fn b2_a_level_is_judged_only_once_it_is_actually_running() {
        let model = |n: usize| match n {
            0..=1 => mbps(120.0),
            2 => mbps(200.0),
            3 => mbps(150.0),
            4 => mbps(105.0),
            _ => mbps(60.0),
        };
        let mut c = controller(4);
        let trace = run_lagged(&mut c, 60, Duration::from_millis(2500), true, model);
        let modal = modal_level(&trace, 30);
        assert!(
            modal <= 2,
            "should have reached and kept the faster level 2, lived at {modal}: residency {:?}",
            residency(&trace, 30)
        );
    }

    /// **A step down that cuts nothing measures nothing (c13).** Since c12 a
    /// connection asks once for its whole share, so a level lowered after the
    /// response keeps every connection it had, often to the end of the
    /// download. The level fallen back to is then measured with the rejected
    /// level's connections, and the two samples differ only by what changed
    /// between them: here a line slowly losing capacity (other traffic
    /// joining it), on a real link its noise. The rejected level won that
    /// comparison (`Remeasured`) and the next step went higher: three times
    /// in 25 s here, 8 → 16 → 24 → 32 (the cap), and 8 → 54 on a 1 MiB/s
    /// link (TEST-FIXES.md, source_refresh j). A window with more
    /// connections running than its level decides nothing upward.
    #[test]
    fn a_level_fallen_back_to_while_its_old_connections_run_on_does_not_climb() {
        let mut c = controller(8);
        let dt = Duration::from_millis(250);
        let mut now = Instant::now();
        let mut committed = 0u64;
        let mut active = c.target();
        let mut trace = vec![];
        for i in 0..(25 * 4) {
            // Whole shares: a new level's connections open at once, and no
            // connection stands down before the end.
            active = active.max(c.target());
            let line = mb(12.0) * (1.0 - i as f64 / 4.0 / 40.0);
            committed += ((active as f64 * mb(3.0)).min(line) * dt.as_secs_f64()) as u64;
            now += dt;
            c.tick(LinkSignals {
                now,
                committed_bytes: committed,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 10 * GIB,
                usable: true,
                active_connections: Some(active),
                cut_bytes: None,
                served_at_refusal: None,
            });
            trace.push(c.target());
        }
        let up_again = c.decisions().filter(|d| d.why == Why::Remeasured && d.to > d.from).count();
        assert_eq!(up_again, 0, "a crowded window took a rejected level back: {trace:?}");
        assert!(active <= 16, "climbed past the first level that bought nothing: {active} connections, {trace:?}");
    }

    /// **c14. The climb's next step, for a request to leave room for.**
    /// While the first climb is on, each step that pays doubles the level:
    /// what a request asks now leaves room for those connections, which then
    /// start on free bytes instead of cutting live responses. Once the climb
    /// ends at a knee there is no room to leave, nor on a paced origin (one
    /// connection a step, each request waiting for its pace), nor past what
    /// the bytes left can use.
    #[test]
    fn the_climb_leaves_room_for_its_next_step_until_it_ends() {
        let mut c = controller(8);
        let mut now = Instant::now();
        assert_eq!(c.climb_room(10 * GIB, 0.0, now), 8, "8 → 16 is the first step");
        // 40 MB left at the 12 MB/s the link carries: 3.3 s, too little for
        // a step to pay back its probe.
        assert_eq!(c.climb_room(40_000_000, mb(12.0), now), 0);
        // A line that binds at 12 MB/s, 1.2 MB/s a connection: 8 → 16 earns
        // a quarter, not in proportion, and 16 is held as the knee.
        let dt = Duration::from_millis(250);
        let mut committed = 0u64;
        let mut rooms = vec![];
        for _ in 0..(20 * 4) {
            let active = c.target();
            committed += ((active as f64 * mb(1.2)).min(mb(12.0)) * dt.as_secs_f64()) as u64;
            now += dt;
            c.tick(LinkSignals {
                now,
                committed_bytes: committed,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 10 * GIB,
                usable: true,
                active_connections: Some(active),
                cut_bytes: None,
                served_at_refusal: None,
            });
            rooms.push((c.target(), c.climb_room(10 * GIB, mb(9.6), now)));
        }
        assert!(rooms.iter().any(|&(level, room)| level == 16 && room == 16), "at 16, still climbing, the next step is 32: {rooms:?}");
        assert_eq!(c.state(), ControlState::Hold, "the knee is held: {rooms:?}");
        assert_eq!(c.climb_room(10 * GIB, mb(12.0), now), 0, "a held level leaves no room");
        // Paced: each request waits for the pace, so none is asked for room.
        let mut p = controller(8);
        p.seed_paced(now);
        assert_eq!(p.climb_room(10 * GIB, 0.0, now), 0);
        // 12 MiB left at 1 MiB segments: the step could add 4, not 8.
        assert_eq!(controller(8).climb_room(12 * MIB, 0.0, now), 4);
    }

    /// **Hysteresis.** A 2 % difference is noise, and noise must not buy
    /// sockets: the level should not keep climbing for it.
    #[test]
    fn noise_sized_gains_do_not_buy_connections() {
        // Each doubling is worth 2 %, far below min_gain.
        let model = |n: usize| mbps(200.0) * (1.0 + 0.02 * (n as f64).log2());
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, model, never, &mut trace);
        let modal = modal_level(&trace, 60);
        assert!(
            modal <= 4,
            "2 % per doubling is not worth more sockets; sat at {modal}: residency {:?}",
            residency(&trace, 60)
        );
    }
    /// **8.1** One healthy link is not held at 32 when every step keeps
    /// paying: it may use the whole per-download budget of 64.
    #[test]
    fn one_link_may_climb_to_the_whole_budget_when_it_pays() {
        let limits = ConnectionLimits::default().sanitised();
        assert_eq!(limits.per_interface, 64);
        let mut c = ConnectionController::new(8, limits.per_interface, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, |n| n as f64 * 1_000_000.0, never, &mut trace);
        assert!(trace.iter().any(|&n| n > 32), "never went past 32: {trace:?}");
        assert!(trace.iter().all(|&n| n <= 64));
        // And it is still earned: where more stops paying, it does not climb.
        let mut c = ConnectionController::new(8, limits.per_interface, ControllerConfig::default());
        let mut trace = vec![];
        sim.run(&mut c, 120, |n| n.min(12) as f64 * 1_000_000.0, never, &mut trace);
        assert!(modal_level(&trace, 60) <= 16, "residency {:?}", residency(&trace, 60));
    }

    /// **8.3/8.4** What the controller found is reported as the fewest
    /// connections within `min_gain` of the best level, and a later
    /// download starts there instead of climbing again — bounded by what the
    /// file can use and never above 64.
    #[test]
    fn the_useful_level_is_learned_and_becomes_the_next_start() {
        let mut c = ConnectionController::new(4, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        // Saturates at 16.
        sim.run(&mut c, 90, |n| n.min(16) as f64 * 1_000_000.0, never, &mut trace);
        let l = c.learned().expect("levels were judged");
        assert!((12..=16).contains(&l.connections), "{l:?}");
        assert!(l.levels_judged >= 2 && l.best_bps > 15_000_000.0, "{l:?}");
        assert!(ConnectionController::fixed(8).learned().is_none(), "a fixed level learns nothing");

        // The next download starts at the learned level...
        assert_eq!(initial_connections_learned(4 * GIB, 1, Some(l.connections), MIB), l.connections);
        // ...but never above what the file can use, nor for a small file, nor above 64.
        assert_eq!(initial_connections_learned(6 * MIB, 1, Some(24), MIB), 6);
        assert_eq!(initial_connections_learned(MIB, 1, Some(24), MIB), 1);
        assert_eq!(initial_connections_learned(40 * GIB, 1, Some(500), MIB), 64);
        // A learned low level is honoured too, and no hint means size-based.
        assert_eq!(initial_connections_learned(4 * GIB, 1, Some(2), MIB), 2);
        assert_eq!(initial_connections_learned(4 * GIB, 1, None, MIB), initial_connections(4 * GIB, 1));

        // Starting at the learned level reaches the saturation point sooner.
        let reach = |start: usize| {
            let mut c = ConnectionController::new(start, 64, ControllerConfig::default());
            let mut sim = Sim::new(10 * GIB);
            let mut trace = vec![];
            sim.run(&mut c, 60, |n| n.min(16) as f64 * 1_000_000.0, never, &mut trace);
            trace.iter().position(|&n| n >= 12).unwrap_or(usize::MAX)
        };
        assert!(reach(l.connections) < reach(initial_connections(4 * GIB, 1)), "a learned start must converge faster");
    }

    /// **8.2** A budget shared by two links follows their useful capacity,
    /// not an even split.
    #[test]
    fn a_shared_budget_follows_useful_capacity_not_an_even_split() {
        let got = allocate_budget(&[(64, 80.0), (64, 20.0)], 64);
        assert_eq!(got.iter().sum::<usize>(), 64);
        assert!(got[0] >= 50 && got[1] >= 1 && got[1] <= 14, "{got:?}");
    }
    /// **8.3 Faster convergence.** An origin that pays for every connection
    /// is climbed by doubling on short windows: 64 within a few seconds, where
    /// two-second windows and +50 % steps above 16 took four times as long.
    #[test]
    fn a_proportional_origin_is_ramped_to_the_limit_quickly() {
        let mut c = ConnectionController::new(4, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 8, |n| n as f64 * 4_000_000.0, never, &mut trace);
        let at = trace.iter().position(|&n| n == 64).map(|i| (i + 1) as f64 / 4.0);
        assert!(at.is_some_and(|t| t <= 6.0), "reached 64 at {at:?}s: {trace:?}");
    }

    /// A link whose new connections earn their speed as TCP does: each
    /// starts at 24 KiB/s and doubles every 250 ms to `cap` bytes/s, and
    /// together they never exceed `line`. Ticks every 250 ms, as the other
    /// simulations here; returns the level each tick.
    fn run_slow_start(c: &mut ConnectionController, secs: u64, cap: f64, line: f64) -> Vec<usize> {
        let dt = Duration::from_millis(250);
        let mut now = Instant::now();
        let mut committed = 0u64;
        let mut ages: Vec<f64> = vec![2.0; c.target()];
        let mut trace = vec![];
        for _ in 0..(secs * 4) {
            let target = c.target();
            while ages.len() < target {
                ages.push(0.0);
            }
            ages.truncate(target);
            let own: f64 = ages.iter().map(|a| (24.0 * 1024.0 * 2f64.powf(a / 0.25)).min(cap)).sum();
            committed += (own.min(line) * dt.as_secs_f64()) as u64;
            for a in &mut ages {
                *a += dt.as_secs_f64();
            }
            now += dt;
            c.tick(LinkSignals {
                now,
                committed_bytes: committed,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 10 * GIB,
                usable: true,
                active_connections: Some(target),
                cut_bytes: None,
                served_at_refusal: None,
            });
            trace.push(c.target());
        }
        trace
    }

    /// **75 B2.** A step whose new connections are still in their slow start
    /// at the ramp window looks short of proportional there and proportional
    /// at the full window. The ramp used to end at the first look anyway,
    /// and the climb went on in two-second half steps (the slow-start fixture
    /// held 36 against 64, 12.4 s against 9.2 s; n74b B2 held 16 while IDM
    /// took 25-31). It goes on ramping now, by half from such a level.
    #[test]
    fn a_step_still_in_its_slow_start_does_not_end_the_ramp() {
        let mut c = ConnectionController::new(8, 64, ControllerConfig::default());
        let trace = run_slow_start(&mut c, 12, 384.0 * 1024.0, f64::INFINITY);
        let at = |n: usize| trace.iter().position(|&l| l >= n).map(|i| (i + 1) as f64 / 4.0);
        assert!(at(48).is_some_and(|t| t <= 9.0), "48 at {:?}s, 32 at {:?}s: {trace:?}", at(48), at(32));
    }

    /// ... and a real knee is still found under slow start: a line that
    /// binds at 16 connections is not climbed past one half step.
    #[test]
    fn a_slow_start_does_not_carry_the_ramp_past_a_knee() {
        let mut c = ConnectionController::new(8, 64, ControllerConfig::default());
        let trace = run_slow_start(&mut c, 30, 384.0 * 1024.0, 16.0 * 384.0 * 1024.0);
        let peak = trace.iter().copied().max().unwrap_or(0);
        assert!(peak <= 24, "peak {peak}: {trace:?}");
        assert!(modal_level(&trace, 20) >= 12 && modal_level(&trace, 20) <= 24, "{:?}", residency(&trace, 20));
    }

    /// The ramp ends at the knee: past it the ladder and full window apply,
    /// and a saturated link is not flapped.
    #[test]
    fn the_ramp_ends_at_the_knee() {
        let mut c = ConnectionController::new(4, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 120, |n| n.min(20) as f64 * 4_000_000.0, never, &mut trace);
        let last_minute = &trace[trace.len() - 240..];
        let changes = last_minute.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(changes <= 4, "{changes} changes in the last minute: {last_minute:?}");
        assert!(modal_level(&trace, 60) >= 16 && modal_level(&trace, 60) <= 32, "{:?}", residency(&trace, 60));
    }

    /// A link too slow to commit `ramp_min_bytes` in a short window is judged
    /// on the full window, exactly as before the ramp existed.
    #[test]
    fn a_slow_link_is_not_judged_on_a_short_noisy_sample() {
        let mut c = ConnectionController::new(2, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        // 2 connections at 150 kB/s each: 300 kB/s, far below 1 MiB per 0.7 s.
        sim.run(&mut c, 4, |n| n as f64 * 150_000.0, never, &mut trace);
        let first_change = trace.windows(2).position(|w| w[0] != w[1]).map(|i| (i + 1) as f64 / 4.0);
        assert!(first_change.is_none_or(|t| t >= 2.0), "changed at {first_change:?}s: {trace:?}");
    }

    /// A uniform draw in `[0, 1)` for tick `i` of a run (SplitMix64).
    fn draw(i: u64) -> f64 {
        let mut z = i.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// The reported download's shape: 0.4 MiB/s per connection up to a 9 MiB/s
    /// origin cap (best from 23 connections), the rate moving by up to ±35 %
    /// every 250 ms. Returns the level trace and the mean throughput the
    /// chosen levels really deliver (without the noise).
    fn noisy_run(cfg: ControllerConfig, secs: u64) -> (Vec<usize>, f64) {
        let capacity = |n: usize| (n as f64 * 0.4 * MIB as f64).min(9.0 * MIB as f64);
        let tick = std::cell::Cell::new(0u64);
        let mut c = ConnectionController::new(8, 64, cfg);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(
            &mut c,
            secs,
            |n| {
                let i = tick.get();
                tick.set(i + 1);
                capacity(n) * (1.0 + 0.35 * (2.0 * draw(i) - 1.0))
            },
            never,
            &mut trace,
        );
        let delivered = trace.iter().map(|&n| capacity(n)).sum::<f64>() / trace.len() as f64;
        (trace, delivered)
    }

    /// The rules before the noise rule: a single window decides, whatever its
    /// spread.
    fn noise_blind() -> ControllerConfig {
        ControllerConfig { noise_z: 0.0, material_change: f64::INFINITY, ..ControllerConfig::default() }
    }

    /// On a noisy origin, noise is not taken for a gain or a loss. The rules
    /// blind to noise read one bad window at a higher level as contention and
    /// halved (48 → 16, 36 → 12), costing seconds at a third of the speed each
    /// time; aware of it, the link never drops to a level that cannot carry
    /// the origin, delivers at least as much, and probes less often as the
    /// same answer repeats.
    #[test]
    fn noise_is_not_taken_for_a_gain_or_a_loss() {
        let secs = 300;
        let (blind, blind_delivered) = noisy_run(noise_blind(), secs);
        let (aware, aware_delivered) = noisy_run(ControllerConfig::default(), secs);
        // A level carries the origin from 23 connections (0.4 MiB/s each up
        // to 9 MiB/s); below 18 it loses a fifth or more.
        let starved = |t: &[usize]| t[120..].iter().filter(|&&n| n < 18).count();
        eprintln!(
            "blind: {} ticks starved, delivers {:.2} MiB/s; aware: {} ticks starved, delivers {:.2} MiB/s",
            starved(&blind),
            blind_delivered / MIB as f64,
            starved(&aware),
            aware_delivered / MIB as f64
        );
        // Holding a proven level is a second line of defence: even judgments
        // blind to noise no longer starve the link, because a proven level is
        // never probed downward. (Before Hold, the blind rules starved it for
        // 24 of 1,080 ticks here.)
        assert_eq!(starved(&blind), 0, "{:?}", residency(&blind, secs as usize));
        assert_eq!(starved(&aware), 0, "{:?}", residency(&aware, secs as usize));
        assert!(aware_delivered >= blind_delivered, "aware {aware_delivered} vs blind {blind_delivered}");
        // Settled: at least 90 % of the time at a level that carries 90 % of
        // what the origin gives.
        let good = aware.iter().filter(|&&n| n as f64 * 0.4 >= 9.0 * 0.9).count();
        assert!(good * 100 / aware.len() >= 90, "{good} of {} ticks at a good level: {:?}", aware.len(), residency(&aware, secs as usize));
        // Probes get rarer: the last minute moves at most twice.
        let last = &aware[aware.len() - 240..];
        assert!(last.windows(2).filter(|w| w[0] != w[1]).count() <= 4, "{last:?}");
    }

    /// A real change still gets through the noise: an origin that doubles its
    /// capacity is climbed to, although its rate jumps around as much as ever.
    #[test]
    fn a_real_change_still_shows_through_the_noise() {
        let tick = std::cell::Cell::new(0u64);
        let capacity = |n: usize, t: u64| {
            let cap = if t < 4 * 90 { 9.0 } else { 18.0 };
            (n as f64 * 0.4 * MIB as f64).min(cap * MIB as f64)
        };
        let mut c = ConnectionController::new(8, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(
            &mut c,
            300,
            |n| {
                let i = tick.get();
                tick.set(i + 1);
                capacity(n, i) * (1.0 + 0.35 * (2.0 * draw(i) - 1.0))
            },
            never,
            &mut trace,
        );
        let late = modal_level(&trace, 60);
        assert!(late as f64 * 0.4 >= 18.0 * 0.85, "after the origin doubled it sits at {late}: {:?}", residency(&trace, 60));
    }

    // ── Discovery, hold, recovery, backoff: the acceptance gates ────────────

    /// The reported line: 80 Mbps (10 MB/s), no single connection able to fill
    /// it (0.75 MB/s each, so 14 are needed), the rate moving ±25 % every
    /// 250 ms. Returns the level trace and the throughput each level really
    /// carries (without the noise), per tick.
    fn eighty_mbps_run(secs: u64) -> (Vec<usize>, Vec<f64>, ConnectionController) {
        let capacity = |n: usize| (n as f64 * 750_000.0).min(10_000_000.0);
        let tick = std::cell::Cell::new(0u64);
        let mut c = ConnectionController::new(8, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(
            &mut c,
            secs,
            |n| {
                let i = tick.get();
                tick.set(i + 1);
                capacity(n) * (1.0 + 0.25 * (2.0 * draw(i + 7) - 1.0))
            },
            never,
            &mut trace,
        );
        let carried = trace.iter().map(|&n| capacity(n)).collect();
        (trace, carried, c)
    }

    /// **Ramp fast, hold hard.** 90 % of the ceiling within a few seconds;
    /// from the first hold on, the level never falls below the held one (a
    /// failed probe up returns to it, never under it), and probes above it
    /// are never closer together than `ceiling_hold`: no oscillation, and no
    /// change that costs throughput.
    #[test]
    fn the_ceiling_is_reached_fast_and_then_held() {
        let (trace, carried, c) = eighty_mbps_run(300);
        let t90 = carried.iter().position(|&b| b >= 9_000_000.0).expect("reaches 90 % of the ceiling");
        assert!(t90 <= 4 * 5, "90 % of the ceiling after {} s: {trace:?}", t90 as f64 / 4.0);
        let floor = *trace[t90..].iter().min().unwrap();
        assert!(floor as f64 * 750_000.0 >= 9_000_000.0, "fell to {floor} after reaching the ceiling: {trace:?}");
        let log: Vec<ControlRecord> = c.decisions().copied().collect();
        let first_hold = log.iter().find(|d| d.why == Why::HoldNearBest).expect("holds");
        let held = first_hold.to;
        let since = log.iter().filter(|d| d.at >= first_hold.at);
        assert!(since.clone().all(|d| d.to >= held), "went below the held level {held}: {:?}", log.iter().map(|d| (d.why, d.from, d.to)).collect::<Vec<_>>());
        let probes: Vec<Instant> = since.filter(|d| d.why == Why::HeadroomProbe).map(|d| d.at).collect();
        assert!(
            probes.windows(2).all(|w| w[1].saturating_duration_since(w[0]) >= ControllerConfig::default().ceiling_hold),
            "headroom probes closer than the hold: {:?}",
            log.iter().map(|d| (d.why, d.from, d.to)).collect::<Vec<_>>()
        );
        assert!(!log.iter().any(|d| matches!(d.why, Why::Throttled | Why::Errors | Why::DiskPressure)));
        assert_eq!(c.state(), ControlState::Hold);
        assert!(c.high_water() >= 14 && c.best_stable_bps().is_some_and(|b| b > 8_000_000.0), "{:?} {:?}", c.high_water(), c.best_stable_bps());
    }

    /// Hold state, then windows at half speed with no pressure signal: noise
    /// or the path, not the level. The level stays, and the dip is logged as
    /// ignored rather than acted on.
    #[test]
    fn a_dip_never_cuts_a_proven_level() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        let model = |n: usize| (n as f64 * 750_000.0).min(10_000_000.0);
        sim.run(&mut c, 30, model, never, &mut trace);
        assert_eq!(c.state(), ControlState::Hold, "{trace:?}");
        let held = c.target();
        // One window at half speed, then two more (a longer outage).
        let mut dip = vec![];
        sim.run(&mut c, 2, |n| model(n) * 0.5, never, &mut dip);
        assert!(dip.iter().all(|&n| n >= held), "one bad window cut the level: {dip:?}");
        sim.run(&mut c, 6, |n| model(n) * 0.5, never, &mut dip);
        assert!(dip.iter().all(|&n| n >= held), "a sustained dip cut the level: {dip:?}");
        assert!(c.decisions().any(|d| d.why == Why::IgnoreDip), "{:?}", c.decisions().map(|d| d.why).collect::<Vec<_>>());
    }

    /// Throttling: a quarter fewer per event, never half at once, and the
    /// level a throttle forced is held rather than probed further down.
    #[test]
    fn throttling_steps_down_by_a_quarter() {
        let mut c = controller(16);
        let now = Instant::now();
        let tick = |c: &mut ConnectionController, ms: u64, throttled: bool| {
            c.tick(LinkSignals {
                now: now + Duration::from_millis(ms),
                committed_bytes: ms * 10_000,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled,
                refusal: if throttled { RefusalKind::Connections } else { RefusalKind::None },
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: GIB,
                usable: true,
                active_connections: None,
                cut_bytes: None,
                served_at_refusal: None,
            })
        };
        tick(&mut c, 0, false);
        let d = tick(&mut c, 250, true);
        assert!(matches!(d, Decision::Change { from: 16, to: 12, reason: ChangeReason::Throttled }), "{d:?}");
        // Fewer *requests*: the responses already granted are read to their
        // end (RC2), the link sends nothing new until the deadline passes.
        assert_eq!(c.stand_down(), StandDown::AfterResponse, "granted responses are not thrown away");
        // The same burst (within a settle period) is one event.
        assert_eq!(tick(&mut c, 400, true), Decision::Hold);
        // Still throttled a settle period later: another quarter.
        let d = tick(&mut c, 800, true);
        assert!(matches!(d, Decision::Change { from: 12, to: 9, .. }), "{d:?}");
    }

    /// Recovery: an origin that throttles for a while and then stops. The
    /// level proven before the throttling comes back in one step once the
    /// freeze and ceiling have passed, not by climbing the ladder again.
    #[test]
    fn the_high_water_level_is_restored_in_one_step_after_pressure() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        let model = |n: usize| n.min(16) as f64 * 1_000_000.0;
        sim.run(&mut c, 20, model, never, &mut trace);
        let proven = c.high_water();
        assert!(proven >= 16, "{trace:?}");
        // Throttled above 8 for ten seconds.
        let mut pressured = vec![];
        sim.run(&mut c, 10, model, |n| n > 8, &mut pressured);
        assert!(c.target() <= 8, "{pressured:?}");
        let low = c.target();
        // Then no more pressure: back to the proven level in one step.
        let mut after = vec![];
        sim.run(&mut c, 60, model, never, &mut after);
        let first_up = after.windows(2).find(|w| w[1] > w[0]).expect("recovers");
        assert_eq!((first_up[0], first_up[1]), (low, proven), "one step back to the proven level: {after:?}");
        assert!(c.decisions().any(|d| d.why == Why::Recovered), "{:?}", c.decisions().map(|d| d.why).collect::<Vec<_>>());
    }

    /// A knee between the ladder's levels: best at 6 (2 MB/s each up to
    /// 12 MB/s, 8 % less for every connection above that). From the
    /// size-based start of 8 the search jumps to 4, finds it worse, and
    /// bisects to 6 instead of settling back on 8.
    #[test]
    fn a_knee_between_ladder_levels_is_found_by_bisecting() {
        let model = |n: usize| {
            let n = n as f64;
            if n <= 6.0 { n * 2_000_000.0 } else { 12_000_000.0 / (1.0 + 0.08 * (n - 6.0)) }
        };
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 60, model, never, &mut trace);
        assert_eq!(modal_level(&trace, 40), 6, "residency {:?}: {trace:?}", residency(&trace, 40));
    }

    /// How connections leave follows the reason: a failed probe up and a
    /// refusal let them finish their response (the connection stays warm);
    /// errors and a probe down that must be measured on the lower level cut
    /// them at once.
    #[test]
    fn connections_leave_warm_unless_something_needs_relief() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        // Saturates at 8: the probe to 16 buys nothing and reverts. Checked
        // at the tick it happens (a step down from the unproven start of 8
        // follows, and that one is immediate).
        for _ in 0..40 {
            sim.run(&mut c, 0, |n| n.min(8) as f64 * 1_000_000.0, never, &mut trace);
            let d = {
                sim.now += Duration::from_millis(250);
                sim.committed += (c.target().min(8) as f64 * 250_000.0) as u64;
                c.tick(LinkSignals {
                    now: sim.now,
                    committed_bytes: sim.committed,
                    errors: 0,
                    hard_at_level: 0,
                    unanswered: 0,
                    unanswered_at_level: 0,
                    throttled: false,
                    refusal: RefusalKind::None,
                    disk: DiskPressure::Normal,
                    disk_bound: false,
                    remaining_bytes: GIB,
                    usable: true,
                    active_connections: None,
                    cut_bytes: None,
                    served_at_refusal: None,
                })
            };
            if let Decision::Change { reason: ChangeReason::NoGain, from, to } = d {
                assert_eq!((from, to), (16, 8));
                assert_eq!(c.stand_down(), StandDown::AfterResponse, "a failed probe up leaves warm");
                break;
            }
        }
        assert!(c.decisions().any(|d| d.why == Why::KneeFound), "{:?}", c.decisions().map(|d| d.why).collect::<Vec<_>>());
        let d = c.tick(LinkSignals {
            now: sim.now + Duration::from_secs(1),
            committed_bytes: sim.committed,
            errors: 0,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: true,
            refusal: RefusalKind::Connections,
            disk: DiskPressure::Normal,
            disk_bound: false,
            remaining_bytes: GIB,
            usable: true,
            active_connections: None,
            cut_bytes: None,
            served_at_refusal: None,
        });
        assert!(matches!(d, Decision::Change { reason: ChangeReason::Throttled, .. }), "{d:?}");
        // A refusal stops new requests (the link parks for its deadline); the
        // granted responses finish (RC2).
        assert_eq!(c.stand_down(), StandDown::AfterResponse);
    }

    /// A refusal is remembered as the level the origin was still serving.
    #[test]
    fn what_a_controller_learned_includes_the_level_an_origin_refused_above() {
        // An origin that takes four: more draws a refusal.
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 20, |n| n.min(4) as f64 * 3_000_000.0, |n| n > 4, &mut trace);
        assert!(trace.iter().any(|&n| n > 4), "the scenario needs a refused step up: {trace:?}");
        assert_eq!(c.learned().expect("a refusal is an answer").refused_above, Some(4), "{trace:?}");
        // An origin that never refused leaves nothing of the kind.
        let mut quiet = controller(4);
        sim.run(&mut quiet, 20, |n| n.min(24) as f64 * 2_000_000.0, never, &mut trace);
        assert_eq!(quiet.learned().unwrap().refused_above, None);
    }

    /// A remembered refusal holds a new link under it, as a refusal of its
    /// own would: no step above it for the throttle hold, none below it,
    /// and after the hold it may ask again.
    #[test]
    fn a_seeded_ceiling_starts_and_holds_a_link_under_a_remembered_refusal() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        c.seed_ceiling(4, sim.now);
        assert_eq!(c.target(), 4, "starts no higher");
        let mut trace = vec![];
        // Every connection would help, as it did before the origin refused:
        // only the remembered answer holds the level.
        let hold = ControllerConfig::default().throttle_hold.as_secs();
        sim.run(&mut c, hold - 1, |n| n as f64 * 2_000_000.0, never, &mut trace);
        assert!(trace.iter().all(|&n| n == 4), "{trace:?}");
        sim.run(&mut c, 20, |n| n as f64 * 2_000_000.0, never, &mut trace);
        assert!(c.target() > 4, "{trace:?}");
        // A start below it is a start, not a cap: it climbs to the ceiling.
        let mut low = controller(2);
        let mut sim = Sim::new(10 * GIB);
        low.seed_ceiling(4, sim.now);
        let mut trace = vec![];
        // Within the hold: the climb stops at the remembered level.
        sim.run(&mut low, hold - 1, |n| n as f64 * 2_000_000.0, never, &mut trace);
        assert_eq!(trace.iter().max(), Some(&4), "{trace:?}");
    }

    /// A learned level from an origin that refused before is held as a knee:
    /// where an unseeded start of 16 doubles to 32 (hexaqa's 429s, B2), the
    /// held one climbs a quarter at a time.
    #[test]
    fn a_held_learned_level_climbs_a_quarter_at_a_time_not_by_doubling() {
        let every = |n: usize| n as f64 * 2_000_000.0;
        let ups = |trace: &[usize]| trace.windows(2).filter(|w| w[1] > w[0]).map(|w| (w[0], w[1])).collect::<Vec<_>>();
        let mut seeded = controller(16);
        let mut sim = Sim::new(10 * GIB);
        seeded.seed_learned(16, sim.now);
        let mut trace = vec![];
        sim.run(&mut seeded, 30, every, never, &mut trace);
        let steps = ups(&trace);
        assert_eq!(steps.first(), Some(&(16, 20)), "{trace:?}");
        assert!(steps.iter().all(|&(a, b)| b - a <= (a / 4).max(1)), "{trace:?}");
        let mut ramp = controller(16);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut ramp, 30, every, never, &mut trace);
        assert_eq!(ups(&trace).first(), Some(&(16, 32)), "unseeded, the ramp doubles: {trace:?}");
    }

    /// With less of the transfer left than a refusal's `Retry-After` and
    /// the step's judging would take, the held level carries the rest: no
    /// step above it, and no efficiency step down either.
    #[test]
    fn a_held_learned_level_takes_no_step_it_cannot_repay() {
        for per_connection in [6_250_000.0, 100_000_000.0] {
            let mut c = controller(16);
            let mut sim = Sim::new(GIB);
            c.seed_learned(16, sim.now);
            let mut trace = vec![];
            // 100 MB/s at 16: about 10.7 s to go, under `learned_probe_left`
            // but over `probe_payback`; 1.6 GB/s: under both.
            sim.run(&mut c, 20, |n| n as f64 * per_connection, never, &mut trace);
            assert!(trace.iter().all(|&n| n == 16), "{per_connection}: {trace:?}");
        }
    }

    /// A climb that starts under the held level (here, after a coordinator
    /// budget) stops at it instead of doubling past it.
    #[test]
    fn a_climb_from_under_a_held_learned_level_stops_at_it() {
        let mut c = controller(16);
        let mut sim = Sim::new(10 * GIB);
        c.seed_learned(16, sim.now);
        c.set_budget(Some(10), sim.now);
        let mut trace = vec![];
        sim.run(&mut c, 10, |n| n as f64 * 2_000_000.0, never, &mut trace);
        c.set_budget(None, sim.now);
        sim.run(&mut c, 30, |n| n as f64 * 2_000_000.0, never, &mut trace);
        let crossing = trace.windows(2).filter(|w| w[0] < 16 && w[1] > 16).count();
        assert_eq!(crossing, 0, "{trace:?}");
        assert!(trace.contains(&16), "it climbs back to the held level: {trace:?}");
    }

    /// The tail keeps connections while each can still get a worthwhile
    /// lease, instead of leaving the last megabytes to one or two.
    #[test]
    fn the_tail_is_shared_out_not_left_to_one_connection() {
        let mut c = controller(16);
        let now = Instant::now();
        let at = |c: &mut ConnectionController, ms: u64, remaining: u64| {
            c.tick(LinkSignals {
                now: now + Duration::from_millis(ms),
                committed_bytes: ms * 10_000,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: remaining,
                usable: true,
                active_connections: None,
                cut_bytes: None,
                served_at_refusal: None,
            })
        };
        // 4 MiB left: sixteen 256 KiB shares, so all sixteen stay.
        assert_eq!(at(&mut c, 0, 4 * MIB), Decision::Hold);
        assert_eq!(c.target(), 16);
        // 1 MiB left: four.
        let d = at(&mut c, 250, MIB);
        assert!(matches!(d, Decision::Change { from: 16, to: 4, reason: ChangeReason::LittleRemaining }), "{d:?}");
        assert_eq!(c.stand_down(), StandDown::AfterResponse, "the tail finishes what it is fetching");
        assert_eq!(c.state(), ControlState::Tail);
        // And growth still needs a full segment each: 3 MiB never grows past 3.
        let mut small = controller(1);
        let mut committed = 0;
        for i in 0..200u64 {
            committed += 1_000_000;
            small.tick(LinkSignals {
                now: now + Duration::from_millis(250 * i),
                committed_bytes: committed,
                errors: 0,
                hard_at_level: 0,
                unanswered: 0,
                unanswered_at_level: 0,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 3 * MIB,
                usable: true,
                active_connections: None,
                cut_bytes: None,
                served_at_refusal: None,
            });
            assert!(small.target() <= 3);
        }
    }

    /// A budget from outside is held as a ceiling, so the link does not probe
    /// back above it and get clamped again every window.
    #[test]
    fn a_budget_is_not_probed_through_every_window() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        let model = |n: usize| n as f64 * 1_000_000.0;
        sim.run(&mut c, 6, model, never, &mut trace);
        assert!(c.target() > 8, "{trace:?}");
        let _ = c.clamp_to(8, sim.now);
        assert_eq!(c.stand_down(), StandDown::AfterResponse);
        let mut after = vec![];
        sim.run(&mut c, 20, model, never, &mut after);
        assert!(after.iter().all(|&n| n <= 8), "probed through the budget: {after:?}");
    }

    /// The decision log tells the story of a download: the ramp, the knee,
    /// the hold, each with its reason and the numbers it was based on.
    #[test]
    fn every_decision_is_logged_with_its_reason() {
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 20, |n| n.min(16) as f64 * 1_000_000.0, never, &mut trace);
        let whys: Vec<Why> = c.decisions().map(|d| d.why).collect();
        for w in [Why::RampUp, Why::MarginalGain, Why::KneeFound, Why::HoldNearBest] {
            assert!(whys.contains(&w), "{w:?} missing from {whys:?}");
        }
        let hold = c.decisions().find(|d| d.why == Why::HoldNearBest).unwrap();
        assert_eq!(hold.state, ControlState::Hold);
        assert_eq!(hold.high_water, 16);
        assert!(hold.mean_bps.is_some_and(|m| m > 15_000_000.0), "{hold:?}");
        assert_eq!(c.decisions_logged() as usize, c.decisions().count());
    }

    /// The knee search must not be decided by one lucky sample: here the
    /// start level's first short window reads 35 % high, so the level the
    /// bisect finds (6) loses against it and the search falls back to 8. Back
    /// at 8, a full window shows 8 is clearly worse than 6, and 6 is kept.
    #[test]
    fn a_lucky_reference_sample_does_not_hide_the_knee() {
        let model = |n: usize| {
            let n = n as f64;
            if n <= 6.0 { n * 2_000_000.0 } else { 12_000_000.0 / (1.0 + 0.08 * (n - 6.0)) }
        };
        let tick = std::cell::Cell::new(0u64);
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(
            &mut c,
            60,
            |n| {
                let i = tick.get();
                tick.set(i + 1);
                // The first 1.5 s read 35 % high.
                model(n) * if i < 6 { 1.35 } else { 1.0 }
            },
            never,
            &mut trace,
        );
        let log: Vec<(Why, usize, usize)> = c.decisions().map(|d| (d.why, d.from, d.to)).collect();
        assert!(log.contains(&(Why::Remeasured, 8, 6)), "the re-measure must be what finds 6: {log:?}");
        assert_eq!(modal_level(&trace, 40), 6, "residency {:?}: {log:?}", residency(&trace, 40));
    }

    /// A network that cannot reach the origin commits nothing, and its
    /// connections hang in connect without an error until the system gives
    /// up (seconds). Nothing measured is not a gain: it used to count as
    /// one (`0 >= 0 × 1.1`), so such a link doubled every ramp window, to
    /// 63 connections in 20 s in the app. It stays where it started, and
    /// ramps as usual once it delivers.
    #[test]
    fn a_link_that_delivers_nothing_is_not_given_more_connections() {
        let mut c = ConnectionController::new(2, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 30, |_| 0.0, never, &mut trace);
        let log: Vec<(Why, usize, usize)> = c.decisions().map(|d| (d.why, d.from, d.to)).collect();
        assert!(trace.iter().all(|&n| n <= 2), "climbed on nothing: {log:?}");
        assert_finite(&c);

        // It starts delivering: nothing it did while silent holds it back.
        sim.run(&mut c, 30, |n| n.min(24) as f64 * 2_000_000.0, never, &mut trace);
        let log: Vec<(Why, usize, usize)> = c.decisions().map(|d| (d.why, d.from, d.to)).collect();
        assert!(c.target() >= 16, "should ramp once bytes flow, ended at {}: {log:?}", c.target());
        assert_finite(&c);
    }

    /// Everything the decision log reports is a number: no ratio against a
    /// reference of nothing leaks out as `inf` or `NaN`.
    fn assert_finite(c: &ConnectionController) {
        for d in c.decisions() {
            for v in [d.mean_bps, d.best_bps].into_iter().flatten() {
                assert!(v.is_finite(), "non-finite value in {d:?}");
            }
        }
        assert!(c.stable_mean.is_none_or(f64::is_finite));
        assert!(c.best_stable.is_none_or(f64::is_finite));
        assert!(c.noise_var.is_none_or(f64::is_finite));
    }

    /// A step up from a level with no measured throughput has nothing to be
    /// compared with. It is not an infinite gain: it goes back to the level
    /// it left, and says why.
    #[test]
    fn a_step_up_from_no_reference_is_not_a_gain() {
        let mut c = ConnectionController::new(2, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        // Sets the controller's clock running at 2.
        sim.run(&mut c, 1, |_| 0.0, never, &mut trace);
        // A state no path reaches any more, forced: a step up from 2 to 4
        // taken from a level whose throughput is unknown (`None`) or was
        // nothing (`Some(0)`), judged on a level that delivers nothing and
        // on one that does.
        for model in [0.0, 4_000_000.0] {
            c.move_to(4, LastMove::ProbeUp, sim.now, sim.committed, Marks { errors: sim.errors, ..Marks::default() });
            c.previous = 2;
            c.stable_mean = if model > 0.0 { Some(0.0) } else { None };
            let mut t = vec![];
            sim.run(&mut c, 4, |_| model, never, &mut t);
            let judged = c.decisions().filter(|d| d.why == Why::NoReference).last().copied();
            let d = judged.unwrap_or_else(|| panic!("no NoReference decision at {model} B/s: {t:?}"));
            assert_eq!((d.from, d.to), (4, 2));
            assert!(!c.decisions().any(|d| matches!(d.why, Why::MarginalGain | Why::HeadroomFound)));
            assert_finite(&c);
        }
    }

    /// Silent, delivering, silent, delivering: each silence holds the
    /// level, each return is measured afresh, and a silence leaves nothing
    /// behind that makes a real gain afterwards look like noise.
    #[test]
    fn a_link_that_goes_silent_twice_ramps_again_each_time() {
        let mut c = ConnectionController::new(2, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 20, |_| 0.0, never, &mut trace);
        assert!(trace.iter().all(|&n| n <= 2), "{trace:?}");

        // Delivering: a path that pays up to 8 connections.
        sim.run(&mut c, 30, |n| n.min(8) as f64 * 2_000_000.0, never, &mut trace);
        assert_eq!(c.target(), 8, "{:?}", c.decisions().map(|d| (d.why, d.from, d.to)).collect::<Vec<_>>());

        // Silent again: held, never probed up.
        let before = c.target();
        let mut silent = vec![];
        sim.run(&mut c, 30, |_| 0.0, never, &mut silent);
        assert!(silent.iter().all(|&n| n <= before), "{silent:?}");

        // Back, on a path that now pays up to 24: it climbs past 8 again.
        sim.run(&mut c, 180, |n| n.min(24) as f64 * 2_000_000.0, never, &mut trace);
        let log: Vec<(Why, usize, usize)> = c.decisions().map(|d| (d.why, d.from, d.to)).collect();
        assert!(c.target() >= 16, "should climb again after the second silence, ended at {}: {log:?}", c.target());
        assert!(c.noise_var.is_some_and(|v| v < 0.01), "silence left noise behind: {:?}", c.noise_var);
        assert_finite(&c);
    }

    /// The zero guard is about nothing, not about little: a link carrying a
    /// few hundred bytes a second is measured, and climbs, like any other.
    #[test]
    fn a_very_slow_link_still_earns_its_steps() {
        let mut c = ConnectionController::new(1, 64, ControllerConfig::default());
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        // 200 B/s per connection, paying up to 8.
        sim.run(&mut c, 60, |n| n.min(8) as f64 * 200.0, never, &mut trace);
        let log: Vec<(Why, usize, usize)> = c.decisions().map(|d| (d.why, d.from, d.to)).collect();
        assert_eq!(c.target(), 8, "{log:?}");
        assert!(log.iter().any(|(w, _, _)| *w == Why::MarginalGain), "{log:?}");
        assert!(!log.iter().any(|(w, _, _)| *w == Why::NoReference), "{log:?}");
        assert_finite(&c);
    }

    /// The same for a link that was delivering and stops dead: a window with
    /// nothing committed says nothing about how many connections would help,
    /// so it is no reason to probe above the level it had.
    #[test]
    fn a_stalled_link_is_not_probed_upward() {
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 60, |n| n.min(8) as f64 * 5_000_000.0, never, &mut trace);
        let settled = c.target();
        let mut stalled = vec![];
        sim.run(&mut c, 120, |_| 0.0, never, &mut stalled);
        let log: Vec<(Why, usize, usize)> = c.decisions().map(|d| (d.why, d.from, d.to)).collect();
        assert!(stalled.iter().all(|&n| n <= settled), "probed up from {settled} while stalled: {log:?}");
        assert_finite(&c);
    }
    // ── The flight recorder (Phase G) ─────────────────────────────────────

    fn knee_at_8(n: usize) -> f64 {
        n.min(8) as f64 * 2_000_000.0
    }

    /// A flight with a knee, a refusal above 12, a budget set and lifted, a
    /// clamp from outside and errors: everything the session can tell a
    /// controller.
    fn eventful_flight() -> (ConnectionController, Vec<usize>) {
        eventful_flight_with(PressureRule::Legacy)
    }

    fn eventful_flight_with(rule: PressureRule) -> (ConnectionController, Vec<usize>) {
        let mut c = ConnectionController::new(4, 32, ControllerConfig { pressure_rule: rule, ..ControllerConfig::default() });
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 20, knee_at_8, |n| n > 12, &mut trace);
        c.set_budget(Some(3), sim.now);
        sim.run(&mut c, 10, knee_at_8, never, &mut trace);
        c.set_budget(None, sim.now);
        c.clamp_to(2, sim.now);
        sim.run(&mut c, 10, knee_at_8, never, &mut trace);
        sim.errors = 3;
        sim.run(&mut c, 20, knee_at_8, never, &mut trace);
        (c, trace)
    }

    #[test]
    fn the_flight_recorder_replays_to_the_same_decisions() {
        let (c, trace) = eventful_flight();
        let flight = c.flight();
        assert!(!flight.truncated);
        assert_eq!(flight.frames.len(), trace.len() + 3, "every tick and every instruction is a frame");
        let changes = flight.frames.iter().filter(|f| matches!(f.decision, Decision::Change { .. })).count();
        assert!(changes >= 4, "the flight had decisions in it: {changes}");
        assert!(flight.frames.iter().any(|f| matches!(f.decision, Decision::Change { reason: ChangeReason::Budget, .. })));
        assert!(flight.frames.iter().any(|f| matches!(f.decision, Decision::Change { reason: ChangeReason::Errors, .. })));
        assert!(flight.replays_identically(), "a fresh controller fed the same inputs decides the same");
        let replayed = flight.replay();
        assert_eq!(replayed.len(), flight.frames.len());
        // The level after each frame is what the replay reaches too.
        let mut again = ConnectionController::new(flight.initial, flight.max, flight.cfg);
        for f in &flight.frames {
            match f.event {
                FlightEvent::Tick(s) => {
                    again.tick(s);
                }
                FlightEvent::SetBudget { budget, at } => {
                    again.set_budget(budget, at);
                }
                FlightEvent::ClampTo { to, at } => {
                    again.clamp_to(to, at);
                }
                FlightEvent::SeedCeiling { level, at } => again.seed_ceiling(level, at),
                FlightEvent::SeedPaced { at } => again.seed_paced(at),
                FlightEvent::SeedLearned { level, at } => again.seed_learned(level, at),
                FlightEvent::SeedUnsafe { level, at } => again.seed_unsafe(level, at),
            }
            assert_eq!(again.target(), f.target);
        }
    }

    #[test]
    fn a_changed_replay_is_told_apart() {
        let (c, _) = eventful_flight();
        let mut flight = c.flight();
        // The same inputs under other tunables are another flight.
        flight.cfg.error_threshold = 100;
        assert!(!flight.replays_identically());
    }

    #[test]
    fn a_long_flight_keeps_the_last_frames_and_says_so() {
        let mut c = controller(4);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        sim.run(&mut c, 200, knee_at_8, never, &mut trace);
        let flight = c.flight();
        assert_eq!(trace.len(), 800);
        assert_eq!(flight.frames.len(), FLIGHT_LEN);
        assert!(flight.truncated);
        assert!(!flight.replays_identically(), "a trace that does not start at birth is not claimed to replay");
        assert_eq!(flight.frames.last().unwrap().target, c.target());
        match flight.frames.last().unwrap().event {
            FlightEvent::Tick(s) => assert_eq!(s.now, sim.now, "the newest frame is the last tick"),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn flight_rows_hold_numbers_and_names_only() {
        let (c, _) = eventful_flight();
        let flight = c.flight();
        let rows = flight.rows();
        assert_eq!(rows.len(), flight.frames.len());
        assert!(rows.iter().any(|r| r.reason.is_some()));
        assert!(rows.iter().any(|r| r.event == "set_budget" && r.level == Some(3)));
        assert!(rows.iter().any(|r| r.event == "clamp_to" && r.level == Some(2)));
        assert_eq!(rows[0].at_ms, 0);
        assert_eq!(rows.last().unwrap().at_ms, 59_750, "sixty seconds of ticks, from the first");
        assert!(rows.iter().any(|r| r.errors == 3));
        // Serialised, nothing but numbers, booleans and snake_case names: no
        // field can carry an address, a URL or a header.
        let json = serde_json::to_value(&rows).unwrap();
        fn only_numbers_and_names(v: &serde_json::Value, path: &str) {
            match v {
                serde_json::Value::Object(m) => m.iter().for_each(|(k, v)| only_numbers_and_names(v, &format!("{path}.{k}"))),
                serde_json::Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| only_numbers_and_names(v, &format!("{path}[{i}]"))),
                serde_json::Value::String(s) => {
                    assert!(!s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c == '_'), "{path}: {s:?}")
                }
                _ => {}
            }
        }
        only_numbers_and_names(&json, "rows");
    }

    // ── The causal pressure rule (Phase G) ────────────────────────────────

    fn with_rule(level: usize, rule: PressureRule) -> ConnectionController {
        ConnectionController::new(level, level, ControllerConfig { pressure_rule: rule, ..ControllerConfig::default() })
    }

    /// A link with the session's pressure bookkeeping: throughput follows a
    /// model, and every pressure event — a hard error, or a request given
    /// back unanswered — is attributed to the level epoch that issued its
    /// request, as the session attributes them (`Lease::level_epoch`).
    struct PressureSim {
        now: Instant,
        committed: u64,
        errors: u64,
        unanswered: u64,
        by_epoch: BTreeMap<u64, (u64, u64)>,
    }

    impl PressureSim {
        fn new() -> Self {
            Self { now: Instant::now(), committed: 0, errors: 0, unanswered: 0, by_epoch: BTreeMap::new() }
        }

        /// A hard error answering a request the level at `epoch` issued.
        fn hard(&mut self, epoch: u64) {
            self.errors += 1;
            self.by_epoch.entry(epoch).or_default().0 += 1;
        }

        /// A request the level at `epoch` issued, given back unanswered while
        /// the link delivered.
        fn soft(&mut self, epoch: u64) {
            self.unanswered += 1;
            self.by_epoch.entry(epoch).or_default().1 += 1;
        }

        /// One 250 ms tick at `bps`.
        fn tick(&mut self, c: &mut ConnectionController, bps: f64) -> Decision {
            let dt = Duration::from_millis(250);
            self.committed += (bps * dt.as_secs_f64()) as u64;
            self.now += dt;
            let (hard_at_level, unanswered_at_level) = self.by_epoch.get(&c.changes()).copied().unwrap_or((0, 0));
            c.tick(LinkSignals {
                now: self.now,
                committed_bytes: self.committed,
                errors: self.errors,
                hard_at_level,
                unanswered: self.unanswered,
                unanswered_at_level,
                throttled: false,
                refusal: RefusalKind::None,
                disk: DiskPressure::Normal,
                disk_bound: false,
                remaining_bytes: 10 * GIB,
                usable: true,
                active_connections: None,
                cut_bytes: None,
                served_at_refusal: None,
            })
        }

        /// `secs` of ticks at `model(level)`: the level after each tick.
        fn run(&mut self, c: &mut ConnectionController, secs: u64, model: impl Fn(usize) -> f64) -> Vec<usize> {
            (0..secs * 4)
                .map(|_| {
                    self.tick(c, model(c.target()));
                    c.target()
                })
                .collect()
        }
    }

    /// A controller settled and proven at `level`, on a line that pays per
    /// connection, with the level's mean measured.
    fn settled(level: usize, rule: PressureRule) -> (ConnectionController, PressureSim) {
        let mut c = with_rule(level, rule);
        let mut sim = PressureSim::new();
        let trace = sim.run(&mut c, 16, |n| n as f64 * 1e6);
        assert_eq!(c.target(), level, "settled at {level}: {trace:?}");
        assert_eq!(c.state(), ControlState::Hold, "{:?}", c.decisions().map(|d| (d.why, d.from, d.to)).collect::<Vec<_>>());
        (c, sim)
    }

    fn cuts(c: &ConnectionController) -> Vec<(usize, usize, Why)> {
        c.decisions().filter(|d| matches!(d.why, Why::Errors | Why::Unanswered)).map(|d| (d.from, d.to, d.why)).collect()
    }

    /// **Owner's case 1, Program 06 D1.** The level fell 32 → 7 in six
    /// seconds while throughput rose, on answers to requests an earlier
    /// level had sent: each cut reset the count, and the late answers
    /// reached the threshold again at every new level.
    #[test]
    fn late_answers_from_an_earlier_level_do_not_cut_a_level_that_carries_the_line() {
        for (rule, hard) in [(PressureRule::Legacy, true), (PressureRule::Causal, false), (PressureRule::Causal, true)] {
            let (mut c, mut sim) = settled(32, rule);
            let before = c.changes();
            let mut trace = vec![];
            for i in 0..32u64 {
                // Two late answers a second, all from the level that sent
                // them before the first cut, while the line widens by a
                // quarter whatever the level runs.
                if i % 2 == 0 {
                    if hard {
                        sim.hard(before);
                    } else {
                        sim.soft(before);
                    }
                }
                sim.tick(&mut c, 32e6 * (1.0 + 0.25 * i as f64 / 32.0));
                trace.push(c.target());
            }
            let min = *trace.iter().min().unwrap();
            let log = cuts(&c);
            match (rule, hard) {
                (PressureRule::Legacy, _) => assert!(min <= 18 && log.len() >= 3, "the legacy rule collapses: {trace:?}"),
                (PressureRule::Causal, false) => {
                    assert_eq!((min, log.len()), (32, 0), "unanswered requests on a level carrying the line: held; {trace:?} {log:?}");
                    assert!(c.decisions().any(|d| d.why == Why::PressureIgnored));
                }
                (PressureRule::Causal, true) => {
                    // Hard errors the level drew itself cut once, at once; the
                    // late ones after that are not a verdict on the new level.
                    assert_eq!(log, vec![(32, 24, Why::Errors)], "{trace:?}");
                    assert_eq!(min, 24);
                    assert!(c.decisions().any(|d| d.why == Why::PressureIgnored));
                }
            }
        }
    }

    /// **Owner's case 2, deg-watch.** The link's capacity falls eightfold and
    /// its new requests at every level go unanswered: the cuts must come as
    /// fast as under the legacy rule, whichever level's requests said so.
    #[test]
    fn a_level_that_lost_its_throughput_is_cut_as_fast_as_before() {
        let mut when: Vec<Vec<usize>> = vec![];
        for rule in [PressureRule::Legacy, PressureRule::Causal] {
            let (mut c, mut sim) = settled(8, rule);
            let mut at = vec![];
            for i in 0..24usize {
                // Three unanswered requests a second, from the level running now.
                if i % 4 != 3 {
                    if rule == PressureRule::Legacy {
                        sim.hard(c.changes());
                    } else {
                        sim.soft(c.changes());
                    }
                }
                // One megabyte a second, whatever the level: the line collapsed.
                if let Decision::Change { reason: ChangeReason::Errors, .. } = sim.tick(&mut c, 1e6) {
                    at.push(i);
                }
            }
            assert!(c.target() <= 3, "{rule:?}: cut down to {}: cuts at ticks {at:?}", c.target());
            when.push(at);
        }
        assert_eq!(when[0], when[1], "the causal rule cuts at the ticks the legacy rule cuts at (legacy, causal)");
    }

    /// **Owner's case 3.** One connection among 32 keeps failing while the
    /// others carry the line: a verdict on that connection, not on the level.
    #[test]
    fn one_failing_connection_among_healthy_ones_costs_one_cut_not_a_cascade() {
        for rule in [PressureRule::Legacy, PressureRule::Causal] {
            let (mut c, mut sim) = settled(32, rule);
            for i in 0..48usize {
                // Two hard errors a second, from requests the running level
                // issued, while the other connections carry the line.
                if i % 2 == 0 {
                    sim.hard(c.changes());
                }
                sim.tick(&mut c, 32e6);
            }
            let log = cuts(&c);
            match rule {
                PressureRule::Legacy => assert!(log.len() >= 3, "legacy: a cut every three errors: {log:?}"),
                PressureRule::Causal => {
                    assert_eq!(log, vec![(32, 24, Why::Errors)], "causal: one cut, then held");
                    assert_eq!(c.target(), 24);
                    assert!(c.decisions().filter(|d| d.why == Why::PressureIgnored).count() >= 2);
                    assert!(!c.decisions().any(|d| d.why == Why::PressureLifted), "the errors never stopped: no early lift");
                }
            }
        }
    }

    /// **Owner's case 5.** A burst of errors cuts the level; the errors stop
    /// and every connection is back at its full rate: the high-water level
    /// comes back within a window, not after a 30 s hold.
    #[test]
    fn after_a_burst_of_errors_the_level_comes_back_within_a_window_not_a_hold() {
        for rule in [PressureRule::Legacy, PressureRule::Causal] {
            let (mut c, mut sim) = settled(32, rule);
            for _ in 0..3 {
                sim.hard(c.changes());
            }
            let d = sim.tick(&mut c, 32e6);
            assert!(matches!(d, Decision::Change { to: 24, reason: ChangeReason::Errors, .. }), "{rule:?}: {d:?}");
            let trace = sim.run(&mut c, 10, |n| n as f64 * 1e6);
            let back = trace.iter().position(|&l| l == 32).map(|t| t as f64 / 4.0);
            match rule {
                PressureRule::Legacy => assert_eq!(back, None, "legacy: held under the ceiling for 30 s: {trace:?}"),
                PressureRule::Causal => {
                    let t = back.expect("recovered");
                    assert!(t <= 6.0, "causal: back at 32 after {t} s: {trace:?}");
                    assert!(c.decisions().any(|d| d.why == Why::PressureLifted));
                    assert!(c.decisions().any(|d| d.why == Why::Recovered));
                }
            }
        }
    }

    /// With no requests given back unanswered, the causal rule answers
    /// refusals, budgets, clamps and a burst of errors as the legacy rule
    /// does, to the tick. The one difference is after the cut on errors:
    /// the errors stop, every connection is back at its full rate, and the
    /// causal rule lifts the ceiling early while the legacy rule holds it.
    #[test]
    fn without_unanswered_requests_the_causal_rule_decides_as_the_legacy_rule() {
        let decisions = |rule| eventful_flight_with(rule).0.flight().frames.iter().map(|f| f.decision).collect::<Vec<_>>();
        let (legacy, causal) = (decisions(PressureRule::Legacy), decisions(PressureRule::Causal));
        let cut = legacy.iter().position(|d| matches!(d, Decision::Change { reason: ChangeReason::Errors, .. })).expect("a cut on errors");
        assert_eq!(legacy[..=cut], causal[..=cut], "identical through the cut on errors");
        assert!(legacy[cut + 1..].iter().all(|d| *d == Decision::Hold), "legacy: held under the 30 s ceiling");
        let lifted = causal[cut + 1..].iter().position(|d| matches!(d, Decision::Change { reason: ChangeReason::Probe, .. }));
        assert!(lifted.is_some_and(|t| t <= 12), "causal: recovers within three seconds of the errors stopping: {:?}", &causal[cut..]);
    }

    /// A cut driven by unanswered requests holds `throttle_hold`, not
    /// `ceiling_hold`: the width is asked again soon.
    #[test]
    fn a_cut_on_unanswered_requests_holds_the_short_hold() {
        let (mut c, mut sim) = settled(8, PressureRule::Causal);
        // Corroborated: the line really fell, and the level's own requests
        // went unanswered.
        for _ in 0..3 {
            sim.soft(c.changes());
        }
        for _ in 0..4 {
            sim.tick(&mut c, 2e6);
        }
        assert_eq!(cuts(&c), vec![(8, 6, Why::Unanswered)]);
        // The line is back, but one request every three seconds still goes
        // unanswered: never quiet, so the early lift cannot fire, and the
        // level comes back when the hold runs out: 8 s, not 30.
        let mut trace = vec![];
        for i in 0..56usize {
            if i % 12 == 11 {
                sim.soft(c.changes());
            }
            let bps = c.target() as f64 * 1e6;
            sim.tick(&mut c, bps);
            trace.push(c.target());
        }
        let back = trace.iter().position(|&l| l == 8).map(|t| t as f64 / 4.0);
        // The cut came about a second into the first loop, so the hold ends
        // about seven seconds into this one; a 30 s hold would not end here.
        assert!(back.is_some_and(|t| (6.0..=12.0).contains(&t)), "back at 8 after the 8 s hold: {back:?} {trace:?}");
        assert_eq!(cuts(&c), vec![(8, 6, Why::Unanswered)], "the trickle never reached a corroborated cut");
        assert!(!c.decisions().any(|d| d.why == Why::PressureLifted));
    }

    /// Hard errors answering requests an earlier level sent, after the level
    /// moved for another reason (here a budget from outside): with the new
    /// level carrying the line they are not its verdict. Attribution is what
    /// tells them from the level's own errors, which cut at once.
    #[test]
    fn late_hard_errors_after_a_level_change_do_not_cut_a_level_that_carries_the_line() {
        let (mut c, mut sim) = settled(32, PressureRule::Causal);
        let before = c.changes();
        assert!(matches!(c.set_budget(Some(28), sim.now), Decision::Change { to: 28, reason: ChangeReason::Budget, .. }));
        assert_ne!(c.changes(), before);
        for i in 0..16usize {
            // Two late answers a second, all to the level before the budget.
            if i % 2 == 0 {
                sim.hard(before);
            }
            sim.tick(&mut c, 28e6);
        }
        assert_eq!(c.target(), 28, "{:?}", cuts(&c));
        assert!(cuts(&c).is_empty());
        assert!(c.decisions().any(|d| d.why == Why::PressureIgnored));
        // The same errors, drawn by the level's own requests: cut at once.
        let (mut c, mut sim) = settled(32, PressureRule::Causal);
        c.set_budget(Some(28), sim.now);
        for i in 0..6usize {
            if i % 2 == 0 {
                sim.hard(c.changes());
            }
            sim.tick(&mut c, 28e6);
        }
        assert_eq!(cuts(&c), vec![(28, 21, Why::Errors)]);
    }

    fn signal(now: Instant, committed: u64, active: usize, refusal: RefusalKind, remaining: u64) -> LinkSignals {
        LinkSignals {
            now,
            committed_bytes: committed,
            errors: 0,
            hard_at_level: 0,
            unanswered: 0,
            unanswered_at_level: 0,
            throttled: refusal != RefusalKind::None,
            refusal,
            disk: DiskPressure::Normal,
            disk_bound: false,
            remaining_bytes: remaining,
            usable: true,
            active_connections: Some(active),
            cut_bytes: None,
            served_at_refusal: None,
        }
    }

    /// **Request pressure is not a connection ceiling.** Eight requests at
    /// first contact, three served, one refused as part of the burst: the
    /// level is held at the three being served, nothing is remembered as a
    /// refusal level, and the climb from there goes one connection at a time.
    #[test]
    fn a_rate_refusal_holds_what_is_served_and_leaves_no_ceiling_behind() {
        let mut c = controller(8);
        let now = Instant::now();
        let d = c.tick(signal(now, 0, 3, RefusalKind::Rate, 10 * GIB));
        assert_eq!(d, Decision::Change { from: 8, to: 3, reason: ChangeReason::Throttled });
        assert!(c.decisions().any(|r| r.why == Why::Paced && r.from == 8 && r.to == 3));
        assert_eq!(c.learned().and_then(|l| l.refused_above), None, "a rate refusal is no connection ceiling");
        assert!(c.is_paced());
        // Every connection would help: it climbs again, one at a time.
        let mut sim = Sim::new(10 * GIB);
        sim.now = now;
        let mut trace = vec![];
        sim.run(&mut c, 30, |n| n as f64 * 3_000_000.0, never, &mut trace);
        assert!(trace.windows(2).all(|w| w[1] <= w[0] + 1), "one connection per step: {trace:?}");
        assert!(c.target() > 3, "it climbed again: {trace:?}");
        assert_eq!(c.learned().and_then(|l| l.refused_above), None);
        assert!(c.flight().replays_identically());
    }

    /// **A connection refusal is the stronger answer.** Paced after a burst
    /// was refused, the link later has one well-spaced request refused while
    /// four are served: that is the origin's answer about connections, cut
    /// and remembered as a refusal always was.
    #[test]
    fn a_connection_refusal_after_a_rate_refusal_is_remembered_as_the_ceiling() {
        let mut c = controller(8);
        let now = Instant::now();
        c.tick(signal(now, 0, 4, RefusalKind::Rate, 10 * GIB));
        assert_eq!(c.target(), 4);
        let later = now + Duration::from_secs(10);
        let d = c.tick(signal(later, 50 * MIB, 4, RefusalKind::Connections, 10 * GIB));
        assert!(matches!(d, Decision::Change { from: 4, to, reason: ChangeReason::Throttled } if to < 4), "{d:?}");
        assert!(c.learned().and_then(|l| l.refused_above).is_some());
        assert!(!c.is_paced(), "a connection refusal ends the paced climb");
    }

    /// **A remembered pace climbs one connection at a time**, and replays.
    #[test]
    fn a_seeded_pace_climbs_one_connection_at_a_time() {
        let mut c = controller(3);
        let mut sim = Sim::new(10 * GIB);
        c.seed_paced(sim.now);
        let mut trace = vec![];
        sim.run(&mut c, 30, |n| n as f64 * 3_000_000.0, never, &mut trace);
        assert!(trace.windows(2).all(|w| w[1] <= w[0] + 1), "{trace:?}");
        assert!(c.target() > 3, "{trace:?}");
        assert!(c.flight().replays_identically());
    }

    /// **A cooldown is waited out, not learned from.** A lone request
    /// refused while nothing is served says the origin refuses everything
    /// for now: the level is held, and no refusal level is remembered.
    #[test]
    fn a_cooldown_refusal_holds_the_level_and_remembers_nothing() {
        let mut c = controller(4);
        let now = Instant::now();
        assert_eq!(c.tick(signal(now, 0, 0, RefusalKind::Cooldown, 10 * GIB)), Decision::Hold);
        assert_eq!(c.target(), 4);
        assert_eq!(c.learned().and_then(|l| l.refused_above), None);
    }

    /// A climb on an open line until its first step up; returns the level
    /// the step asked.
    fn climb_once(c: &mut ConnectionController, sim: &mut Sim) -> usize {
        let start = c.target();
        let mut trace = vec![];
        for _ in 0..40 {
            sim.run(c, 1, |n| n as f64 * 2_000_000.0, never, &mut trace);
            if c.target() > start {
                return c.target();
            }
        }
        panic!("no step up: {trace:?}");
    }

    fn cooldown(now: Instant, committed: u64, asked: usize, served: Option<usize>) -> LinkSignals {
        LinkSignals { served_at_refusal: served, ..signal(now, committed, asked, RefusalKind::Cooldown, 10 * GIB) }
    }

    /// **77: a cooldown that answers a step up is never a clean level.** The
    /// origin, serving the eight the link had, named a wait as the step to
    /// sixteen opened: nine is unsafe in this download (one above what it
    /// served, above the level the step left), the level asked is never
    /// learned as clean, and (84) the level goes back to the eight the step
    /// left, kept as the level refused above, as a refusal answering the step
    /// is (77 held sixteen and reopened it in full after the wait). n76a B2
    /// r2 drew eight such cooldowns at 8 -> 16 -> 32, and c18 learned only
    /// "refused before" at 32.
    #[test]
    fn a_cooldown_answering_a_step_up_is_an_unsafe_level_never_a_clean_one() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let asked = climb_once(&mut c, &mut sim);
        assert!(asked > 8, "{asked}");
        let at = sim.now + Duration::from_millis(400);
        assert!(matches!(c.tick(cooldown(at, sim.committed, asked, Some(8))), Decision::Change { to: 8, .. }));
        assert_eq!(c.target(), 8, "back to the level the step left");
        let l = c.learned().unwrap();
        assert_eq!(l.refused_above, Some(8), "{l:?}");
        assert_eq!(l.unsafe_at, None, "one answer is not learned as unsafe: {l:?}");
        assert!(l.clean.is_some_and(|k| k.max == 8), "{l:?}");
        assert!(c.flight().replays_identically());
        // Request pressure later in the same download is the same limiter's
        // other answer: the pace takes it, the unsafe level goes.
        assert_eq!(c.unsafe_at(), Some(9));
        c.tick(LinkSignals { served_at_refusal: None, ..signal(at + Duration::from_secs(5), sim.committed, 8, RefusalKind::Rate, 10 * GIB) });
        assert_eq!(c.unsafe_at(), None);
    }

    /// **84 (K5): a step up answered with a wait while the origin served is
    /// held under the door, whichever way its refusals were read.** An edge
    /// that takes ten, its door shut for the wait it names (the
    /// `request_pacing` door test): the link served eight and stepped to
    /// sixteen, eight requests went at once, and the origin served two and
    /// refused six. The first of the eight counts as a lone request, so the
    /// tick's answer is about connections when the origin refused that one
    /// and a cooldown when it served it. Both readings now do the same: the
    /// level goes back to the eight the step left, is held there past the
    /// wait (so the reopening never asks for an eleventh), and is kept as
    /// the level refused above (so the next download does not ask again).
    /// c19 and the integration kept sixteen on the cooldown reading: a
    /// second lockout, an extra 429 burst and ~4.5 s; held but not kept
    /// (84's first fix), the next download climbed into the door again
    /// (`learning_sequence`).
    #[test]
    fn a_step_answered_with_a_wait_while_serving_is_held_under_the_door_either_way() {
        let mut readings = Vec::new();
        for kind in [RefusalKind::Connections, RefusalKind::Cooldown] {
            let mut c = controller(8);
            let mut sim = Sim::new(10 * GIB);
            let asked = climb_once(&mut c, &mut sim);
            assert!(asked >= 11, "{asked}");
            sim.now += Duration::from_millis(400);
            c.tick(LinkSignals { served_at_refusal: Some(10), ..signal(sim.now, sim.committed, asked, kind, 10 * GIB) });
            let after = c.target();
            // The wait (2 s, plus the door's own overrun) and the reopening.
            let mut trace = vec![];
            sim.run(&mut c, 6, |n| n.min(10) as f64 * 3_000_000.0, never, &mut trace);
            let refused_above = c.learned().and_then(|l| l.refused_above);
            assert!(c.flight().replays_identically(), "{kind:?}");
            readings.push((kind, after, trace.iter().copied().max().unwrap_or(0), refused_above));
        }
        for &(kind, after, most, refused_above) in &readings {
            assert_eq!(after, 8, "{kind:?}: back to the level the step left: {readings:?}");
            assert!(most <= 8, "{kind:?}: climbed back past the door during the wait: {readings:?}");
            assert_eq!(refused_above, Some(8), "{kind:?}: the next download would ask again: {readings:?}");
        }
    }

    /// **77: a cooldown with nothing served, or at the opening, teaches
    /// nothing.** The door shut (an outage) or the opening's burst (a
    /// request window): waited out, and no level is unsafe, so an open origin
    /// is never held for it next time.
    #[test]
    fn a_cooldown_with_nothing_served_or_at_the_opening_marks_nothing() {
        let mut c = controller(8);
        let now = Instant::now();
        assert_eq!(c.tick(cooldown(now, 0, 8, Some(7))), Decision::Hold);
        assert_eq!(c.unsafe_at(), None, "the opening is not a step up");
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let asked = climb_once(&mut c, &mut sim);
        assert_eq!(c.tick(cooldown(sim.now + Duration::from_millis(400), sim.committed, asked, None)), Decision::Hold);
        assert_eq!(c.unsafe_at(), None, "nothing served: an outage, not the step's answer");
        // Long after the step, a level held clean that long is not what was
        // refused either.
        assert_eq!(c.tick(cooldown(sim.now + Duration::from_secs(9), sim.committed, asked, Some(asked - 1))), Decision::Hold);
        assert_eq!(c.unsafe_at(), None);
        assert!(c.flight().replays_identically());
    }

    /// **77: one level judged clean is learned.** n76a B2 r1 ran 8
    /// connections clean and judged nothing else; c18 recorded nothing.
    #[test]
    fn one_clean_judged_level_is_learned_with_its_throughput() {
        let mut c = controller(8);
        let mut sim = Sim::new(10 * GIB);
        let mut trace = vec![];
        for _ in 0..20 {
            sim.run(&mut c, 1, |n| n.min(8) as f64 * 2_000_000.0, never, &mut trace);
            if c.learned().and_then(|l| l.clean).is_some() {
                break;
            }
        }
        let k = c.learned().and_then(|l| l.clean).expect("a judged level");
        assert_eq!((k.useful, k.max, k.levels), (8, 8, 1), "{k:?} {trace:?}");
        assert!(k.best_bps > 15_000_000.0, "{k:?}");
    }

    /// **77: a remembered unsafe level holds the link under it** for the
    /// long hold, not the 8 s throttle hold: a step to it would be answered
    /// with the origin's wait again. Held from the learned start, on a line
    /// where more would pay.
    #[test]
    fn a_remembered_unsafe_level_holds_the_link_under_it() {
        let mut c = ConnectionController::new(16, 64, ControllerConfig::default());
        let now = Instant::now();
        c.seed_learned(16, now);
        c.seed_unsafe(17, now);
        assert_eq!(c.target(), 16);
        let mut sim = Sim::new(10 * GIB);
        sim.now = now;
        let mut trace = vec![];
        sim.run(&mut c, 60, |n| n as f64 * 2_000_000.0, never, &mut trace);
        assert!(trace.iter().all(|&n| n <= 16), "{trace:?}");
        assert!(c.flight().replays_identically());
        // Under the start it is a ceiling only: a start below it climbs to it.
        let mut c = ConnectionController::new(8, 64, ControllerConfig::default());
        c.seed_unsafe(17, now);
        let mut trace = vec![];
        let mut sim = Sim::new(10 * GIB);
        sim.now = now;
        sim.run(&mut c, 60, |n| n as f64 * 2_000_000.0, never, &mut trace);
        assert!(trace.iter().all(|&n| n <= 16) && trace.contains(&16), "{trace:?}");
        // A connection ceiling remembered beside it, lower and held 8 s, does
        // not lift it when it lapses.
        let mut c = ConnectionController::new(16, 64, ControllerConfig::default());
        c.seed_unsafe(13, now);
        c.seed_ceiling(9, now);
        let mut trace = vec![];
        let mut sim = Sim::new(10 * GIB);
        sim.now = now;
        sim.run(&mut c, 60, |n| n as f64 * 2_000_000.0, never, &mut trace);
        assert!(trace.iter().all(|&n| n <= 12) && trace.contains(&12), "{trace:?}");
        assert!(c.flight().replays_identically());
    }

    /// **c16: a connection refusal is answered by what was served at it.**
    /// Eight connections, one lone request refused while nine responses
    /// were being served; by the tick the link is parked for the wait and
    /// has drained to none. The cut is the quarter (8 -> 6), not to the
    /// drained 0 read as 1, which held one connection to the end. Without the
    /// count at the refusal the old reading stands.
    #[test]
    fn a_connection_refusal_is_judged_by_what_was_served_at_it_not_after_the_park() {
        let run = |served_at_refusal: Option<usize>| {
            let mut c = controller(8);
            let now = Instant::now();
            c.tick(signal(now, 0, 8, RefusalKind::None, 10 * GIB));
            let mut s = signal(now + Duration::from_secs(3), 30 * MIB, 0, RefusalKind::Connections, 10 * GIB);
            s.served_at_refusal = served_at_refusal;
            c.tick(s);
            assert!(c.flight().replays_identically());
            c.target()
        };
        assert_eq!(run(Some(9)), 6);
        assert_eq!(run(Some(3)), 3, "fewer served than the quarter: what was served");
        assert_eq!(run(None), 1, "unknown: the tick's own count, as before");
    }
}
