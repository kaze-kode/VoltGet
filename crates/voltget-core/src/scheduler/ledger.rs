// SPDX-License-Identifier: AGPL-3.0-only
//! The Range Ledger: sole authority over byte ownership and completion.
//!
//! Nothing else in the engine is allowed to decide what is done. A worker does
//! not "know" it finished a chunk; it asks the ledger to record bytes and the
//! ledger decides whether that is permitted.
//!
//! # The three tiers of progress
//!
//! Conflating these is how a download manager reports success for a file that
//! is not on disk. They are kept strictly separate:
//!
//! ```text
//! received   bytes arrived from the socket          — NOT progress
//!     ↓
//! written    a positioned write was acknowledged    — recoverable within this run
//!     ↓
//! durable    fsync crossed, safe to persist         — survives power loss
//! ```
//!
//! Only `durable` may be written into a resume manifest. Promising a range that
//! is still in the page cache is the failure mode the whole design exists to
//! avoid.
//!
//! # Ownership
//!
//! Every outstanding unit of work is a [`Lease`] carrying job, generation,
//! interface and worker identity. A commit must be a **prefix of the range that
//! lease owns**, from the worker that owns it, in the current generation. A
//! worker cannot commit an arbitrary offset, and a worker from a dead attempt
//! cannot commit at all.
//!
//! # Generations
//!
//! When an attempt is torn down (interface loss, re-probe, policy change) the
//! generation is bumped. Results still in flight from the previous generation
//! are rejected rather than applied: a socket that was slow to die must not be
//! able to write into a ledger that has since been rebuilt.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::interfaces::InterfaceId;
use crate::scheduler::policy::LinkState;

use super::rangeset::{ByteRange, RangeSet};

/// Identifies the download this ledger belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub u64);

/// Attempt counter. Bumped whenever the worker set is rebuilt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Generation(pub u64);

/// Identifies one worker (connection slot) within a generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkerId(pub u64);

/// Identifier for one outstanding unit of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseId(pub u64);

impl std::fmt::Display for LeaseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lease#{}", self.0)
    }
}

/// A unit of work owned by exactly one worker.
#[derive(Debug, Clone)]
pub struct Lease {
    pub id: LeaseId,
    pub job_id: JobId,
    pub generation: Generation,
    pub iface: InterfaceId,
    pub worker: WorkerId,
    /// The range this lease still owes. Shrinks only by an explicit,
    /// ledger-mediated transfer of ownership.
    pub range: ByteRange,
    /// Contiguous bytes written from `range.start`.
    pub received: u64,
    /// Contiguous bytes from `range.start` handed to the worker to write
    /// ([`ChunkLedger::claim`]): `received` plus any write still in flight.
    /// A write cleared here may land on disk after the ledger has moved on,
    /// so nothing up to it is ever given to another worker in stream mode.
    pub claimed: u64,
    pub issued_at: Instant,
    /// Last time this lease made progress; drives expiry.
    pub last_progress: Instant,
    /// Stream mode: this request's own useful delivery rate, bytes/sec, over
    /// the last whole window of [`ChunkLedger::observe_rates`]. `None` until
    /// it has delivered through one window past its first (which a new
    /// response spends ramping up). A link's rate is the average of all its
    /// requests and lags a change; this is the request's own, now.
    pub observed_bps: Option<f64>,
    /// Where the current rate window began: when, and `received` then.
    rate_mark: Option<(Instant, u64)>,
    /// Whole rate windows measured so far.
    rate_windows: u32,
    /// The connection level of its link when the request was issued (the
    /// controller's change count then; [`ChunkLedger::set_level_epoch`]).
    /// What the request later says — an error, or nothing — is attributed
    /// to that level, not to whichever level the link runs when the answer
    /// arrives.
    pub level_epoch: u64,
    /// The HTTP version its response came over ([`ChunkLedger::set_via`]),
    /// noted only while the per-request rows are asked for (RC2 issue 10):
    /// `None` otherwise. Nothing in the scheduling reads it.
    pub via: Option<crate::net::HttpVersion>,
}

impl Lease {
    /// Absolute offset of the next byte this lease expects.
    pub fn next_offset(&self) -> u64 {
        self.range.start + self.received
    }

    /// Bytes still owed.
    pub fn remaining(&self) -> u64 {
        self.range.end.saturating_sub(self.next_offset())
    }

    /// Bytes one response of this request has in flight: its own measured
    /// rate ([`Self::observed_bps`]) over its link's response `latency`
    /// ([`LinkState::in_flight_at`]), what cutting *this* response throws
    /// away. `None` without both; the link's estimate then stands in.
    pub fn in_flight(&self, latency: Option<Duration>) -> Option<u64> {
        let bps = self.observed_bps.filter(|r| r.is_finite() && *r >= 0.0)?;
        Some(LinkState::in_flight_at(bps, latency?))
    }

    /// The portion no worker has delivered yet — the only part safe to reclaim.
    pub fn unstarted_tail(&self) -> ByteRange {
        ByteRange::new(self.next_offset(), self.range.end)
    }

    /// The portion no write has even been cleared for: past both what is
    /// committed and what the worker may still be writing.
    pub fn unclaimed_tail(&self) -> ByteRange {
        let from = (self.range.start + self.received.max(self.claimed)).min(self.range.end);
        ByteRange::new(from, self.range.end)
    }

    /// Whether this lease has neither delivered a byte nor been cleared to
    /// write one: nothing of it can be on its way to the disk.
    pub fn untouched(&self) -> bool {
        self.received == 0 && self.claimed == 0
    }

    fn is_stale(&self, now: Instant, max_idle: Duration) -> bool {
        now.saturating_duration_since(self.last_progress) >= max_idle
    }

    /// Dead for [`ChunkLedger::reclaim_economical`]: no progress for
    /// `max_idle` while waiting for bytes, or for [`HELD_LEASE_CEILING`] times
    /// that while held by the disk or a speed limit (a write cleared and not
    /// yet committed). A held worker is writing; releasing its lease fetched
    /// the same bytes again on another connection exactly when the disk was
    /// the bottleneck, the waste 3b33a0e removed from the F13 replacement
    /// (IDM-REA feature 3). The ceiling is for a worker that died mid-write:
    /// it never pins its bytes.
    fn is_dead(&self, now: Instant, max_idle: Duration) -> bool {
        self.is_stale(now, max_idle) && (self.awaiting_bytes() || self.is_stale(now, max_idle * HELD_LEASE_CEILING))
    }

    /// Waiting for the network: every byte cleared to write is written. A
    /// worker held by the disk or by a speed limit has a write cleared and
    /// not yet committed, and is not stuck on its response.
    fn awaiting_bytes(&self) -> bool {
        self.claimed <= self.received
    }
}

/// How many takeover thresholds a lease held by the disk or a speed limit may
/// go without progress before it is released as dead ([`Lease::is_dead`]).
pub const HELD_LEASE_CEILING: u32 = 10;

/// Why an `acquire` returned nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoWork {
    /// Every byte is written — nothing left to hand out.
    Complete,
    /// Nothing free, but other workers hold leases.
    AllLeased,
}

/// Where [`ChunkLedger::acquire_stream`] found a stream's next request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// The free bytes starting exactly where this worker's last request
    /// ended: the same worker goes straight on through the file.
    Continued,
    /// The reservation starting there, whose worker had delivered nothing
    /// and been cleared to write nothing: taken over whole or in part.
    TookOver,
    /// The middle of the largest free gap in the placement window, the gap's
    /// front half left to the live request that ends where it begins.
    Midpoint,
    /// The start of the largest free gap in the placement window, nothing
    /// live running into it.
    GapStart,
    /// The earliest free bytes of the start of the file a preview waits for
    /// ([`ChunkLedger::acquire_prefix`]).
    Prefix,
}

/// Why a commit was refused.
///
/// Every variant is a case where applying the bytes would corrupt ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitRejection {
    /// The lease was released, expired, or never existed.
    UnknownLease,
    /// The committing worker belongs to a superseded attempt.
    StaleGeneration {
        lease: Generation,
        current: Generation,
    },
    /// Another worker owns this lease now.
    NotOwner,
    /// A commit must continue exactly where the lease left off.
    OutOfOrder { expected: u64, got: u64 },
}

/// Outcome of committing bytes against a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Bytes recorded; the lease is still open.
    Recorded { newly_written: u64 },
    /// Bytes recorded and the lease's range is fully satisfied.
    LeaseComplete { newly_written: u64 },
    /// Nothing was recorded.
    Rejected(CommitRejection),
}

impl CommitOutcome {
    pub fn newly_written(&self) -> u64 {
        match self {
            CommitOutcome::Recorded { newly_written }
            | CommitOutcome::LeaseComplete { newly_written } => *newly_written,
            CommitOutcome::Rejected(_) => 0,
        }
    }

    pub fn is_rejected(&self) -> bool {
        matches!(self, CommitOutcome::Rejected(_))
    }
}

/// Where reclaimed work came from, in descending order of safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StealSource {
    /// A lease whose interface was declared dead.
    FailedInterface,
    /// A lease whose worker has made no progress for too long.
    ExpiredLease,
    /// Work a worker explicitly gave back.
    Surrendered,
    /// A lease that has received nothing, on a link delivering nothing,
    /// taken whole by a link that is (see [`SILENT_LEASE_GRACE`]).
    SilentLease,
    /// Last resort: the un-received tail of a live lease was split off.
    ActiveSplit,
}

/// How long a lease may receive nothing, on a link with no measured rate,
/// before a link that is delivering takes it whole.
///
/// Without this a lease too small to split (under twice the minimum steal)
/// waited for the lease idle timeout (6 s) whenever it sat on a link that
/// cannot reach the origin, while the link that can stood idle: the A13
/// black-box run on a machine with Ethernet and a Wi-Fi on another network
/// stopped at 99.9 % for 5.5 s. A second is many round trips on any link
/// that works, and this only runs when there is no free work left.
pub const SILENT_LEASE_GRACE: Duration = Duration::from_secs(1);

/// Where a stream placed in the middle of a gap may start: a multiple of this,
/// so requests and disk writes begin on a round boundary.
pub const PLACEMENT_ALIGN: u64 = 64 * 1024;

/// A stream request is a straggler when, at its own delivery rate, its future
/// would take more than this many times the download's expected remaining
/// time ([`ChunkLedger::release_stragglers`]). Twice: well past where the
/// rest is expected to end, so a request merely a little slower than average
/// keeps its work and its connection.
pub const STRAGGLER_FACTOR: f64 = 2.0;

/// How much of a free gap of `available` bytes a stream request asking for
/// `want` takes: `want`, or the whole gap when what it would leave behind is
/// less than half a request. That sliver would otherwise become a request of
/// its own later — one more turnaround, and one more request an origin that
/// counts them (a CDN edge's rate rule) counts. RC1 left them between
/// placements of different sizes: 218 KiB, 576 KiB, 640 KiB, each fetched
/// alone at the end of a 100 MiB download, where they burst together.
pub fn whole_if_sliver(want: u64, available: u64) -> u64 {
    if available.saturating_sub(want) < want / 2 {
        available
    } else {
        want.min(available)
    }
}

/// While a preview waits for the start of the file: where the start ends,
/// when it is due at the links' measured rates, the least of it a straggler
/// gives back, and which links another link outpaces, whose pieces of the
/// start are judged against `due` ([`ChunkLedger::release_stragglers_with`]).
pub struct StartDue<'a> {
    pub end: u64,
    pub due: Duration,
    pub least: u64,
    pub outpaced: &'a dyn Fn(InterfaceId) -> bool,
}

/// Future work given back by [`ChunkLedger::release_stragglers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Released {
    pub lease: LeaseId,
    pub iface: InterfaceId,
    /// Now free: never received, never cleared for a write.
    pub range: ByteRange,
    /// The request had delivered nothing at all and was given back whole:
    /// it is gone, not shortened.
    pub whole: bool,
    /// The level that issued the request ([`Lease::level_epoch`]).
    pub level_epoch: u64,
}

/// What a split of a live lease is judged by ([`ChunkLedger::reclaim_economical`]),
/// from the links' measurements.
#[derive(Debug, Clone, Default)]
pub struct SplitTerms {
    /// Useful bytes/sec one connection on each link delivers.
    pub rates: BTreeMap<InterfaceId, f64>,
    /// Bytes one response on each link has in flight by the link's average
    /// (`LinkState::in_flight_estimate`): for a request with no rate of its
    /// own.
    pub in_flight: BTreeMap<InterfaceId, u64>,
    /// Each link's response latency. With a request's own rate, the bytes
    /// cutting that request throws away ([`Lease::in_flight`], F1).
    pub latency: BTreeMap<InterfaceId, Duration>,
    /// RC2 request economy: a split of a lease on the thief's own link takes
    /// at least this many seconds of the victim's time. 0: no floor.
    pub own_link_secs: f64,
    /// The download is in its tail (`ChunkPolicy::tail_threshold`): a
    /// straggler is taken over whole (F2).
    pub tail: bool,
    /// Stream mode: F2 judges the thief by its own rate over its last
    /// request, where measured, as it judges the straggler by its own; else
    /// by its link's average per connection. Over several of a host's
    /// addresses one link's connections differ tenfold (78: a fast address's
    /// ~6 MB/s against its link's ~1.5 average), and the average refused an
    /// idle fast connection the straggler's last 2 MB, 2.6 s at 0.86 MB/s.
    pub thief_own: bool,
    /// What one cut has measurably thrown away on each link, where measured
    /// (c16, `LinkState::measured_cut_bytes`: HTTP/2): a split there is
    /// priced at no less, since the estimate is the bandwidth-delay product
    /// and a stream's window lets the origin send far past it (1.1-1.3 MB a
    /// cut on dl.google.com where the estimate said 0.15-0.5). Only the price
    /// of a split in proportion: a straggler taken over keeps its own wire.
    pub cut_cost: BTreeMap<InterfaceId, u64>,
}

/// Refused splits are logged at most this often: idle workers ask again
/// every few tens of milliseconds while the tail runs.
const REFUSAL_LOG_EVERY: Duration = Duration::from_secs(1);

/// What one response of `l` has on the wire, which a cut throws away: by
/// its own rate where it has one (F1), else by its link's average.
fn wire_of(l: &Lease, terms: &SplitTerms) -> u64 {
    l.in_flight(terms.latency.get(&l.iface).copied())
        .or_else(|| terms.in_flight.get(&l.iface).copied())
        .unwrap_or(0)
}

/// What a split may take from `l`: in stream mode, nothing a write has
/// already been cleared for.
fn splittable_of(l: &Lease, stream: bool) -> ByteRange {
    if stream { l.unclaimed_tail() } else { l.unstarted_tail() }
}

/// What a refused split would have taken from, for its log line.
struct RefusedSplit {
    lease: LeaseId,
    iface: InterfaceId,
    splittable: u64,
    need: u64,
    /// The link's estimate (`LinkState::in_flight_estimate`).
    link_in_flight: Option<u64>,
    /// What the split was priced at ([`Lease::in_flight`] where measured).
    in_flight: u64,
    observed_bps: Option<f64>,
}

impl StealSource {
    /// Whether this reclaim took work from a worker that is still running.
    pub fn contended(self) -> bool {
        matches!(self, StealSource::ActiveSplit)
    }
}

#[derive(Debug)]
pub struct ChunkLedger {
    job_id: JobId,
    total: u64,
    generation: Generation,
    /// Positioned writes the disk acknowledged.
    written: RangeSet,
    /// Subset of `written` that has crossed an fsync. Only this may be persisted.
    durable: RangeSet,
    /// Currently out on lease. Disjoint from `written` by construction.
    leased: RangeSet,
    leases: BTreeMap<LeaseId, Lease>,
    next_lease_id: u64,
    /// Leases surrendered without being finished, reclaimable first.
    surrendered: RangeSet,
    /// Stream mode ([`Self::set_stream_mode`]): splits never cut below what a
    /// victim has been cleared to write.
    stream: bool,
    /// When a refused split was last logged ([`REFUSAL_LOG_EVERY`]).
    refusal_logged: Option<Instant>,
    /// Stream mode: each worker's own useful rate over its last request
    /// ([`Lease::observed_bps`] when the request ended), for the straggler
    /// rule's thief (F2, [`SplitTerms::thief_own`]).
    worker_bps: BTreeMap<(InterfaceId, WorkerId), f64>,
    /// When each link's workers last started again: a request issued before
    /// says nothing of them ([`Self::forget_worker_rates`]).
    forgotten: BTreeMap<InterfaceId, Instant>,
}

impl ChunkLedger {
    /// A request ended: its worker's own rate over it is kept for the
    /// straggler rule (F2), where measured. One that delivered nothing, or
    /// ended at no rate, leaves its worker none (not an older, faster one);
    /// one too short to measure leaves what was kept. A request issued
    /// before its link's workers started again says nothing of the new ones.
    fn note_worker_rate(&mut self, lease: &Lease) {
        if self.forgotten.get(&lease.iface).is_some_and(|t| lease.issued_at < *t) {
            return;
        }
        match lease.observed_bps {
            Some(bps) if bps.is_finite() && bps > 0.0 => {
                self.worker_bps.insert((lease.iface, lease.worker), bps);
            }
            None if lease.received > 0 => {}
            _ => {
                self.worker_bps.remove(&(lease.iface, lease.worker));
            }
        }
    }

    /// A link's workers start again (a new epoch: readmitted, or its
    /// address moved): what its old ones measured, or measure before their
    /// requests end, says nothing of them.
    pub fn forget_worker_rates(&mut self, iface: InterfaceId) {
        self.worker_bps.retain(|(i, _), _| *i != iface);
        self.forgotten.insert(iface, Instant::now());
    }

    /// A worker's request runs on another connection than its last one
    /// (that one gone, busy or failed): what it kept was that connection's
    /// rate, and only one measured on this one counts now.
    pub fn forget_worker_rate(&mut self, iface: InterfaceId, worker: WorkerId) {
        self.worker_bps.remove(&(iface, worker));
    }

    pub fn new(job_id: JobId, total: u64) -> Self {
        Self {
            job_id,
            total,
            generation: Generation(1),
            written: RangeSet::new(),
            durable: RangeSet::new(),
            leased: RangeSet::new(),
            leases: BTreeMap::new(),
            next_lease_id: 1,
            surrendered: RangeSet::new(),
            stream: false,
            refusal_logged: None,
            worker_bps: BTreeMap::new(),
            forgotten: BTreeMap::new(),
        }
    }

    /// Continuous streams: each lease is one request's whole span, placed by
    /// [`Self::acquire_stream`], and a split of a live lease never reaches
    /// below the bytes its worker has been cleared to write
    /// ([`Lease::unclaimed_tail`]), so no write can land in bytes that have
    /// changed hands. Off, the ledger behaves exactly as before.
    pub fn set_stream_mode(&mut self, on: bool) {
        self.stream = on;
    }

    pub fn stream_mode(&self) -> bool {
        self.stream
    }

    /// Bytes each interface holds on lease and has not yet delivered.
    /// Diagnostics only.
    pub fn reserved_by_iface(&self) -> BTreeMap<InterfaceId, u64> {
        let mut out = BTreeMap::new();
        for l in self.leases.values() {
            *out.entry(l.iface).or_insert(0) += l.range.len().saturating_sub(l.received);
        }
        out
    }

    /// Ledger restored from a persisted manifest.
    ///
    /// Persisted state is untrusted: it is normalised and clamped to the file
    /// size, so a corrupt or hand-edited manifest cannot make the engine skip
    /// bytes it never downloaded. Restored ranges are `durable` by definition —
    /// they survived a process boundary.
    pub fn restore(job_id: JobId, total: u64, durable: RangeSet) -> Self {
        let clamped = RangeSet::from_unsorted(
            durable
                .iter()
                .filter_map(|r| {
                    let start = r.start.min(total);
                    let end = r.end.min(total);
                    (start < end).then(|| ByteRange::new(start, end))
                })
                .collect(),
        );
        Self {
            job_id,
            total,
            generation: Generation(1),
            written: clamped.clone(),
            durable: clamped,
            leased: RangeSet::new(),
            leases: BTreeMap::new(),
            next_lease_id: 1,
            surrendered: RangeSet::new(),
            stream: false,
            refusal_logged: None,
            worker_bps: BTreeMap::new(),
            forgotten: BTreeMap::new(),
        }
    }

    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// Abandon the current attempt: every lease is dropped and late results
    /// from it will be refused.
    ///
    /// Written bytes survive — a torn-down attempt does not undo work that
    /// reached the disk.
    pub fn bump_generation(&mut self) -> Generation {
        for lease in std::mem::take(&mut self.leases).into_values() {
            let tail = lease.unstarted_tail();
            if !tail.is_empty() {
                self.leased.remove(tail);
            }
        }
        self.surrendered = RangeSet::new();
        self.generation = Generation(self.generation.0 + 1);
        self.generation
    }

    /// Bytes the disk has acknowledged.
    pub fn written_bytes(&self) -> u64 {
        self.written.total_bytes()
    }

    /// Bytes that have crossed an fsync.
    pub fn durable_bytes(&self) -> u64 {
        self.durable.total_bytes()
    }

    /// The durable set — the only thing safe to persist.
    pub fn durable(&self) -> &RangeSet {
        &self.durable
    }

    /// The written set, for progress reporting.
    pub fn written(&self) -> &RangeSet {
        &self.written
    }

    /// Promote `synced` to durable: the written set as it was **before** an
    /// fsync of the data file that has since completed.
    ///
    /// Before, not after. The writer works in order, so every write
    /// acknowledged before the sync was asked for is behind it. Writes
    /// acknowledged while it ran, or the moment it returned, are written but
    /// may be only in the page cache, and the set read after the sync names
    /// them too. Promoting anything else is indistinguishable from lying
    /// about what is on disk.
    pub fn mark_durable(&mut self, synced: &RangeSet) {
        for r in synced.iter() {
            self.durable.insert(*r);
        }
    }

    /// True when every byte has been written.
    pub fn is_complete(&self) -> bool {
        self.total > 0 && self.written.covers(&ByteRange::new(0, self.total))
    }

    /// True when every byte is durable.
    pub fn is_durably_complete(&self) -> bool {
        self.total > 0 && self.durable.covers(&ByteRange::new(0, self.total))
    }

    pub fn open_lease_count(&self) -> usize {
        self.leases.len()
    }

    pub fn leases(&self) -> impl Iterator<Item = &Lease> {
        self.leases.values()
    }

    /// Exactly what is not yet written, within the file.
    pub fn missing(&self) -> Vec<ByteRange> {
        self.written.gaps_within(self.total)
    }

    /// Ranges neither written nor currently leased — free to hand out.
    pub fn available(&self) -> Vec<ByteRange> {
        let mut taken = self.written.clone();
        for r in self.leased.iter() {
            taken.insert(*r);
        }
        taken.gaps_within(self.total)
    }

    /// Leases handed out so far: in stream mode one a request (IDM-REA
    /// feature 1 asks whether a file came in more than one response).
    pub fn leases_issued(&self) -> u64 {
        self.next_lease_id.saturating_sub(1)
    }

    /// Bytes not yet written (including bytes in flight).
    pub fn outstanding_bytes(&self) -> u64 {
        self.total.saturating_sub(self.written.total_bytes())
    }

    /// The requests on `iface` stuck on their responses: waiting for bytes
    /// (nothing cleared to write is unwritten: not held by the disk or a speed
    /// limit) with no progress for `max_idle`, the takeover threshold. And when
    /// the next of the others waiting for bytes will have made none for that
    /// long.
    pub fn stale_on(&self, iface: InterfaceId, max_idle: Duration, now: Instant) -> (usize, Option<Instant>) {
        let mut stale = 0;
        let mut next: Option<Instant> = None;
        for l in self.leases.values().filter(|l| l.iface == iface && l.awaiting_bytes()) {
            if l.is_stale(now, max_idle) {
                stale += 1;
            } else {
                let at = l.last_progress + max_idle;
                next = Some(next.map_or(at, |n| n.min(at)));
            }
        }
        (stale, next)
    }

    /// Take over the request on `iface` stuck on its response for the longest
    /// ([`stale_on`](Self::stale_on)), once that is `max_idle` or more: it is
    /// released as [`reclaim_economical`](Self::reclaim_economical) releases a
    /// stale lease (its worker's later claims and commits are refused by lease
    /// identity),
    /// and up to `want` bytes from where its unstarted part begins are leased
    /// to `worker`. Nothing else: a worker admitted only to replace a stuck
    /// request (W2-F13) never takes new work. `None` when no request there is
    /// stuck, or the stuck one has nothing left unstarted.
    pub fn take_over_stuck(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        want: u64,
        max_idle: Duration,
        now: Instant,
    ) -> Option<Lease> {
        let (id, tail) = self
            .leases
            .values()
            .filter(|l| l.iface == iface && l.awaiting_bytes() && l.is_stale(now, max_idle))
            .min_by_key(|l| l.last_progress)
            .map(|l| (l.id, l.unstarted_tail()))?;
        self.release(id);
        if tail.is_empty() {
            return None;
        }
        let range = ByteRange::new(tail.start, tail.start + want.max(1).min(tail.len()));
        tracing::debug!(lease = %id, thief = %iface, range = %range, "replaced a request that had made no progress");
        Some(self.take_free(iface, worker, range, now))
    }

    /// Take up to `want` bytes of unclaimed work.
    ///
    /// Work comes from the earliest free gap so the file fills roughly
    /// front-to-back, which keeps partial files usable and sequential playback
    /// viable.
    pub fn acquire(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        want: u64,
    ) -> Result<Lease, NoWork> {
        debug_assert!(want > 0, "acquire(0) is a caller bug");
        let Some(gap) = self.available().first().copied() else {
            return Err(if self.leases.is_empty() {
                NoWork::Complete
            } else {
                NoWork::AllLeased
            });
        };
        let take = want.min(gap.len());
        let range = ByteRange::new(gap.start, gap.start + take);
        self.leased.insert(range);
        self.surrendered.remove(range);
        Ok(self.issue(iface, worker, range, Instant::now()))
    }

    /// Take up to `want` bytes for one stream request, in this order:
    ///
    /// 1. **Continue.** The free bytes starting at `after`, the exact end of
    ///    this worker's previous request: the same connection goes straight on
    ///    through the file.
    /// 2. **Take over.** A reservation starting at `after` whose worker has
    ///    delivered nothing and been cleared to write nothing
    ///    ([`Lease::untouched`]) for at least `takeover_grace` of its link.
    ///    The old lease is removed in the same critical section that issues
    ///    the new one, so its worker's later `claim`/`commit` are refused by
    ///    lease identity and nothing of it can already be on its way to disk.
    /// 3. **Place.** The largest free gap starting within `window` of the
    ///    first free byte. When a live request ends exactly where the gap
    ///    begins, the new request starts in the gap's middle, leaving the
    ///    front half for that request's worker to continue into; otherwise at
    ///    the gap's start. The window keeps every write close to the data
    ///    already written: a far write on a file not yet filled makes NTFS
    ///    zero everything before it, synchronously. A gap is split only when
    ///    each part is at least `min_split` (the engine passes the request
    ///    size, so a split never leaves a fragment shorter than one request).
    ///
    /// A request never crosses the next reserved or written byte: it takes
    /// at most the free gap it starts in.
    #[allow(clippy::too_many_arguments)]
    pub fn acquire_stream(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        want: u64,
        after: Option<u64>,
        window: u64,
        min_split: u64,
        takeover_grace: &dyn Fn(InterfaceId) -> Duration,
        now: Instant,
    ) -> Result<(Lease, Placement), NoWork> {
        debug_assert!(want > 0, "acquire_stream(0) is a caller bug");
        let want = want.max(1);
        let gaps = self.available();

        if let Some(end) = after {
            // A gap containing `end` must start there: the bytes before it
            // were this worker's own, and it finished them.
            if let Some(gap) = gaps.iter().find(|g| g.start == end).copied() {
                let range = ByteRange::new(end, end + whole_if_sliver(want, gap.len()));
                return Ok((self.take_free(iface, worker, range, now), Placement::Continued));
            }
            let idle_neighbour = self
                .leases
                .values()
                .find(|l| {
                    l.range.start == end
                        && l.untouched()
                        && now.saturating_duration_since(l.issued_at) >= takeover_grace(l.iface)
                })
                .map(|l| l.id);
            if let Some(id) = idle_neighbour {
                let old = self.leases.remove(&id).expect("found above");
                self.note_worker_rate(&old);
                let take = want.min(old.range.len());
                let mine = ByteRange::new(end, end + take);
                let rest = ByteRange::new(mine.end, old.range.end);
                if !rest.is_empty() {
                    // Free again, for whoever comes next.
                    self.leased.remove(rest);
                }
                tracing::debug!(
                    lease = %old.id,
                    owner = %old.iface,
                    thief = %iface,
                    range = %mine,
                    "took over a neighbouring request that had delivered nothing"
                );
                return Ok((self.issue(iface, worker, mine, now), Placement::TookOver));
            }
        }

        let Some(first) = gaps.first().copied() else {
            return Err(if self.leases.is_empty() {
                NoWork::Complete
            } else {
                NoWork::AllLeased
            });
        };
        let window_end = first.start.saturating_add(window.max(1)).min(self.total);
        let clipped = |g: &ByteRange| ByteRange::new(g.start, g.end.min(window_end).max(g.start));
        let gap = gaps
            .iter()
            .filter(|g| g.start < window_end)
            // Largest within the window; the earliest of equals.
            .max_by(|a, b| clipped(a).len().cmp(&clipped(b).len()).then(b.start.cmp(&a.start)))
            .copied()
            .unwrap_or(first);
        let span = clipped(&gap);
        let live_left = gap.start > 0 && self.leases.values().any(|l| l.range.end == gap.start);
        let min_split = min_split.max(1);
        let (start, placement) = if live_left && span.len() >= min_split.saturating_mul(2) {
            let mid = gap.start + span.len() / 2;
            let aligned = mid - mid % PLACEMENT_ALIGN;
            let start = if aligned >= gap.start + min_split { aligned } else { mid };
            (start, Placement::Midpoint)
        } else {
            (gap.start, Placement::GapStart)
        };
        let range = ByteRange::new(start, start + whole_if_sliver(want, gap.end - start));
        Ok((self.take_free(iface, worker, range, now), placement))
    }

    /// Lease up to `want` bytes from `from`, for a response already on its
    /// way from there (the probe's own, which asked from the first byte the
    /// download needs). Only from a free byte, and never past the free gap
    /// it is in; `None` when `from` is written or leased.
    pub fn acquire_at(&mut self, iface: InterfaceId, worker: WorkerId, from: u64, want: u64, now: Instant) -> Option<Lease> {
        let gap = self.available().into_iter().find(|g| g.start <= from && from < g.end)?;
        let range = ByteRange::new(from, from + want.max(1).min(gap.end - from));
        Some(self.take_free(iface, worker, range, now))
    }

    /// Lease `range`, which must be free.
    fn take_free(&mut self, iface: InterfaceId, worker: WorkerId, range: ByteRange, now: Instant) -> Lease {
        self.leased.insert(range);
        self.surrendered.remove(range);
        self.issue(iface, worker, range, now)
    }

    /// Stream mode: measure each live request's own delivery rate.
    ///
    /// A window opens at the first call after a request has delivered a byte
    /// and closes at the first call `window` or more later, giving
    /// [`Lease::observed_bps`] for it, zero included. The first whole window
    /// is not used: a response spends it ramping up. Off stream mode, nothing.
    pub fn observe_rates(&mut self, now: Instant, window: Duration) {
        if !self.stream {
            return;
        }
        for l in self.leases.values_mut() {
            if l.received == 0 {
                continue;
            }
            let Some((at, from)) = l.rate_mark else {
                l.rate_mark = Some((now, l.received));
                continue;
            };
            let span = now.saturating_duration_since(at);
            if span < window || span.is_zero() {
                continue;
            }
            let bps = l.received.saturating_sub(from) as f64 / span.as_secs_f64();
            l.rate_windows = l.rate_windows.saturating_add(1);
            if l.rate_windows >= 2 {
                l.observed_bps = Some(bps);
            }
            l.rate_mark = Some((now, l.received));
        }
    }

    /// Stream mode: give back the future of every request that would finish
    /// long after the download.
    ///
    /// `download_eta` is when everything outstanding is expected to be done at
    /// the download's current useful rate (`None` when nothing measures it,
    /// and then no request is judged by its rate). A request whose unclaimed future
    /// would take more than [`STRAGGLER_FACTOR`] times that at its own
    /// [`observed`](Lease::observed_bps) rate keeps only `keep_at_least` of
    /// its link (what one of its responses already has on the wire, which a
    /// cut would throw away); the rest is free again, for any worker. Nothing
    /// it has received or been cleared to write moves, and its worker learns
    /// of the new end from [`claim`](Self::claim), as a split victim does,
    /// then asks for its next request at once. A release smaller than
    /// `release_at_least` of the link is not worth the request it costs.
    ///
    /// This is how work owned before a path changed leaves it: judged by the
    /// request's own measured rate, not the link's average, which lags; and
    /// given back whole, not kept in proportion, because a rate measured
    /// under the old conditions says nothing about what a new request would
    /// get. The new request finds out.
    ///
    /// A request that has delivered nothing and been cleared to write nothing
    /// has no rate to judge. Once `silent_grace` of its link has passed since
    /// it was issued, it is as far behind as a stopped one, and is given back
    /// whole, as a [takeover](Self::acquire_stream) would take it: its worker
    /// learns from `claim` that it no longer exists. A link with no grace
    /// (`None`) is never judged on silence; the caller gives none while no
    /// link delivers, so a slow first byte on the only link is waited for.
    ///
    /// `keep_at_least` and `release_at_least` are asked per request: a
    /// request's own rate prices what its response has on the wire better
    /// than its link's average (F1, [`Lease::in_flight`]).
    pub fn release_stragglers(
        &mut self,
        now: Instant,
        download_eta: Option<Duration>,
        keep_at_least: &dyn Fn(&Lease) -> u64,
        release_at_least: &dyn Fn(&Lease) -> u64,
        silent_grace: &dyn Fn(InterfaceId) -> Option<Duration>,
    ) -> Vec<Released> {
        self.release_stragglers_with(now, download_eta, None, false, keep_at_least, release_at_least, silent_grace)
    }

    /// [`Self::release_stragglers`], and while a preview waits for the start
    /// of the file, [`StartDue`]: a request inside the start on a link
    /// another link far outpaces is judged against when the start is due at
    /// the links' measured rates, not against the whole download, and may
    /// give back as little as `least`. A piece of the start that would
    /// arrive long after the rest of it holds the preview back alone; given
    /// back, the faster link fetches it (MP3 Phase E: one request on a
    /// 0.1 MB/s link beside a 1.9 MB/s one held a 1 MiB preview to 3.7 s).
    /// A link no other outpaces keeps its pieces: at the end of the start
    /// every last piece looks late against the time left, and giving one
    /// back to a link no faster only pays for a new request (measured: two
    /// equal links with 20 and 300 ms round trips, +94 ms to the preview).
    ///
    /// In the `tail` the cut is where the straggler's wire ends, not rounded
    /// up to a placement boundary: what rounding would keep on a request
    /// trickling at a few KB/s, up to 64 KiB, is what the end of the
    /// download would wait for (RC2 tail stall, F3).
    #[allow(clippy::too_many_arguments)]
    pub fn release_stragglers_with(
        &mut self,
        now: Instant,
        download_eta: Option<Duration>,
        prefix: Option<StartDue<'_>>,
        tail: bool,
        keep_at_least: &dyn Fn(&Lease) -> u64,
        release_at_least: &dyn Fn(&Lease) -> u64,
        silent_grace: &dyn Fn(InterfaceId) -> Option<Duration>,
    ) -> Vec<Released> {
        let mut out = Vec::new();
        if !self.stream {
            return out;
        }
        let silent: Vec<LeaseId> = self
            .leases
            .values()
            .filter(|l| {
                l.untouched() && silent_grace(l.iface).is_some_and(|g| now.saturating_duration_since(l.issued_at) >= g)
            })
            .map(|l| l.id)
            .collect();
        for id in silent {
            let l = self.leases.remove(&id).expect("listed above");
            self.note_worker_rate(&l);
            self.leased.remove(l.range);
            tracing::debug!(lease = %id, iface = %l.iface, released = %l.range, "released a request that never delivered");
            out.push(Released { lease: id, iface: l.iface, range: l.range, whole: true, level_epoch: l.level_epoch });
        }
        let horizon = download_eta.map(|d| d.as_secs_f64()).filter(|h| h.is_finite() && *h > 0.0);
        let prefix = prefix.filter(|p| p.due.as_secs_f64().is_finite() && !p.due.is_zero());
        if horizon.is_none() && prefix.is_none() {
            return out;
        }
        // Behind is relative: while no request is moving at all (the origin
        // paused every one of them), none is behind the others.
        if !self.leases.values().any(|l| l.observed_bps.is_some_and(|r| r > 0.0)) {
            return out;
        }
        for l in self.leases.values_mut() {
            let Some(bps) = l.observed_bps.filter(|r| r.is_finite() && *r >= 0.0) else {
                continue;
            };
            let future = l.unclaimed_tail();
            if future.is_empty() {
                continue;
            }
            let in_start = prefix.as_ref().filter(|p| future.start < p.end && (p.outpaced)(l.iface));
            let Some(horizon) = [horizon, in_start.map(|p| p.due.as_secs_f64())].into_iter().flatten().reduce(f64::min) else {
                continue;
            };
            let straggles = bps <= 0.0 || future.len() as f64 / bps > STRAGGLER_FACTOR * horizon;
            if !straggles {
                continue;
            }
            // The freed part starts on a round boundary, as placements do,
            // where one is left before the end; in the tail, where the wire
            // ends.
            let cut = future.start.saturating_add(keep_at_least(l)).min(future.end);
            let aligned = cut.div_ceil(PLACEMENT_ALIGN).saturating_mul(PLACEMENT_ALIGN);
            let cut = if aligned < future.end && !tail { aligned } else { cut };
            let range = ByteRange::new(cut, future.end);
            let least = in_start.map_or_else(|| release_at_least(l), |p| p.least);
            if range.is_empty() || range.len() < least {
                continue;
            }
            // Under the caller's lock, as every transfer of ownership is: the
            // end moves back and the bytes are free in one step.
            l.range = ByteRange::new(l.range.start, cut);
            self.leased.remove(range);
            tracing::debug!(lease = %l.id, iface = %l.iface, released = %range, bps, "released a straggler's future");
            out.push(Released { lease: l.id, iface: l.iface, range, whole: false, level_epoch: l.level_epoch });
        }
        out
    }

    /// Bytes from the first byte of the file on, written without a gap.
    pub fn written_prefix(&self) -> u64 {
        self.written.iter().next().filter(|r| r.start == 0).map_or(0, |r| r.end)
    }

    /// Stream mode, while a preview waits for the start of the file,
    /// `[0, prefix_end)`: the earliest free bytes there, at most `piece` of
    /// them, for one request. `None` when none of the start is free, and off
    /// stream mode: the caller places as usual. Free bytes only, as every
    /// placement takes, so nothing anyone owns or has written moves.
    pub fn acquire_prefix(&mut self, iface: InterfaceId, worker: WorkerId, prefix_end: u64, piece: u64) -> Option<Lease> {
        if !self.stream {
            return None;
        }
        let end = prefix_end.min(self.total);
        let gap = self.available().into_iter().find(|g| g.start < end)?;
        let range = ByteRange::new(gap.start, gap.start + piece.max(1).min(gap.len()));
        Some(self.take_free(iface, worker, range, Instant::now()))
    }

    /// Stream mode: make room for a preview waiting on the start of the file,
    /// `[0, prefix_end)`, so that requests of about `piece` bytes fetch what
    /// is missing of it side by side, instead of one request fetching it at
    /// its share of the line.
    ///
    /// 1. A request inside the start keeps one piece past what it has been
    ///    cleared to write (at least `keep_at_least` of its link: what one of
    ///    its responses already has on the wire) and gives back the rest.
    /// 2. Requests wholly past the start, the most future first, keep only
    ///    `keep_at_least` and give back the rest, until there are as many of
    ///    them as there are free pieces of the start.
    ///
    /// Their workers learn of their new ends from [`claim`](Self::claim), as
    /// a straggler's do ([`Self::release_stragglers`]), and ask again at
    /// once; [`Self::acquire_prefix`] then hands them the start. Nothing
    /// anyone has received or been cleared to write moves. Off stream mode,
    /// nothing.
    pub fn yield_to_prefix(&mut self, prefix_end: u64, piece: u64, keep_at_least: &dyn Fn(InterfaceId) -> u64) -> Vec<Released> {
        let mut out = Vec::new();
        let end = prefix_end.min(self.total);
        if !self.stream || end == 0 {
            return out;
        }
        let piece = piece.max(1);
        // Under the caller's lock, as every transfer of ownership is: the end
        // moves back and the bytes are free in one step. The freed part
        // starts on a round boundary where one is left before the end.
        let shorten = |l: &mut Lease, keep: u64, leased: &mut RangeSet, out: &mut Vec<Released>| {
            let future = l.unclaimed_tail();
            let cut = future.start.saturating_add(keep).min(future.end);
            let aligned = cut.div_ceil(PLACEMENT_ALIGN).saturating_mul(PLACEMENT_ALIGN);
            let cut = if aligned < future.end { aligned } else { cut };
            let range = ByteRange::new(cut, future.end);
            if range.is_empty() {
                return;
            }
            l.range = ByteRange::new(l.range.start, cut);
            leased.remove(range);
            tracing::debug!(lease = %l.id, iface = %l.iface, released = %range, "gave back work to fetch the start of the file first");
            out.push(Released { lease: l.id, iface: l.iface, range, whole: false, level_epoch: l.level_epoch });
        };
        for l in self.leases.values_mut() {
            if !l.unclaimed_tail().is_empty() && l.unclaimed_tail().start < end {
                shorten(l, piece.max(keep_at_least(l.iface)), &mut self.leased, &mut out);
            }
        }
        let free: u64 = self.available().iter().map(|g| g.end.min(end).saturating_sub(g.start)).sum();
        let helpers = free.div_ceil(piece) as usize;
        let mut beyond: Vec<(u64, LeaseId)> = self
            .leases
            .values()
            .filter(|l| l.unclaimed_tail().start >= end)
            .map(|l| (l.unclaimed_tail().len(), l.id))
            .collect();
        beyond.sort_by(|a, b| b.cmp(a));
        for (_, id) in beyond.into_iter().take(helpers) {
            let l = self.leases.get_mut(&id).expect("listed above");
            shorten(l, keep_at_least(l.iface), &mut self.leased, &mut out);
        }
        out
    }

    /// Reclaim work from somewhere safer than a live worker, if possible.
    ///
    /// Sources are tried in descending order of safety:
    ///
    /// 1. leases belonging to an interface that was declared dead
    /// 2. leases whose worker has stalled past `max_idle`
    /// 3. explicitly surrendered ranges
    /// 4. only if `allow_active_split`, the un-received tail of a live lease
    ///
    /// Splitting a live lease is correct but contended, and correctness is
    /// worth more than an aggressive scheduler — so it is last and optional.
    /// Crucially, no source ever reclaims bytes a worker has already written,
    /// nor bytes another live worker may still validly commit.
    pub fn reclaim(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        min_tail: u64,
        max_idle: Duration,
        allow_active_split: bool,
        now: Instant,
    ) -> Option<(Lease, StealSource)> {
        self.reclaim_weighted(
            iface,
            worker,
            min_tail,
            max_idle,
            allow_active_split,
            now,
            &BTreeMap::new(),
        )
    }

    /// [`reclaim`](Self::reclaim), with measured per-connection rates.
    ///
    /// Rates change only *which* live lease is split and *where*, never what
    /// may be reclaimed — every ownership rule above is identical.
    ///
    /// * **Victim:** the lease with the longest estimated time to finish
    ///   (`remaining / rate of its link`), not merely the most bytes. A 4 MiB
    ///   lease on a 100 KB/s link is the straggler; a 16 MiB lease on a
    ///   100 MB/s link is not.
    /// * **Split point:** the thief takes a share of the unstarted tail in
    ///   proportion to its own rate, so both halves are expected to finish at
    ///   about the same moment. A fast worker stealing from a ten-times slower
    ///   one takes ~90 % of what is left rather than half, which is the
    ///   difference between avoiding the slow tail and merely halving it.
    ///
    /// With no rates for a link the old behaviour applies: most bytes, split
    /// in the middle.
    #[allow(clippy::too_many_arguments)]
    pub fn reclaim_weighted(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        min_tail: u64,
        max_idle: Duration,
        allow_active_split: bool,
        now: Instant,
        rates: &BTreeMap<InterfaceId, f64>,
    ) -> Option<(Lease, StealSource)> {
        self.reclaim_measured(
            iface,
            worker,
            min_tail,
            max_idle,
            allow_active_split,
            now,
            rates,
            &BTreeMap::new(),
        )
    }

    /// [`reclaim_weighted`](Self::reclaim_weighted), knowing how many bytes
    /// one connection on each link has in flight.
    ///
    /// Splitting a live lease cuts its response short at the seam, and what
    /// the origin had already sent past the seam is thrown away: it crossed
    /// the wire, and on a metered link it was paid for. That is about one
    /// bandwidth-delay product of the victim's link (`in_flight`). A split
    /// is only worth it when the thief takes at least **twice** that: a
    /// stolen tail no longer than what is already on its way to the victim
    /// is fetched twice and finishes no sooner. Links with no estimate are
    /// split as before.
    #[allow(clippy::too_many_arguments)]
    pub fn reclaim_measured(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        min_tail: u64,
        max_idle: Duration,
        allow_active_split: bool,
        now: Instant,
        rates: &BTreeMap<InterfaceId, f64>,
        in_flight: &BTreeMap<InterfaceId, u64>,
    ) -> Option<(Lease, StealSource)> {
        let terms = SplitTerms { rates: rates.clone(), in_flight: in_flight.clone(), ..SplitTerms::default() };
        self.reclaim_economical(iface, worker, min_tail, max_idle, allow_active_split, now, &terms)
    }

    /// [`reclaim_measured`](Self::reclaim_measured), with [`SplitTerms`].
    ///
    /// * **Cost (F1):** a request with a rate of its own is priced by it:
    ///   [`Lease::in_flight`] at its link's latency, not its link's average
    ///   over the connections running now, which lags a change by seconds.
    /// * **Own link (RC2 request economy):** a split of a lease on the
    ///   thief's *own* link must take at least `own_link_secs` of the
    ///   victim's time. Two connections of one link run at about the same
    ///   rate, so such a split saves at most half of what the victim has
    ///   left, and costs a request the origin counts: below about a second
    ///   of the connection's time the saving is the turnaround it pays. A
    ///   lease on another link is judged by `min_tail` alone, as before:
    ///   there a slow link's small lease is exactly the straggler worth
    ///   taking.
    /// * **Tail takeover (F2):** in the tail, a victim whose own rate says it
    ///   will finish more than [`STRAGGLER_FACTOR`] times later than the
    ///   thief could (one turnaround, then all of it at the thief's rate)
    ///   keeps only what its response has on the wire, and the thief takes
    ///   the rest: no `min_tail` remainder, which at a few KB/s is itself
    ///   seconds of stall (12.8 s in RC2's G3r-vg-2).
    #[allow(clippy::too_many_arguments)]
    pub fn reclaim_economical(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        min_tail: u64,
        max_idle: Duration,
        allow_active_split: bool,
        now: Instant,
        terms: &SplitTerms,
    ) -> Option<(Lease, StealSource)> {
        let rates = &terms.rates;
        // 1 & 2 — leases that are no longer being served. Drop them, which
        // returns their unstarted tails to the free pool, then acquire normally.
        let dead: Vec<LeaseId> = self
            .leases
            .values()
            .filter(|l| l.is_dead(now, max_idle))
            .map(|l| l.id)
            .collect();
        if !dead.is_empty() {
            for id in dead {
                self.release(id);
            }
            if let Ok(lease) = self.acquire(iface, worker, min_tail.max(1)) {
                return Some((lease, StealSource::ExpiredLease));
            }
        }

        // 3 — explicitly surrendered work. Copy the span out before mutating,
        // so the borrow of the set ends first.
        let surrendered_head = self.surrendered.iter().next().copied();
        if let Some(r) = surrendered_head {
            self.surrendered.remove(r);
            self.leased.insert(r);
            return Some((self.issue(iface, worker, r, now), StealSource::Surrendered));
        }

        if !allow_active_split {
            return None;
        }

        // 3b — a lease that has received nothing, on another link that is
        // delivering nothing, while the thief's link is: taken whole. Releasing
        // it is what the idle timeout would do later; the silent worker learns
        // from `clamp` that the lease is gone, as a split victim does.
        let rate = |i: InterfaceId| rates.get(&i).copied().filter(|r| r.is_finite() && *r > 0.0);
        let stream = self.stream;
        if rate(iface).is_some() {
            let silent = self
                .leases
                .values()
                .filter(|l| {
                    l.iface != iface
                        && l.received == 0
                        // Stream mode: not even a write cleared.
                        && (!stream || l.claimed == 0)
                        && rate(l.iface).is_none()
                        && now.saturating_duration_since(l.issued_at) >= SILENT_LEASE_GRACE
                })
                .min_by_key(|l| l.range.start)
                .map(|l| (l.id, l.range));
            if let Some((id, range)) = silent {
                if let Some(gone) = self.leases.remove(&id) {
                    self.note_worker_rate(&gone);
                }
                tracing::debug!(lease = %id, thief = %iface, range = %range, "took a silent lease whole");
                return Some((self.issue(iface, worker, range, now), StealSource::SilentLease));
            }
        }

        self.split_live(iface, worker, min_tail, now, terms, false)
    }

    /// What W2-F13 admits a parked worker of `iface` to replace beside a
    /// stuck request (81): a straggler of its own link, taken over as
    /// [`Self::reclaim_economical`] takes one (F2: it keeps its wire, the
    /// worker takes the rest), and nothing else. On the only link the tail
    /// sheds the level to the requests left, one at the very end; when that
    /// one collapsed (10 kB/s), every other worker was parked, nobody took
    /// it over, and it trickled to the end: 30 s for 300 KiB.
    pub fn take_over_straggler(&mut self, iface: InterfaceId, worker: WorkerId, now: Instant, terms: &SplitTerms) -> Option<Lease> {
        self.split_live(iface, worker, 1, now, terms, true).map(|(lease, _)| lease)
    }

    /// The requests on `iface` that `worker` would take over now as
    /// stragglers ([`Self::take_over_straggler`]).
    pub fn stragglers_on(&self, iface: InterfaceId, worker: WorkerId, terms: &SplitTerms) -> usize {
        self.leases.values().filter(|l| l.iface == iface && self.straggles(l, iface, worker, terms)).count()
    }

    /// F2: in the tail, a request taken over. Its own rate (a window with
    /// nothing delivered counts, as no rate at all) finishes what it has
    /// left more than STRAGGLER_FACTOR times later than the thief would:
    /// one turnaround, then all of it at the thief's rate. It keeps its
    /// wire, so nothing past the seam is in flight to be thrown away, and
    /// the thief takes at least a socket read: twice the wire, the rule
    /// for a cut in proportion, would leave up to 32 KiB on a flow at a
    /// few KB/s.
    ///
    /// c13: or less than a socket read, when what moves pays for its own
    /// request by the same rule: at the victim's rate it would finish more
    /// than STRAGGLER_FACTOR times later than one turnaround and the
    /// thief's time for it. A straggler released while its rate window
    /// still held the bytes from before its collapse kept a wire priced at
    /// that rate (26-33 KiB at 0.7-0.9 MB/s, where a 10 kB/s flow has
    /// 16 KiB); under two wires it was cut no more and trickled the rest,
    /// 1-1.7 s, at the end of one fragmented resume in eleven
    /// (TEST-FIXES.md, "a straggler released mid-collapse"). Its own rate
    /// catches up a window later, and what it kept past its present wire
    /// is then taken.
    fn straggles(&self, l: &Lease, iface: InterfaceId, worker: WorkerId, terms: &SplitTerms) -> bool {
        let stream = self.stream;
        let measured = if stream { l.observed_bps.filter(|r| r.is_finite() && *r >= 0.0) } else { None };
        let turnaround = terms.latency.get(&iface).map_or(0.0, Duration::as_secs_f64);
        // The thief at its own rate over its last request where kept
        // (`SplitTerms::thief_own`), else at its link's average.
        let own_thief = if stream && terms.thief_own { self.worker_bps.get(&(iface, worker)).copied() } else { None };
        let link = terms.rates.get(&iface).copied().filter(|r| r.is_finite() && *r > 0.0);
        let (Some(v), Some(t)) = (measured, own_thief.or(link)) else { return false };
        let left = splittable_of(l, stream).len();
        let wire = wire_of(l, terms);
        let moved = left.saturating_sub(wire);
        let late = |n: u64| n as f64 / v > STRAGGLER_FACTOR * (turnaround + n as f64 / t);
        terms.tail && moved > 0 && ((left >= wire.saturating_add(LinkState::MIN_IN_FLIGHT) && late(left)) || late(moved))
    }

    /// Step 4 of [`Self::reclaim_economical`]: split a live lease. With
    /// `only_stragglers`, only a straggler of `iface`'s own
    /// ([`Self::take_over_straggler`]).
    fn split_live(
        &mut self,
        iface: InterfaceId,
        worker: WorkerId,
        min_tail: u64,
        now: Instant,
        terms: &SplitTerms,
        only_stragglers: bool,
    ) -> Option<(Lease, StealSource)> {
        let rates = &terms.rates;
        let rate = |i: InterfaceId| rates.get(&i).copied().filter(|r| r.is_finite() && *r > 0.0);
        let stream = self.stream;
        // 4 — split the un-received tail of the least-advanced live lease.
        // Prefer a victim on another interface; splitting our own just churns
        // connections on the same link. In stream mode a request's own
        // measured rate, where it has one, says how slow it is better than
        // its link's average, which lags a change.
        let own_rate = |l: &Lease| if stream { l.observed_bps.filter(|r| r.is_finite() && *r > 0.0) } else { None };
        let eta = |l: &Lease| match own_rate(l).or_else(|| rate(l.iface)) {
            Some(r) => l.remaining() as f64 / r,
            // Unknown rate: rank by bytes, below any lease with a known rate
            // only when rates exist at all.
            None if rates.is_empty() => l.remaining() as f64,
            None => f64::MAX,
        };
        let wire = |l: &Lease| wire_of(l, terms);
        // The least a split must take from `l` to be worth the bytes it
        // throws away, and on the thief's own link the request it costs.
        let least_stolen = |l: &Lease| {
            let price = wire(l).max(terms.cut_cost.get(&l.iface).copied().unwrap_or(0));
            let least = min_tail.max(price.saturating_mul(2));
            if l.iface == iface {
                let own = own_rate(l).or_else(|| rate(l.iface)).map_or(0, |r| (r * terms.own_link_secs) as u64);
                least.max(own)
            } else {
                least
            }
        };
        let splittable = |l: &Lease| splittable_of(l, stream);
        // F2 ([`Self::straggles`]).
        let takes_over = |l: &Lease| self.straggles(l, iface, worker, terms);
        let by_finish = |a: &&Lease, b: &&Lease| {
            let ka = (a.iface != iface, eta(a));
            let kb = (b.iface != iface, eta(b));
            if rates.is_empty() {
                ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
            } else {
                // With rates, time-to-finish decides; interface is only a
                // tie-break.
                (ka.1, ka.0)
                    .partial_cmp(&(kb.1, kb.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }
        };
        let note = |l: &Lease, need: u64| RefusedSplit {
            lease: l.id,
            iface: l.iface,
            splittable: splittable(l).len(),
            need,
            link_in_flight: terms.in_flight.get(&l.iface).copied(),
            in_flight: wire(l),
            observed_bps: l.observed_bps,
        };
        let victim = self
            .leases
            .values()
            .filter(|l| match only_stragglers {
                true => l.iface == iface && takes_over(l),
                false => takes_over(l) || splittable(l).len() >= least_stolen(l).saturating_mul(2),
            })
            .max_by(by_finish)
            .map(|l| l.id);
        let Some(victim_id) = victim else {
            if only_stragglers {
                return None;
            }
            // Nothing qualifies: say why for the one that would finish last.
            let refused = self
                .leases
                .values()
                .filter(|l| !splittable(l).is_empty())
                .max_by(by_finish)
                .map(|l| note(l, least_stolen(l).saturating_mul(2)));
            if let Some(r) = refused {
                self.log_refused_split(now, iface, terms.tail, r, "too little left to split");
            }
            return None;
        };

        let thief_rate = rate(iface);
        let (whole, unstarted, victim_rate, keep_wire, least, refused) = {
            let v = self.leases.get(&victim_id)?;
            let whole = takes_over(v);
            // A takeover has paid for itself already (`takes_over`).
            let least = if whole { 1 } else { least_stolen(v) };
            (whole, splittable(v), own_rate(v).or_else(|| rate(v.iface)), wire(v), least, note(v, least))
        };
        let keep_len = if whole {
            // F2: the victim keeps what its response has on the wire.
            keep_wire.max(1)
        } else {
            // The thief's share, in proportion to its speed. Bounded so
            // neither side is left with a sliver that costs more in request
            // overhead than it saves.
            let thief_share = match (thief_rate, victim_rate) {
                (Some(t), Some(v)) => (t / (t + v)).clamp(0.1, 0.9),
                _ => 0.5,
            };
            let keep_len = ((unstarted.len() as f64) * (1.0 - thief_share)) as u64;
            keep_len.clamp(
                min_tail.min(unstarted.len() / 2).max(1),
                unstarted.len().saturating_sub(min_tail).max(1),
            )
        };
        // Split the *un-received* part only. Already-written bytes are never
        // reclaimable, and the boundary sits strictly ahead of the victim's
        // write cursor so the two workers cannot both target one byte.
        let at = unstarted.start + keep_len;
        let (keep, stolen) = unstarted.split_at(at)?;
        if stolen.len() < least {
            self.log_refused_split(now, iface, terms.tail, refused, "the stolen part would be too small");
            return None;
        }

        // Ownership transfer, atomic under the caller's lock: the victim's end
        // moves back and the new lease is issued in the same critical section,
        // so no interleaving can observe both owning the same byte.
        let victim = self.leases.get_mut(&victim_id)?;
        victim.range = ByteRange::new(victim.range.start, keep.end);
        let victim_iface = victim.iface;
        let observed_bps = victim.observed_bps;
        tracing::debug!(
            victim = %victim_id,
            %victim_iface,
            thief = %iface,
            stolen = %stolen,
            whole,
            in_flight = keep_wire,
            ?observed_bps,
            "split an active lease"
        );
        Some((
            self.issue(iface, worker, stolen, now),
            StealSource::ActiveSplit,
        ))
    }

    /// A split [`Self::reclaim_economical`] refused, logged at most every
    /// [`REFUSAL_LOG_EVERY`]: what the would-be victim is priced at, by its
    /// link's average and by its own rate, so a tail that waits can be read
    /// from the log.
    fn log_refused_split(&mut self, now: Instant, thief: InterfaceId, tail: bool, r: RefusedSplit, why: &'static str) {
        if !self.refusal_logged.is_none_or(|t| now.saturating_duration_since(t) >= REFUSAL_LOG_EVERY) {
            return;
        }
        self.refusal_logged = Some(now);
        tracing::debug!(
            victim = %r.lease,
            victim_iface = %r.iface,
            %thief,
            tail,
            splittable = r.splittable,
            need = r.need,
            in_flight_estimate = ?r.link_in_flight,
            in_flight = r.in_flight,
            observed_bps = ?r.observed_bps,
            why,
            "refused to split a live lease"
        );
    }

    fn issue(&mut self, iface: InterfaceId, worker: WorkerId, range: ByteRange, now: Instant) -> Lease {
        let id = LeaseId(self.next_lease_id);
        self.next_lease_id += 1;
        let lease = Lease {
            id,
            job_id: self.job_id,
            generation: self.generation,
            iface,
            worker,
            range,
            received: 0,
            claimed: 0,
            issued_at: now,
            last_progress: now,
            observed_bps: None,
            rate_mark: None,
            rate_windows: 0,
            level_epoch: 0,
            via: None,
        };
        self.leases.insert(id, lease.clone());
        lease
    }

    /// Record which connection level issued lease `id` (see
    /// [`Lease::level_epoch`]). Nothing else about the lease changes.
    pub fn set_level_epoch(&mut self, id: LeaseId, epoch: u64) {
        if let Some(l) = self.leases.get_mut(&id) {
            l.level_epoch = epoch;
        }
    }

    /// Record the HTTP version lease `id`'s response came over (see
    /// [`Lease::via`]). Nothing else about the lease changes.
    pub fn set_via(&mut self, id: LeaseId, version: crate::net::HttpVersion) {
        if let Some(l) = self.leases.get_mut(&id) {
            l.via = Some(version);
        }
    }

    /// How many of the `len` bytes at `offset` this lease still wants.
    ///
    /// Returns 0 when the lease is gone, superseded, owned by someone else, or
    /// was shortened past `offset`. Workers call this before every write, which
    /// is how a split victim learns to stop without any cross-task signalling.
    pub fn clamp(
        &self,
        id: LeaseId,
        generation: Generation,
        worker: WorkerId,
        offset: u64,
        len: u64,
    ) -> u64 {
        let Some(lease) = self.leases.get(&id) else {
            return 0;
        };
        if lease.generation != generation || lease.generation != self.generation {
            return 0;
        }
        if lease.worker != worker {
            return 0;
        }
        if offset != lease.next_offset() {
            return 0;
        }
        len.min(lease.range.end.saturating_sub(offset))
    }

    /// [`clamp`](Self::clamp) for a write the worker is about to make: the
    /// same answer, and the bytes granted are recorded as cleared
    /// ([`Lease::claimed`]) until the commit that follows the write.
    ///
    /// Only the write path calls this. An ownership probe that writes
    /// nothing uses `clamp`, so asking never counts as writing.
    pub fn claim(
        &mut self,
        id: LeaseId,
        generation: Generation,
        worker: WorkerId,
        offset: u64,
        len: u64,
    ) -> u64 {
        let granted = self.clamp(id, generation, worker, offset, len);
        if granted > 0 {
            if let Some(lease) = self.leases.get_mut(&id) {
                let through = offset + granted - lease.range.start;
                lease.claimed = lease.claimed.max(through);
            }
        }
        granted
    }

    /// Record that `len` bytes from the lease's cursor are on disk.
    ///
    /// The caller must have awaited a successful positioned write. A disk error
    /// must never reach this function — that is what turns a failed write into
    /// a successful range commit.
    pub fn commit(
        &mut self,
        id: LeaseId,
        generation: Generation,
        worker: WorkerId,
        len: u64,
    ) -> CommitOutcome {
        let current = self.generation;
        let Some(lease) = self.leases.get_mut(&id) else {
            return CommitOutcome::Rejected(CommitRejection::UnknownLease);
        };
        if lease.generation != generation || generation != current {
            return CommitOutcome::Rejected(CommitRejection::StaleGeneration {
                lease: lease.generation,
                current,
            });
        }
        if lease.worker != worker {
            return CommitOutcome::Rejected(CommitRejection::NotOwner);
        }
        if len == 0 {
            return CommitOutcome::Recorded { newly_written: 0 };
        }

        let start = lease.next_offset();
        // A commit can never run past the lease's (possibly shortened) end.
        let end = (start + len).min(lease.range.end);
        if end <= start {
            return CommitOutcome::Recorded { newly_written: 0 };
        }
        let region = ByteRange::new(start, end);
        lease.received += region.len();
        lease.last_progress = Instant::now();
        let complete = lease.next_offset() >= lease.range.end;

        self.written.insert(region);
        self.leased.remove(region);

        if complete {
            if let Some(done) = self.leases.remove(&id) {
                self.note_worker_rate(&done);
            }
            CommitOutcome::LeaseComplete {
                newly_written: region.len(),
            }
        } else {
            CommitOutcome::Recorded {
                newly_written: region.len(),
            }
        }
    }

    /// Drop a lease, returning its un-received tail to the free pool.
    ///
    /// Written bytes stay written — a failed connection does not undo work that
    /// reached the disk.
    pub fn release(&mut self, id: LeaseId) {
        self.release_freed(id);
    }

    /// Bytes of this lease's response arrived that it does not write (a
    /// boundary witness's, compared and dropped): the request is moving, not
    /// stuck, so W2-F13's takeover ([`Self::stale_on`]) leaves it alone. A slow
    /// witness was otherwise replaced again and again, each replacement
    /// carrying a new one (review of the Hybrid).
    pub fn note_progress(&mut self, id: LeaseId) {
        if let Some(lease) = self.leases.get_mut(&id) {
            lease.last_progress = Instant::now();
        }
    }

    /// [`release`](Self::release), returning how many bytes became free.
    pub fn release_freed(&mut self, id: LeaseId) -> u64 {
        let Some(lease) = self.leases.remove(&id) else {
            return 0;
        };
        self.note_worker_rate(&lease);
        let tail = lease.unstarted_tail();
        if !tail.is_empty() {
            self.leased.remove(tail);
        }
        tail.len()
    }

    /// Give work back explicitly, marking it preferred for reassignment.
    pub fn surrender(&mut self, id: LeaseId) {
        let Some(lease) = self.leases.remove(&id) else {
            return;
        };
        let tail = lease.unstarted_tail();
        if !tail.is_empty() {
            self.leased.remove(tail);
            self.surrendered.insert(tail);
        }
    }

    /// Release every lease held by an interface that has gone away.
    ///
    /// Returns how many were recycled; their ranges become immediately
    /// available to surviving interfaces. The download does not restart.
    pub fn release_interface(&mut self, iface: InterfaceId) -> usize {
        let ids: Vec<LeaseId> = self
            .leases
            .values()
            .filter(|l| l.iface == iface)
            .map(|l| l.id)
            .collect();
        let n = ids.len();
        for id in ids {
            self.surrender(id);
        }
        n
    }

    /// Debug-only cross-check of the ledger's own invariants.
    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        // durable ⊆ written
        for r in self.durable.iter() {
            assert!(
                self.written.covers(r),
                "durable range {r} is not covered by written"
            );
        }
        // written ∩ leased = ∅
        for r in self.leased.iter() {
            assert!(
                !self.written.intersects(r),
                "leased {r} overlaps written data"
            );
        }
        // every open lease's unstarted tail is marked leased
        for l in self.leases.values() {
            let tail = l.unstarted_tail();
            if !tail.is_empty() {
                assert!(
                    self.leased.covers(&tail),
                    "lease {} tail {tail} is not marked leased",
                    l.id
                );
            }
            assert!(
                l.range.end <= self.total,
                "lease {} extends past EOF",
                l.id
            );
            // Stream mode: a split never moved an end below a cleared write.
            if self.stream {
                assert!(
                    l.claimed <= l.range.len(),
                    "lease {} was cut below bytes its worker was cleared to write",
                    l.id
                );
            }
        }
        // no two live leases overlap
        let live: Vec<&Lease> = self.leases.values().collect();
        for (i, a) in live.iter().enumerate() {
            for b in &live[i + 1..] {
                assert!(
                    !a.range.intersects(&b.range),
                    "leases {} {} and {} {} overlap",
                    a.id,
                    a.range,
                    b.id,
                    b.range
                );
            }
        }
        // written never exceeds the file
        assert!(
            self.written.total_bytes() <= self.total,
            "written {} exceeds file size {}",
            self.written.total_bytes(),
            self.total
        );
        // written and missing partition the file exactly
        let missing: u64 = self.missing().iter().map(|r| r.len()).sum();
        assert_eq!(
            self.written.total_bytes() + missing,
            self.total,
            "written + missing must equal the file size"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOB: JobId = JobId(1);
    const ETH: InterfaceId = InterfaceId::new(3);
    const WIFI: InterfaceId = InterfaceId::new(12);
    const LTE: InterfaceId = InterfaceId::new(20);
    const W1: WorkerId = WorkerId(1);
    const W2: WorkerId = WorkerId(2);
    const GEN1: Generation = Generation(1);
    const IDLE: Duration = Duration::from_secs(30);

    fn ledger(total: u64) -> ChunkLedger {
        ChunkLedger::new(JOB, total)
    }

    // ── ownership ──────────────────────────────────────────────────────────

    #[test]
    fn acquire_hands_out_disjoint_work() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 100).unwrap();
        let b = l.acquire(WIFI, W2, 100).unwrap();
        assert_eq!(a.range, ByteRange::new(0, 100));
        assert_eq!(b.range, ByteRange::new(100, 200));
        assert!(!a.range.intersects(&b.range));
        assert_eq!(a.job_id, JOB);
        assert_eq!(a.generation, GEN1);
        l.check_invariants();
    }

    #[test]
    fn a_worker_cannot_commit_to_another_workers_lease() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 100).unwrap();
        let out = l.commit(a.id, GEN1, W2, 50);
        assert_eq!(out, CommitOutcome::Rejected(CommitRejection::NotOwner));
        assert_eq!(l.written_bytes(), 0, "a foreign commit must write nothing");
        l.check_invariants();
    }

    #[test]
    fn clamp_refuses_a_foreign_worker() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 100).unwrap();
        assert_eq!(l.clamp(a.id, GEN1, W1, 0, 50), 50);
        assert_eq!(l.clamp(a.id, GEN1, W2, 0, 50), 0);
    }

    #[test]
    fn commit_must_continue_where_the_lease_left_off() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 100).unwrap();
        // Skipping ahead would leave a hole that nothing would ever detect.
        assert_eq!(l.clamp(a.id, GEN1, W1, 40, 10), 0);
        assert_eq!(l.clamp(a.id, GEN1, W1, 0, 10), 10);
    }

    #[test]
    fn commit_cannot_run_past_the_lease() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 100).unwrap();
        let out = l.commit(a.id, GEN1, W1, 500);
        assert_eq!(out, CommitOutcome::LeaseComplete { newly_written: 100 });
        assert_eq!(l.written_bytes(), 100);
        l.check_invariants();
    }

    // ── generations / stale workers ────────────────────────────────────────

    #[test]
    fn a_late_result_from_a_dead_generation_cannot_commit() {
        let mut l = ledger(1000);
        let old = l.acquire(ETH, W1, 400).unwrap();
        l.commit(old.id, GEN1, W1, 100);
        assert_eq!(l.written_bytes(), 100);

        // Attempt torn down; a new one begins.
        let gen2 = l.bump_generation();
        assert_eq!(gen2, Generation(2));

        // The generation-1 worker finally wakes up and tries to finish.
        let out = l.commit(old.id, GEN1, W1, 300);
        assert!(out.is_rejected(), "stale generation must not commit: {out:?}");
        assert_eq!(
            l.written_bytes(),
            100,
            "already-written bytes survive, nothing new is added"
        );
        l.check_invariants();
    }

    #[test]
    fn stale_clamp_returns_zero_so_the_worker_stops() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 400).unwrap();
        assert_eq!(l.clamp(a.id, GEN1, W1, 0, 100), 100);
        l.bump_generation();
        assert_eq!(
            l.clamp(a.id, GEN1, W1, 0, 100),
            0,
            "a superseded worker must be told to want nothing"
        );
    }

    #[test]
    fn bumping_generation_frees_leases_but_keeps_written_bytes() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 400).unwrap();
        l.commit(a.id, GEN1, W1, 150);
        l.bump_generation();

        assert_eq!(l.open_lease_count(), 0);
        assert_eq!(l.written_bytes(), 150);
        // The rest is available again, starting at the written edge.
        let next = l.acquire(WIFI, W2, 10_000).unwrap();
        assert_eq!(next.range, ByteRange::new(150, 1000));
        l.check_invariants();
    }

    #[test]
    fn a_stale_worker_cannot_commit_even_at_a_valid_offset() {
        // The subtle case: generation 2 re-leases the same bytes, then the
        // generation-1 worker commits at what looks like the right offset.
        let mut l = ledger(1000);
        let old = l.acquire(ETH, W1, 400).unwrap();
        l.bump_generation();
        let fresh = l.acquire(WIFI, W2, 400).unwrap();
        assert_eq!(fresh.range, old.range, "same bytes, new owner");

        let out = l.commit(old.id, GEN1, W1, 400);
        assert!(out.is_rejected());
        assert_eq!(l.written_bytes(), 0);
        // The legitimate owner still works.
        let ok = l.commit(fresh.id, Generation(2), W2, 400);
        assert_eq!(ok, CommitOutcome::LeaseComplete { newly_written: 400 });
        l.check_invariants();
    }

    // ── partial success ────────────────────────────────────────────────────

    #[test]
    fn partial_commit_splits_into_done_and_reassignable() {
        // lease [100,108); only [100,104) actually arrives.
        let mut l = ledger(200);
        // Put the lease where the test describes by consuming the prefix first.
        let pre = l.acquire(ETH, W1, 100).unwrap();
        l.commit(pre.id, GEN1, W1, 100);
        let a = l.acquire(ETH, W1, 8).unwrap();
        assert_eq!(a.range, ByteRange::new(100, 108));

        l.commit(a.id, GEN1, W1, 4);
        l.release(a.id);

        // [100,104) is done and must never be handed out again.
        assert!(l.written().covers(&ByteRange::new(100, 104)));

        // [104,108) is reassignable. It coalesces with the adjacent free space
        // beyond the original lease, so a fresh request may legitimately cover
        // more than the old tail — what matters is where it *starts*.
        let next = l.acquire(WIFI, W2, 8).unwrap();
        assert_eq!(
            next.range.start, 104,
            "must resume at the written edge, not redownload the committed prefix"
        );
        assert!(
            !next.range.intersects(&ByteRange::new(100, 104)),
            "reassigned work {} overlaps already-written bytes",
            next.range
        );
        l.check_invariants();
    }

    // ── durability tiers ───────────────────────────────────────────────────

    #[test]
    fn written_is_not_durable_until_a_sync_is_declared() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 400).unwrap();
        l.commit(a.id, GEN1, W1, 400);

        assert_eq!(l.written_bytes(), 400);
        assert_eq!(
            l.durable_bytes(),
            0,
            "bytes in the page cache must not be persistable"
        );
        assert!(l.durable().is_empty());

        l.mark_durable(&l.written().clone());
        assert_eq!(l.durable_bytes(), 400);
        l.check_invariants();
    }

    #[test]
    fn completion_and_durable_completion_are_different_questions() {
        let mut l = ledger(100);
        let a = l.acquire(ETH, W1, 100).unwrap();
        l.commit(a.id, GEN1, W1, 100);
        assert!(l.is_complete(), "all bytes written");
        assert!(!l.is_durably_complete(), "but not yet synced");
        l.mark_durable(&l.written().clone());
        assert!(l.is_durably_complete());
    }

    #[test]
    fn restored_state_is_durable_by_definition() {
        let persisted = RangeSet::from_unsorted(vec![ByteRange::new(0, 500)]);
        let l = ChunkLedger::restore(JOB, 1000, persisted);
        assert_eq!(l.durable_bytes(), 500);
        assert_eq!(l.written_bytes(), 500);
        l.check_invariants();
    }

    #[test]
    fn restore_clamps_untrusted_state_to_the_file() {
        let persisted = RangeSet::from_unsorted(vec![
            ByteRange::new(0, 100),
            ByteRange::new(900, 5_000),
        ]);
        let l = ChunkLedger::restore(JOB, 1000, persisted);
        assert_eq!(l.durable_bytes(), 200);
        assert!(!l.is_complete());
        l.check_invariants();
    }

    // ── reclaiming ─────────────────────────────────────────────────────────

    #[test]
    fn a_failed_interfaces_work_is_reclaimed_first() {
        let mut l = ledger(10_000);
        let eth = l.acquire(ETH, W1, 4_000).unwrap();
        let wifi = l.acquire(WIFI, W2, 4_000).unwrap();
        l.commit(eth.id, GEN1, W1, 1_000);
        l.commit(wifi.id, GEN1, W2, 2_000);

        assert_eq!(l.release_interface(WIFI), 1);
        // Surrendered work is taken before any live lease is disturbed.
        let (lease, src) = l
            .reclaim(ETH, WorkerId(9), 512, IDLE, false, Instant::now())
            .expect("surrendered work must be reclaimable without splitting");
        assert_eq!(src, StealSource::Surrendered);
        assert!(!src.contended());
        assert!(lease.range.start >= 6_000, "must be the dead link's tail");
        // Ethernet's own lease was never touched.
        assert!(l.leases().any(|x| x.id == eth.id));
        l.check_invariants();
    }

    #[test]
    fn an_expired_lease_is_reclaimed_without_splitting_a_live_one() {
        let mut l = ledger(10_000);
        let stalled = l.acquire(LTE, W1, 5_000).unwrap();
        l.commit(stalled.id, GEN1, W1, 100);

        // Pretend the LTE worker has been silent well past the idle limit.
        let later = Instant::now() + Duration::from_secs(60);
        let (lease, src) = l
            .reclaim(ETH, W2, 512, Duration::from_secs(30), false, later)
            .expect("a stalled lease must be reclaimable");
        assert_eq!(src, StealSource::ExpiredLease);
        assert!(!src.contended());
        assert!(lease.range.start >= 100, "written bytes are never reclaimed");
        l.check_invariants();
    }

    #[test]
    fn live_leases_are_not_split_unless_explicitly_allowed() {
        let mut l = ledger(10_000);
        let a = l.acquire(LTE, W1, 9_000).unwrap();
        l.commit(a.id, GEN1, W1, 100);

        // Nothing dead, nothing surrendered, splitting disallowed.
        assert!(l
            .reclaim(ETH, W2, 512, IDLE, false, Instant::now())
            .is_none());
        // With splitting permitted it succeeds, and is reported as contended.
        let (lease, src) = l
            .reclaim(ETH, W2, 512, IDLE, true, Instant::now())
            .unwrap();
        assert_eq!(src, StealSource::ActiveSplit);
        assert!(src.contended());
        assert!(lease.range.start > a.range.start + 100);
        l.check_invariants();
    }

    #[test]
    fn a_lease_too_small_to_split_on_a_silent_link_is_taken_whole() {
        // The A13 stall: the last small lease sits on a link that cannot
        // reach the origin while the link that can is idle.
        let mut l = ledger(10_000);
        let a = l.acquire(ETH, W1, 9_900).unwrap();
        l.commit(a.id, GEN1, W1, 9_900);
        let silent = l.acquire(LTE, W2, 100).unwrap();
        let rates: BTreeMap<InterfaceId, f64> = [(ETH, 4e6), (LTE, 0.0)].into_iter().collect();
        let now = Instant::now();
        // Within the grace, and too small to split: nothing.
        assert!(l.reclaim_weighted(ETH, W1, 512, IDLE, true, now, &rates).is_none());
        // After it, the whole lease moves to the link that delivers.
        let later = now + SILENT_LEASE_GRACE;
        let (lease, src) = l.reclaim_weighted(ETH, W1, 512, IDLE, true, later, &rates).expect("taken whole");
        assert_eq!(src, StealSource::SilentLease);
        assert!(!src.contended());
        assert_eq!(lease.range, silent.range);
        assert_eq!(lease.iface, ETH);
        // The silent worker is told to stop.
        assert_eq!(l.clamp(silent.id, GEN1, W2, silent.range.start, 100), 0);
        l.check_invariants();
    }

    #[test]
    fn a_lease_that_has_received_bytes_or_a_link_that_delivers_is_left_alone() {
        let mut l = ledger(10_000);
        let a = l.acquire(ETH, W1, 9_900).unwrap();
        l.commit(a.id, GEN1, W1, 9_900);
        let b = l.acquire(LTE, W2, 100).unwrap();
        let later = Instant::now() + SILENT_LEASE_GRACE * 2;
        // The other link is delivering: not silent.
        let rates: BTreeMap<InterfaceId, f64> = [(ETH, 4e6), (LTE, 1e5)].into_iter().collect();
        assert!(l.reclaim_weighted(ETH, W1, 512, IDLE, true, later, &rates).is_none());
        // The lease has received bytes: its link works.
        l.commit(b.id, GEN1, W2, 10);
        let rates: BTreeMap<InterfaceId, f64> = [(ETH, 4e6), (LTE, 0.0)].into_iter().collect();
        assert!(l.reclaim_weighted(ETH, W1, 512, IDLE, true, later, &rates).is_none());
        // The thief's own link has no rate either: nothing to prefer it.
        let rates: BTreeMap<InterfaceId, f64> = [(ETH, 0.0), (LTE, 0.0)].into_iter().collect();
        let mut c = ledger_with_silent();
        assert!(c.reclaim_weighted(ETH, W1, 512, IDLE, true, later, &rates).is_none());
        l.check_invariants();
    }

    fn ledger_with_silent() -> ChunkLedger {
        let mut l = ledger(10_000);
        let a = l.acquire(ETH, W1, 9_900).unwrap();
        l.commit(a.id, GEN1, W1, 9_900);
        l.acquire(LTE, W2, 100).unwrap();
        l
    }

    #[test]
    fn splitting_never_takes_bytes_already_written() {
        let mut l = ledger(10_000);
        let a = l.acquire(LTE, W1, 8_000).unwrap();
        l.commit(a.id, GEN1, W1, 6_000);

        let before = l.written().clone();
        let stolen = l.reclaim(ETH, W2, 512, IDLE, true, Instant::now());
        if let Some((lease, _)) = stolen {
            assert!(
                lease.range.start >= 6_000,
                "stolen range {} overlaps written data",
                lease.range
            );
        }
        assert_eq!(&before, l.written(), "stealing must not alter written data");
        l.check_invariants();
    }

    #[test]
    fn a_split_victim_is_told_to_stop_at_the_seam() {
        let mut l = ledger(10_000);
        let victim = l.acquire(LTE, W1, 8_000).unwrap();
        l.commit(victim.id, GEN1, W1, 1_000);

        let (stolen, _) = l.reclaim(ETH, W2, 512, IDLE, true, Instant::now()).unwrap();
        // Victim may continue up to the seam and no further.
        let allowed = l.clamp(victim.id, GEN1, W1, 1_000, 100_000);
        assert_eq!(allowed, stolen.range.start - 1_000);
        assert_eq!(l.clamp(victim.id, GEN1, W1, stolen.range.start, 100), 0);
        l.check_invariants();
    }

    #[test]
    fn released_work_returns_to_the_pool_but_written_bytes_do_not() {
        let mut l = ledger(1000);
        let a = l.acquire(ETH, W1, 100).unwrap();
        l.commit(a.id, GEN1, W1, 30);
        l.release(a.id);
        assert_eq!(l.written_bytes(), 30);
        let b = l.acquire(WIFI, W2, 1000).unwrap();
        assert_eq!(b.range.start, 30);
        l.check_invariants();
    }

    // ── missing ranges ─────────────────────────────────────────────────────

    #[test]
    fn missing_is_the_exact_complement_of_written() {
        let mut l = ledger(100);
        for (s, e) in [(0u64, 10u64), (20, 35), (50, 80), (90, 100)] {
            let lease = {
                // Reach the offset by leasing exactly the wanted span.
                let id = l.issue(ETH, W1, ByteRange::new(s, e), Instant::now());
                l.leased.insert(ByteRange::new(s, e));
                id
            };
            l.commit(lease.id, GEN1, W1, e - s);
        }
        assert_eq!(
            l.missing(),
            vec![
                ByteRange::new(10, 20),
                ByteRange::new(35, 50),
                ByteRange::new(80, 90),
            ]
        );
        assert_eq!(l.written_bytes(), 10 + 15 + 30 + 10);
        l.check_invariants();
    }

    #[test]
    fn no_work_distinguishes_complete_from_all_leased() {
        let mut l = ledger(100);
        let a = l.acquire(ETH, W1, 100).unwrap();
        assert_eq!(l.acquire(WIFI, W2, 10).unwrap_err(), NoWork::AllLeased);
        l.commit(a.id, GEN1, W1, 100);
        assert_eq!(l.acquire(WIFI, W2, 10).unwrap_err(), NoWork::Complete);
    }

    // ── adversarial soak ───────────────────────────────────────────────────

    /// Interleaves every operation and asserts, byte by byte, that each byte of
    /// the file is written exactly once.
    #[test]
    fn no_byte_is_written_twice_under_interleaved_operations() {
        const TOTAL: u64 = 60_000;
        let mut l = ledger(TOTAL);
        let mut times_written = vec![0u32; TOTAL as usize];
        let ifaces = [ETH, WIFI, LTE];
        let mut round = 0usize;

        while !l.is_complete() && round < 200_000 {
            round += 1;
            let iface = ifaces[round % 3];
            let worker = WorkerId(round as u64 % 5);

            let lease = match l.acquire(iface, worker, 1_500) {
                Ok(x) => x,
                Err(NoWork::Complete) => break,
                Err(NoWork::AllLeased) => {
                    match l.reclaim(iface, worker, 256, IDLE, true, Instant::now()) {
                        Some((x, _)) => x,
                        None => {
                            // Drain an existing lease instead of spinning.
                            let Some(open) = l.leases().next().cloned() else { break };
                            let want = l.clamp(
                                open.id,
                                open.generation,
                                open.worker,
                                open.next_offset(),
                                4_096,
                            );
                            let start = open.next_offset();
                            if l.commit(open.id, open.generation, open.worker, want)
                                .newly_written()
                                > 0
                            {
                                for b in start..start + want {
                                    times_written[b as usize] += 1;
                                }
                            }
                            continue;
                        }
                    }
                }
            };

            let chunk = (lease.range.len() / 2).max(1);
            let want = l.clamp(lease.id, lease.generation, lease.worker, lease.next_offset(), chunk);
            let start = lease.next_offset();
            let out = l.commit(lease.id, lease.generation, lease.worker, want);
            if out.newly_written() > 0 {
                for b in start..start + out.newly_written() {
                    times_written[b as usize] += 1;
                }
            }

            match round % 13 {
                0 => l.release(lease.id),
                3 => l.surrender(lease.id),
                7 => {
                    l.release_interface(ifaces[(round + 1) % 3]);
                }
                11 => {
                    // A whole attempt dies. Any in-flight worker from it must
                    // not be able to write afterwards.
                    let dead = l.leases().next().map(|x| (x.id, x.generation, x.worker));
                    l.bump_generation();
                    if let Some((id, g, w)) = dead {
                        assert!(l.commit(id, g, w, 4_096).is_rejected());
                    }
                }
                _ => {}
            }
            l.check_invariants();
        }

        assert!(l.is_complete(), "ledger failed to converge in {round} rounds");
        assert_eq!(l.written_bytes(), TOTAL);
        for (i, n) in times_written.iter().enumerate() {
            assert_eq!(*n, 1, "byte {i} was written {n} times, expected exactly once");
        }
    }

    #[test]
    fn a_tail_no_bigger_than_what_is_in_flight_to_its_owner_is_not_split() {
        // One connection on a link with 1 MiB in flight: splitting a lease
        // with 1.5 MiB left would throw away 1 MiB for at most 0.75 MiB of
        // parallel work.
        let mut l = ledger(10 * 1024 * 1024);
        let a = l.acquire(LTE, W1, 10 * 1024 * 1024).unwrap();
        l.commit(a.id, GEN1, W1, 10 * 1024 * 1024 - 1536 * 1024);
        let in_flight: BTreeMap<InterfaceId, u64> = [(LTE, 1024 * 1024)].into_iter().collect();
        let none = BTreeMap::new();
        assert!(l
            .reclaim_measured(ETH, W2, 64 * 1024, IDLE, true, Instant::now(), &none, &in_flight)
            .is_none());
        // Without an estimate the same lease is split, as before.
        let (lease, src) = l
            .reclaim_measured(ETH, W2, 64 * 1024, IDLE, true, Instant::now(), &none, &BTreeMap::new())
            .expect("split without an estimate");
        assert_eq!(src, StealSource::ActiveSplit);
        assert!(lease.range.len() >= 64 * 1024);
        l.check_invariants();
    }

    #[test]
    fn a_split_takes_at_least_twice_what_is_in_flight() {
        let mut l = ledger(64 * 1024 * 1024);
        let _a = l.acquire(LTE, W1, 64 * 1024 * 1024).unwrap();
        let in_flight: BTreeMap<InterfaceId, u64> = [(LTE, 2 * 1024 * 1024)].into_iter().collect();
        let (lease, src) = l
            .reclaim_measured(ETH, W2, 64 * 1024, IDLE, true, Instant::now(), &BTreeMap::new(), &in_flight)
            .expect("a large lease is still split");
        assert_eq!(src, StealSource::ActiveSplit);
        assert!(lease.range.len() >= 4 * 1024 * 1024, "stole only {}", lease.range.len());
        l.check_invariants();
    }

    #[test]
    fn a_fast_thief_takes_most_of_a_slow_workers_tail() {
        // Worker A on a link ten times faster than worker B's. When A runs out
        // of work and splits B's lease, A must take most of what is left —
        // halving it would still leave B holding the download hostage.
        const SLOW: InterfaceId = InterfaceId::new(2);
        let mut l = ChunkLedger::new(JobId(1), 100 * 1024);
        let _slow = l.acquire(SLOW, WorkerId(1), 100 * 1024).unwrap();

        let rates: BTreeMap<InterfaceId, f64> =
            [(ETH, 100_000_000.0), (SLOW, 10_000_000.0)].into_iter().collect();
        let (stolen, source) = l
            .reclaim_weighted(ETH, WorkerId(2), 512, IDLE, true, Instant::now(), &rates)
            .expect("an idle fast worker must be able to split a slow lease");
        assert_eq!(source, StealSource::ActiveSplit);
        let share = stolen.range.len() as f64 / (100.0 * 1024.0);
        assert!(
            (0.85..=0.92).contains(&share),
            "the fast thief should take ~90 % of the tail, took {share:.2}"
        );
    }

    #[test]
    fn the_victim_is_the_slowest_to_finish_not_the_largest() {
        // Two leases: a large one on a fast link and a smaller one on a very
        // slow link. Time to finish, not bytes, picks the straggler.
        const FAST: InterfaceId = InterfaceId::new(30);
        const SLOW: InterfaceId = InterfaceId::new(4);
        let mut l = ChunkLedger::new(JobId(1), 200 * 1024);
        let big_fast = l.acquire(FAST, WorkerId(1), 150 * 1024).unwrap();
        let small_slow = l.acquire(SLOW, WorkerId(2), 50 * 1024).unwrap();
        assert_eq!(l.outstanding_bytes(), 200 * 1024);

        let rates: BTreeMap<InterfaceId, f64> =
            [(FAST, 100_000_000.0), (SLOW, 10_000.0), (ETH, 50_000_000.0)].into_iter().collect();
        let (stolen, _) = l
            .reclaim_weighted(ETH, WorkerId(3), 512, IDLE, true, Instant::now(), &rates)
            .unwrap();
        assert!(
            stolen.range.start >= small_slow.range.start && stolen.range.end <= small_slow.range.end,
            "stole {} but the straggler was {} (the big fast lease was {})",
            stolen.range,
            small_slow.range,
            big_fast.range
        );
    }

    // ── continuous streams ────────────────────────────────────────────────

    const MIB: u64 = 1024 * 1024;
    const NO_GRACE: fn(InterfaceId) -> Duration = |_| Duration::ZERO;
    const LONG_GRACE: fn(InterfaceId) -> Duration = |_| Duration::from_secs(3600);

    fn stream_ledger(total: u64) -> ChunkLedger {
        let mut l = ChunkLedger::new(JOB, total);
        l.set_stream_mode(true);
        l
    }

    /// Place a request for `worker` with a window covering the whole file.
    fn place(l: &mut ChunkLedger, worker: WorkerId, want: u64, after: Option<u64>) -> (Lease, Placement) {
        l.acquire_stream(ETH, worker, want, after, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap()
    }

    /// Deliver a whole lease the way the worker does: claim, then commit.
    fn deliver(l: &mut ChunkLedger, lease: &Lease) {
        let n = l.claim(lease.id, lease.generation, lease.worker, lease.next_offset(), lease.range.len());
        assert_eq!(n, lease.range.len());
        assert!(matches!(
            l.commit(lease.id, lease.generation, lease.worker, n),
            CommitOutcome::LeaseComplete { .. }
        ));
    }

    #[test]
    fn stream_goes_straight_on_from_where_its_request_ended() {
        let mut l = stream_ledger(100 * MIB);
        let (first, p) = place(&mut l, W1, 4 * MIB, None);
        assert_eq!((first.range, p), (ByteRange::new(0, 4 * MIB), Placement::GapStart));
        deliver(&mut l, &first);
        let (next, p) = place(&mut l, W1, 4 * MIB, Some(first.range.end));
        assert_eq!(p, Placement::Continued);
        assert_eq!(next.range, ByteRange::new(4 * MIB, 8 * MIB), "the next request starts exactly at the old end");
        l.check_invariants();
    }

    #[test]
    fn a_new_stream_starts_in_the_middle_of_the_gap_a_live_request_runs_into() {
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 100, None);
        let (b, p) = place(&mut l, W2, 100, None);
        assert_eq!(p, Placement::Midpoint);
        assert_eq!(b.range, ByteRange::new(550, 650), "the middle of [100, 1000)");
        // The front half is left to the request that runs into it.
        deliver(&mut l, &a);
        let (cont, p) = place(&mut l, W1, 10_000, Some(a.range.end));
        assert_eq!(p, Placement::Continued);
        assert_eq!(cont.range, ByteRange::new(100, 550), "a request never crosses the next reservation");
        l.check_invariants();
    }

    #[test]
    fn a_gap_after_finished_bytes_is_taken_from_its_start() {
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 100, None);
        deliver(&mut l, &a);
        // Nothing live runs into [100, 1000): start at the gap's start.
        let (b, p) = place(&mut l, W2, 100, None);
        assert_eq!((b.range, p), (ByteRange::new(100, 200), Placement::GapStart));
        l.check_invariants();
    }

    /// ENG-096: a lease is issued on the caller's clock. `issue` used to read
    /// the clock again, so a lease placed at `now` was aged against another
    /// instant than the one its takeover grace and rate windows are judged at.
    #[test]
    fn a_lease_is_issued_at_the_callers_now() {
        let mut l = stream_ledger(1000);
        let at = Instant::now() + Duration::from_secs(30);
        let (a, _) = l.acquire_stream(ETH, W1, 100, None, u64::MAX, 1, &NO_GRACE, at).unwrap();
        assert_eq!((a.issued_at, a.last_progress), (at, at));
        // A takeover of an untouched neighbour, judged and issued at one instant.
        let (b, _) = l.acquire_stream(ETH, W2, 100, None, u64::MAX, 1, &NO_GRACE, at).unwrap();
        let later = at + Duration::from_secs(5);
        let (c, p) = l.acquire_stream(ETH, W1, 100, Some(b.range.start), u64::MAX, 1, &NO_GRACE, later).unwrap();
        assert_eq!(p, Placement::TookOver);
        assert_eq!(c.issued_at, later);
        l.check_invariants();
    }

    #[test]
    fn a_worker_that_finished_continues_at_once() {
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 100, None);
        deliver(&mut l, &a);
        // At the very instant of its last commit: nothing has to elapse, and
        // nothing is held for it either.
        let now = Instant::now();
        let (c, p) = l.acquire_stream(ETH, W1, 100, Some(a.range.end), u64::MAX, 1, &LONG_GRACE, now).unwrap();
        assert_eq!((c.range, p), (ByteRange::new(100, 200), Placement::Continued));
        l.check_invariants();
    }

    #[test]
    fn a_gap_taken_before_its_worker_returns_is_placed_around_without_overlap() {
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 100, None);
        deliver(&mut l, &a);
        // Between W1's last commit and its next request, W2 places first and
        // takes the gap's start: no reservation protects it.
        let (b, p) = l.acquire_stream(ETH, W2, 100, None, u64::MAX, 1, &LONG_GRACE, Instant::now()).unwrap();
        assert_eq!((b.range.start, p), (100, Placement::GapStart));
        // W1 is placed elsewhere, and no byte has two owners.
        let (c, p) = l.acquire_stream(ETH, W1, 100, Some(a.range.end), u64::MAX, 1, &LONG_GRACE, Instant::now()).unwrap();
        assert_ne!(p, Placement::Continued);
        assert!(c.range.start >= b.range.end || c.range.end <= b.range.start, "{} overlaps {}", c.range, b.range);
        l.check_invariants();
    }

    #[test]
    fn reserved_by_iface_counts_what_each_link_has_not_yet_delivered() {
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 300, None);
        let (b, _) = l.acquire_stream(WIFI, W2, 200, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap();
        let n = l.claim(a.id, a.generation, a.worker, a.next_offset(), 100);
        l.commit(a.id, a.generation, a.worker, n);
        let r = l.reserved_by_iface();
        assert_eq!((r.get(&ETH).copied(), r.get(&WIFI).copied()), (Some(200), Some(b.range.len())));
        deliver(&mut l, &b);
        assert_eq!(l.reserved_by_iface().get(&WIFI), None, "a finished lease holds nothing");
    }

    #[test]
    fn placement_stays_within_the_window_and_on_a_round_boundary() {
        let mut l = stream_ledger(1024 * MIB);
        let (a, _) = l.acquire_stream(ETH, W1, 4 * MIB, None, 16 * MIB, MIB, &NO_GRACE, Instant::now()).unwrap();
        let (b, p) = l.acquire_stream(ETH, W2, 4 * MIB, None, 16 * MIB, MIB, &NO_GRACE, Instant::now()).unwrap();
        assert_eq!(a.range.start, 0);
        assert_eq!(p, Placement::Midpoint);
        // The window runs 16 MiB from the first free byte, a's end.
        assert!(b.range.start < a.range.end + 16 * MIB, "placed at {} beyond the window", b.range.start);
        assert_eq!(b.range.start % PLACEMENT_ALIGN, 0, "placed at {}", b.range.start);
        assert!(b.range.start >= a.range.end + MIB, "the front of the gap is left to the live request");
        l.check_invariants();
    }

    #[test]
    fn a_small_gap_behind_a_live_request_is_not_split() {
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 600, None);
        // [600, 1000) is 400 bytes behind a live request; with a minimum split
        // of 256 it is too small to halve, so it is taken from its start.
        let (b, p) = l.acquire_stream(ETH, W2, 50, None, u64::MAX, 256, &NO_GRACE, Instant::now()).unwrap();
        assert_eq!((b.range, p), (ByteRange::new(600, 650), Placement::GapStart));
        assert!(!a.range.intersects(&b.range));
        l.check_invariants();
    }

    #[test]
    fn a_request_that_would_leave_a_sliver_takes_the_whole_gap() {
        // RC2 request economy: 900 of a 1000-byte gap would leave 100 bytes,
        // less than half a request, to be fetched alone later.
        let mut l = stream_ledger(1000);
        let (a, p) = place(&mut l, W1, 900, None);
        assert_eq!((a.range, p), (ByteRange::new(0, 1000), Placement::GapStart));
        l.check_invariants();
        // Half a request or more is left free, as before.
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 600, None);
        assert_eq!(a.range, ByteRange::new(0, 600));
        // Going straight on absorbs a sliver too.
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 500, None);
        deliver(&mut l, &a);
        let (b, p) = l.acquire_stream(ETH, W1, 400, Some(500), u64::MAX, 400, &NO_GRACE, Instant::now()).unwrap();
        assert_eq!((b.range, p), (ByteRange::new(500, 1000), Placement::Continued));
        l.check_invariants();
    }

    #[test]
    fn whole_if_sliver_keeps_a_request_or_takes_what_a_sliver_would_waste() {
        assert_eq!(whole_if_sliver(100, 1000), 100);
        assert_eq!(whole_if_sliver(100, 150), 100, "exactly half a request left: kept for its own");
        assert_eq!(whole_if_sliver(100, 149), 149);
        assert_eq!(whole_if_sliver(100, 60), 60, "never more than the gap");
        assert_eq!(whole_if_sliver(1, 1), 1);
    }

    /// W1 finished [0, 100); W2 holds [100, 1000) and has done nothing;
    /// [1000, 2000) is free.
    fn idle_neighbour() -> (ChunkLedger, Lease, Lease) {
        let mut l = stream_ledger(2000);
        let (a, _) = place(&mut l, W1, 100, None);
        // A minimum split larger than the gap: placed at the gap's start.
        let b = l.acquire_stream(WIFI, W2, 900, None, u64::MAX, 1_000_000, &NO_GRACE, Instant::now()).unwrap().0;
        assert_eq!(b.range, ByteRange::new(100, 1000));
        deliver(&mut l, &a);
        (l, a, b)
    }

    #[test]
    fn an_untouched_neighbour_is_taken_over_after_its_grace() {
        let (mut l, a, b) = idle_neighbour();
        let later = Instant::now() + Duration::from_secs(10);
        let grace = |_: InterfaceId| Duration::from_secs(1);
        let (mine, p) = l.acquire_stream(ETH, W1, 300, Some(a.range.end), u64::MAX, 1, &grace, later).unwrap();
        assert_eq!(p, Placement::TookOver);
        assert_eq!(mine.range, ByteRange::new(100, 400));
        assert_ne!(mine.id, b.id, "a new identity: the old one is dead");
        l.check_invariants();
    }

    #[test]
    fn takeover_gives_back_what_it_does_not_take() {
        let (mut l, a, _b) = idle_neighbour();
        let later = Instant::now() + Duration::from_secs(10);
        let (mine, _) = l.acquire_stream(ETH, W1, 300, Some(a.range.end), u64::MAX, 1, &NO_GRACE, later).unwrap();
        assert_eq!(l.available(), vec![ByteRange::new(mine.range.end, 2000)]);
        l.check_invariants();
    }

    #[test]
    fn late_bytes_from_a_taken_over_request_are_refused() {
        let (mut l, a, b) = idle_neighbour();
        let later = Instant::now() + Duration::from_secs(10);
        let (mine, _) = l.acquire_stream(ETH, W1, 300, Some(a.range.end), u64::MAX, 1, &NO_GRACE, later).unwrap();
        // The old request's first bytes arrive now: nothing may be written…
        assert_eq!(l.claim(b.id, b.generation, b.worker, b.next_offset(), 50), 0);
        assert_eq!(l.clamp(b.id, b.generation, b.worker, b.next_offset(), 50), 0);
        // …and nothing committed.
        assert_eq!(
            l.commit(b.id, b.generation, b.worker, 50),
            CommitOutcome::Rejected(CommitRejection::UnknownLease)
        );
        // The new owner writes them, once.
        deliver(&mut l, &mine);
        assert_eq!(l.written_bytes(), 100 + 300);
        l.check_invariants();
    }

    #[test]
    fn a_neighbour_within_its_grace_is_not_taken_over() {
        let (mut l, a, b) = idle_neighbour();
        let (mine, p) = l.acquire_stream(ETH, W1, 300, Some(a.range.end), u64::MAX, 1, &LONG_GRACE, Instant::now()).unwrap();
        assert_ne!(p, Placement::TookOver);
        assert!(!mine.range.intersects(&b.range));
        assert!(l.leases().any(|x| x.id == b.id), "the neighbour keeps its request");
        l.check_invariants();
    }

    #[test]
    fn a_neighbour_that_delivered_is_never_taken_over() {
        let (mut l, a, b) = idle_neighbour();
        let n = l.claim(b.id, b.generation, b.worker, b.next_offset(), 10);
        l.commit(b.id, b.generation, b.worker, n);
        let later = Instant::now() + Duration::from_secs(10);
        let got = l.acquire_stream(ETH, W1, 300, Some(a.range.end), u64::MAX, 1, &NO_GRACE, later);
        assert!(!matches!(got, Ok((_, Placement::TookOver))), "{got:?}");
        l.check_invariants();
    }

    #[test]
    fn a_neighbour_that_committed_without_clearing_is_never_taken_over() {
        // The engine always clears before it commits; a commit that did not
        // is still delivery, and delivery alone rules a takeover out.
        let (mut l, a, b) = idle_neighbour();
        l.commit(b.id, b.generation, b.worker, 10);
        assert_eq!(l.leases().find(|x| x.id == b.id).unwrap().claimed, 0);
        let later = Instant::now() + Duration::from_secs(10);
        let got = l.acquire_stream(ETH, W1, 300, Some(a.range.end), u64::MAX, 1, &NO_GRACE, later);
        assert!(!matches!(got, Ok((_, Placement::TookOver))), "{got:?}");
        l.check_invariants();
    }

    #[test]
    fn a_neighbour_with_a_write_in_flight_is_never_taken_over() {
        let (mut l, a, b) = idle_neighbour();
        // Cleared to write 10 bytes, not yet committed: they may still land.
        assert_eq!(l.claim(b.id, b.generation, b.worker, b.next_offset(), 10), 10);
        let later = Instant::now() + Duration::from_secs(10);
        let got = l.acquire_stream(ETH, W1, 300, Some(a.range.end), u64::MAX, 1, &NO_GRACE, later);
        assert!(!matches!(got, Ok((_, Placement::TookOver))), "{got:?}");
        assert!(l.leases().any(|x| x.id == b.id));
        l.check_invariants();
    }

    #[test]
    fn claim_answers_as_clamp_and_records_the_cleared_bytes() {
        let mut l = stream_ledger(1000);
        let (a, _) = place(&mut l, W1, 100, None);
        assert_eq!(l.clamp(a.id, GEN1, W1, 0, 30), 30);
        assert_eq!(l.leases().next().unwrap().claimed, 0, "asking is not writing");
        assert_eq!(l.claim(a.id, GEN1, W1, 0, 30), 30);
        assert_eq!(l.leases().next().unwrap().claimed, 30);
        // Past the lease's end nothing more is granted.
        l.commit(a.id, GEN1, W1, 30);
        assert_eq!(l.claim(a.id, GEN1, W1, 30, 500), 70);
        assert_eq!(l.claim(a.id, GEN1, W2, 30, 5), 0, "another worker is granted nothing");
        l.check_invariants();
    }

    #[test]
    fn a_stream_split_never_cuts_below_a_cleared_write() {
        let mut l = stream_ledger(2 * MIB);
        let (a, _) = place(&mut l, W1, 2 * MIB, None);
        // Cleared to write 1.5 MiB, none of it committed yet.
        let cleared = 3 * MIB / 2;
        assert_eq!(l.claim(a.id, GEN1, W1, 0, cleared), cleared);
        let (stolen, src) = l.reclaim(WIFI, W2, 64 * 1024, IDLE, true, Instant::now()).unwrap();
        assert_eq!(src, StealSource::ActiveSplit);
        assert!(stolen.range.start >= cleared, "split at {} inside a write cleared to {cleared}", stolen.range.start);
        l.check_invariants();
    }

    #[test]
    fn outside_stream_mode_a_split_is_unchanged() {
        // The production rule splits the un-received tail, as it always has.
        let mut l = ledger(2 * MIB);
        let a = l.acquire(ETH, W1, 2 * MIB).unwrap();
        l.claim(a.id, GEN1, W1, 0, 3 * MIB / 2);
        let (stolen, _) = l.reclaim(WIFI, W2, 64 * 1024, IDLE, true, Instant::now()).unwrap();
        assert_eq!(stolen.range, ByteRange::new(MIB, 2 * MIB), "half of the un-received tail, as before");
    }

    #[test]
    fn a_silent_lease_with_a_write_cleared_is_not_taken_in_stream_mode() {
        let mut l = stream_ledger(1000);
        let b = l.acquire_stream(WIFI, W2, 1000, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap().0;
        l.claim(b.id, GEN1, W2, 0, 10);
        let rates: BTreeMap<InterfaceId, f64> = [(ETH, 1e6)].into_iter().collect();
        let later = Instant::now() + Duration::from_secs(5);
        let got = l.reclaim_weighted(ETH, W1, 400, IDLE, true, later, &rates);
        assert!(!matches!(got, Some((_, StealSource::SilentLease))), "{got:?}");
        l.check_invariants();
    }

    #[test]
    fn stream_placement_reports_complete_and_all_leased() {
        let mut l = stream_ledger(100);
        let (a, _) = place(&mut l, W1, 100, None);
        assert_eq!(
            l.acquire_stream(ETH, W2, 10, None, u64::MAX, 1, &LONG_GRACE, Instant::now()).unwrap_err(),
            NoWork::AllLeased
        );
        deliver(&mut l, &a);
        assert_eq!(
            l.acquire_stream(ETH, W2, 10, Some(100), u64::MAX, 1, &LONG_GRACE, Instant::now()).unwrap_err(),
            NoWork::Complete
        );
    }

    // ── redistributing future work (Stage 2) ────────────────────────────

    const WINDOW: Duration = Duration::from_secs(1);
    const ON_THE_WIRE: u64 = 64 * 1024;

    fn lease_of(l: &ChunkLedger, a: &Lease) -> Lease {
        l.leases().find(|x| x.id == a.id).cloned().expect("lease is live")
    }

    /// Deliver `n` more bytes of `a` the way the worker does: clear, commit.
    fn deliver_some(l: &mut ChunkLedger, a: &Lease, n: u64) {
        let at = lease_of(l, a).next_offset();
        assert_eq!(l.claim(a.id, a.generation, a.worker, at, n), n);
        l.commit(a.id, a.generation, a.worker, n);
    }

    // ── W2-F13: a stuck request replaced ───────────────────────────────────

    #[test]
    fn stale_on_counts_one_link_s_stuck_requests_and_says_when_the_next_will_be() {
        let mut l = stream_ledger(1024 * 1024);
        let (a, _) = place(&mut l, W1, 256 * 1024, None);
        deliver_some(&mut l, &a, 64 * 1024);
        let (b, _) = place(&mut l, W2, 256 * 1024, None);
        let idle = Duration::from_secs(6);
        let at = lease_of(&l, &a).last_progress.max(lease_of(&l, &b).last_progress);
        let (stuck, next) = l.stale_on(ETH, idle, at);
        assert_eq!(stuck, 0, "nothing has been idle that long");
        assert!(next.is_some_and(|n| n <= at + idle), "the next one is due within the threshold");
        assert_eq!(l.stale_on(ETH, idle, at + idle).0, 2, "both idle for the threshold");
        assert_eq!(l.stale_on(WIFI, idle, at + idle), (0, None), "another link's requests are not this link's");
    }

    #[test]
    fn a_replacement_takes_the_stuck_request_s_unstarted_bytes_and_nothing_else() {
        let mut l = stream_ledger(1024 * 1024);
        let (a, _) = place(&mut l, W1, 256 * 1024, None);
        deliver_some(&mut l, &a, 64 * 1024);
        let idle = Duration::from_secs(6);
        let now = lease_of(&l, &a).last_progress;
        assert!(l.take_over_stuck(ETH, W2, 512 * 1024, idle, now).is_none(), "not stuck yet");
        let later = now + idle;
        let r = l.take_over_stuck(ETH, W2, 512 * 1024, idle, later).expect("the stuck request is taken over");
        assert_eq!(r.range, ByteRange::new(a.range.start + 64 * 1024, a.range.end), "exactly its unstarted bytes");
        assert_eq!(r.worker, W2);
        assert_eq!(l.claim(a.id, a.generation, a.worker, a.range.start + 64 * 1024, 1), 0, "the stuck worker is refused");
        assert!(l.available().iter().any(|g| g.start == a.range.end), "the rest of the file was left free");
        assert!(l.take_over_stuck(ETH, W1, 512 * 1024, idle, later).is_none(), "nothing else is stuck");
    }

    #[test]
    fn a_request_held_by_the_disk_or_a_speed_limit_is_not_stuck_however_long() {
        let mut l = stream_ledger(1024 * 1024);
        let (a, _) = place(&mut l, W1, 256 * 1024, None);
        deliver_some(&mut l, &a, 64 * 1024);
        // A write cleared and not yet committed: the worker waits on the disk
        // (or on its speed limit), not on its response.
        let at = lease_of(&l, &a).next_offset();
        assert_eq!(l.claim(a.id, a.generation, a.worker, at, 16 * 1024), 16 * 1024);
        let idle = Duration::from_secs(6);
        let much_later = lease_of(&l, &a).last_progress + 10 * idle;
        assert_eq!(l.stale_on(ETH, idle, much_later), (0, None), "held, not stuck");
        assert!(l.take_over_stuck(ETH, W2, 512 * 1024, idle, much_later).is_none(), "nothing to replace");
        // Once the write lands and the response then goes quiet, it is stuck.
        l.commit(a.id, a.generation, a.worker, 16 * 1024);
        let quiet = lease_of(&l, &a).last_progress + idle;
        assert_eq!(l.stale_on(ETH, idle, quiet).0, 1);
        assert!(l.take_over_stuck(ETH, W2, 512 * 1024, idle, quiet).is_some());
    }

    /// IDM-REA feature 3: the expired-lease path keeps the F13 rule. A lease
    /// held by the disk or a speed limit is not released as dead, however
    /// quiet, until the ceiling; one waiting for bytes is, at the idle limit.
    #[test]
    fn a_lease_held_by_the_disk_is_not_reclaimed_as_dead_until_the_ceiling() {
        let mut l = stream_ledger(1024 * 1024);
        let (a, _) = place(&mut l, W1, 256 * 1024, None);
        deliver_some(&mut l, &a, 64 * 1024);
        let at = lease_of(&l, &a).next_offset();
        assert_eq!(l.claim(a.id, a.generation, a.worker, at, 16 * 1024), 16 * 1024);
        let idle = Duration::from_secs(6);
        let held = lease_of(&l, &a).last_progress + (HELD_LEASE_CEILING - 1) * idle;
        assert!(l.reclaim(ETH, W2, 512, idle, false, held).is_none(), "a worker held by the disk is writing, not dead");
        assert!(l.leases().any(|x| x.id == a.id), "its lease stands");
        let past = lease_of(&l, &a).last_progress + (HELD_LEASE_CEILING + 1) * idle;
        let (_, src) = l.reclaim(ETH, W2, 512, idle, false, past).expect("past the ceiling a held lease is dead");
        assert_eq!(src, StealSource::ExpiredLease);
        assert!(!l.leases().any(|x| x.id == a.id));
        l.check_invariants();

        // Waiting for bytes: dead at the idle limit, as before.
        let mut m = stream_ledger(1024 * 1024);
        let (b, _) = place(&mut m, W1, 256 * 1024, None);
        deliver_some(&mut m, &b, 64 * 1024);
        let quiet = lease_of(&m, &b).last_progress + idle;
        let (_, src) = m.reclaim(ETH, W2, 512, idle, false, quiet).expect("a silent response is dead at the idle limit");
        assert_eq!(src, StealSource::ExpiredLease);
        m.check_invariants();
    }

    /// `a` delivers `per_window` bytes before the first window and in each of
    /// two whole windows: it then has a measured rate of `per_window` a
    /// second, and has received three times `per_window`.
    fn measure(l: &mut ChunkLedger, a: &Lease, per_window: u64) {
        let t0 = Instant::now();
        deliver_some(l, a, per_window);
        l.observe_rates(t0, WINDOW);
        deliver_some(l, a, per_window);
        l.observe_rates(t0 + WINDOW, WINDOW);
        deliver_some(l, a, per_window);
        l.observe_rates(t0 + 2 * WINDOW, WINDOW);
    }

    /// Release stragglers, the download due in `eta`, a release at least
    /// `at_least`, and silence never judged.
    fn release(l: &mut ChunkLedger, eta: Duration, at_least: u64) -> Vec<Released> {
        l.release_stragglers(Instant::now(), Some(eta), &|_| ON_THE_WIRE, &|_| at_least, &|_| None)
    }

    #[test]
    fn a_request_is_judged_only_after_a_whole_window_past_its_first() {
        let mut l = stream_ledger(64 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        let t0 = Instant::now();
        l.observe_rates(t0, WINDOW);
        deliver_some(&mut l, &a, MIB);
        // The window opens at the first look after its first bytes.
        l.observe_rates(t0, WINDOW);
        deliver_some(&mut l, &a, MIB);
        l.observe_rates(t0 + WINDOW / 2, WINDOW);
        // The first whole window is the response ramping up: not used.
        l.observe_rates(t0 + WINDOW, WINDOW);
        assert_eq!(lease_of(&l, &a).observed_bps, None);
        deliver_some(&mut l, &a, 2 * MIB);
        l.observe_rates(t0 + 2 * WINDOW, WINDOW);
        assert_eq!(lease_of(&l, &a).observed_bps, Some(2.0 * MIB as f64));
        l.check_invariants();
    }

    #[test]
    fn a_request_given_back_whole_says_which_level_issued_it() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        assert_eq!(a.level_epoch, 0, "unstamped until the worker says");
        l.set_level_epoch(a.id, 7);
        assert_eq!(lease_of(&l, &a).level_epoch, 7);
        l.set_level_epoch(LeaseId(9_999), 1);
        // Unanswered past its link's grace: given back whole, with the level
        // that issued it, so the answer is attributed there.
        let later = Instant::now() + 2 * SILENT_LEASE_GRACE;
        let got = l.release_stragglers(later, None, &|_| ON_THE_WIRE, &|_| MIB, &|_| Some(SILENT_LEASE_GRACE));
        assert_eq!(got, vec![Released { lease: a.id, iface: ETH, range: a.range, whole: true, level_epoch: 7 }]);
        l.check_invariants();
    }

    #[test]
    fn a_straggler_gives_back_its_future_and_keeps_what_is_on_the_wire() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        measure(&mut l, &a, MIB / 2);
        // 14.5 MiB left at 0.5 MiB/s is 29 s; the download is due in 5 s.
        let got = release(&mut l, Duration::from_secs(5), MIB);
        let cut = 3 * MIB / 2 + ON_THE_WIRE;
        assert_eq!(got, vec![Released { lease: a.id, iface: ETH, range: ByteRange::new(cut, 16 * MIB), whole: false, level_epoch: 0 }]);
        assert_eq!(lease_of(&l, &a).range, ByteRange::new(0, cut));
        l.check_invariants();
        // What it gave back is anyone's: another worker is placed in it.
        let (b, _) = place(&mut l, W2, 4 * MIB, None);
        assert!(b.range.start >= cut && b.range.end <= 16 * MIB, "{}", b.range);
        l.check_invariants();
    }

    #[test]
    fn a_piece_of_a_previews_start_is_judged_against_when_the_start_is_due() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, MIB, None);
        let (b, _) = place(&mut l, W2, 4 * MIB, None);
        assert!(a.range.start == 0 && b.range.start >= MIB, "{} {}", a.range, b.range);
        measure(&mut l, &a, 64 * KIB);
        measure(&mut l, &b, MIB / 4);
        let now = Instant::now();
        let eta = Some(Duration::from_secs(60));
        // 832 KiB left at 64 KiB/s is 13 s: on time for a download due in
        // 60 s, so without a preview nothing moves.
        assert!(l.release_stragglers_with(now, eta, None, false, &|_| ON_THE_WIRE, &|_| MIB, &|_| None).is_empty());
        // A preview waits for the first MiB, due in 1 s. While no link
        // outpaces this one, a faster link could not fetch the piece sooner:
        // it keeps it.
        let start = |outpaced: &'static dyn Fn(InterfaceId) -> bool| StartDue { end: MIB, due: Duration::from_secs(1), least: 32 * KIB, outpaced };
        assert!(l.release_stragglers_with(now, eta, Some(start(&|_| false)), false, &|_| ON_THE_WIRE, &|_| MIB, &|_| None).is_empty());
        // Outpaced, the piece holding the start back gives back what is not
        // on the wire, however small the rule for the download; the request
        // past the start is judged as before.
        let got = l.release_stragglers_with(now, eta, Some(start(&|_| true)), false, &|_| ON_THE_WIRE, &|_| MIB, &|_| None);
        let cut = 3 * 64 * KIB + ON_THE_WIRE;
        assert_eq!(got, vec![Released { lease: a.id, iface: ETH, range: ByteRange::new(cut, MIB), whole: false, level_epoch: 0 }]);
        assert_eq!(lease_of(&l, &b).range, b.range, "past the start: untouched");
        l.check_invariants();
    }

    #[test]
    fn a_request_on_time_keeps_its_work() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        measure(&mut l, &a, 2 * MIB);
        // 10 MiB left at 2 MiB/s is 5 s: inside twice the 4 s the download has.
        assert!(release(&mut l, Duration::from_secs(4), MIB).is_empty());
        assert_eq!(lease_of(&l, &a).range, a.range);
    }

    #[test]
    fn nothing_received_or_cleared_for_a_write_is_released() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        measure(&mut l, &a, MIB / 2);
        // A 1 MiB write cleared and still on its way to the disk.
        let at = lease_of(&l, &a).next_offset();
        assert_eq!(l.claim(a.id, GEN1, W1, at, MIB), MIB);
        let got = release(&mut l, Duration::from_secs(5), MIB);
        assert_eq!(got.len(), 1);
        let kept = lease_of(&l, &a);
        assert!(kept.range.end >= at + MIB + ON_THE_WIRE, "kept {} under a write cleared to {}", kept.range, at + MIB);
        assert!(got[0].range.start >= at + MIB);
        l.check_invariants();
    }

    #[test]
    fn the_old_owner_cannot_write_what_it_gave_back() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        measure(&mut l, &a, MIB / 2);
        release(&mut l, Duration::from_secs(5), MIB);
        let kept = lease_of(&l, &a);
        let next = kept.next_offset();
        let owed = kept.range.end - next;
        // Asked for well past the new end: granted only up to it.
        assert_eq!(l.claim(a.id, GEN1, W1, next, owed + MIB), owed);
        assert_eq!(l.clamp(a.id, GEN1, W1, kept.range.end, MIB), 0, "nothing past the end");
        assert!(matches!(l.commit(a.id, GEN1, W1, owed + MIB), CommitOutcome::LeaseComplete { newly_written } if newly_written == owed));
        assert!(!l.written().intersects(&ByteRange::new(kept.range.end, 16 * MIB)), "freed bytes were written");
        l.check_invariants();
    }

    #[test]
    fn a_release_too_small_to_be_worth_a_request_is_not_made() {
        // Near the end of the file little is left: not worth a request.
        let mut l = stream_ledger(2 * MIB);
        let (a, _) = place(&mut l, W1, 2 * MIB, None);
        measure(&mut l, &a, 64 * 1024);
        assert!(release(&mut l, Duration::from_millis(100), 4 * MIB).is_empty());
        assert_eq!(lease_of(&l, &a).range, a.range);
    }

    #[test]
    fn a_request_that_stopped_while_another_moves_gives_back_its_future() {
        let mut l = stream_ledger(32 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        let (b, _) = place(&mut l, W2, 8 * MIB, None);
        let t0 = Instant::now();
        for (i, at) in [t0, t0 + WINDOW, t0 + 2 * WINDOW].into_iter().enumerate() {
            // `a` stops after its first window; `b` keeps going.
            if i < 2 {
                deliver_some(&mut l, &a, MIB);
            }
            deliver_some(&mut l, &b, MIB / 4);
            l.observe_rates(at, WINDOW);
        }
        assert_eq!(lease_of(&l, &a).observed_bps, Some(0.0));
        let got = release(&mut l, Duration::from_secs(1000), MIB);
        assert_eq!(got.len(), 1, "however long the download has, a stopped request is behind: {got:?}");
        assert_eq!(got[0].lease, a.id);
        l.check_invariants();
    }

    #[test]
    fn while_nothing_moves_no_request_is_behind() {
        // The origin paused every response: none is behind the others, and
        // cutting them all would only reconnect them all.
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        let t0 = Instant::now();
        deliver_some(&mut l, &a, MIB);
        l.observe_rates(t0, WINDOW);
        deliver_some(&mut l, &a, MIB);
        l.observe_rates(t0 + WINDOW, WINDOW);
        l.observe_rates(t0 + 2 * WINDOW, WINDOW);
        assert_eq!(lease_of(&l, &a).observed_bps, Some(0.0));
        assert!(release(&mut l, Duration::from_secs(1), MIB).is_empty());
        // Nor with the download's end unknown.
        assert!(l.release_stragglers(Instant::now(), None, &|_| ON_THE_WIRE, &|_| MIB, &|_| None).is_empty());
    }

    #[test]
    fn a_request_that_never_delivered_is_given_back_whole_after_its_grace() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 8 * MIB, None);
        let grace = |_: InterfaceId| Some(Duration::from_secs(2));
        let issued = lease_of(&l, &a).issued_at;
        // Within its grace it is waited for.
        assert!(l.release_stragglers(issued + Duration::from_secs(1), None, &|_| ON_THE_WIRE, &|_| MIB, &grace).is_empty());
        // Past it, given back whole: no lease left to write with.
        let got = l.release_stragglers(issued + Duration::from_secs(2), None, &|_| ON_THE_WIRE, &|_| MIB, &grace);
        assert_eq!(got, vec![Released { lease: a.id, iface: ETH, range: a.range, whole: true, level_epoch: 0 }]);
        assert!(l.leases().all(|x| x.id != a.id));
        assert_eq!(l.claim(a.id, GEN1, W1, 0, 100), 0, "its worker learns it is gone");
        let (b, _) = place(&mut l, W2, 8 * MIB, None);
        assert_eq!(b.range.start, 0, "and its bytes are anyone's");
        l.check_invariants();
    }

    #[test]
    fn a_request_on_a_link_never_judged_on_silence_is_waited_for() {
        let mut l = stream_ledger(16 * MIB);
        let (a, _) = place(&mut l, W1, 8 * MIB, None);
        let later = lease_of(&l, &a).issued_at + Duration::from_secs(3600);
        assert!(l.release_stragglers(later, None, &|_| ON_THE_WIRE, &|_| MIB, &|_| None).is_empty());
        // Nor one with a write cleared, however long: it may still land.
        let (b, _) = place(&mut l, W2, 4 * MIB, None);
        l.claim(b.id, GEN1, W2, b.range.start, 10);
        let grace = |_: InterfaceId| Some(Duration::from_secs(1));
        let got = l.release_stragglers(later, None, &|_| ON_THE_WIRE, &|_| MIB, &grace);
        assert!(got.iter().all(|r| r.lease != b.id), "{got:?}");
        l.check_invariants();
    }

    #[test]
    fn outside_stream_mode_nothing_is_measured_or_released() {
        let mut l = ledger(16 * MIB);
        let a = l.acquire(ETH, W1, 16 * MIB).unwrap();
        measure(&mut l, &a, MIB / 2);
        assert_eq!(lease_of(&l, &a).observed_bps, None);
        assert!(release(&mut l, Duration::from_secs(5), MIB).is_empty());
        assert_eq!(lease_of(&l, &a).range, a.range);
    }

    #[test]
    fn a_helper_splits_the_request_slowest_by_its_own_measure() {
        // Two requests on one link: by bytes left (or the link's one rate)
        // the first is the straggler; by what each actually delivers, the
        // second is.
        let mut l = stream_ledger(32 * MIB);
        let (a, _) = place(&mut l, W1, 16 * MIB, None);
        let (b, _) = place(&mut l, W2, 8 * MIB, None);
        let t0 = Instant::now();
        for at in [t0, t0 + WINDOW, t0 + 2 * WINDOW] {
            deliver_some(&mut l, &a, MIB);
            deliver_some(&mut l, &b, MIB / 8);
            l.observe_rates(at, WINDOW);
        }
        let rates: BTreeMap<InterfaceId, f64> = [(ETH, MIB as f64), (WIFI, 4.0 * MIB as f64)].into_iter().collect();
        let (stolen, src) = l
            .reclaim_measured(WIFI, WorkerId(3), 64 * 1024, IDLE, true, Instant::now(), &rates, &BTreeMap::new())
            .unwrap();
        assert_eq!(src, StealSource::ActiveSplit);
        assert!(
            stolen.range.start >= b.range.start && stolen.range.end <= b.range.end,
            "split {} instead of the slow request {}",
            stolen.range,
            b.range
        );
        l.check_invariants();
    }

    // ── the tail stall (RC2 Phase 4, F1–F3) ─────────────────────────────

    /// RC2's G3r-vg-2 at the moment Tail had shed both links to one
    /// connection: the last request of a 520 KiB remainder on Wi-Fi trickles
    /// at 10 kB/s, while Wi-Fi's average, over its one connection, still says
    /// 2 MB/s (600 kB on the wire at 300 ms). The idle thief is on Ethernet.
    /// `delivering` is the victim's own rate, measured over two whole
    /// windows (`None`: not measured yet).
    fn trickling_victim(total: u64, delivering: Option<u64>) -> (ChunkLedger, Lease) {
        let mut l = stream_ledger(total);
        let (a, _) = l.acquire_stream(WIFI, W1, total, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap();
        if let Some(bps) = delivering {
            measure(&mut l, &a, bps);
        }
        (l, a)
    }

    fn tail_terms(tail: bool) -> SplitTerms {
        SplitTerms {
            rates: [(ETH, 2_000_000.0), (WIFI, 2_000_000.0)].into_iter().collect(),
            in_flight: [(ETH, 340_000), (WIFI, 600_000)].into_iter().collect(),
            latency: [(ETH, Duration::from_millis(170)), (WIFI, Duration::from_millis(300))].into_iter().collect(),
            own_link_secs: 1.0,
            tail,
            cut_cost: BTreeMap::new(),
            thief_own: false,
        }
    }

    /// **c16: a cut measured dear prices a split, never a takeover.** The
    /// trickling Wi-Fi request is split at once by its own 10 kB/s (F1). With
    /// Wi-Fi's cuts measured at 300 kB each (HTTP/2: what the origin sent past
    /// them), a split must take 600 kB of its 490 kB future: refused. In the
    /// tail the straggler is still taken over, keeping only its own wire
    /// (F2): the measured price is not what it has on the wire.
    #[test]
    fn a_measured_cut_cost_prices_a_split_in_proportion_but_not_a_takeover() {
        let dear = |tail: bool| SplitTerms { cut_cost: [(WIFI, 300_000)].into_iter().collect(), ..tail_terms(tail) };
        let (mut l, _) = trickling_victim(520 * KIB, Some(10_000));
        assert!(l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &dear(false)).is_none());
        l.check_invariants();
        let (mut l, _) = trickling_victim(520 * KIB, Some(10_000));
        assert!(l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(false)).is_some());
        l.check_invariants();
        let (mut l, a) = trickling_victim(520 * KIB, Some(10_000));
        let future = lease_of(&l, &a).unclaimed_tail();
        let (stolen, _) = l
            .reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &dear(true))
            .expect("taken over");
        assert_eq!(stolen.range, ByteRange::new(future.start + LinkState::MIN_IN_FLIGHT, future.end));
        l.check_invariants();
    }

    #[test]
    fn a_requests_own_rate_prices_what_its_cut_throws_away() {
        let (l, a) = trickling_victim(520 * KIB, Some(10_000));
        let a = lease_of(&l, &a);
        // 10 kB/s × 300 ms is 3 kB: one socket read, the floor.
        assert_eq!(a.in_flight(Some(Duration::from_millis(300))), Some(LinkState::MIN_IN_FLIGHT));
        assert_eq!(a.in_flight(None), None, "no latency, no estimate of its own");
        let fresh = Lease { observed_bps: None, ..a.clone() };
        assert_eq!(fresh.in_flight(Some(Duration::from_millis(300))), None, "no rate, no estimate of its own");
        let fast = Lease { observed_bps: Some(4_000_000.0), ..a };
        assert_eq!(fast.in_flight(Some(Duration::from_millis(300))), Some(1_200_000));
        assert_eq!(LinkState::in_flight_at(f64::NAN, Duration::from_secs(1)), LinkState::MIN_IN_FLIGHT);
        assert_eq!(LinkState::in_flight_at(1e12, Duration::from_secs(1)), LinkState::MAX_IN_FLIGHT);
    }

    #[test]
    fn an_idle_link_splits_a_trickling_request_at_once_priced_by_its_own_rate() {
        // F1. By Wi-Fi's average the cut throws away 600 kB, so the split
        // must take 1.2 MB of a 490 kB future: refused until the average
        // decays, about 10 s. By the request's own 10 kB/s it throws away
        // 16 KiB, and the idle Ethernet worker splits it now.
        let (mut l, a) = trickling_victim(520 * KIB, Some(10_000));
        let future = lease_of(&l, &a).unclaimed_tail();
        let (stolen, src) = l
            .reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(false))
            .expect("split at once");
        assert_eq!(src, StealSource::ActiveSplit);
        assert_eq!(stolen.iface, ETH);
        // Outside the tail the split is in proportion, the victim keeping
        // `min_tail` at least, as before.
        assert_eq!(stolen.range, ByteRange::new(future.start + 64 * KIB, future.end));
        l.check_invariants();

        // A request with no rate of its own is still priced by its link.
        let (mut l, _) = trickling_victim(520 * KIB, None);
        assert!(l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(false)).is_none());
        l.check_invariants();
    }

    #[test]
    fn in_the_tail_a_trickling_request_keeps_only_its_wire() {
        // F2. 490 kB at 10 kB/s is 49 s; Ethernet fetches it in one 170 ms
        // turnaround and 0.25 s. The thief takes the whole unclaimed tail;
        // the victim keeps what its response has on the wire, not a 64 KiB
        // `min_tail` that at 10 kB/s is another 6.5 s.
        let (mut l, a) = trickling_victim(520 * KIB, Some(10_000));
        let future = lease_of(&l, &a).unclaimed_tail();
        let (stolen, src) = l
            .reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(true))
            .expect("taken over");
        assert_eq!(src, StealSource::ActiveSplit);
        let seam = future.start + LinkState::MIN_IN_FLIGHT;
        assert_eq!(stolen.range, ByteRange::new(seam, future.end));
        assert_eq!(lease_of(&l, &a).range.end, seam);
        l.check_invariants();
        // Nothing past the wire is left to take: no second split.
        assert!(l.reclaim_economical(LTE, WorkerId(3), 64 * KIB, IDLE, true, Instant::now(), &tail_terms(true)).is_none());

        // A request that stopped delivering altogether is taken over too.
        let (mut l, a) = trickling_victim(520 * KIB, None);
        let t0 = Instant::now();
        deliver_some(&mut l, &a, 10_000);
        l.observe_rates(t0, WINDOW);
        deliver_some(&mut l, &a, 10_000);
        l.observe_rates(t0 + WINDOW, WINDOW);
        l.observe_rates(t0 + 2 * WINDOW, WINDOW);
        assert_eq!(lease_of(&l, &a).observed_bps, Some(0.0));
        let future = lease_of(&l, &a).unclaimed_tail();
        let (stolen, _) = l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(true)).unwrap();
        assert_eq!(stolen.range, ByteRange::new(future.start + LinkState::MIN_IN_FLIGHT, future.end));
        l.check_invariants();
    }

    #[test]
    fn in_the_tail_a_wire_kept_at_an_old_rate_is_taken_once_the_rate_shows() {
        // c13. Released while its rate window still held the bytes from
        // before its collapse, a request kept 28 KiB: its wire at 0.8 MB/s.
        // At the 10 kB/s it delivers now its wire is 16 KiB. Under two wires
        // the socket-read rule refused a takeover, and the 12 KiB past its
        // wire trickled for 1.2 s at the end of the download. At its rate
        // that much comes far later than one turnaround and the thief's time
        // for it: taken, down to its wire.
        let (mut l, a) = trickling_victim(30_000 + 28 * KIB, Some(10_000));
        let future = lease_of(&l, &a).unclaimed_tail();
        assert_eq!(future.len(), 28 * KIB);
        let (stolen, _) = l
            .reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(true))
            .expect("taken over");
        let seam = future.start + LinkState::MIN_IN_FLIGHT;
        assert_eq!(stolen.range, ByteRange::new(seam, future.end));
        assert_eq!(lease_of(&l, &a).range.end, seam);
        l.check_invariants();
        // Nothing past the wire is left: no second takeover.
        assert!(l.reclaim_economical(LTE, WorkerId(3), 64 * KIB, IDLE, true, Instant::now(), &tail_terms(true)).is_none());

        // A request keeping pace keeps the little it has past its wire: at
        // 400 kB/s, 23 KB more is no later than the thief would bring it.
        let (mut l, _) = trickling_victim(3 * 400_000 + 140 * KIB, Some(400_000));
        assert!(l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(true)).is_none());
        // Outside the tail, nothing is taken over.
        let (mut l, _) = trickling_victim(30_000 + 28 * KIB, Some(10_000));
        assert!(l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(false)).is_none());
    }

    #[test]
    fn in_the_tail_a_request_keeping_pace_is_split_in_proportion_not_taken_over() {
        // F2 only takes over a straggler: at the thief's own rate a request
        // finishes no later than the thief would, and is split as before.
        let (mut l, a) = trickling_victim(16 * MIB, Some(2_000_000));
        let future = lease_of(&l, &a).unclaimed_tail();
        let (stolen, _) = l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &tail_terms(true)).unwrap();
        let half = future.start + future.len() / 2;
        assert_eq!(stolen.range, ByteRange::new(half, future.end), "an even split between equal rates");
        l.check_invariants();
    }

    /// **81: the only link's last request, collapsed.** The tail has shed
    /// the link to the one request left, so its other workers are parked,
    /// and W2-F13 admits one only to replace a request with no progress:
    /// this one makes some, at 10 kB/s, and trickled its 300 KiB to the end
    /// (30 s). It is a straggler of its own link, and the worker admitted to
    /// replace it takes it over as F2 does, down to its wire, and nothing
    /// more.
    #[test]
    fn the_only_link_s_collapsed_last_request_is_taken_over_by_a_replacing_worker() {
        let left = 300 * KIB;
        let mut l = stream_ledger(3 * 10_000 + left);
        let (v, _) = l.acquire_stream(ETH, W1, 3 * 10_000 + left, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap();
        measure(&mut l, &v, 10_000);
        let terms = tail_terms(true);
        assert_eq!(l.stale_on(ETH, IDLE, Instant::now()).0, 0, "it makes progress: not stuck");
        assert_eq!(l.stragglers_on(ETH, W2, &terms), 1);
        assert_eq!(l.stragglers_on(ETH, W2, &tail_terms(false)), 0, "outside the tail, no straggler");
        let future = lease_of(&l, &v).unclaimed_tail();
        let stolen = l.take_over_straggler(ETH, W2, Instant::now(), &terms).expect("taken over");
        let seam = future.start + LinkState::MIN_IN_FLIGHT;
        assert_eq!(stolen.range, ByteRange::new(seam, future.end));
        assert_eq!(lease_of(&l, &v).range.end, seam, "it keeps its wire");
        l.check_invariants();
        assert_eq!(l.stragglers_on(ETH, W2, &terms), 0);
        assert!(l.take_over_straggler(ETH, W2, Instant::now(), &terms).is_none(), "nothing past its wire is left");
    }

    /// A worker admitted only to replace takes a straggler of its own link
    /// and nothing else: not free bytes, not one keeping pace, not one of
    /// another link (that link's own workers, or a split, take those).
    #[test]
    fn a_replacing_worker_takes_only_a_straggler_of_its_own_link() {
        // Free bytes, no live request: nothing to replace.
        let mut l = stream_ledger(MIB);
        assert!(l.take_over_straggler(ETH, W2, Instant::now(), &tail_terms(true)).is_none());
        assert_eq!(l.outstanding_bytes(), MIB, "nothing taken");
        // Keeping pace.
        let (mut l, _) = trickling_victim(3 * 2_000_000 + MIB, Some(2_000_000));
        assert!(l.take_over_straggler(WIFI, W2, Instant::now(), &tail_terms(true)).is_none());
        // A straggler, but of Wi-Fi: not for an Ethernet worker replacing.
        let (mut l, v) = trickling_victim(30_000 + 300 * KIB, Some(10_000));
        assert_eq!(l.stragglers_on(ETH, W2, &tail_terms(true)), 0);
        assert!(l.take_over_straggler(ETH, W2, Instant::now(), &tail_terms(true)).is_none());
        assert_eq!(lease_of(&l, &v).range.end, 30_000 + 300 * KIB, "left whole");
        l.check_invariants();
    }

    /// **78: one link's connections at tenfold rates (spread over a host's
    /// addresses).** The 77 trace's tail: a request on a slow address has
    /// 2.25 MB left at its own 0.86 MB/s (2.6 s); an idle worker whose last
    /// request ran at 6 MB/s (a fast address) asks; the link's average per
    /// connection is 1.57 MB/s and a split in proportion is priced at the
    /// measured cut (needs 3.47 MB). Judged at the average, the thief would
    /// take 1.5 s, not half the straggler's 2.6 s: refused, and the fast
    /// connection idles while the slow one trickles. Judged at its own rate
    /// (0.4 s), it takes the straggler over, down to its wire.
    #[test]
    fn in_the_tail_a_fast_worker_takes_over_a_straggler_of_its_own_link_by_its_own_rate() {
        // The thief's request: 600 kB per 100 ms window, 6 MB/s.
        let short = Duration::from_millis(100);
        let per_window = 600_000;
        let thief_done = 4 * per_window;
        let left = 2_250_000;
        let setup = || {
            let mut l = stream_ledger(thief_done + 3 * 860_000 + left);
            let (t, _) = l.acquire_stream(ETH, W2, thief_done, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap();
            assert_eq!(t.range, ByteRange::new(0, thief_done));
            // A rate shows after two whole windows; the fourth ends the request.
            let t0 = Instant::now();
            for i in 0..4 {
                deliver_some(&mut l, &t, per_window);
                l.observe_rates(t0 + i * short, short);
            }
            assert!(l.leases().all(|x| x.id != t.id), "the thief's request ended, its rate kept");
            // The straggler's request: the rest of the file.
            let (v, _) = l.acquire_stream(ETH, W1, 3 * 860_000 + left, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap();
            measure(&mut l, &v, 860_000);
            assert_eq!(lease_of(&l, &v).unclaimed_tail().len(), left);
            (l, v)
        };
        let terms = |thief_own: bool| SplitTerms {
            rates: [(ETH, 1_570_000.0)].into_iter().collect(),
            in_flight: [(ETH, 500_000)].into_iter().collect(),
            latency: [(ETH, Duration::from_millis(55))].into_iter().collect(),
            own_link_secs: 0.165,
            tail: true,
            cut_cost: [(ETH, 868_352)].into_iter().collect(),
            thief_own,
        };
        // c19: judged at the link's average, refused.
        let (mut l, _) = setup();
        assert!(l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &terms(false)).is_none());
        l.check_invariants();
        // At its own rate: taken over, the straggler keeping its wire.
        let (mut l, v) = setup();
        let victim = lease_of(&l, &v);
        let future = victim.unclaimed_tail();
        let wire = victim.in_flight(Some(Duration::from_millis(55))).unwrap();
        let (stolen, src) = l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &terms(true)).expect("taken over");
        assert_eq!(src, StealSource::ActiveSplit);
        assert_eq!(stolen.range, ByteRange::new(future.start + wire, future.end));
        assert_eq!(lease_of(&l, &v).range.end, future.start + wire);
        l.check_invariants();
        // A worker with no rate of its own yet is judged at the average.
        let (mut l, _) = setup();
        assert!(l.reclaim_economical(ETH, WorkerId(3), 64 * KIB, IDLE, true, Instant::now(), &terms(true)).is_none());
        // Outside the tail nothing is taken over, whatever the thief's rate.
        let (mut l, _) = setup();
        assert!(l.reclaim_economical(ETH, W2, 64 * KIB, IDLE, true, Instant::now(), &SplitTerms { tail: false, ..terms(true) }).is_none());
    }

    /// 78 review: a worker's kept rate is its last measured one, never an
    /// older, faster one, and a link's new workers start with none.
    #[test]
    fn a_workers_rate_goes_with_a_request_that_delivered_nothing_or_a_new_epoch() {
        let mut l = stream_ledger(4 * MIB);
        let (a, _) = l.acquire_stream(ETH, W1, MIB, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap();
        l.note_worker_rate(&Lease { observed_bps: Some(6e6), ..a.clone() });
        assert_eq!(l.worker_bps.get(&(ETH, W1)), Some(&6e6));
        l.note_worker_rate(&Lease { observed_bps: None, received: 64 * KIB, ..a.clone() });
        assert_eq!(l.worker_bps.get(&(ETH, W1)), Some(&6e6), "a request too short to measure keeps it");
        l.note_worker_rate(&Lease { observed_bps: None, received: 0, ..a.clone() });
        assert_eq!(l.worker_bps.get(&(ETH, W1)), None, "one that delivered nothing clears it");
        l.note_worker_rate(&Lease { observed_bps: Some(6e6), ..a.clone() });
        l.note_worker_rate(&Lease { observed_bps: Some(0.0), ..a.clone() });
        assert_eq!(l.worker_bps.get(&(ETH, W1)), None, "one that ended at no rate clears it");
        l.note_worker_rate(&Lease { observed_bps: Some(6e6), ..a.clone() });
        l.forget_worker_rate(ETH, W1);
        assert_eq!(l.worker_bps.get(&(ETH, W1)), None, "another connection: forgotten");
        // A new epoch: kept rates go, and a request issued before it that
        // ends after says nothing of the new workers.
        l.note_worker_rate(&Lease { observed_bps: Some(6e6), ..a.clone() });
        l.note_worker_rate(&Lease { observed_bps: Some(1e6), iface: WIFI, ..a.clone() });
        std::thread::sleep(Duration::from_millis(2));
        l.forget_worker_rates(ETH);
        assert_eq!(l.worker_bps.get(&(ETH, W1)), None);
        assert_eq!(l.worker_bps.get(&(WIFI, W1)), Some(&1e6), "another link's are kept");
        l.note_worker_rate(&Lease { observed_bps: Some(9e6), ..a.clone() });
        assert_eq!(l.worker_bps.get(&(ETH, W1)), None, "an old epoch's request, ended late");
        let (b, _) = l.acquire_stream(ETH, W1, MIB, None, u64::MAX, 1, &NO_GRACE, Instant::now()).unwrap();
        l.note_worker_rate(&Lease { observed_bps: Some(5e6), ..b });
        assert_eq!(l.worker_bps.get(&(ETH, W1)), Some(&5e6), "the new epoch's");
    }

    #[test]
    fn in_the_tail_a_straggler_gives_back_a_400_kb_future_down_to_its_wire() {
        // F3. 400 kB at 10 kB/s is 40 s. At the old 512 KiB floor nothing
        // is ever released; at the tail's (an eighth, 64 KiB) all but the
        // request's wire is, cut where the wire ends.
        let (mut l, a) = trickling_victim(430 * KIB, Some(10_000));
        let future = lease_of(&l, &a).unclaimed_tail();
        assert!(future.len() > 400 * KIB && future.len() < 512 * KIB, "{future}");
        let latency = |r: &Lease| r.in_flight(Some(Duration::from_millis(300))).unwrap_or(600_000);
        let eta = Some(Duration::from_millis(500));
        let at_floor = |floor: u64| move |r: &Lease| floor.max(latency(r) * 2);
        let old = at_floor(512 * KIB);
        assert!(l.release_stragglers_with(Instant::now(), eta, None, true, &latency, &old, &|_| None).is_empty());
        let tail = at_floor(64 * KIB);
        let got = l.release_stragglers_with(Instant::now(), eta, None, true, &latency, &tail, &|_| None);
        let seam = future.start + LinkState::MIN_IN_FLIGHT;
        assert_eq!(got, vec![Released { lease: a.id, iface: WIFI, range: ByteRange::new(seam, future.end), whole: false, level_epoch: 0 }]);
        l.check_invariants();
        // Outside the tail the cut is rounded up to a placement boundary,
        // as before.
        let (mut l, a) = trickling_victim(430 * KIB, Some(10_000));
        let got = l.release_stragglers_with(Instant::now(), eta, None, false, &latency, &tail, &|_| None);
        assert_eq!(got[0].range.start, (future.start + LinkState::MIN_IN_FLIGHT).next_multiple_of(PLACEMENT_ALIGN));
        assert_eq!(lease_of(&l, &a).range.end, got[0].range.start);
    }

    // ── the start of the file first, for a preview ──────────────────────

    const KIB: u64 = 1024;

    /// A 12 MiB file started at eight requests of 1.5 MiB, as the start
    /// table places it, each with `delivered` bytes written.
    fn eight_requests(delivered: u64) -> (ChunkLedger, Vec<Lease>) {
        let mut l = stream_ledger(12 * MIB);
        let leases: Vec<Lease> = (0..8)
            .map(|w| l.acquire_stream(ETH, WorkerId(w), 3 * MIB / 2, None, u64::MAX, 3 * MIB / 2, &NO_GRACE, Instant::now()).unwrap().0)
            .collect();
        for a in &leases {
            deliver_some(&mut l, a, delivered);
        }
        (l, leases)
    }

    #[test]
    fn the_written_prefix_is_the_start_without_a_gap() {
        let (mut l, leases) = eight_requests(0);
        assert_eq!(l.written_prefix(), 0);
        let first = leases.iter().find(|a| a.range.start == 0).unwrap();
        deliver_some(&mut l, first, 100 * KIB);
        let other = leases.iter().find(|a| a.range.start > 0).unwrap();
        deliver_some(&mut l, other, MIB);
        assert_eq!(l.written_prefix(), 100 * KIB, "bytes past a gap are not the start");
    }

    #[test]
    fn a_preview_gets_the_start_in_pieces_from_requests_that_give_back_their_future() {
        let (mut l, leases) = eight_requests(32 * KIB);
        let written = l.written().clone();
        let got = l.yield_to_prefix(MIB, 128 * KIB, &|_| 16 * KIB);
        l.check_invariants();
        assert_eq!(*l.written(), written, "nothing written moves");
        // The request at the start keeps one piece past what it has written,
        // on a round boundary.
        let first = leases.iter().find(|a| a.range.start == 0).unwrap();
        assert_eq!(lease_of(&l, first).range, ByteRange::new(0, 192 * KIB));
        // [192 KiB, 1 MiB) is free: seven pieces, so seven requests past the
        // start give back their future and keep what is on their wire.
        assert_eq!(got.len(), 8, "{got:?}");
        for a in leases.iter().filter(|a| a.range.start >= MIB) {
            let kept = lease_of(&l, a).range;
            assert_eq!(kept.end, (a.range.start + 48 * KIB).div_ceil(PLACEMENT_ALIGN) * PLACEMENT_ALIGN, "{}", a.range);
        }
        // Their workers come back and are handed the start, piece by piece,
        // from its earliest free byte, until none of it is free. The last
        // piece runs on past the start, as the request it came from would.
        let mut at = 192 * KIB;
        for w in 10..17 {
            let p = l.acquire_prefix(ETH, WorkerId(w), MIB, 128 * KIB).unwrap();
            assert_eq!(p.range, ByteRange::new(at, at + 128 * KIB));
            at = p.range.end;
        }
        assert_eq!(at, 1088 * KIB);
        assert!(l.acquire_prefix(ETH, WorkerId(17), MIB, 128 * KIB).is_none(), "the start is all spoken for");
        l.check_invariants();
    }

    #[test]
    fn a_request_that_gave_back_its_future_cannot_write_it() {
        let (mut l, leases) = eight_requests(32 * KIB);
        l.yield_to_prefix(MIB, 128 * KIB, &|_| 16 * KIB);
        let a = leases.iter().find(|a| a.range.start >= MIB).unwrap();
        let kept = lease_of(&l, a);
        let owed = kept.range.end - kept.next_offset();
        assert_eq!(l.claim(a.id, GEN1, a.worker, kept.next_offset(), owed + MIB), owed);
        assert_eq!(l.clamp(a.id, GEN1, a.worker, kept.range.end, MIB), 0, "nothing past the new end");
        l.commit(a.id, GEN1, a.worker, owed + MIB);
        assert!(!l.written().intersects(&ByteRange::new(kept.range.end, a.range.end)));
        l.check_invariants();
    }

    #[test]
    fn nothing_cleared_for_a_write_is_given_back_for_a_preview() {
        let (mut l, leases) = eight_requests(32 * KIB);
        let a = leases.iter().find(|a| a.range.start >= MIB).unwrap();
        let at = lease_of(&l, a).next_offset();
        // A 512 KiB write cleared and still on its way to the disk.
        assert_eq!(l.claim(a.id, GEN1, a.worker, at, 512 * KIB), 512 * KIB);
        l.yield_to_prefix(MIB, 128 * KIB, &|_| 16 * KIB);
        assert!(lease_of(&l, a).range.end >= at + 512 * KIB + 16 * KIB);
        l.check_invariants();
    }

    #[test]
    fn only_as_many_requests_give_back_as_the_start_has_pieces() {
        // Most of the start is written: one piece is left, so one request
        // past it is enough.
        let (mut l, leases) = eight_requests(0);
        let first = leases.iter().find(|a| a.range.start == 0).unwrap();
        deliver_some(&mut l, first, 800 * KIB);
        let got = l.yield_to_prefix(MIB, 128 * KIB, &|_| 16 * KIB);
        // The first keeps a piece from 800 KiB: all of the start that is left.
        assert_eq!(lease_of(&l, first).range.end, 960 * KIB);
        assert_eq!(got.iter().filter(|r| r.lease != first.id).count(), 1, "{got:?}");
        l.check_invariants();
    }

    #[test]
    fn a_written_start_or_a_production_ledger_is_left_alone() {
        let (mut l, leases) = eight_requests(0);
        let first = leases.iter().find(|a| a.range.start == 0).unwrap();
        deliver_some(&mut l, first, MIB);
        assert!(l.yield_to_prefix(MIB, 128 * KIB, &|_| 16 * KIB).is_empty());
        assert!(l.acquire_prefix(ETH, W1, MIB, 128 * KIB).is_none());

        let mut l = ledger(12 * MIB);
        let a = l.acquire(ETH, W1, 12 * MIB).unwrap();
        assert!(l.yield_to_prefix(MIB, 128 * KIB, &|_| 16 * KIB).is_empty());
        assert!(l.acquire_prefix(ETH, W2, MIB, 128 * KIB).is_none());
        assert_eq!(lease_of(&l, &a).range, a.range);
    }
}