// SPDX-License-Identifier: AGPL-3.0-only
//! Download orchestration: the thing that actually moves the bytes.
//!
//! A session owns one download. It probes the origin, decides whether
//! segmentation is possible, opens one client per selected adapter, runs a pool
//! of workers that pull ranges from the ledger, checkpoints resume state, and
//! verifies the result.
//!
//! # Ordering rules that make crash recovery real
//!
//! The sequence below is the whole basis for "we know exactly which bytes are
//! on disk", and every step is load-bearing:
//!
//! 1. bytes arrive from the socket
//! 2. the ledger is asked how many are still wanted (they may have been stolen)
//! 3. the wanted bytes are written at their offset and the write is awaited
//! 4. **only then** are they committed in the ledger
//! 5. at a checkpoint the data file is `sync_data`'d **before** the manifest
//!    naming those ranges is persisted
//!
//! Between checkpoints, the ranges written so far are also recorded in the
//! written journal, cheaply and without an `fsync`, for a crash of VoltGet
//! alone (see `resume` for why that is safe and when it is not used).
//!
//! Swapping 4 and 3 gives you a progress bar that runs ahead of the disk.
//! Swapping 5's order gives you a manifest that promises bytes the page cache
//! never flushed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http::StatusCode;
use http_body_util::{BodyExt, Full};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::disk::{DiskWriter, DEFAULT_QUEUE_DEPTH};
use crate::interfaces::{InterfaceId, NetInterface};
use crate::limiter::RateLimits;
use crate::net::context::RequestContext;
use crate::net::{ClientConfigOpts, InterfaceClient};
use crate::probe::identity::validate_partial_response;
use crate::probe::{RangeSupport, ResourceIdentity, Validator};
use crate::resume::{BootStamp, ResumeManifest, ResumeStore};
use crate::scheduler::boost::RefusalKind;
use crate::scheduler::boost::{
    ControlState, StandDown, Why,
    allocate_budget, initial_connections_learned, BoostMode, LearnedLevel, SMALL_FILE_BYTES, ConnectionController, ConnectionLimits,
    ControllerConfig, Decision, FlightTrace, LinkSignals, PressureRule, DISK_BOUND_BUSY,
};
use crate::scheduler::policy::{
    chunk_size_for, retry_backoff_jittered, stream_request_size, target_connections, ChunkPolicy, LinkHealth, LinkState,
    RequestSizing, SourceState,
};
use crate::source::{Confidence, Need, ResolveError, SourceResolver, UniversalResolver};
use crate::scheduler::ledger::{JobId, SplitTerms, StartDue, WorkerId, PLACEMENT_ALIGN, SILENT_LEASE_GRACE, STRAGGLER_FACTOR};
use crate::scheduler::{ByteRange, ChunkLedger, Lease, NoWork, Placement};
use crate::telemetry::{BoostSnapshot, BoostState, LinkTelemetry, ProgressSnapshot, TelemetryCollector, WireStats};
use crate::{Error, LinkFailure, Result, Retryability};

mod mirrors;
pub use mirrors::{mirrors_usable, Mirror, MAX_MIRRORS};
mod prefix_hash;
pub use prefix_hash::WriteWatch;
mod seam;
mod publish_gate;
pub use publish_gate::PublishGate;
use prefix_hash::{BlockSource, Digests, PrefixDigests, PrefixHasher};

/// What to download and where to put it.
#[derive(Debug, Clone)]
pub struct DownloadRequest {
    pub url: String,
    pub destination: PathBuf,
    pub context: RequestContext,
    /// Adapters the user chose. Empty means "pick sensible defaults".
    pub interfaces: Vec<InterfaceId>,
    /// Optional expected SHA-256, checked before the download is called done.
    pub expected_sha256: Option<String>,
    /// A checksum in another algorithm (SHA-512, or MD5 for old lists),
    /// checked the same way: before the file takes its name, so a file that
    /// fails it stays a part file and is never reported complete.
    pub expected_digest: Option<ExpectedDigest>,
    /// The caller has established, by its own evidence, that this URL
    /// serves the same bytes as the one the partial file was started from
    /// (a trusted checksum the result will be checked against, or a size
    /// and date the user confirmed). A resume then accepts the same size
    /// under a different validator, which it otherwise refuses. Never set
    /// from anything an origin says.
    pub identity_vouched: bool,
    /// The validator the vouched-for source showed when the caller
    /// established its identity. A vouched resume accepts only a response
    /// that still shows it: a source that changed since (a new version of the
    /// same size) starts over rather than having its bytes joined to the old
    /// ones (O-NET-D5). `None` when it showed none: the size decides, as the
    /// caller's evidence did.
    pub vouched_validator: Option<crate::probe::Validator>,
    /// The caller compared samples of the partial file with the same ranges
    /// fetched from the origin now, and every one matched. A resume then
    /// accepts identity evidence that is consistent but weak (the same
    /// `Last-Modified`, the same weak `ETag`), which it otherwise refuses;
    /// a validator that *changed* is still refused. Never set from anything
    /// an origin says.
    pub content_proven: bool,
    /// Whether the origin may choose the file name.
    ///
    /// Set when `destination`'s file name is a *guess* — derived from the URL
    /// path because nobody told us better. In that case a `Content-Disposition`
    /// is better information than the URL and the engine adopts it.
    ///
    /// Left false when the user named the file. A name the user typed outranks
    /// anything the origin says: they chose it, they will look for it, and an
    /// origin that could overrule it could also make a download land under a
    /// name the user never agreed to.
    ///
    /// Only the *name* is ever affected. The directory comes from
    /// `destination` and is never taken from the header.
    pub allow_origin_file_name: bool,
    /// What identifies this download across attempts, when `url` does not.
    ///
    /// A debrid provider hands out a fresh signed link for the same file
    /// every time it is asked. Keyed on the link, a partial download could
    /// never be resumed: each attempt would look like a different download.
    /// With a key, the resume file is matched on the key, records the key in
    /// place of the URL, and records no final URL. So a signed link is also
    /// never written to disk. The file's own identity (size, validator) is
    /// still checked as for any resume.
    pub resume_key: Option<String>,
    /// Where the unfinished download is kept: staged by the caller in an
    /// app-owned folder on the destination's volume, or beside the
    /// destination as earlier builds kept it (the default). See
    /// [`crate::storage`].
    pub staging: crate::storage::Staging,
    /// Asks the file's provider for a fresh direct link through a given
    /// adapter, when the download's link is turned away (see
    /// [`crate::source`]). `None` for an ordinary server, and then nothing
    /// changes: every network downloads from the one URL.
    ///
    /// The exception, not the rule: every HTTP download already has the
    /// universal resolver ([`crate::source::universal`]), which follows the
    /// address again and reads the pages it lands on or came from. This is
    /// tried after it, for a source none of that understands.
    pub resolver: Option<Arc<dyn SourceResolver>>,
    /// Whether pages may be read for the file ([`crate::source::page`]): a
    /// page served where the address names a file, and a network's fresh
    /// link, are looked for on the page the address lands on and on the page
    /// the download came from (`context.referer`). On by default; off for a
    /// link an account or a provider generated, refreshed only by following
    /// it again.
    pub page_resolution: bool,
    /// Other addresses that serve the same file ([`Mirror`]). They feed the
    /// file at once, each proven to serve it before anything from it is
    /// written, only when the finished file is checked against a SHA-2
    /// digest ([`mirrors_usable`]); otherwise they are ignored here.
    pub mirrors: Vec<Mirror>,
    /// What the browser saw succeed for this download, when it handed it
    /// over (see [`crate::source::BrowserEvidence`]). Memory only: never
    /// serialised, and its `Debug` shows no address or cookie. When the
    /// download's own address leads to a page or is refused, the resolver
    /// tries the browser's link first, verified like any other candidate,
    /// and the transfer then asks it with the browser's context, scoped to
    /// that link's origin.
    pub browser_evidence: Option<crate::source::BrowserEvidence>,
    /// Mark the file as from the Internet ([`crate::motw`]) before it takes
    /// its name, so it is never there to open without the mark (ENG-067).
    /// `None` (the default) writes no mark. Best effort, as the mark always
    /// is: a volume that cannot hold it still gets its download.
    pub mark_of_the_web: Option<crate::motw::ZoneMark>,
    /// Held before publishing (RC2 issue 12, [`PublishGate`]): the transfer
    /// runs and is verified as usual, then the file takes its name only when
    /// the gate opens, at the destination it opens to. `None` (the default)
    /// publishes at once, at [`Self::destination`].
    pub publish_gate: Option<PublishGate>,
    /// The caller keeps a record of its own of what finished, and clears the
    /// download's resume state itself once that record is on disk. The
    /// session then leaves the manifest, which names the file it published
    /// (ENG-061), where it is: without it, a stop between the finish and the
    /// caller's save leaves a finished file nobody knows is the download's,
    /// and the next start fetches it again. Off by default: a caller that
    /// keeps no record gets the state cleared at the finish, as before.
    pub keep_receipt: bool,
}

impl DownloadRequest {
    pub fn new(url: impl Into<String>, destination: impl Into<PathBuf>) -> Result<Self> {
        let url = url.into();
        let context = RequestContext::for_url(&url)?;
        Ok(Self {
            url,
            destination: destination.into(),
            context,
            interfaces: Vec::new(),
            expected_sha256: None,
            expected_digest: None,
            identity_vouched: false,
            vouched_validator: None,
            content_proven: false,
            allow_origin_file_name: false,
            resume_key: None,
            staging: crate::storage::Staging::Beside,
            resolver: None,
            page_resolution: true,
            mirrors: Vec::new(),
            browser_evidence: None,
            mark_of_the_web: None,
            publish_gate: None,
            keep_receipt: false,
        })
    }
}

/// Engine tunables.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub chunk_policy: ChunkPolicy,
    pub client: ClientConfigOpts,
    /// Writes queued for the disk, each one body frame as its connection
    /// delivered it ([`crate::disk::DEFAULT_QUEUE_DEPTH`]).
    pub disk_queue_depth: usize,
    /// Longest time between durable checkpoints (an `fsync` of the data file,
    /// then the manifest): what a crash of Windows may cost. 10 s by
    /// default, with no byte trigger ([`Self::checkpoint_bytes`]; RC2 issue
    /// 11, `89-v1-rc2-fixes/issue11/RESULTS-AB.md`), but sooner where a sync
    /// of what is unsynced would take longer than
    /// [`Self::checkpoint_flush_budget`] on this disk. Each flush holds the
    /// disk writer, and with it every write behind it, while the device
    /// drains its cache: at 2 s or 64 MiB a 4 GiB download to a 5,400 rpm
    /// disk took 61 s, by time every 10 s 45 s, the disk's own time. But by
    /// time alone a Pause, a cancel or the application's shutdown then ended
    /// with a final sync of up to 10 s of writes: 8–11 s on that disk
    /// (`issue11/STOP-LATENCY.md`), one shutdown past `voltget-app-api`'s
    /// 10 s deadline. The budget bounds that final sync instead.
    ///
    /// A power loss or a crash of Windows refetches what the last finished
    /// sync did not cover: up to one interval of transfer, or, where the
    /// budget decides, about a budget's worth of flushing at the rate the
    /// last syncs measured (some 800 MiB on that disk; before the first
    /// sync is measured, up to [`Self::checkpoint_probe_bytes`], 1 GiB),
    /// plus whatever was written while a sync ran and a supervisor tick. The interval runs
    /// from when a sync is asked for, and one due while another is still
    /// running waits for it. Nothing else changes: a manifest still names
    /// only bytes a finished sync covered (d529d63, `sync_durable`), and the
    /// final flush before the file is published is kept.
    ///
    /// A crash of VoltGet alone costs what the written journal has not
    /// recorded instead, but only where there is one: with
    /// [`Self::written_journal`] on and this boot of Windows known
    /// (`BootStamp::current`). Without it, and for FTP, which has no journal
    /// and takes its checkpoint on this cadence (and when its transfer ends,
    /// is paused or stopped, stalls, or its data connection fails; not on a
    /// cancel whose files are deleted, [`SessionHandle::cancel_discard`]),
    /// a crash of VoltGet alone costs up to an interval too.
    ///
    /// A pause, and so the application's shutdown (a pause, which
    /// `voltget-app-api` waits 10 s for before it aborts the job), still ends
    /// with a final sync of whatever Windows has not yet written back: with
    /// the budget, about a budget's worth by the last measured rate plus
    /// what was written since the last checkpoint was asked for, not up to
    /// 10 s of writes: up to about 4 s once a sync was measured, and on a
    /// 5,400 rpm disk 5.2–6.7 s for a stop before the first measurement
    /// (8 s in, against 7.9–10.3 s by time alone), under the 10 s deadline
    /// ([`Self::checkpoint_flush_budget`]). A job aborted at that deadline
    /// still resumes from its written
    /// journal, unless Windows starts again first: then from its last
    /// periodic manifest.
    pub checkpoint_interval: Duration,
    /// A durable checkpoint is also taken once this many bytes have been
    /// written since the last. `u64::MAX`, the default, is no byte trigger
    /// (RC2 issue 11): one every 64 MiB flushed a fast download several times
    /// a second, the cost above, for what a crash of VoltGet alone does not
    /// need (the journal has it) and a power loss costs at most one interval
    /// of. A measurement build may still set one (`VOLTGET_EXP_CKPT_BYTES`,
    /// feature `exp-knobs`).
    pub checkpoint_bytes: u64,
    /// The longest a durable sync should take on this download's disk
    /// (RC2 issue 11 stop latency): a checkpoint is due once the bytes
    /// written since the last one, at what a sync was measured to cost per
    /// byte here, would take this long to flush. 4 s by default. The cost
    /// is measured on each periodic checkpoint's sync (its own time over the
    /// bytes it newly covered, samples under 8 MiB ignored), conservatively:
    /// a dearer sample is believed at once, a cheaper one only halfway
    /// (`FlushCost`). A sync's cost per byte also says how much of it
    /// Windows had written back beforehand, so a cheap one is trusted for
    /// one doubling at a time: whatever the cost, a checkpoint waits for no
    /// more than twice what the last sync newly covered, or
    /// [`Self::checkpoint_probe_bytes`] if that is more (`FlushRule`). On an NVMe drive (0.3–0.5 s per GiB by the stops in
    /// `STOP-LATENCY.md`) that is 8–13 GiB, more than the 10 s interval
    /// covers at 300 MiB/s, so the interval decides; on a 5,400 rpm disk
    /// (about 5 s per GiB when Windows has a lot cached) this does, so a
    /// stop's final sync stays about this short, at the price of a sync
    /// every 800 MiB or so there.
    ///
    /// Tuned on that disk (RC2 issue 11, `89-v1-rc2-fixes/issue11`, the
    /// flush on the disk writer's thread): 4 GiB at a 250 MB/s line took
    /// 54.3–54.8 s by time only, 64.6 s at 1.5 s with a 256 MiB probe (the
    /// default before), 59.9–60.8 s at 4 s with a 1 GiB probe; 1 GiB took
    /// 12.7–13.3, 15.1–15.7 and 13.1–13.3 s. On an NVMe drive 4 s is level
    /// with time only, and 1.5 s up to 20 % slower with occasional 2x
    /// outliers (more syncs, and dearer: a sync right after the writes
    /// flushes the data itself). A stop on the 5,400 rpm disk 8 s in,
    /// before the first sample, took 7.9–10.3 s by time only (one shutdown
    /// hit the 10 s deadline), 0.7–1.8 s at 1.5 s, 5.2–6.7 s at 4 s with
    /// the 1 GiB probe; once a sync is measured, a stop's final sync is
    /// about the budget, up to about 4 s. A disk that becomes slower between two
    /// samples (another program writing to it) is not seen until the next
    /// one. FTP on several sessions applies it to the file's unsynced
    /// bytes, as a sync flushes every session's (`FtpFlush`). Zero turns the budget, and [`Self::checkpoint_probe_bytes`]
    /// with it, off: by time alone, as e3dcbae
    /// (`VOLTGET_EXP_FLUSH_BUDGET_MS=0`, feature `exp-knobs`).
    pub checkpoint_flush_budget: Duration,
    /// Before any sync was measured: a checkpoint is due once this many
    /// bytes are unsynced, 1 GiB by default, so the first measurement
    /// comes early and is large enough to mean something. Also the rule
    /// where a path cannot measure its syncs. Only while
    /// [`Self::checkpoint_flush_budget`] is on (`VOLTGET_EXP_PROBE_BYTES`).
    pub checkpoint_probe_bytes: u64,
    /// Record the ranges written in the written journal (see `resume`)
    /// every [`Self::journal_interval`] that has written at least
    /// [`JOURNAL_MIN_STEP`] more: what a crash of VoltGet alone may cost.
    /// Off only to measure the difference.
    pub written_journal: bool,
    /// How often the written journal may be saved. On its own timer, not the
    /// supervisor's tick, so what a crash costs does not grow with it.
    pub journal_interval: Duration,
    pub telemetry_interval: Duration,
    /// Smallest tail worth stealing from another worker.
    pub min_steal_bytes: u64,
    /// Half-life for throughput smoothing.
    pub throughput_half_life: Duration,
    /// Hold every link at exactly this many connections instead of letting
    /// Volt Boost choose. **Benchmarking and diagnostics only** — never set
    /// from user settings: it is how the cost of each level (1, 2, 4 … 64) is
    /// measured on its own, which the adaptive controller exists to avoid
    /// needing. Clamped by the connection limits. Segmentation, stealing and
    /// multi-link behave exactly as in Auto.
    pub pin_connections: Option<usize>,
    /// A lease that has committed nothing for this long may be taken over by
    /// a worker that has nothing else to do.
    ///
    /// Short on purpose. Taking a lease over is not destructive: the original
    /// worker's later commits are refused by generation, no written byte is
    /// ever reclaimed, and it only happens when every free byte is already
    /// leased. Waiting longer is what left a healthy link idle behind a dead
    /// connection. See the stall policy notes beside `guarded_wait`.
    pub lease_idle_timeout: Duration,
    /// A response body that delivers no bytes for this long is abandoned and
    /// its unwritten range returned to the pool.
    ///
    /// An *inactivity* limit, reset by every byte received, never a limit on
    /// how long a response may take. Longer than `lease_idle_timeout` because
    /// giving up a connection costs a new handshake, and because it is the
    /// only recovery when there is no other worker to take the range over.
    pub body_idle_timeout: Duration,
    /// Require a strong validator to resume across a restart.
    pub strict_resume: bool,
    /// How long an offline link waits before it is tried again. Doubles on
    /// each failed attempt, up to four minutes.
    pub link_rejoin_after: Duration,
    /// Volt Boost for this download.
    pub boost: BoostMode,
    /// Connection limits. Sanitised before use, so no field can exceed 64.
    pub limits: ConnectionLimits,
    pub controller: ControllerConfig,
    /// Permits shared with every other download that holds a clone of the
    /// same [`ConnectionPermits`]. This is what makes the global and
    /// per-origin limits span downloads rather than apply to each one.
    pub permits: ConnectionPermits,
    /// What the origin has said about how many connections it takes in all,
    /// shared with every other download holding the same coordinator: each
    /// link of this download joins its origin over its network and is held
    /// to a fair share of a limit any member learned
    /// ([`crate::scheduler::coordinator`]). `None`: each link learns alone.
    pub coordinator: Option<Arc<crate::scheduler::coordinator::OriginCoordinator>>,
    /// Bandwidth limits that apply to this download, most specific first.
    /// Empty when nothing is limited. See [`crate::limiter`].
    pub rate: RateLimits,
    /// Where each link's Volt Boost starts: the useful level an earlier
    /// download to this origin found on this kind of link. A hint only; see
    /// [`initial_connections_learned`]. Links without one start by file size.
    pub start_hints: BTreeMap<InterfaceId, usize>,
    /// Where an earlier download from this origin, over the same kind of
    /// link, was refused more (429, or 503 with `Retry-After`): each link
    /// starts no higher and holds there as after a refusal of its own
    /// ([`ConnectionController::seed_ceiling`]).
    pub start_ceilings: BTreeMap<InterfaceId, usize>,
    /// Links whose origin refused an earlier download over the same kind of
    /// link (429 or a cooldown) but left neither a ceiling nor a pace: the
    /// learned start is held as a knee rather than ramped from
    /// ([`ConnectionController::seed_learned`], [`held_learned`]).
    pub start_held: BTreeSet<InterfaceId>,
    /// Where an earlier download from this origin, over the same kind of
    /// link, asked that many connections and the origin, serving, answered
    /// the step with a wait (77, `LearnedLevel::unsafe_at`): each link holds
    /// below it ([`ConnectionController::seed_unsafe`]). A held learned start
    /// sits under it ([`held_learned`]).
    pub start_unsafe: BTreeMap<InterfaceId, usize>,
    /// The request pace an earlier download from this origin, over the same
    /// kind of link, was held to: each link's requests are spaced so from
    /// its first, and its climb goes one connection at a time
    /// ([`crate::net::pacing::seed`], [`ConnectionController::seed_paced`]).
    pub start_pace: BTreeMap<InterfaceId, crate::net::pacing::PaceHint>,
    /// Continuous streams, the transfer path (on by default): each worker
    /// keeps its connection productive. A request is one reservation, sized
    /// so its turnaround is a small share of the connection's time
    /// ([`stream_request_size`]); the next goes straight on from where it
    /// ended, takes over a neighbour that delivered nothing, or starts in the
    /// middle of the largest free gap ([`ChunkLedger::acquire_stream`]); a
    /// parked or idle worker is woken by an event instead of a poll. A request
    /// that falls far behind the download, by its own measured rate, gives its
    /// future back for any worker ([`ChunkLedger::release_stragglers`]).
    /// Volt Boost is unchanged either way. Off: the earlier production loop,
    /// exactly, kept as the way back and for diagnostics only: no production
    /// or app path turns it off (ENG-006), so its link-average pricing never
    /// prices a user's download.
    pub continuous_streams: bool,
}

/// Connection permits that bound concurrency beyond one download.
///
/// A worker holds one global and one per-origin permit for the duration of
/// each request, and none while parked or idle. Permits are acquired origin
/// first, then global, always in that order, so two workers can never hold
/// one each while waiting for the other.
#[derive(Debug, Clone)]
pub struct ConnectionPermits {
    global: Arc<Semaphore>,
    origin: Arc<Semaphore>,
}

impl ConnectionPermits {
    /// Permits private to whoever holds this value and its clones.
    pub fn new(limits: ConnectionLimits) -> Self {
        let l = limits.sanitised();
        Self {
            global: Arc::new(Semaphore::new(l.global)),
            origin: Arc::new(Semaphore::new(l.per_origin)),
        }
    }

    /// Build from semaphores owned by the application: one global, and one
    /// per origin that the caller keys by scheme, host and port.
    pub fn shared(global: Arc<Semaphore>, origin: Arc<Semaphore>) -> Self {
        Self { global, origin }
    }

    async fn acquire(&self) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let o = self.origin.clone().acquire_owned().await.ok()?;
        let g = self.global.clone().acquire_owned().await.ok()?;
        Some((o, g))
    }

    /// Both permits now, or none: for a request that starts only if the
    /// caps have room for it at once (the probe's, when it asks for data).
    fn try_acquire(&self) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let o = self.origin.clone().try_acquire_owned().ok()?;
        let g = self.global.clone().try_acquire_owned().ok()?;
        Some((o, g))
    }

    /// One connection's worth of both caps, for work outside a session that
    /// must still count against them (a stream's segments). Held until the
    /// returned guard is dropped. `None` only if the caps were closed.
    pub async fn acquire_connection(&self) -> Option<ConnectionPermit> {
        self.acquire().await.map(|(o, g)| ConnectionPermit { _origin: o, _global: g })
    }
}

/// A connection counted against the global and per-origin caps.
#[derive(Debug)]
pub struct ConnectionPermit {
    _origin: OwnedSemaphorePermit,
    _global: OwnedSemaphorePermit,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            chunk_policy: ChunkPolicy::default(),
            client: ClientConfigOpts::default(),
            disk_queue_depth: DEFAULT_QUEUE_DEPTH,
            checkpoint_interval: Duration::from_secs(10),
            checkpoint_bytes: u64::MAX,
            checkpoint_flush_budget: Duration::from_millis(4000),
            checkpoint_probe_bytes: 1024 * 1024 * 1024,
            written_journal: true,
            journal_interval: Duration::from_millis(100),
            telemetry_interval: Duration::from_millis(400),
            min_steal_bytes: 512 * 1024,
            throughput_half_life: Duration::from_secs(3),
            pin_connections: None,
            lease_idle_timeout: Duration::from_secs(6),
            body_idle_timeout: Duration::from_secs(20),
            strict_resume: true,
            link_rejoin_after: LinkState::REJOIN_AFTER,
            boost: BoostMode::Auto,
            limits: ConnectionLimits::default(),
            controller: ControllerConfig::default(),
            permits: ConnectionPermits::new(ConnectionLimits::default()),
            coordinator: None,
            rate: RateLimits::none(),
            start_hints: BTreeMap::new(),
            start_ceilings: BTreeMap::new(),
            start_held: BTreeSet::new(),
            start_unsafe: BTreeMap::new(),
            start_pace: BTreeMap::new(),
            continuous_streams: true,
        }
    }
}

/// Result of a finished download.
#[derive(Debug, Clone)]
pub struct DownloadSummary {
    pub destination: PathBuf,
    pub total_bytes: u64,
    pub elapsed: Duration,
    /// Committed bytes per adapter — the evidence that aggregation happened.
    /// An adapter's mirror lanes count toward it.
    pub per_interface_bytes: BTreeMap<InterfaceId, u64>,
    /// Committed bytes per source: 0 is the download's own address, `k` its
    /// `k`th mirror ([`DownloadRequest::mirrors`]). Each byte once, by the
    /// source that wrote it.
    pub per_source_bytes: BTreeMap<u16, u64>,
    pub sha256: Option<String>,
    /// The digest the server stated for the file, when it stated one and
    /// the finished file was checked against it (ENG-035): "SHA-256
    /// (Repr-Digest)". `None` when the server stated none.
    pub verified_by: Option<String>,
    pub range_support: RangeSupport,
    pub used_interfaces: Vec<String>,
    /// Present when only one link ended up carrying the download.
    pub single_link_reason: Option<String>,
    pub boost: BoostReport,
    pub checkpoints: CheckpointStats,
    /// How the finished file's checksums were computed, when it had any.
    pub verify: VerifyReport,
    /// How its blocks were checked before it took its name (ENG-062 + ENG-063).
    pub integrity: IntegrityReport,
    /// From the start of the run that finished (`elapsed`'s start: the part
    /// file opened, the ledger restored, links started) to its last byte
    /// committed (RC2 issue 11). 0 where the run does not measure it (one
    /// stream, FTP, a download adopted finished).
    pub transfer_ms: u64,
    /// From the last byte committed to the summary: the final sync, the
    /// writer's close, the checks and hashing before publishing, the publish
    /// itself, but not [`Self::held_ms`]. `transfer_ms + finishing_ms +
    /// held_ms` is `elapsed` at the summary. 0 where not measured, as
    /// `transfer_ms`.
    pub finishing_ms: u64,
    /// How long the verified file waited at its publish gate for the Add
    /// window's decision (RC2 issue 12, [`PublishGate`]): neither transfer nor
    /// finishing work. 0 without a gate, or where not measured, as
    /// `transfer_ms`.
    pub held_ms: u64,
    /// The disk writer's timing at the summary, the run's worst single
    /// write included. Default where the run had no segmented writer.
    pub disk: crate::disk::DiskTiming,
}

/// How a finished file's blocks were checked against what was written there
/// before it took its name (ENG-062), and how much of that the read beside
/// the transfer did (ENG-063; C1, one read for both).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrityReport {
    /// Bytes of blocks the read beside the transfer checked, not read again.
    pub checked_beside: u64,
    /// Bytes the check before publishing read.
    pub read_at_publish: u64,
    /// No other program could write the file from its first write to its
    /// name: what the read beside the transfer checked could be trusted.
    pub guarded: bool,
    /// Bytes the download had received twice at seams (a steal, a lease that
    /// moved on), compared with the finished file: no request, no traffic
    /// (IDM-REA feature 1, `session::seam`).
    pub seam_bytes: u64,
    /// Bytes fetched again at spread windows and compared, for a download
    /// nothing else tells one version of its file from another in (no strong
    /// validator, no Last-Modified, no digest; more than one response): at
    /// most a quarter of a megabyte (`source::verify_spread`). 0 for others.
    pub spread_bytes: u64,
    /// Bytes compared by boundary witnesses while the download ran: the start
    /// of a request asked again over bytes already written, for a download
    /// nothing else tells versions apart in (Hybrid Integrity Guard).
    pub witness_bytes: u64,
    /// Seam witnesses (B-28) that compared all of their bytes, and those
    /// bytes: each a [`WITNESS_BYTES`] window ending at a cut or a resume
    /// boundary, asked at most once per boundary while it matches.
    pub seam_witnesses: u64,
    pub seam_witness_bytes: u64,
    /// Seams compared at publish (no request went on from them, or their
    /// witness was cut twice), and the bytes asked for that.
    pub seam_checks: u64,
    pub seam_check_bytes: u64,
    /// What the file's consistency rests on.
    pub consistency: Consistency,
}

/// What a published file's consistency rests on (Hybrid Integrity Guard). A
/// detected mismatch is never published; every state here is a published one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Consistency {
    /// A digest the user gave or the server sent matched the whole file.
    DigestVerified,
    /// Every response was held to the probe's strong ETag or Last-Modified.
    ValidatorHeld,
    /// Nothing tells versions apart: every comparison made — bytes received
    /// twice (witnesses, seams) and windows fetched again — agreed. A sample,
    /// not a proof.
    Sampled,
    /// Nothing tells versions apart, but the file came in one response.
    OneResponse,
    /// Nothing tells versions apart, and the end check could not be made (why).
    Unverified(&'static str),
    /// Not judged on this path.
    #[default]
    NotJudged,
}

/// What the end check found ([`DownloadSession::check_one_version`]).
enum SpreadOutcome {
    NotNeeded,
    Same(u64),
    Unverifiable(&'static str),
}

/// The third time a download's source is found serving two versions, it
/// stops: not fetched again by itself (Hybrid Integrity Guard's ladder).
const MAX_INCONSISTENT_RESTARTS: u8 = 3;

/// `fut`, unless the user cancels first (looked at every 100 ms): `None` then.
async fn until_cancelled<T>(cancel: &AtomicBool, fut: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            v = &mut fut => return Some(v),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
            }
        }
    }
}

/// How a finished file's checksums were computed (ENG-063).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Bytes hashed while the file downloaded, and used.
    pub hashed_during_transfer: u64,
    /// Bytes read for the checks after the last byte was written: what was
    /// not hashed yet, or the whole file once per digest when the ones made
    /// during the transfer could not be used or there were none.
    pub read_at_completion: u64,
    /// Why the digests made during the transfer were not used, when one was
    /// made: the whole file was hashed again.
    pub fallback: Option<&'static str>,
    /// How long the checks took once the last byte was written: the hasher
    /// finishing, and whatever was read again. Zero without checks.
    pub completion: Duration,
}

/// What recording progress cost during one attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckpointStats {
    /// Durable checkpoints: an `fsync` of the data file, then the manifest.
    pub durable: u64,
    /// Written-journal saves: a small file, no `fsync`.
    pub journal: u64,
    /// Time spent on both, microseconds. Workers never wait on a journal
    /// save. A durable checkpoint's `fsync` runs on the disk writer's one
    /// thread, so writes queue behind it; flushing from a second handle
    /// instead made writes slower, as Windows holds them during the flush
    /// (Advanced C, `docs/PERFORMANCE.md`).
    pub busy_micros: u64,
    /// Durable checkpoints that fell due while the previous one was still
    /// running, and were left to the next time one is due (RC2 issue 11
    /// F2b): never two in flight.
    pub skipped: u64,
}

/// A durable checkpoint running beside the supervisor loop (RC2 issue 11
/// F2b): what it returns (with what its sync cost, when it synced), with the
/// manifest it saved and how long it took.
type CheckpointRun<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = (Result<Option<SyncSample>>, ResumeManifest, Duration)> + Send + 'a>>;

/// One durable sync, as [`sync_durable`] measured it: how long the sync
/// itself took (`DiskWriter::sync`, not the manifest after it) and how many
/// bytes it newly covered: the written bytes it covers less what was
/// durable before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyncSample {
    took: Duration,
    covered: u64,
}

/// A sync covering less than this says more about its fixed cost than about
/// the disk's rate: it is no sample of [`FlushCost`], and the flush budget
/// never asks for a checkpoint of less (`FlushRule::due`), so each one it
/// asks for is measured.
const FLUSH_SAMPLE_MIN: u64 = 8 * 1024 * 1024;

/// What a durable sync costs on one download's destination, in seconds per
/// byte newly covered, from the periodic checkpoints' syncs so far (RC2
/// issue 11 stop latency, [`SessionConfig::checkpoint_flush_budget`]).
/// Conservative: a dearer sample is believed at once, a cheaper one only
/// halfway. A sync's cost per byte says how much of what it covered Windows
/// had already written back, not only the disk's rate: a cheap one (the
/// probe's first GiB written slowly while the connections ramp, a throttled
/// stretch) would let the next checkpoint wait for far more than the disk
/// can flush within the budget once the transfer outruns it. So the bytes
/// the last sync covered are kept too, and the window grows by at most
/// twice that from one checkpoint to the next ([`FlushRule::due`]): a cheap
/// sample's error is one doubling, never the whole interval.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct FlushCost {
    /// Seconds per byte, once a sync of at least [`FLUSH_SAMPLE_MIN`] was
    /// measured.
    per_byte: Option<f64>,
    /// The bytes the last sync newly covered, whether a sample or not.
    last_covered: u64,
}

impl FlushCost {
    /// Take one sync's sample; one under [`FLUSH_SAMPLE_MIN`] is no
    /// measurement of the cost, though what it covered is kept.
    fn note(&mut self, sample: SyncSample) {
        self.last_covered = sample.covered;
        if sample.covered < FLUSH_SAMPLE_MIN {
            return;
        }
        let s = sample.took.as_secs_f64() / sample.covered as f64;
        self.per_byte = Some(match self.per_byte {
            None => s,
            Some(e) => s.max((e + s) / 2.0),
        });
    }

    /// Seconds per byte, once a sync was measured.
    fn per_byte(&self) -> Option<f64> {
        self.per_byte
    }
}

/// When the supervisor's next tick falls, after the one due at `due` woke it
/// at `now`: one interval on, keeping the cadence, unless the wake was so
/// late that this is already past. Then one interval from now: a late wake
/// (a busy machine, a long step in the loop) is never followed by catch-up
/// ticks fired back to back, each judging a window of next to nothing
/// (RC2 issue 11 F2b).
fn next_tick_after(due: tokio::time::Instant, now: tokio::time::Instant, interval: Duration) -> tokio::time::Instant {
    let next = due + interval;
    if next <= now {
        now + interval
    } else {
        next
    }
}

/// The least a journal save must add: a slow download is not recorded ten
/// times a second for a few kilobytes. A crash of VoltGet alone costs at
/// most this, or one journal interval of transfer, whichever is more, plus
/// what was in flight.
pub const JOURNAL_MIN_STEP: u64 = 1024 * 1024;

/// What Volt Boost did during one download, for the harness and diagnostics.
#[derive(Debug, Clone, Default)]
pub struct BoostReport {
    pub mode: BoostMode,
    /// Most connections open at once, across all links.
    pub peak_connections: usize,
    /// Every change of any link's connection level.
    pub connection_changes: u64,
    /// Bytes received but never committed: stolen tails, cut-off bodies.
    pub redundant_bytes: u64,
    /// The whole attempt's traffic, useful and not (see [`WireStats`]).
    pub wire: WireStats,
    pub errors: u64,
    /// Requests given back unanswered while their link kept delivering:
    /// pressure under the causal rule, counted apart from `errors`.
    pub unanswered: u64,
    pub throttle_events: u64,
    /// Time from 90 % committed to done. Where a slow straggler shows up.
    pub tail: Option<Duration>,
    /// Connections opened (probe included) and requests sent. Many more
    /// connections than a level needs, or close to one request each, is churn.
    pub connections_opened: u64,
    pub requests: u64,
    /// What each link's controller found useful, for next time.
    pub learned: BTreeMap<InterfaceId, LearnedLevel>,
    /// Every Volt Boost decision on every link, in order (the first
    /// [`DECISION_LOG_CAP`]).
    pub decisions: Vec<DecisionEntry>,
    /// Each link's flight recorder: the last inputs its controller saw and
    /// what it decided, replayable ([`FlightTrace`]). Counts and rates only.
    pub flight: BTreeMap<InterfaceId, FlightTrace>,
    /// Times a worker allowed to work found nothing free and nothing worth
    /// splitting: the rest was in flight elsewhere. Normal in the tail; many
    /// of them mid-download would mean the scheduler starves the level.
    pub idle_polls: u64,
    /// Times a worker waited for a global or per-origin connection permit.
    pub permit_waits: u64,
    /// Times a worker waited for the origin's request pace before starting
    /// a request, and the time spent waiting in all (`net::pacing`).
    pub pace_waits: u64,
    pub pace_wait_total: Duration,
    /// Refusals by what they said: pressure on the request budget, and a
    /// connection limit ([`RefusalKind`]).
    pub rate_refusals: u64,
    pub conn_refusals: u64,
    pub cooldown_refusals: u64,
    /// The pace each adapter's origin was held to at the end, if paced.
    pub pace: BTreeMap<InterfaceId, crate::net::pacing::PaceHint>,
    /// From one request ending to the same worker's next one starting, when
    /// it went straight on: how long a connection sat without work.
    pub assignment_mean: Duration,
    pub assignment_worst: Duration,
    /// How the transfer loop kept its connections busy, request by request.
    pub transfer: TransferReport,
}

/// What the transfer loop did with its connections: diagnostics only, read
/// by nothing that decides anything. Recorded in both loops, so the two can
/// be compared.
#[derive(Debug, Clone, Default)]
pub struct TransferReport {
    /// Whether this attempt ran continuous streams.
    pub continuous_streams: bool,
    /// Range requests sent by workers (the probe is not one).
    pub range_requests: u64,
    /// Of those, sent on a connection that had carried a request before:
    /// reuse proved by the connection, not inferred from the worker.
    pub reused_requests: u64,
    /// Responses read to exactly the end they were asked for.
    pub exact_ends: u64,
    /// Distinct connections that carried a range request.
    pub sockets_used: u64,
    /// Most range requests any one connection carried.
    pub max_requests_per_socket: u64,
    /// Useful bytes per connection that carried a range request.
    pub useful_bytes_per_socket: f64,
    /// Bytes asked for per range request.
    pub request_bytes_mean: f64,
    /// Request sent to its first body byte.
    pub first_byte: Spread,
    /// A worker's request ending to its next request going out, when it went
    /// straight on (not parked or starved in between).
    pub end_to_request: Spread,
    /// A worker's request ending to the next useful byte it committed, when
    /// it went straight on: the connection's turnaround, all of it.
    pub end_to_useful_byte: Spread,
    /// The sum of `end_to_useful_byte`: connection-seconds with no useful
    /// byte between requests.
    pub idle_connection_seconds: f64,
    /// Where stream requests were placed, and how many came from reclaim.
    pub placements: PlacementCounts,
    /// Parked or idle workers woken by an event, and by their fallback timer.
    pub event_wakes: u64,
    pub fallback_wakes: u64,
    /// The first stream requests' sizes and what chose them, for reviewing
    /// the horizon (capped).
    pub sizing: Vec<SizingSample>,
    /// What each link held on lease and had not yet delivered, at each
    /// Volt Boost tick (capped).
    pub reserved: Vec<ReservedSample>,
    /// Warm connections closed for sitting unused, and live ones not reused
    /// for their age: each of the latter costs a new handshake.
    pub retired_idle: u64,
    pub retired_aged: u64,
    /// Every connection that carried a range request, with the protocol it
    /// spoke (ENG-047): from the connection itself, never from a setting.
    pub connections: Vec<ConnectionReport>,
    /// How each range request was left (c12).
    pub ends: RequestEnds,
}

/// How range requests were left: read to the end they asked for, ended
/// short by the origin, or left by their worker, and why (perf/v2-speed-
/// recovery, c12). Every request left before its end is a cut: what the
/// origin had already sent past that point is thrown away.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestEnds {
    /// Read to exactly the end asked for.
    pub exact: u64,
    /// The origin ended the body before that end (a capped range).
    pub short: u64,
    /// Its end was taken by another request (a split), or it reached the
    /// end of its lease while the response went on (the probe's own, which
    /// asked to the end of the file).
    pub tail_taken: u64,
    /// Volt Boost lowered the level below its worker.
    pub above_level: u64,
    /// Its lease was taken over, given back as a straggler's, or lost under
    /// the speed limit.
    pub lease_lost: u64,
    /// The download was stopping (finished, paused, failed).
    pub stopping: u64,
    /// A commit was refused: ownership had moved on.
    pub commit_refused: u64,
    /// The request failed: an error status, a broken or stalled body.
    pub failed: u64,
}

/// One connection that carried range requests (ENG-047).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionReport {
    /// VoltGet's id for it (as in its binding proof).
    pub connection_id: u64,
    pub adapter: InterfaceId,
    pub protocol: crate::net::HttpVersion,
    /// quinn's stable id for the QUIC connection, for HTTP/3.
    pub quic_id: Option<u64>,
    pub range_requests: u64,
    /// The highest request number seen on it (1 = its first): above
    /// `range_requests` when it had carried another request first, the probe.
    pub last_request_on_connection: u64,
    pub useful_bytes: u64,
}

/// Bytes each link held on lease, undelivered, at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct ReservedSample {
    pub at: Instant,
    pub by_link: Vec<(InterfaceId, u64)>,
}

/// How many reservation samples a report keeps.
pub const RESERVED_SAMPLE_CAP: usize = 8192;

/// Count, mean and quantiles of a duration, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Spread {
    pub n: u64,
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

/// Where requests were placed ([`Placement`]), and those that had to reclaim.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlacementCounts {
    pub continued: u64,
    pub took_over: u64,
    pub midpoint: u64,
    pub gap_start: u64,
    /// The production loop's earliest-free acquire.
    pub earliest_free: u64,
    /// Nothing free: taken from a stale, surrendered or silent lease, or split.
    pub reclaimed: u64,
    /// Bytes those takeovers and reclaims moved to a new owner.
    pub took_over_bytes: u64,
    pub reclaimed_bytes: u64,
    /// Stragglers' future given back (`ChunkLedger::release_stragglers`):
    /// how many times, and the bytes freed.
    pub released: u64,
    pub released_bytes: u64,
    /// Of `released`, requests that had delivered nothing, given back whole.
    pub released_untouched: u64,
    /// While a preview waited for the start of the file
    /// ([`SessionHandle::want_prefix`]): requests placed in it, and work
    /// given back to make room for it, how many times and the bytes.
    pub prefix: u64,
    pub prefix_released: u64,
    pub prefix_released_bytes: u64,
}

/// One stream request's size, its link, and what chose it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizingSample {
    pub at: Duration,
    pub iface: InterfaceId,
    pub bytes: u64,
    pub sizing: RequestSizing,
}

/// How many sizing samples a report keeps.
pub const SIZING_SAMPLE_CAP: usize = 256;
/// How many samples of each duration a report keeps for its quantiles.
const SPREAD_SAMPLE_CAP: usize = 16_384;

/// Collected by workers as requests end; turned into a [`TransferReport`].
#[derive(Default)]
struct TransferCounters {
    range_requests: AtomicU64,
    reused_requests: AtomicU64,
    exact_ends: AtomicU64,
    requested_bytes: AtomicU64,
    /// Per connection id: requests carried, useful bytes committed.
    per_connection: Mutex<BTreeMap<u64, (u64, u64)>>,
    /// Per connection id: what carried it, and its highest request number.
    via: Mutex<BTreeMap<u64, (ConnVia, u64)>>,
    first_byte_us: Mutex<Vec<u64>>,
    end_to_request_us: Mutex<Vec<u64>>,
    end_to_byte_us: Mutex<Vec<u64>>,
    idle_us: AtomicU64,
    continued: AtomicU64,
    took_over: AtomicU64,
    midpoint: AtomicU64,
    gap_start: AtomicU64,
    earliest_free: AtomicU64,
    reclaimed: AtomicU64,
    took_over_bytes: AtomicU64,
    reclaimed_bytes: AtomicU64,
    released: AtomicU64,
    released_bytes: AtomicU64,
    released_untouched: AtomicU64,
    prefix: AtomicU64,
    prefix_released: AtomicU64,
    prefix_released_bytes: AtomicU64,
    event_wakes: AtomicU64,
    fallback_wakes: AtomicU64,
    sizing: Mutex<Vec<SizingSample>>,
    reserved: Mutex<Vec<ReservedSample>>,
    /// [`RequestEnds`], but `exact` (`exact_ends`).
    ended_short: AtomicU64,
    left_tail_taken: AtomicU64,
    left_above_level: AtomicU64,
    left_lease_lost: AtomicU64,
    left_stopping: AtomicU64,
    left_commit_refused: AtomicU64,
    failed: AtomicU64,
}

impl TransferCounters {
    /// How a range request that was not read to its end was left: the
    /// `left` of `fetch_range`, or `ended` by the origin short of it.
    fn left(&self, ended: bool, left: &str) {
        let c = match left {
            _ if ended => &self.ended_short,
            "tail taken" | "tail taken mid-write" => &self.left_tail_taken,
            "above the level" => &self.left_above_level,
            "stopping" => &self.left_stopping,
            "commit refused" => &self.left_commit_refused,
            _ => &self.left_lease_lost,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    fn sample_reserved(&self, at: Instant, by_link: BTreeMap<InterfaceId, u64>) {
        let mut l = self.reserved.lock().unwrap();
        if l.len() < RESERVED_SAMPLE_CAP {
            l.push(ReservedSample { at, by_link: by_link.into_iter().collect() });
        }
    }

    fn sample(list: &Mutex<Vec<u64>>, us: u64) {
        let mut l = list.lock().unwrap();
        if l.len() < SPREAD_SAMPLE_CAP {
            l.push(us);
        }
    }

    fn placed(&self, p: Placement) {
        let c = match p {
            Placement::Continued => &self.continued,
            Placement::TookOver => &self.took_over,
            Placement::Midpoint => &self.midpoint,
            Placement::GapStart => &self.gap_start,
            Placement::Prefix => &self.prefix,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// One worker request ended: what it asked for, which connection carried
    /// it, and how its bytes arrived.
    fn request_ended(&self, asked: u64, trace: &FetchTrace, useful: u64) {
        let Some(sent) = trace.sent_at else { return };
        self.range_requests.fetch_add(1, Ordering::Relaxed);
        self.requested_bytes.fetch_add(asked, Ordering::Relaxed);
        if let Some((conn, nth)) = trace.connection {
            if nth > 1 {
                self.reused_requests.fetch_add(1, Ordering::Relaxed);
            }
            let mut per = self.per_connection.lock().unwrap();
            let e = per.entry(conn).or_default();
            e.0 += 1;
            e.1 += useful;
            if let Some(via) = trace.via {
                let mut v = self.via.lock().unwrap();
                let e = v.entry(conn).or_insert((via, 0));
                e.1 = e.1.max(nth);
            }
        }
        if trace.ended_exact {
            self.exact_ends.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(first) = trace.first_byte_at {
            Self::sample(&self.first_byte_us, first.saturating_duration_since(sent).as_micros() as u64);
        }
    }

    /// A worker that went straight on from a request ending at `ended`.
    fn turnaround(&self, ended: Instant, trace: &FetchTrace) {
        if let Some(sent) = trace.sent_at {
            Self::sample(&self.end_to_request_us, sent.saturating_duration_since(ended).as_micros() as u64);
        }
        if let Some(first) = trace.first_commit_at {
            let us = first.saturating_duration_since(ended).as_micros() as u64;
            Self::sample(&self.end_to_byte_us, us);
            self.idle_us.fetch_add(us, Ordering::Relaxed);
        }
    }

    fn spread(list: &Mutex<Vec<u64>>) -> Spread {
        let mut v = list.lock().unwrap().clone();
        if v.is_empty() {
            return Spread::default();
        }
        v.sort_unstable();
        let ms = |us: u64| us as f64 / 1000.0;
        let at = |q: f64| ms(v[((v.len() - 1) as f64 * q).round() as usize]);
        Spread {
            n: v.len() as u64,
            mean_ms: ms(v.iter().sum::<u64>()) / v.len() as f64,
            p50_ms: at(0.5),
            p95_ms: at(0.95),
            max_ms: ms(*v.last().unwrap()),
        }
    }

    fn report(&self, continuous_streams: bool) -> TransferReport {
        let per = self.per_connection.lock().unwrap();
        let requests = self.range_requests.load(Ordering::Relaxed);
        let useful: u64 = per.values().map(|(_, u)| *u).sum();
        TransferReport {
            continuous_streams,
            range_requests: requests,
            reused_requests: self.reused_requests.load(Ordering::Relaxed),
            exact_ends: self.exact_ends.load(Ordering::Relaxed),
            sockets_used: per.len() as u64,
            max_requests_per_socket: per.values().map(|(r, _)| *r).max().unwrap_or(0),
            useful_bytes_per_socket: if per.is_empty() { 0.0 } else { useful as f64 / per.len() as f64 },
            request_bytes_mean: if requests == 0 {
                0.0
            } else {
                self.requested_bytes.load(Ordering::Relaxed) as f64 / requests as f64
            },
            first_byte: Self::spread(&self.first_byte_us),
            end_to_request: Self::spread(&self.end_to_request_us),
            end_to_useful_byte: Self::spread(&self.end_to_byte_us),
            idle_connection_seconds: self.idle_us.load(Ordering::Relaxed) as f64 / 1e6,
            placements: PlacementCounts {
                continued: self.continued.load(Ordering::Relaxed),
                took_over: self.took_over.load(Ordering::Relaxed),
                midpoint: self.midpoint.load(Ordering::Relaxed),
                gap_start: self.gap_start.load(Ordering::Relaxed),
                earliest_free: self.earliest_free.load(Ordering::Relaxed),
                reclaimed: self.reclaimed.load(Ordering::Relaxed),
                took_over_bytes: self.took_over_bytes.load(Ordering::Relaxed),
                reclaimed_bytes: self.reclaimed_bytes.load(Ordering::Relaxed),
                released: self.released.load(Ordering::Relaxed),
                released_bytes: self.released_bytes.load(Ordering::Relaxed),
                released_untouched: self.released_untouched.load(Ordering::Relaxed),
                prefix: self.prefix.load(Ordering::Relaxed),
                prefix_released: self.prefix_released.load(Ordering::Relaxed),
                prefix_released_bytes: self.prefix_released_bytes.load(Ordering::Relaxed),
            },
            event_wakes: self.event_wakes.load(Ordering::Relaxed),
            fallback_wakes: self.fallback_wakes.load(Ordering::Relaxed),
            sizing: self.sizing.lock().unwrap().clone(),
            reserved: self.reserved.lock().unwrap().clone(),
            // The clients' counts, filled in by the session.
            retired_idle: 0,
            retired_aged: 0,
            connections: {
                let via = self.via.lock().unwrap();
                per.iter()
                    .filter_map(|(id, (requests, useful))| {
                        let (v, last) = via.get(id)?;
                        Some(ConnectionReport {
                            connection_id: *id,
                            adapter: v.adapter,
                            protocol: v.protocol,
                            quic_id: v.quic_id,
                            range_requests: *requests,
                            last_request_on_connection: *last,
                            useful_bytes: *useful,
                        })
                    })
                    .collect()
            },
            ends: RequestEnds {
                exact: self.exact_ends.load(Ordering::Relaxed),
                short: self.ended_short.load(Ordering::Relaxed),
                tail_taken: self.left_tail_taken.load(Ordering::Relaxed),
                above_level: self.left_above_level.load(Ordering::Relaxed),
                lease_lost: self.left_lease_lost.load(Ordering::Relaxed),
                stopping: self.left_stopping.load(Ordering::Relaxed),
                commit_refused: self.left_commit_refused.load(Ordering::Relaxed),
                failed: self.failed.load(Ordering::Relaxed),
            },
        }
    }
}

/// How one worker request went, for [`TransferCounters`].
/// What carried a request: its protocol, its QUIC connection for HTTP/3, its
/// adapter (ENG-047).
#[derive(Debug, Clone, Copy)]
struct ConnVia {
    protocol: crate::net::HttpVersion,
    quic_id: Option<u64>,
    adapter: InterfaceId,
}

#[derive(Debug, Default, Clone, Copy)]
struct FetchTrace {
    sent_at: Option<Instant>,
    first_byte_at: Option<Instant>,
    first_commit_at: Option<Instant>,
    /// The connection's diagnostic id, and which request on it this was
    /// (1 = its first).
    connection: Option<(u64, u64)>,
    /// What carried it: protocol, QUIC connection, adapter (ENG-047).
    via: Option<ConnVia>,
    /// The origin ended the body exactly at the end asked for.
    ended_exact: bool,
    /// The connection this worker's previous request ran on, asked for
    /// again ([`crate::net::client::PreferConnection`], 78).
    prefer: Option<u64>,
    /// Refused: it left the link's open connections at the refusal, and its
    /// worker's [`ActiveConnection`] counts it out no second time (81).
    left_open: bool,
    /// The response compared all of a seam's or boundary's witness and it
    /// matched (B-28): verification made, whatever came after it.
    witnessed: bool,
}

/// How many decisions a download's report keeps.
pub const DECISION_LOG_CAP: usize = 512;

/// One Volt Boost decision, as the download's report records it. Counts and
/// rates only: no URL, header or credential ever enters it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecisionEntry {
    /// Since the transfer started.
    pub at: Duration,
    pub interface: InterfaceId,
    pub state: ControlState,
    pub from: usize,
    pub to: usize,
    pub why: Why,
    /// The mean useful throughput the decision was based on, bytes/sec.
    pub mean_bps: Option<f64>,
    /// The best throughput a held level has shown, bytes/sec.
    pub best_bps: Option<f64>,
    pub high_water: usize,
    /// Transfers in flight on the link when it was made.
    pub active_connections: usize,
    /// The link's errors so far.
    pub errors: u64,
    /// The link's requests given back unanswered while it delivered, so far.
    pub unanswered: u64,
}

/// Say, where a check vouched for bytes an earlier build's download kept,
/// what that check proves for them (ENG-062): their claims were made from
/// the disk when they were first resumed, so they have not changed since,
/// which is not proof that they are the bytes the server sent.
fn note_adopted(when: &str, adopted: u64) {
    if adopted > 0 {
        tracing::info!(
            bytes = adopted,
            "{when}: some bytes came from an earlier build's download and were claimed as they were on disk; unchanged since then, not proven to be what the server sent"
        );
    }
}

impl DownloadSummary {
    /// Adapters that committed at least one byte.
    pub fn contributing_interfaces(&self) -> usize {
        self.per_interface_bytes.values().filter(|b| **b > 0).count()
    }

    pub fn average_bps(&self) -> f64 {
        let s = self.elapsed.as_secs_f64();
        if s <= 0.0 {
            return 0.0;
        }
        self.total_bytes as f64 / s
    }
}

/// Each end-check window and the adapters (`if_index`) that wrote part of it
/// (`Shared::window_writers`).
type WindowWriters = Vec<(ByteRange, BTreeSet<u32>)>;

/// Shared mutable state for one download.
struct Shared {
    ledger: Mutex<ChunkLedger>,
    links: Mutex<BTreeMap<InterfaceId, LinkState>>,
    writer: DiskWriter,
    identity: ResourceIdentity,
    /// The `Last-Modified` this run's probe saw from the download's own
    /// origin, when it sent one.
    last_modified: Option<String>,
    ctx: RequestContext,
    cfg: SessionConfig,
    /// How a network gets a link of its own: the universal resolver, with
    /// the caller's resolver last. `None` for FTP.
    resolver: Option<Arc<UniversalResolver>>,
    /// The URL every network downloads from unless it has its own.
    base_url: Arc<str>,
    /// Networks with a link of their own, each proven to serve this file
    /// ([`crate::source::verify_source`]). Never logged, never shown.
    link_urls: Mutex<BTreeMap<InterfaceId, Arc<str>>>,
    /// For each network whose link says when it expires: when it was obtained
    /// and how long it said it had then (ENG-044), what plans its
    /// replacement ahead of expiry ([`refresh_ahead_due`]). Memory only.
    link_lives: Mutex<BTreeMap<InterfaceId, LinkLife>>,
    /// The download's mirrors, one per mirror lane ([`mirrors`]).
    mirrors: mirrors::Lanes,
    /// Each proven mirror lane's own validator: its responses are held to
    /// it, never to the download's or another mirror's. Memory only.
    link_validators: Mutex<BTreeMap<InterfaceId, Validator>>,
    /// Bytes outstanding at the last tick, for a decision that finds the
    /// ledger busy (`stands_down_for_tail`).
    outstanding_hint: AtomicU64,
    /// Every range a mirror lane wrote to the part file, this attempt and
    /// earlier ones (the manifest keeps it): what a failed digest check
    /// lets go of.
    mirror_written: Mutex<crate::scheduler::RangeSet>,
    /// The session's seam samples (`DownloadSession::seam`).
    seam: Arc<Mutex<seam::SeamBook>>,
    /// Boundary witnesses (Hybrid Integrity Guard): on for a download nothing
    /// else tells versions apart in, off once the origin cannot serve one.
    witnesses_on: AtomicBool,
    /// Witness bytes this attempt may still ask for, and those compared.
    witness_budget: AtomicU64,
    witness_bytes: AtomicU64,
    /// Cut seams (round 107, B-28): where a response of the download's own
    /// address stopped before its end without this engine walking away from
    /// it (the origin ended it short, the connection broke or went quiet),
    /// and where each run resumed from, each with where the bytes before it
    /// began. A byte lost on the way (a tunnel or middlebox torn down mid
    /// response) puts every byte after it one place early up to the cut, and
    /// nothing else notices: a strong validator says which file the origin
    /// serves, not that these bytes are its bytes. The request that goes on
    /// from a seam carries a witness of the bytes before it, whatever the
    /// identity; a seam no such request reached is compared before
    /// publishing. Verified seams leave the map.
    cut_seams: Mutex<BTreeMap<u64, u64>>,
    /// Every range asked from past the file's start carries the bytes before
    /// it (B-42): a download held to a strong ETag or a Last-Modified, with no
    /// digest to check the file against. A 206 can name the range asked and
    /// carry another offset's bytes of the same version, and nothing else
    /// tells. No request more: each starts [`opening_bytes`] early.
    starts_checked: bool,
    /// Where each response of the download's own address stopped writing, and
    /// where it began (B-42): what a byte lost before a range's start damaged.
    wrote: Mutex<BTreeMap<u64, u64>>,
    /// The bytes before a range as its own response sent them, where the ones
    /// before it were not written yet (ranges asked side by side): compared
    /// with the file as soon as they are, before publishing at the latest.
    openings: Mutex<BTreeMap<u64, Opening>>,
    /// What seam witnesses found not the origin's: fetched again before the
    /// file takes its name.
    seam_damage: Mutex<Vec<ByteRange>>,
    /// The origin would not serve a seam's witness (another slice, or too
    /// little): seams are left to the check before publishing.
    seam_witnesses_refused: AtomicBool,
    /// Witnesses sent for each seam that did not compare all their bytes (the
    /// response was cut inside them): after [`SEAM_WITNESS_TRIES`] the seam is
    /// left to the check before publishing, never witnessed again.
    seam_tries: Mutex<BTreeMap<u64, u32>>,
    /// Boundaries whose 16 KiB before them matched the origin's in this run:
    /// never witnessed again in it (the bytes there do not change within a
    /// run; a damage round starts a new one).
    verified: Mutex<BTreeSet<u64>>,
    seam_witnesses: AtomicU64,
    seam_witness_bytes: AtomicU64,
    /// The end check's windows and which adapters (`if_index`) wrote each,
    /// for a download nothing else tells versions apart in (`None` for every
    /// other): each window is asked again over another adapter.
    window_writers: Option<Mutex<WindowWriters>>,
    /// What every write put where, block by block (ENG-062): saved with each
    /// checkpoint, checked on the next resume and before the file takes its
    /// name.
    book: Mutex<crate::integrity::BlockBook>,
    /// Its block size, for the claims a worker makes before it writes.
    block: u64,
    /// Each link's membership of its origin's coordination, when there is
    /// one (`SessionConfig::coordinator`). Dropped with the session.
    memberships: Mutex<BTreeMap<InterfaceId, crate::scheduler::coordinator::Membership>>,
    /// The download's own origin answered a range with `If-Range` with the
    /// whole body under the very validator the probe saw: it ignores
    /// `If-Range`, the file did not change. From then on its ranges are asked
    /// for without one, each 206 still held to that validator.
    if_range_ignored: AtomicBool,
    /// Internal "workers should wind down" signal. Set on completion as well as
    /// on cancellation, so it must never be read as "the user cancelled".
    stop: AtomicBool,
    /// Set only by [`SessionHandle::cancel`].
    user_cancel: Arc<AtomicBool>,
    /// Set while a window shows this download's requests
    /// ([`SessionHandle::set_request_rows`]).
    request_rows: Arc<AtomicBool>,
    /// Woken by [`SessionHandle::cancel`].
    cancel_wake: Arc<CancelWake>,
    /// Set when a fatal error occurs; workers stop and `run` reports it.
    fatal: Mutex<Option<Error>>,
    /// Two versions seen while the download ran (a boundary witness), kept
    /// apart from `fatal`, which keeps only the first error: another fatal
    /// error set before or beside it must not hide it, or the checkpoint that
    /// holds both versions would be resumed (review of the Hybrid).
    inconsistent: Mutex<Option<String>>,
    /// A response of the download's own address carried none of the probe's
    /// validators and no If-Range held it (`fetch_range`): the download is
    /// sampled as unprotected from then on, whatever the probe said.
    unheld: AtomicBool,
    /// A user's or the server's digest is checked on the finished file.
    digest_checked: bool,
    /// Worker tasks still alive. Shared with [`SessionHandle`].
    live_workers: Arc<AtomicU64>,
    /// The disk writer's busy time as the previous tick read it, and when
    /// (RC2 issue 11 F3, [`disk_bound`]).
    disk_busy_seen: Mutex<Option<(Instant, u64)>>,
    peak_connections: AtomicU64,
    connection_changes: AtomicU64,
    /// The latest level change on any link: from, to, why, when.
    last_change: Mutex<Option<(usize, usize, crate::scheduler::boost::ChangeReason, Instant)>>,
    ninety_percent_at: Mutex<Option<Instant>>,
    /// The client each link uses now. Replaced when an adapter's address
    /// changes, never removed, so an excluded link is still named.
    clients: Mutex<BTreeMap<InterfaceId, Arc<InterfaceClient>>>,
    /// Every client this download ever used, for its connection counts.
    all_clients: Mutex<Vec<Arc<InterfaceClient>>>,
    /// Wakes the supervisor before its next tick: the last byte committed, a
    /// fatal error, a worker gone. Without it a download that finished in
    /// five milliseconds waited out the rest of a 400 ms tick.
    wake: tokio::sync::Notify,
    /// Live leases split, for [`WireStats::lease_splits`].
    lease_splits: AtomicU64,
    /// Other reclaims, for [`WireStats::tail_steals`].
    tail_steals: AtomicU64,
    /// For [`WireStats::cuts`].
    cuts: AtomicU64,
    /// When the transfer started, for decision times.
    started: Instant,
    decisions: Mutex<Vec<DecisionEntry>>,
    idle_polls: AtomicU64,
    permit_waits: AtomicU64,
    /// Waits for the origin's request pace: how many, and microseconds in all.
    pace_waits: AtomicU64,
    pace_wait_micros: AtomicU64,
    /// Sum, count and worst of assignment gaps, in microseconds.
    assign_micros: AtomicU64,
    assign_count: AtomicU64,
    assign_worst: AtomicU64,
    /// Continuous streams: wakes parked workers when who may work could have
    /// changed (a level, a link's health or source, stopping).
    admission: tokio::sync::Notify,
    /// Continuous streams: wakes workers with nothing to do when bytes are
    /// given back.
    work_freed: tokio::sync::Notify,
    /// What admission looked like at the last tick, per link: effective
    /// target, accepts work, source pending, epoch, standing down for the
    /// tail. A change notifies [`Self::admission`].
    admission_seen: Mutex<Vec<AdmissionView>>,
    /// Stragglers each link had at the last tick ([`note_stragglers`]). One
    /// more notifies [`Self::admission`].
    stragglers_seen: Mutex<BTreeMap<InterfaceId, usize>>,
    transfer: TransferCounters,
    /// A preview waiting for the start of the file. Shared with
    /// [`SessionHandle`].
    prefix: Arc<PrefixWant>,
    /// The probe's own response, its body unread, and the lease it carries:
    /// the first request of its link's first worker ([`stage_head`]).
    head: Mutex<Option<(Lease, Head)>>,
}

/// Everything a parked worker's admission reads for one link: effective
/// target, accepts work, source pending, epoch, standing down for the tail.
type AdmissionView = (InterfaceId, usize, bool, bool, u64, bool);

impl Shared {
    /// The probe's response and its lease, for the first worker of
    /// `iface`'s link to carry on with ([`stage_head`]).
    fn take_head(&self, iface: InterfaceId) -> Option<(Lease, Head)> {
        let mut head = self.head.lock().unwrap();
        if head.as_ref().is_some_and(|(lease, _)| lease.iface == iface) {
            head.take()
        } else {
            None
        }
    }

    fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
            || self.user_cancel.load(Ordering::Relaxed)
            || self.fatal.lock().unwrap().is_some()
    }

    /// Tell the workers to wind down, waking any that wait on an event.
    fn stop_workers(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.admission.notify_waiters();
        self.work_freed.notify_waiters();
    }

    /// Bytes went back to the free pool: a worker waiting for work may have
    /// some now.
    fn freed(&self, bytes: u64) {
        if bytes > 0 {
            self.work_freed.notify_waiters();
        }
    }

    /// This attempt's traffic so far.
    fn wire(&self) -> WireStats {
        let links = self.links.lock().unwrap();
        let useful: u64 = links.values().map(|s| s.bytes_committed).sum();
        let received: u64 = links.values().map(|s| s.bytes_received).sum();
        drop(links);
        let network = traffic_of(&self.all_clients.lock().unwrap());
        WireStats {
            useful_bytes: useful,
            received_bytes: received,
            redundant_bytes: received.saturating_sub(useful),
            abandoned_estimate_bytes: network.unread + network.in_air,
            network,
            cuts: self.cuts.load(Ordering::Relaxed),
            // The clients' meters are read where the report is made.
            cuts_measured: 0,
            cut_measured_bytes: 0,
            lease_splits: self.lease_splits.load(Ordering::Relaxed),
            tail_steals: self.tail_steals.load(Ordering::Relaxed),
        }
    }

    fn set_fatal(&self, e: Error) {
        let mut g = self.fatal.lock().unwrap();
        if g.is_none() {
            tracing::error!(error = %e, "download failed fatally");
            *g = Some(e);
        }
        drop(g);
        self.wake.notify_one();
        self.admission.notify_waiters();
        self.work_freed.notify_waiters();
    }
}

/// Clients for a download's adapters, sharing one TLS configuration (and its
/// session cache) and one connection counter, with the options they were
/// made with. Made ahead of a download, by the Add dialog's probe, they can
/// carry it with the connections they already hold
/// ([`DownloadSession::prepare_over`]).
#[derive(Clone)]
pub struct Transport {
    tls: Arc<rustls::ClientConfig>,
    conn_counter: Arc<AtomicU64>,
    clients: Vec<Arc<InterfaceClient>>,
    opts: crate::net::ClientConfigOpts,
}

impl Transport {
    /// A client per adapter, as a download makes them.
    pub fn new(interfaces: &[Arc<NetInterface>], opts: &crate::net::ClientConfigOpts) -> Result<Self> {
        let tls = crate::net::tls::client_config()?;
        let conn_counter = Arc::new(AtomicU64::new(1));
        let clients = interfaces
            .iter()
            .map(|i| Arc::new(InterfaceClient::new(i.clone(), tls.clone(), opts.clone(), conn_counter.clone())))
            .collect();
        Ok(Self { tls, conn_counter, clients, opts: opts.clone() })
    }

    pub fn clients(&self) -> &[Arc<InterfaceClient>] {
        &self.clients
    }

    /// The clients a download over `interfaces` with `opts` needs: these,
    /// with whatever connections they hold, for each adapter they were made
    /// for (the same adapter, on the same addresses), and new ones for the
    /// rest. Made with other options (another proxy, other timeouts) none of
    /// them is used: they would carry the download differently.
    pub fn adopt(self, interfaces: &[Arc<NetInterface>], opts: &crate::net::ClientConfigOpts) -> Result<Self> {
        if self.opts != *opts {
            return Self::new(interfaces, opts);
        }
        let same = |a: &NetInterface, b: &NetInterface| a.id == b.id && a.ipv4 == b.ipv4 && a.ipv6 == b.ipv6;
        let clients = interfaces
            .iter()
            .map(|i| {
                self.clients.iter().find(|c| same(c.interface(), i)).cloned().unwrap_or_else(|| {
                    Arc::new(InterfaceClient::new(i.clone(), self.tls.clone(), opts.clone(), self.conn_counter.clone()))
                })
            })
            .collect();
        Ok(Self { clients, ..self })
    }
}

/// What preparing a download found out about its source, apart from where
/// it is written: the clients and whatever connections they hold, the
/// probe's answer, the login state it settled on, and a link resolved from a
/// page. The same download can be prepared again onto another destination
/// from it ([`DownloadSession::prepare_probed`]) without asking the network.
pub struct Probed {
    url: String,
    tls: Arc<rustls::ClientConfig>,
    conn_counter: Arc<AtomicU64>,
    /// The adapter that answered first comes first.
    clients: Vec<Arc<InterfaceClient>>,
    outcome: crate::probe::ProbeOutcome,
    context: RequestContext,
    fresh: Option<crate::source::Resolved>,
    /// A partial file at the destination decided how the source was
    /// resolved (it makes a page worth reading for its link), so the answer
    /// is only good for that destination.
    resolved_for_part: bool,
    ftp: Option<crate::ftp::FtpUrl>,
    /// The download had finished before its last stop and this is its file
    /// (ENG-061), found before any probe: nothing was asked of the network.
    adopted: Option<PathBuf>,
    /// The probe asked for the first bytes the download needs, and this is
    /// its answer, the body unread: the run's first request (c12). Dropped,
    /// unread, when the run does not use it.
    head: Option<Head>,
}

/// What `clients` have taken from the network, together.
fn traffic_of(clients: &[Arc<InterfaceClient>]) -> crate::net::traffic::Traffic {
    clients.iter().map(|c| c.traffic()).sum()
}

/// The probe's response, its body unread, and the connection it counts
/// against the global and per-origin caps (held from the probe on, as any
/// response whose body flows is): the run's first request (c12).
struct Head {
    held: crate::probe::http::HeldResponse,
    permits: (OwnedSemaphorePermit, OwnedSemaphorePermit),
}

impl Probed {
    /// What a probe made ahead of the download found (the Add dialog's,
    /// ENG-019): its answer for `url` with `context`, and its clients, kept
    /// as [`Transport::adopt`] keeps them for `interfaces` and `opts`.
    /// [`DownloadSession::prepare_probed`] prepares from it without asking
    /// the network again while it holds for the request; the caller has
    /// checked that the request's context is the one probed with
    /// ([`RequestContext::same_request_as`]).
    pub fn ahead(
        url: &str,
        transport: Transport,
        interfaces: &[Arc<NetInterface>],
        opts: &crate::net::ClientConfigOpts,
        outcome: crate::probe::ProbeOutcome,
        context: RequestContext,
    ) -> Result<Self> {
        if crate::ftp::is_ftp(url) {
            return Err(Error::UnsupportedScheme("an FTP address is not probed ahead".into()));
        }
        let Transport { tls, conn_counter, clients, .. } = transport.adopt(interfaces, opts)?;
        Ok(Probed { url: url.to_string(), tls, conn_counter, clients, outcome, context, fresh: None, resolved_for_part: false, ftp: None, adopted: None, head: None })
    }

    /// Whether this answer holds for `req`: the same address, and nothing on
    /// disk at its destination that could have changed how the source was
    /// resolved.
    fn holds_for(&self, req: &DownloadRequest) -> bool {
        req.url == self.url && (self.ftp.is_some() || (!self.resolved_for_part && !has_part_on_disk(req)))
    }
}

/// What the probe found that a session does not otherwise keep, for
/// [`DownloadSession::into_probed`].
struct ProbeNotes {
    redirect_chain: Vec<String>,
    suggested_file_name: Option<String>,
    fresh: Option<crate::source::Resolved>,
    resolved_for_part: bool,
}

/// What Volt Boost learned in a segmented session, however it ended.
///
/// A finished download carries this in its summary ([`BoostReport::learned`]).
/// A paused one ends in [`Error::Cancelled`] with no summary, but what its
/// links measured is just as true, and it is what lets the resume start near
/// the level it had reached instead of climbing to it again.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionLearning {
    /// Each link's useful level, for links whose controller judged one.
    pub levels: BTreeMap<InterfaceId, LearnedLevel>,
    /// The origin rate-limited one of the adapters' links at some point (a
    /// mirror lane's refusal is not counted).
    pub throttled: bool,
    /// The pace each adapter's origin was held to, if paced (`net::pacing`).
    pub pace: BTreeMap<InterfaceId, crate::net::pacing::PaceHint>,
}

/// Wakes a run the moment its user cancels (77). The supervisor saw a
/// cancel at its next tick (up to 250 ms in the app) and each worker in a
/// guarded wait at its next `WAIT_TICK` (200 ms), so a Pause left the
/// download's connections open and reading for up to ~0.5 s, and the
/// workers' connections then still opening for as long sent their requests.
#[derive(Default)]
struct CancelWake {
    /// The supervisor's: a single permit, kept if it is not waiting yet.
    supervisor: tokio::sync::Notify,
    /// Every worker waiting: [`guarded_wait`] and [`sleep_unless_stopping`]
    /// take their `Notified` before they read the flag, and
    /// `notify_waiters` reaches a `Notified` from when it is made.
    workers: tokio::sync::Notify,
}

/// Handle for observing and controlling a running download.
#[derive(Clone)]
pub struct SessionHandle {
    cancel: Arc<AtomicBool>,
    /// Set by [`Self::cancel_discard`].
    discard: Arc<AtomicBool>,
    cancel_wake: Arc<CancelWake>,
    live_workers: Arc<AtomicU64>,
    open_connections: Arc<Mutex<Vec<Arc<AtomicU64>>>>,
    interfaces: Arc<Mutex<Option<Vec<Arc<NetInterface>>>>>,
    learned: Arc<Mutex<Option<SessionLearning>>>,
    prefix: Arc<PrefixWant>,
    request_rows: Arc<AtomicBool>,
}

/// A preview waiting for the start of the file: what
/// [`SessionHandle::want_prefix`] asked for, and how much of the start a
/// segmented run has written.
#[derive(Default)]
struct PrefixWant {
    /// Bytes from the first on that were asked for; 0: none.
    wanted: AtomicU64,
    /// Bytes from the first on written without a gap, as the run last saw.
    written: AtomicU64,
    /// While requests go to the start first: where it ends, and each
    /// request's piece of it. Zero before, and once it is written.
    active_end: AtomicU64,
    piece: AtomicU64,
    /// When the missing start is due at the links' measured rates, in
    /// milliseconds; `0` while nothing measures it. See [`prefix_step`].
    due_ms: AtomicU64,
    /// The `wanted` room was last made for.
    served: AtomicU64,
    /// Wakes the run when something is asked for.
    asked: tokio::sync::Notify,
}

impl PrefixWant {
    /// While requests go to the start first: where it ends, and each
    /// request's piece of it.
    fn active(&self) -> Option<(u64, u64)> {
        let end = self.active_end.load(Ordering::Relaxed);
        (end > 0).then(|| (end, self.piece.load(Ordering::Relaxed)))
    }

    /// While the start is fetched first and something measures it: where it
    /// ends, when it is due, and the least of it a straggler gives back.
    fn due(&self) -> Option<(u64, Duration, u64)> {
        let end = self.active_end.load(Ordering::Relaxed);
        let due = self.due_ms.load(Ordering::Relaxed);
        (end > 0 && due > 0).then(|| (end, Duration::from_millis(due), PREFIX_PIECE_MIN / 4))
    }
}

impl SessionHandle {
    /// Stop the download, keeping what it has: a Pause, a shutdown, any stop
    /// whose files stay. `run` returns once the final durable checkpoint is
    /// made, so the next run resumes from it.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel_wake.workers.notify_waiters();
        self.cancel_wake.supervisor.notify_one();
    }

    /// Stop the download for good: the caller deletes its partial files once
    /// `run` returns (a user's cancel; RC2 issue 11 stop latency). The run
    /// then makes nothing more durable: no final checkpoint, no sync of the
    /// part file, which is let go unsynced, so the stop does not wait for a
    /// slow disk to flush what is about to be deleted (on a 5,400 rpm disk
    /// up to seconds). A periodic checkpoint already running is still waited
    /// for, as on any stop. A download already complete when the run sees the
    /// cancel is finished and published as ever, synced. Nothing a later run
    /// may rely on is lost by it: every manifest still names only bytes a
    /// finished sync covered, so a file kept after all (the run ended in an
    /// error instead) resumes from the last periodic checkpoint.
    pub fn cancel_discard(&self) {
        self.discard.store(true, Ordering::SeqCst);
        self.cancel();
    }

    /// Worker tasks that have not yet ended. Zero once `run` has returned:
    /// shutdown never leaves one behind, however it was blocked.
    pub fn live_workers(&self) -> u64 {
        self.live_workers.load(Ordering::Relaxed)
    }

    /// Sockets this download still has open, across every adapter.
    pub fn open_connections(&self) -> u64 {
        self.open_connections
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .sum()
    }

    /// The adapters this download may use from now on, already filtered by
    /// the caller's policy. Applied at the next supervisor tick of a
    /// segmented download:
    ///
    /// * an adapter no longer listed is **excluded**: its in-flight responses
    ///   stand down at their next frame and it gets no new work;
    /// * a listed adapter whose addresses changed (DHCP, a Wi-Fi reconnect)
    ///   gets a new client and new workers; its byte credit is kept;
    /// * a listed adapter the download does not have yet **joins**, with its
    ///   own controller, unless too little remains or the download is single
    ///   connection;
    /// * an excluded adapter listed again is let back in.
    ///
    /// A download on one connection (a stream, FTP) keeps its adapter.
    pub fn set_interfaces(&self, interfaces: Vec<Arc<NetInterface>>) {
        *self.interfaces.lock().unwrap() = Some(interfaces);
    }

    /// What Volt Boost learned, once `run` has returned from a segmented
    /// download that finished or was stopped (a pause included). `None`
    /// before then, after a failure, and for a download on one stream.
    pub fn learned(&self) -> Option<SessionLearning> {
        self.learned.lock().unwrap().clone()
    }

    /// A preview waits for the first `bytes` of the file: fetch them before
    /// anything else. A segmented download over HTTP makes room for them at
    /// once ([`ChunkLedger::yield_to_prefix`]), places its requests in what is
    /// missing of them first, and once they are written goes on as before.
    /// Nothing else changes: who owns which bytes, what is committed, what a
    /// resume restores. Any other download writes its file in order from the
    /// first byte already, and ignores this.
    pub fn want_prefix(&self, bytes: u64) {
        self.prefix.wanted.fetch_max(bytes, Ordering::Relaxed);
        self.prefix.asked.notify_one();
    }

    /// Bytes from the first byte of the file on written without a gap, as a
    /// segmented download last saw them: the positioned writes the disk
    /// acknowledged, readable from the part file, not yet all durable. Zero
    /// before the run starts and for any other download.
    pub fn written_prefix(&self) -> u64 {
        self.prefix.written.load(Ordering::Relaxed)
    }

    /// Collect a row for each request in flight while `on`
    /// ([`ProgressSnapshot::requests`], RC2 issue 10): set by a window while
    /// it shows them, cleared when it stops. Off by default; while off, no
    /// row is made and nothing more is noted than before. A download that
    /// is not segmented (a single stream, FTP) has no rows either way.
    pub fn set_request_rows(&self, on: bool) {
        self.request_rows.store(on, Ordering::Relaxed);
    }

    /// Whether [`Self::set_request_rows`] last asked for them.
    pub fn request_rows(&self) -> bool {
        self.request_rows.load(Ordering::Relaxed)
    }
}

pub struct DownloadSession {
    req: DownloadRequest,
    cfg: SessionConfig,
    clients: Vec<Arc<InterfaceClient>>,
    identity: ResourceIdentity,
    /// The `Last-Modified` this run's probe saw (see `Shared::last_modified`).
    last_modified: Option<String>,
    /// The file's digest as this run's probe saw the server state it
    /// (ENG-035): checked on the finished file before it takes its name.
    server_digest: Option<crate::probe::ServerDigest>,
    range_support: RangeSupport,
    /// What the source supports, as observed.
    profile: crate::source::SourceProfile,
    resume: ResumeStore,
    manifest: ResumeManifest,
    restored_bytes: u64,
    user_cancel: Arc<AtomicBool>,
    /// [`SessionHandle::set_request_rows`].
    request_rows: Arc<AtomicBool>,
    /// The cancel discards the partial files ([`SessionHandle::cancel_discard`]).
    discard_on_cancel: Arc<AtomicBool>,
    cancel_wake: Arc<CancelWake>,
    live_workers: Arc<AtomicU64>,
    /// Set for an FTP download: where, and how to log in.
    ftp: Option<crate::ftp::FtpUrl>,
    /// For clients opened after the start: an adapter that joins, or one
    /// whose address changed.
    tls: Arc<rustls::ClientConfig>,
    conn_counter: Arc<AtomicU64>,
    /// The adapter list last pushed through [`SessionHandle::set_interfaces`],
    /// not yet applied.
    interface_update: Arc<Mutex<Option<Vec<Arc<NetInterface>>>>>,
    /// Every client's open-socket counter, including clients opened later.
    open_counters: Arc<Mutex<Vec<Arc<AtomicU64>>>>,
    /// Filled when a segmented run stops, for [`SessionHandle::learned`].
    learned: Arc<Mutex<Option<SessionLearning>>>,
    /// For [`SessionHandle::want_prefix`].
    prefix: Arc<PrefixWant>,
    /// For [`Self::into_probed`].
    notes: ProbeNotes,
    /// The download finished before the last stop and its file is here
    /// (ENG-061): [`Self::run`] only clears the resume state.
    adopted: Option<PathBuf>,
    /// Times the check before publishing found damaged blocks and they were
    /// fetched again (ENG-062).
    damage_rounds: u8,
    /// Boundaries a run of this session found to match the origin, carried
    /// into the run a damage round starts, less those next to what it fetches
    /// again: never witnessed twice (B-28).
    verified: BTreeSet<u64>,
    /// Openings (B-42) left to compare once the damage they touch is fetched
    /// again, handed to the next round's run.
    openings: BTreeMap<u64, Opening>,
    /// Bytes dropped at seams, kept to compare before publishing, across the
    /// runs a damaged block can cost (`session::seam`).
    seam: Arc<Mutex<seam::SeamBook>>,
    /// The probe's response, its body unread: the run's first request
    /// ([`Probed::head`]).
    head: Option<Head>,
    /// A new part file may be made sparse ([`DiskWriter::create_with`]).
    sparse_parts: bool,
}

/// Rounds of fetching damaged blocks again before a download fails: bytes
/// that keep changing after they are written are the disk's fault, not the
/// network's.
const MAX_DAMAGE_ROUNDS: u8 = 2;

/// What [`DownloadSession::check_before_publish`] found.
struct PublishCheck {
    /// The blocks to fetch again, when any did not hold.
    damaged: Option<Vec<ByteRange>>,
    bytes_read: u64,
    /// The digests made in the same read, when it was the whole file in
    /// order and every block held.
    digests: Option<Digests>,
}

/// How one run of [`DownloadSession::run_once`] ended.
enum Ran<F> {
    Done(Box<DownloadSummary>),
    /// Damaged blocks were let go before publishing: run again, with the
    /// session's manifest now committing all but them.
    Again(Box<DownloadSession>, F),
}

impl DownloadSession {
    /// Probe the origin, reconcile resume state, and get ready to transfer.
    ///
    /// `interfaces` must already be filtered to adapters the user allows.
    pub async fn prepare(
        req: DownloadRequest,
        cfg: SessionConfig,
        interfaces: Vec<Arc<NetInterface>>,
    ) -> Result<Self> {
        if interfaces.is_empty() {
            return Err(Error::NoUsableInterface(
                "no adapter is available for this download".into(),
            ));
        }

        let Transport { tls, conn_counter, clients, .. } = Transport::new(&interfaces, &cfg.client)?;
        let (req, probed) = Self::probe_unless_published(req, &cfg, tls, conn_counter, clients, true).await?;
        Self::finish(req, cfg, probed).await
    }

    /// [`Self::prepare`] over clients made ahead of the download (the Add
    /// dialog's probe), each kept where it fits `interfaces` and the
    /// session's options ([`Transport::adopt`]).
    ///
    /// The source is probed again: what was learned then may be stale, and
    /// this request's own context (cookies, a login) may differ. It is asked
    /// over the connection the earlier probe left open, though, so without
    /// DNS, TCP or TLS. Measured on a path of 120 ms round trips and 200 ms
    /// to a first byte, a preparation took 0.58 s, of which that setup was
    /// 0.24 s. That probe asks for the first byte alone, as the dialog's
    /// did: the dialog may have prefetched the file's start (ENG-017), which
    /// the download then begins with.
    pub async fn prepare_over(
        req: DownloadRequest,
        cfg: SessionConfig,
        interfaces: Vec<Arc<NetInterface>>,
        transport: Transport,
    ) -> Result<Self> {
        if interfaces.is_empty() {
            return Err(Error::NoUsableInterface("no adapter is available for this download".into()));
        }
        let Transport { tls, conn_counter, clients, .. } = transport.adopt(&interfaces, &cfg.client)?;
        let (req, probed) = Self::probe_unless_published(req, &cfg, tls, conn_counter, clients, false).await?;
        Self::finish(req, cfg, probed).await
    }

    /// [`Self::prepare`] for a download whose source an earlier preparation
    /// already probed ([`Self::into_probed`]), onto another destination: a
    /// unique name in place of a taken one, or another category's folder.
    ///
    /// While that answer holds for `req` (the same address, and nothing on
    /// disk at the new destination that could have changed how the source
    /// was resolved) the network is not asked again. Measured on a path of
    /// 120 ms round trips and 200 ms to a first byte, the second preparation
    /// this replaces cost 0.58 s. Otherwise the source is probed again over
    /// the same clients and whatever connections they already hold.
    pub async fn prepare_probed(req: DownloadRequest, cfg: SessionConfig, probed: Probed) -> Result<Self> {
        if probed.holds_for(&req) {
            let mut req = req;
            req.context = probed.context.clone();
            return Self::finish(req, cfg, probed).await;
        }
        let Probed { tls, conn_counter, clients, .. } = probed;
        let (req, probed) = Self::probe_unless_published(req, &cfg, tls, conn_counter, clients, true).await?;
        Self::finish(req, cfg, probed).await
    }

    /// What this session found out about its source, to prepare the same
    /// download again onto another destination ([`Self::prepare_probed`]).
    /// A session writes nothing before it runs, so nothing is left behind.
    pub fn into_probed(self) -> Probed {
        Probed {
            url: self.req.url,
            tls: self.tls,
            conn_counter: self.conn_counter,
            clients: self.clients,
            outcome: crate::probe::ProbeOutcome {
                identity: self.identity,
                range_support: self.range_support,
                redirect_chain: self.notes.redirect_chain,
                suggested_file_name: self.notes.suggested_file_name,
                last_modified: self.last_modified,
                server_digest: self.server_digest,
            },
            context: self.req.context,
            fresh: self.notes.fresh,
            resolved_for_part: self.notes.resolved_for_part,
            ftp: self.ftp,
            adopted: None,
            head: self.head,
        }
    }

    /// [`Self::probe_source`], unless the download had already finished
    /// before its last stop (ENG-061): its manifest names the file it
    /// published, its part is gone, and that very file (by file id and
    /// length, never by name) is at the destination or one of its numbered
    /// names. Then nothing is asked of the network. The answer is the
    /// manifest's own record of the file, and the run only clears the
    /// resume state. A crash came between the publish and that clearing.
    async fn probe_unless_published(
        req: DownloadRequest,
        cfg: &SessionConfig,
        tls: Arc<rustls::ClientConfig>,
        conn_counter: Arc<AtomicU64>,
        clients: Vec<Arc<InterfaceClient>>,
        first_request: bool,
    ) -> Result<(DownloadRequest, Probed)> {
        let Some((manifest, path)) = Self::published_before(&req.staging, &req.destination).await else {
            return Self::probe_source(req, cfg, tls, conn_counter, clients, first_request).await;
        };
        tracing::info!(file = %path.display(), "the download had finished before the last stop; its file is already in place, so the origin is not asked");
        let ftp = if crate::ftp::is_ftp(&req.url) { Some(crate::ftp::FtpUrl::parse(&req.url)?) } else { None };
        let mut identity = manifest.identity;
        if identity.final_url.is_empty() {
            identity.final_url = req.url.clone();
        }
        let outcome = crate::probe::ProbeOutcome {
            identity,
            range_support: if ftp.is_some() { RangeSupport::OneConnection } else { RangeSupport::Supported },
            redirect_chain: Vec::new(),
            suggested_file_name: None,
            last_modified: None,
            server_digest: None,
        };
        let url = req.url.clone();
        let context = req.context.clone();
        Ok((req, Probed { url, tls, conn_counter, clients, outcome, context, fresh: None, resolved_for_part: false, ftp, adopted: Some(path), head: None }))
    }

    /// The first bytes the download still needs, which its probe asks for
    /// when `first_request` (c12): from 0 to the end of the file for a new
    /// download; for one with a part on disk, the first gap its resume
    /// record does not hold, and no further, so no byte it has is sent
    /// again. `None` asks for the first byte alone, as before: FTP, a caller
    /// whose dialog may have prefetched the file's start
    /// ([`Self::prepare_over`]), and a resume record that holds every byte.
    async fn first_byte_needed(req: &DownloadRequest, first_request: bool) -> Option<(u64, Option<u64>)> {
        if !first_request || crate::ftp::is_ftp(&req.url) {
            return None;
        }
        if !has_part_on_disk(req) {
            return Some((0, None));
        }
        // The same record, read as the resume reads it (`finish`); one that
        // cannot be read starts the download over, from byte 0.
        let Ok(Some(m)) = req.staging.resume_store(&req.destination).load_with_written(BootStamp::current()).await else {
            return Some((0, None));
        };
        let size = m.identity.size;
        let mut at = 0u64;
        let mut next = None;
        for r in m.committed.iter() {
            if r.start > at {
                next = Some(r.start);
                break;
            }
            at = at.max(r.end);
        }
        (size == 0 || at < size).then_some((at, next.filter(|n| *n < size)))
    }

    /// The manifest of a download that finished before its last stop, and
    /// where its file is now ([`Self::probe_unless_published`]). Anything
    /// that cannot be read is not an adoption: the probe and the usual
    /// reconciliation decide.
    pub(crate) async fn published_before(staging: &crate::storage::Staging, destination: &std::path::Path) -> Option<(ResumeManifest, PathBuf)> {
        let part = staging.part_path(destination);
        let mut manifest = staging.resume_store(destination).load().await.ok().flatten()?;
        let published = manifest.published.clone()?;
        let destination = destination.to_path_buf();
        // The name it was published under, when the caller knows only the one
        // it planned (the origin's name for it came after its record).
        let named = Some(manifest.destination.clone()).filter(|d| *d != destination && d.is_absolute());
        let (path, len) = tokio::task::spawn_blocking(move || {
            let path = crate::partial::adopt_published(&destination, &part, &published)
                .or_else(|| crate::partial::adopt_published(&named?, &part, &published))?;
            let len = std::fs::metadata(&path).ok()?.len();
            Some((path, len))
        })
        .await
        .ok()
        .flatten()?;
        // A stream's record claims no ranges and may not know the size: the
        // file does.
        manifest.identity.size = len;
        Some((manifest, path))
    }

    /// The source half of [`Self::prepare`]: the probe, and the file's link
    /// found again when the address no longer leads to it.
    async fn probe_source(
        req: DownloadRequest,
        cfg: &SessionConfig,
        tls: Arc<rustls::ClientConfig>,
        conn_counter: Arc<AtomicU64>,
        clients: Vec<Arc<InterfaceClient>>,
        first_request: bool,
    ) -> Result<(DownloadRequest, Probed)> {
        let mut from = Self::first_byte_needed(&req, first_request).await;
        // The probe's request carries data only while the caps have room for
        // one more connection now: its body flows from the probe on. Without
        // room, the one-byte probe, as before.
        let permits = from.and_then(|_| cfg.permits.try_acquire());
        if permits.is_none() {
            from = None;
        }
        let mut head: Option<Head> = None;
        // FTP: the URL's own login, else one saved for the server.
        let ftp = if crate::ftp::is_ftp(&req.url) {
            let mut u = crate::ftp::FtpUrl::parse(&req.url)?;
            if !u.named_user {
                if let Some(l) = &req.context.login {
                    u.login = l.clone();
                    u.named_user = true;
                }
            }
            Some(u)
        } else {
            None
        };

        // Probe on whichever adapter answers first. A link that cannot reach
        // the origin at all should not veto the download, nor delay it.
        let mut req = req;
        let mut refreshed_at_start: Option<crate::source::Resolved> = None;
        let (mut outcome, answered) = match &ftp {
            Some(u) => probe_ftp_in_turn(&clients, u, &req, cfg).await?,
            None => {
                let (outcome, answered, ctx) = match probe_http_at_once_from(&clients, &req.url, &req.context, from).await {
                    Ok((outcome, answered, ctx, held)) => {
                        head = held.zip(permits).map(|(held, permits)| Head { held, permits });
                        (outcome, answered, ctx)
                    }
                    // The address itself turns every network away (its link
                    // expired, or was issued to another address) and there is
                    // something to ask again for the file: the page the
                    // download came from, the caller's resolver, or what the
                    // browser saw. Found through one network, the fresh link
                    // is probed as the address would be, on every network;
                    // whether the bytes on disk are this file's is shown below
                    // before any of them is reused. Anything else, or nothing
                    // to ask, is the origin's answer, as before.
                    Err(e @ Error::Status { status: 403 | 404 | 410 | 451, .. }) if req.page_resolution => {
                        let resolver = Self::universal_for(&req, None);
                        if !resolver.can_refresh(&req.url) {
                            return Err(e);
                        }
                        let resuming = has_part_on_disk(&req);
                        tracing::info!(status = e.http_status(), resuming, "the download's address turned every network away; resolving its source again");
                        let need = if resuming { Need::Verifiable } else { Need::Certain };
                        let found = match resolver.resolve_through(&clients[0], &req.context, need, std::slice::from_ref(&req.url)).await {
                            Ok(found) => found,
                            Err(why) => {
                                tracing::info!(reason = why.as_str(), status = why.status(), "the download's source could not be resolved again; the address's answer stands");
                                return Err(e);
                            }
                        };
                        let ctx = resolver.transfer_context(&found, &req.context);
                        match probe_http_at_once(&clients, &found.url, &ctx).await {
                            Ok((again, answered, ctx)) if !crate::source::classify::leads_to_file(&again, &req.url) => {
                                tracing::info!(stage = found.stage, confidence = found.confidence.as_str(), "resolved a fresh link for this download");
                                refreshed_at_start = Some(found);
                                (again, answered, ctx)
                            }
                            _ => return Err(e),
                        }
                    }
                    Err(e) => return Err(e),
                };
                // The winning probe's login state: a Digest challenge it
                // answered is what every range is answered with.
                req.context = ctx;
                (outcome, answered)
            }
        };

        // The address no longer leads the adapter that answered to the file:
        // a provider's resolver says its link was turned away (it expired, or
        // it was issued to another address), or a page came back where the
        // address names a file or bytes of one are already on disk. The
        // universal resolver looks for the file's link through that adapter
        // (the address followed again, the page read, the page the download
        // came from read, the caller's resolver last), and it is probed
        // again. The download is still known by its own address, so its
        // partial file and resume state are the same; whether the bytes on
        // disk are this file's is shown below before any of them is reused.
        // A page nobody can safely read a file from fails the download with
        // a reason: never an HTML page written as the file.
        // Bytes of a file (not of a page someone is saving) already on disk.
        let part_on_disk = ftp.is_none() && has_part_on_disk(&req);
        let mut fresh: Option<crate::source::Resolved> = refreshed_at_start.take();
        if ftp.is_none() {
            let refused = req.resolver.as_ref().is_some_and(|r| r.is_refusal(&outcome));
            let page_for_a_file = req.page_resolution
                && crate::source::classify::leads_to_file(&outcome, &req.url)
                // The address says a file is wanted, or the address the
                // server itself redirected it to does (`?export=download`).
                && (part_on_disk
                    || crate::source::classify::file_expected(&req.url)
                    || crate::source::classify::file_expected(&outcome.identity.final_url)
                    // The browser saw this address give a download.
                    || req.browser_evidence.as_ref().is_some_and(|e| {
                        e.is_live() && e.relation() == crate::source::Relation::Download && e.in_scope(&req.url, req.context.referer.as_deref())
                    }));
            if refused || page_for_a_file {
                tracing::info!(page = page_for_a_file, resuming = part_on_disk, "the download's address did not lead to its file; resolving its source");
                let client = &clients[answered];
                let need = if part_on_disk { Need::Verifiable } else { Need::Certain };
                let resolver = Self::universal_for(&req, None);
                let found = resolver.resolve_through(client, &req.context, need, &[]).await.map_err(|e| {
                    tracing::info!(reason = e.as_str(), status = e.status(), "the download's source could not be resolved safely");
                    Error::Unresolved(e)
                })?;
                // The browser's link is asked with the browser's context
                // (its cookie for that link's origin alone); any other link
                // with the download's own.
                let ctx = resolver.transfer_context(&found, &req.context);
                let again = crate::probe::probe(client, &found.url, &ctx).await?;
                if crate::source::classify::leads_to_file(&again, &req.url) || req.resolver.as_ref().is_some_and(|r| r.is_refusal(&again)) {
                    tracing::info!(stage = found.stage, "the resolved link served a page, not the file");
                    return Err(Error::Unresolved(ResolveError::NoLink));
                }
                tracing::info!(stage = found.stage, confidence = found.confidence.as_str(), "resolved a fresh link for this download");
                req.context = ctx;
                outcome = again;
                fresh = Some(found);
                // The first answer was not the file's: its body goes unread.
                head = None;
            }
        }
        // A single connection uses one adapter, the one proven to reach the
        // origin. Otherwise that adapter goes first, so whatever ends up using
        // only one — a small file, an origin without ranges — uses it.
        let clients = if cfg.boost == BoostMode::SingleConnection {
            vec![clients[answered].clone()]
        } else {
            let mut clients = clients;
            clients.swap(0, answered);
            clients
        };
        let url = req.url.clone();
        let context = req.context.clone();
        Ok((req, Probed { url, tls, conn_counter, clients, outcome, context, fresh, resolved_for_part: part_on_disk, ftp, adopted: None, head }))
    }

    /// The destination half of [`Self::prepare`]: the name, the resume state
    /// and whether the bytes on disk are this file's.
    async fn finish(req: DownloadRequest, cfg: SessionConfig, probed: Probed) -> Result<Self> {
        // Read once for the download: product defaults unless this is an
        // `exp-knobs` build (RC2 issue 11).
        let knobs = crate::exp::Knobs::read();
        let mut cfg = cfg;
        knobs.apply(&mut cfg);
        let Probed { tls, conn_counter, clients, outcome, fresh, resolved_for_part, ftp, adopted: published_file, head, .. } = probed;
        let fresh_link = fresh.is_some();
        let part_on_disk = ftp.is_none() && has_part_on_disk(&req);
        let mut req = req;

        // Adopt the origin's suggested name before anything touches the disk.
        // After this point the destination is fixed: the resume store is keyed
        // on it, the output file is opened from it, and a later rename would
        // orphan a manifest or, worse, resume one download's bytes into another
        // download's file.
        // A new download read from a page is named by the link it found,
        // when the file's server suggests no name.
        // Then a download that was redirected is named by where it landed, as
        // a browser names it and as the Add window's probe shows it
        // ([`crate::naming::name_after_redirects`]).
        let suggested = outcome
            .suggested_file_name
            .clone()
            .or_else(|| (fresh_link && !part_on_disk).then(|| crate::source::page::file_name_in(&outcome.identity.final_url)).flatten())
            .or_else(|| {
                let landed = crate::naming::name_after_redirects(&req.url, &outcome.identity.final_url);
                (!part_on_disk && landed != crate::naming::file_name_from_url(&req.url)).then_some(landed)
            });
        // A file adopted before the probe is at the destination it was
        // published under: no name the origin might suggest applies.
        if req.allow_origin_file_name && published_file.is_none() {
            if let Some(suggested) = suggested.as_deref() {
                let renamed = crate::naming::destination_with_origin_name(
                    &req.destination,
                    suggested,
                );
                // Only onto a free path. The origin's name for the file may
                // already belong to a finished download or another partial, and
                // the writer does not truncate: taking it would write over that
                // file. The destination the Core chose is unique, so keeping it
                // is always safe — and it is what a resumed download is at.
                if renamed != req.destination && crate::naming::path_in_use(&renamed) {
                    tracing::info!(
                        suggested = %renamed.display(),
                        "the origin's file name is taken; keeping the unique one"
                    );
                } else if renamed != req.destination {
                    tracing::info!(
                        from = %req.destination.display(),
                        to = %renamed.display(),
                        "using the file name the origin suggested"
                    );
                    req.destination = renamed;
                }
            }
        }
        let req = req;

        req.staging.prepare().map_err(crate::error::storage(0))?;
        let resume = req.staging.resume_store(&req.destination);
        // A manifest that cannot be read is a claim nobody can check: it is
        // discarded and the download starts over, which costs bandwidth, not
        // data. Failing instead left the download unable ever to start.
        let existing = match resume.load_with_written(BootStamp::current()).await {
            Err(Error::ResumeCorrupt(why)) => {
                tracing::warn!(reason = %why, "resume state unreadable; starting over");
                resume.clear().await?;
                None
            }
            other => other?,
        };

        // A manifest is a *claim* about the data file. Before any of it is
        // treated as progress, the data file has to be able to support it.
        //
        // Without this, a manifest that survived a crash the data file did not
        // — or a data file truncated afterwards by a failing volume, a sync
        // tool, or the user — is believed outright. `DiskWriter::create` then
        // calls `set_len` and grows the file back to full size with zeros, so
        // the committed ranges point at zero-filled holes that are never
        // refetched and, without an expected hash, never detected. Starting
        // over costs bandwidth; this costs the user a corrupt file they think
        // is fine.
        // Finished already: the manifest names the file it published, and
        // that very file (never one of its name only) is at the destination
        // or one of its numbered names. A crash came between the publish and
        // clearing this manifest (ENG-061); the run only clears it.
        // Found before the probe as a rule ([`Self::probe_unless_published`]);
        // here for a caller whose answer was probed ahead of that check.
        let published = existing.as_ref().and_then(|m| m.published.clone());
        let part = req.staging.part_path(&req.destination);
        let adopted = match published {
            _ if published_file.is_some() => published_file,
            Some(p) => {
                let (destination, part) = (req.destination.clone(), part.clone());
                tokio::task::spawn_blocking(move || crate::partial::adopt_published(&destination, &part, &p)).await.ok().flatten()
            }
            None => None,
        };
        if let Some(path) = &adopted {
            tracing::info!(file = %path.display(), "the download had finished before the last stop; its file is already in place");
        }
        let existing = if adopted.is_some() { None } else { existing };
        // Nothing is written through a second name of another file. Not asked
        // of a part that is being resumed: a backup that keeps second names of
        // everything must not make each resume a start over.
        let resuming = existing.as_ref().is_some_and(|m| m.published.is_none() && !m.committed.is_empty());
        let existing = if adopted.is_none() && !resuming && crate::partial::let_go_if_shared(&part).map_err(crate::error::storage(0))? {
            resume.clear().await?;
            None
        } else {
            existing
        };
        // A stream's record of the file it was about to publish (it claims no
        // bytes: a stream cannot be resumed), and that file never took its
        // name: nothing to resume from.
        let existing = match existing {
            Some(m) if m.published.is_some() && m.committed.is_empty() => {
                resume.clear().await?;
                None
            }
            other => other,
        };
        // The ladder's place (IDM-REA feature 1), taken before anything below
        // can clear the resume state: a start over because the data file holds
        // less than claimed must not reset the count (review of the Hybrid).
        let ladder = existing.as_ref().map(|m| (m.source_url.clone(), m.single_stream, m.inconsistent_restarts));
        let existing = match existing {
            Some(prev) => {
                let on_disk = tokio::fs::metadata(req.staging.part_path(&req.destination))
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                let claimed = prev.committed.iter().last().map(|r| r.end).unwrap_or(0);
                // With a block record this build reads (ENG-062), what the
                // file still holds is kept and every block of it checked
                // before it is trusted (`restored_checked`); a block the cut
                // runs through fails its check and is fetched again with the
                // rest. Without one there is nothing to check zeros against.
                let checkable = on_disk > 0
                    && prev.blocks.as_ref().is_some_and(|b| crate::integrity::BlockBook::from_record(b, prev.identity.size).is_some());
                if claimed > on_disk && checkable {
                    tracing::warn!(
                        claimed,
                        on_disk,
                        "resume state claims bytes the data file no longer holds; only what it still holds is kept, each block checked"
                    );
                    let mut prev = prev;
                    let mut held = crate::scheduler::RangeSet::new();
                    held.insert(ByteRange::new(0, on_disk));
                    let committed = crate::integrity::intersect(&prev.committed, &held);
                    prev.set_committed(committed);
                    Some(prev)
                } else if claimed > on_disk {
                    tracing::warn!(
                        claimed,
                        on_disk,
                        "resume state claims bytes the data file does not hold; starting over"
                    );
                    resume.clear().await?;
                    None
                } else {
                    Some(prev)
                }
            }
            None => None,
        };

        // Resuming through a fresh link: the bytes on disk are compared with
        // the same ranges from it (as a weak validator's resume is), so a
        // link to another file never adopts this one's progress.
        let fresh_link_proven = match (&existing, fresh_link) {
            (Some(prev), true) => {
                let part = req.staging.part_path(&req.destination);
                let verdict = crate::source::verify_source(&clients[0], &req.context, &outcome.identity.final_url, &prev.identity, &prev.committed, &part, rand::random()).await;
                tracing::info!(verdict = ?verdict, "resume: compared the bytes on disk with the fresh link");
                matches!(verdict, crate::source::Verdict::Same { .. })
            }
            _ => false,
        };

        // What the resume file is matched on and records: the request's own
        // key when it has one (a debrid link changes every attempt), else
        // its URL. A keyed request records no final URL either: that would
        // be the signed link.
        let key = req.resume_key.clone().unwrap_or_else(|| req.url.clone());
        // Nor does it record a link that is temporary: found on a page,
        // signed, or on another host than the download's own address (the
        // same rule as the source profile). Resume starts from the download's
        // own address, and a temporary link can be a secret.
        let temporary = crate::source::classify::is_temporary(&req.url, &outcome.identity.final_url, fresh_link);
        let recorded = match req.resume_key {
            Some(_) => ResourceIdentity { final_url: String::new(), ..outcome.identity.clone() },
            None if temporary => ResourceIdentity { final_url: String::new(), ..outcome.identity.clone() },
            None => outcome.identity.clone(),
        };
        // A source found serving two versions under one identity keeps its
        // place on the ladder, whatever becomes of its bytes (IDM-REA
        // feature 1): a resume refused, or a start over, keeps one stream and
        // the count of restarts.
        let (single_stream, restarts) = ladder.filter(|(url, ..)| *url == key).map_or((false, 0), |(_, one, n)| (one, n));
        // A block record this build reads is checked block by block against
        // what was written, every committed byte (`restored_checked`, below):
        // with the file proven the same by a strong validator, the two
        // sampled windows over the probe's connection (ENG-062) add nothing
        // to that, and on a paced origin they spent the burst ahead of the
        // workers (c9: a resume ran one connection for its first seconds).
        // The record proves the bytes are what was written, not that they
        // are what this source serves now: on weak evidence, or from a
        // source found serving two versions under one identity (the ladder),
        // the probe's path may serve another version, and only the windows
        // tell (hybrid_integrity: a single stream resumed over the other
        // path).
        let block_checked = restarts == 0
            && existing.as_ref().is_some_and(|prev| {
                matches!(prev.identity.check(&outcome.identity), crate::probe::IdentityCheck::Match)
                    && prev.blocks.as_ref().is_some_and(|b| crate::integrity::BlockBook::from_record(b, prev.identity.size).is_some())
            });
        let manifest = match existing {
            // FTP has no strong validator to demand: its identity is the size
            // and the modification time, and both must be what they were.
            Some(prev) if ftp.is_some() && prev.source_url == key => {
                if prev.identity.size == outcome.identity.size && prev.identity.validator == outcome.identity.validator {
                    prev
                } else {
                    tracing::warn!("the FTP file changed since the last attempt; starting over");
                    resume.clear().await?;
                    ResumeManifest::new(new_download_id(), key.clone(), recorded.clone(), req.destination.clone())
                }
            }
            Some(prev) if prev.source_url == key => {
                // Resuming across a process boundary: demand proof this is the
                // same bytes before reusing a single committed range.
                match prev
                    .identity
                    .enforce(&outcome.identity, cfg.strict_resume)
                {
                    Ok(()) => {
                        // The server's file is the same; are the bytes on
                        // disk still its bytes (ENG-062)? Two windows, over
                        // the probe's connection. "Could not tell" resumes as
                        // before; "different" starts over rather than finish
                        // a file half of something else.
                        let part = req.staging.part_path(&req.destination);
                        // Not again when the caller has shown the bytes on
                        // disk are the file's (`content_proven`), nor when
                        // every committed block is about to be checked.
                        let verdict = if prev.committed.is_empty() || ftp.is_some() || req.content_proven {
                            crate::source::Verdict::Unverifiable("nothing_on_disk")
                        } else if block_checked {
                            crate::source::Verdict::Unverifiable("block_record_checked")
                        } else {
                            crate::source::verify_on_disk(&clients[0], &req.context, &outcome.identity.final_url, prev.identity.size, &prev.committed, &part, rand::random()).await
                        };
                        if let crate::source::Verdict::Different(why) = verdict {
                            tracing::warn!(reason = why, "resume: the part file no longer holds the file's bytes where its record says; starting over");
                            resume.clear().await?;
                            ResumeManifest::new(new_download_id(), key.clone(), recorded.clone(), req.destination.clone())
                        } else {
                            tracing::info!(
                                committed = prev.bytes_committed,
                                ranges = prev.committed.iter().count(),
                                validator = prev.identity.validator.describe(),
                                "resume: the same resource, proven by its validator; resuming"
                            );
                            prev
                        }
                    }
                    // Weak evidence (the same Last-Modified or weak ETag),
                    // and the caller found the bytes on disk are the bytes
                    // the origin serves now.
                    Err(e)
                        if (req.content_proven || fresh_link_proven)
                            && matches!(prev.identity.check(&outcome.identity), crate::probe::IdentityCheck::Plausible(_)) =>
                    {
                        tracing::info!(
                            evidence = %e,
                            committed = prev.bytes_committed,
                            ranges = prev.committed.iter().count(),
                            "resume: consistent on weak evidence and the sampled bytes match; resuming"
                        );
                        prev
                    }
                    // A link found on a page with less than full confidence
                    // whose bytes did not match the ones on disk: it is not
                    // shown to be this file, so it may not replace it either.
                    Err(e) if fresh.as_ref().is_some_and(|f| f.confidence < Confidence::High) => {
                        tracing::warn!(error = %e, "resume: the link found for this download is not shown to be its file; keeping the bytes on disk");
                        return Err(Error::Unresolved(ResolveError::LowConfidence));
                    }
                    // The address now answers with a page where a file was
                    // being downloaded (a link that expired into a landing
                    // page) and nothing found the file again: starting over
                    // would write the page as the file and lose the bytes on
                    // disk. Keep them and say why.
                    Err(e) if crate::source::classify::is_page(&outcome) && !prev.identity.content_type.as_deref().is_some_and(is_html_type) => {
                        tracing::warn!(error = %e, "resume: the address now answers with a page where the file was; keeping the bytes on disk");
                        return Err(Error::Unresolved(ResolveError::NoLink));
                    }
                    // Another source of the same file, vouched for by the
                    // caller: its validator is its own, its size is not, and
                    // it is still the validator it was vouched for under.
                    Err(e)
                        if req.identity_vouched
                            && prev.identity.size == outcome.identity.size
                            && req.vouched_validator.as_ref().is_none_or(|v| *v == outcome.identity.validator) =>
                    {
                        tracing::info!(
                            error = %e,
                            committed = prev.bytes_committed,
                            "resuming from another source whose identity the caller established"
                        );
                        prev
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "resource changed since the last attempt; starting over"
                        );
                        // Starting over is safe; silently mixing versions is not.
                        resume.clear().await?;
                        ResumeManifest::new(
                            new_download_id(),
                            key.clone(),
                            recorded.clone(),
                            req.destination.clone(),
                        )
                    }
                }
            }
            _ => ResumeManifest::new(
                new_download_id(),
                key.clone(),
                recorded.clone(),
                req.destination.clone(),
            ),
        };
        let mut manifest = manifest;
        manifest.single_stream |= single_stream;
        manifest.inconsistent_restarts = manifest.inconsistent_restarts.max(restarts);
        // What is kept is checked block by block before it is trusted
        // (ENG-062), so what is restored below is what holds.
        let manifest = Self::restored_checked(&req, manifest, ftp.is_some()).await;

        // A file adopted as already published (ENG-061) is all there: it is
        // what was restored, not nothing, so a finished download never shows
        // (or sums) as 0 bytes while its run only clears the resume state.
        let restored_bytes = match &adopted {
            Some(path) => std::fs::metadata(path).map(|m| m.len()).unwrap_or(manifest.bytes_committed),
            None => manifest.bytes_committed,
        };

        let can_refresh = ftp.is_none() && Self::universal_for(&req, Some(&outcome.identity)).can_refresh(&outcome.identity.final_url);
        let profile = crate::source::classify::profile(
            &req.url,
            &outcome,
            fresh_link,
            can_refresh,
            ftp.is_none() && req.page_resolution,
            req.context.has_credentials(),
        );
        tracing::info!(
            kind = profile.kind.as_str(),
            ranges = profile.supports_ranges,
            resume = profile.supports_resume,
            stable_validator = profile.stable_validator,
            temporary = profile.temporary,
            refreshable = profile.can_refresh,
            browser_context = profile.browser_context,
            "source classified"
        );

        let notes = ProbeNotes {
            redirect_chain: outcome.redirect_chain,
            suggested_file_name: outcome.suggested_file_name,
            fresh,
            resolved_for_part,
        };
        // One stream on one adapter for a source found serving two versions a
        // second time (the ladder's second rung): the adapter that answered
        // the probe, first in `clients`. The caller's configuration chose the
        // adapters before the manifest was read, so every other adapter kept a
        // connection of its own and could take part of the one request: two
        // paths again. MultiWAN stays on for every other download, and an
        // adapter never joins a single-connection download later
        // (`apply_interface_update`).
        let clients = if manifest.single_stream { clients.into_iter().take(1).collect() } else { clients };
        let open_counters = Arc::new(Mutex::new(clients.iter().map(|c| c.open_connections()).collect()));
        // The probe's response is the run's first request only where the run
        // reads ranges: never for a file already published, nor on one
        // stream (the run asks for the whole file itself). Nor where the
        // volume cannot hold the rest of the file: the run's reservation is
        // refused as a full disk, and the response is let go now, so no more
        // of its body arrives than it had in flight.
        let part = req.staging.part_path(&req.destination);
        // A sparse partial file has room only for what it allocated (RC2
        // issue 11): the rest is what it needs.
        let needed = crate::disk::left_to_allocate(&part, outcome.identity.size);
        let fits = || crate::disk::free_space(&part).is_none_or(|free| free >= needed);
        let head = head.filter(|_| adopted.is_none() && outcome.range_support.allows_segmentation() && fits());
        // Clients made before this download (the Add dialog's) count in its
        // book from now on, with what they took for it already.
        if let Some(book) = &cfg.client.traffic.0 {
            for c in &clients {
                c.count_in(book);
            }
        }
        Ok(Self {
            tls,
            conn_counter,
            interface_update: Arc::new(Mutex::new(None)),
            open_counters,
            learned: Arc::new(Mutex::new(None)),
            prefix: Arc::new(PrefixWant::default()),
            req,
            // The source once served two versions under one identity and
            // every byte was let go: one stream from then on, one response
            // being one version (IDM-REA feature 1).
            cfg: if manifest.single_stream { SessionConfig { boost: BoostMode::SingleConnection, ..cfg } } else { cfg },
            clients,
            identity: outcome.identity,
            last_modified: outcome.last_modified,
            server_digest: outcome.server_digest,
            range_support: outcome.range_support,
            profile,
            resume,
            manifest,
            restored_bytes,
            user_cancel: Arc::new(AtomicBool::new(false)),
            request_rows: Arc::new(AtomicBool::new(false)),
            discard_on_cancel: Arc::new(AtomicBool::new(false)),
            cancel_wake: Arc::default(),
            live_workers: Arc::new(AtomicU64::new(0)),
            ftp,
            notes,
            adopted,
            damage_rounds: 0,
            verified: BTreeSet::new(),
            openings: BTreeMap::new(),
            seam: Arc::default(),
            head,
            sparse_parts: knobs.sparse,
        })
    }

    /// Handle for cancelling this download from elsewhere.
    pub fn handle(&self) -> SessionHandle {
        SessionHandle {
            cancel: self.user_cancel.clone(),
            discard: self.discard_on_cancel.clone(),
            cancel_wake: self.cancel_wake.clone(),
            live_workers: self.live_workers.clone(),
            open_connections: self.open_counters.clone(),
            interfaces: self.interface_update.clone(),
            learned: self.learned.clone(),
            prefix: self.prefix.clone(),
            request_rows: self.request_rows.clone(),
        }
    }

    /// Cancelled for good, the partial files about to be deleted
    /// ([`SessionHandle::cancel_discard`]): nothing more is made durable.
    fn discarding(&self) -> bool {
        self.user_cancel.load(Ordering::Relaxed) && self.discard_on_cancel.load(Ordering::SeqCst)
    }

    /// Where this download will actually be written.
    ///
    /// Not necessarily the path the caller passed to [`Self::prepare`]: if the
    /// caller allowed it, the origin's `Content-Disposition` may have supplied
    /// a better file name. The directory is always the caller's.
    pub fn destination(&self) -> &std::path::Path {
        &self.req.destination
    }

    pub fn identity(&self) -> &ResourceIdentity {
        &self.identity
    }

    /// Take bytes `0..prefix.len()` of the file, fetched before the download
    /// was confirmed (the Add dialog's prefetch, ENG-017), as downloaded:
    /// written to the part file, synced, and committed in the manifest
    /// before the transfer starts, so no request asks for them again.
    ///
    /// Only for a new download of a file served in ranges whose identity
    /// this session's own probe confirmed is the one the bytes came from:
    /// the same length and the same validator, a strong `ETag` or a date.
    /// Anything else takes nothing (`Ok(0)`), and the bytes are fetched as
    /// if there had been no prefetch.
    pub async fn adopt_prefix(&mut self, prefix: &[u8], size: u64, validator: &Validator) -> Result<u64> {
        let n = prefix.len() as u64;
        let fits = n > 0
            && n <= size
            && self.ftp.is_none()
            && self.adopted.is_none()
            && self.range_support.allows_segmentation()
            && self.manifest.bytes_committed == 0
            && self.identity.size == size
            && self.identity.validator == *validator
            && matches!(validator, Validator::Strong(_) | Validator::LastModified(_));
        let part = self.req.staging.part_path(&self.req.destination);
        if !fits || tokio::fs::try_exists(&part).await.unwrap_or(true) {
            return Ok(0);
        }
        let bytes = prefix.to_vec();
        let at = part.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            if let Some(dir) = at.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir)?;
            }
            // A new file only: never another download's part.
            let mut f = crate::disk::no_follow(std::fs::OpenOptions::new().write(true).create_new(true)).open(&at)?;
            f.write_all(&bytes)?;
            f.sync_all()
        })
        .await
        .map_err(|e| Error::Other(format!("prefix task panicked: {e}")))?
        .map_err(crate::error::storage(0))?;
        let mut done = crate::scheduler::RangeSet::new();
        done.insert(ByteRange::new(0, n));
        self.manifest.set_committed(done);
        // Claimed from the very bytes written, as any write is (ENG-062):
        // checked before publishing like the rest.
        let mut book = crate::integrity::BlockBook::new(size);
        book.record(crate::integrity::claims_of(book.block(), 0, prefix));
        self.manifest.blocks = Some(book.to_record());
        self.resume.save(&self.manifest).await?;
        tracing::info!(bytes = n, "the Add dialog's prefetched prefix is the download's start");
        Ok(n)
    }

    /// Count this download's connections against `origin`: the caller's pool
    /// for the origin the download lands on after redirects (ENG-013). A
    /// caller keys its pools before [`Self::prepare`] knows where an address
    /// leads; two downloads redirected to one host share that host's limit.
    pub fn set_origin_permits(&mut self, origin: Arc<Semaphore>) {
        self.cfg.permits.origin = origin;
        // The probe's response, already flowing, counts against the origin
        // the download landed on, as its workers will (c12): its permit moves
        // there while that origin has room now; otherwise it is let go
        // unread, and the first worker asks again within the cap.
        if self.head.is_some() {
            match self.cfg.permits.origin.clone().try_acquire_owned() {
                Ok(p) => {
                    if let Some(head) = self.head.as_mut() {
                        head.permits.0 = p;
                    }
                }
                Err(_) => self.head = None,
            }
        }
    }

    pub fn range_support(&self) -> RangeSupport {
        self.range_support
    }

    /// What the download's source supports, as observed: see
    /// [`crate::source::classify`].
    pub fn source_profile(&self) -> crate::source::SourceProfile {
        self.profile
    }

    /// The universal resolver for this download: its own address, the page
    /// it came from, what is known of the file, the caller's resolver last.
    fn universal_for(req: &DownloadRequest, identity: Option<&ResourceIdentity>) -> UniversalResolver {
        let name = req.destination.file_name().and_then(|n| n.to_str());
        let others: Vec<&str> = identity.map(|i| i.final_url.as_str()).filter(|u| !u.is_empty()).into_iter().collect();
        UniversalResolver::new(req.url.clone())
            .origin_page(req.context.referer.as_deref())
            .file(name, identity.map(|i| i.size), &others)
            .fallback(req.resolver.clone())
            .pages(req.page_resolution)
            .browser(req.browser_evidence.clone())
    }

    /// Before a resume trusts any of its committed bytes, every committed
    /// block is read and checked against what was written there (ENG-062).
    /// Only bytes a claim still vouches for stay committed: a damaged block,
    /// or committed bytes nothing claims, is fetched again, and only that.
    /// Beside the two sampled windows, never instead of them.
    ///
    /// A manifest without a record this build reads (an earlier build's)
    /// keeps its bytes as it always did, on the sampled check, and the log
    /// says so; its claims are made from the bytes on disk now, so from here
    /// on they are checked like any others. FTP keeps no record and resumes
    /// as before.
    async fn restored_checked(req: &DownloadRequest, mut manifest: ResumeManifest, ftp: bool) -> ResumeManifest {
        if ftp {
            manifest.blocks = None;
            return manifest;
        }
        if manifest.committed.is_empty() {
            return manifest;
        }
        let size = manifest.identity.size;
        let part = req.staging.part_path(&req.destination);
        let committed = manifest.committed.clone();
        let began = Instant::now();
        let Some(book) = manifest.blocks.as_ref().and_then(|b| crate::integrity::BlockBook::from_record(b, size)) else {
            tracing::info!(
                committed = manifest.bytes_committed,
                record = manifest.blocks.is_some(),
                "resume: no block record this build can read (an earlier build's); the bytes on disk are kept as before, on the sampled check, and claimed as they are now"
            );
            let claimed = tokio::task::spawn_blocking(move || crate::integrity::claim_from_disk(&part, &committed, size)).await;
            match claimed {
                Ok(Ok(book)) => manifest.blocks = Some(book.to_record()),
                _ => {
                    tracing::warn!("resume: the part file could not be read to claim it; starting over");
                    manifest.set_committed(crate::scheduler::RangeSet::new());
                    manifest.blocks = None;
                }
            }
            return manifest;
        };
        let checked = tokio::task::spawn_blocking(move || crate::integrity::restore(&part, &committed, &book)).await;
        match checked {
            Ok(Ok(r)) => {
                tracing::info!(
                    checked = r.bytes_read,
                    ms = began.elapsed().as_millis() as u64,
                    damaged = r.damaged.len(),
                    dropped = r.dropped,
                    adopted = r.book.adopted().total_bytes(),
                    "resume: every committed block checked against what was written there"
                );
                note_adopted("resume", r.book.adopted().total_bytes());
                if r.dropped > 0 {
                    tracing::warn!(blocks = r.damaged.len(), bytes = r.dropped, "resume: bytes on disk are not what was written there; only they are fetched again");
                }
                manifest.set_committed(r.committed);
                manifest.blocks = Some(r.book.to_record());
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "resume: the part file could not be read to check it; starting over");
                manifest.set_committed(crate::scheduler::RangeSet::new());
                manifest.blocks = None;
            }
            Err(e) => {
                tracing::warn!(error = %e, "resume: the check of the part file stopped; starting over");
                manifest.set_committed(crate::scheduler::RangeSet::new());
                manifest.blocks = None;
            }
        }
        manifest
    }

    /// Read the finished part file block by block, and check each block
    /// against what was written there (ENG-062): every block but those in
    /// `holding`, which the read beside the transfer checked and nothing has
    /// written since (C1). `damaged` is `None` when every block holds;
    /// otherwise the blocks to fetch again. Bytes no claim covers cannot be
    /// vouched for and are fetched again too. With `digests`, every byte read
    /// is hashed too, in the same read; they come back only when that read was
    /// the whole file, in order (a stream).
    async fn check_before_publish(
        part: &std::path::Path,
        book: &crate::integrity::BlockBook,
        total: u64,
        holding: &crate::scheduler::RangeSet,
        digests: Option<Digests>,
        bound: Bound,
    ) -> Result<PublishCheck> {
        let mut all = crate::scheduler::RangeSet::new();
        if total > 0 {
            all.insert(ByteRange::new(0, total));
        }
        let mut wanted = all.clone();
        for r in holding.iter() {
            wanted.remove(*r);
        }
        let (path, claims) = (part.to_path_buf(), book.clone());
        let began = Instant::now();
        let (checked, digests) = tokio::task::spawn_blocking(move || {
            let (mut digests, mut next, mut in_order) = (digests, 0u64, true);
            // Only the file this run wrote is read (F15).
            let checked = crate::integrity::check_reading_bound(
                &path,
                &claims,
                &wanted,
                &mut |at, bytes| {
                    in_order &= at == next;
                    next = at + bytes.len() as u64;
                    if let Some(d) = digests.as_mut() {
                        d.update(bytes);
                    }
                },
                bound,
            )?;
            Ok::<_, std::io::Error>((checked, digests.filter(|_| in_order && next == total)))
        })
        .await
        .map_err(|e| Error::Other(format!("block check task panicked: {e}")))?
        .map_err(|e| storage_or_replaced(part, "while it was checked", e))?;
        let mut damaged = checked.damaged;
        let mut unclaimed = all;
        for r in checked.good.iter().chain(&damaged).chain(holding.iter()) {
            unclaimed.remove(*r);
        }
        let unclaimed_bytes = unclaimed.total_bytes();
        let block = book.block();
        for r in unclaimed.iter() {
            let (from, to) = (r.start / block * block, r.end.div_ceil(block) * block);
            let span = ByteRange::new(from, to.min(total));
            if !damaged.contains(&span) {
                damaged.push(span);
            }
        }
        damaged.sort_by_key(|r| r.start);
        tracing::info!(
            checked = checked.bytes_read,
            beside = holding.total_bytes(),
            ms = began.elapsed().as_millis() as u64,
            damaged = damaged.len(),
            unclaimed = unclaimed_bytes,
            adopted = book.adopted().total_bytes(),
            "before publishing: every block checked against what was written there"
        );
        note_adopted("before publishing", book.adopted().total_bytes());
        if damaged.is_empty() {
            return Ok(PublishCheck { damaged: None, bytes_read: checked.bytes_read, digests });
        }
        tracing::warn!(blocks = damaged.len(), "before publishing: bytes on disk are not what was written there; only those blocks are fetched again");
        Ok(PublishCheck { damaged: Some(damaged), bytes_read: checked.bytes_read, digests: None })
    }

    /// Bytes recovered from a previous attempt.
    pub fn restored_bytes(&self) -> u64 {
        self.restored_bytes
    }

    /// The ranges recovered from a previous attempt, as `(start, end)`.
    pub fn restored_ranges(&self) -> Vec<(u64, u64)> {
        self.manifest.committed.iter().map(|r| (r.start, r.end)).collect()
    }

    /// Run to completion, reporting progress through `on_progress`.
    pub async fn run<F>(self, on_progress: F) -> Result<DownloadSummary>
    where
        F: FnMut(ProgressSnapshot) + Send + 'static,
    {
        let (mut session, mut on_progress) = (self, on_progress);
        loop {
            match session.run_once(on_progress).await? {
                Ran::Done(summary) => return Ok(*summary),
                // Damaged blocks found before publishing: the same run again
                // over what is left, which is those blocks (ENG-062).
                Ran::Again(s, p) => (session, on_progress) = (*s, p),
            }
        }
    }

    /// One run, to completion or to a check before publishing that found
    /// damaged blocks ([`Ran::Again`]).
    async fn run_once<F>(mut self, mut on_progress: F) -> Result<Ran<F>>
    where
        F: FnMut(ProgressSnapshot) + Send + 'static,
    {
        let started = Instant::now();
        if let Some(finished) = self.adopted.take() {
            return self.already_finished(finished, started).await.map(|s| Ran::Done(Box::new(s)));
        }
        // An origin that cannot serve ranges — or did not say how long the
        // resource is — is one stream from the first byte to the last. It
        // cannot be divided and it cannot be resumed, so it has a path of its
        // own rather than a ledger that would claim otherwise.
        if self.ftp.is_some() {
            return self.run_ftp(started, on_progress).await.map(|s| Ran::Done(Box::new(s)));
        }
        if !self.range_support.allows_segmentation() {
            return self.run_stream(started, on_progress).await;
        }
        let total = self.identity.size;

        // Everything is written to the part file; the destination name only
        // ever holds a finished file.
        let part = self.req.staging.part_path(&self.req.destination);
        let writer = DiskWriter::create_with(&part, total, self.cfg.disk_queue_depth, self.sparse_parts).await?;
        // However this run ends, the file is let go: it is opened for this
        // run alone, and the next one opens it again (C1).
        let _closes = writer.closes_on_drop();

        // Stable job id derived from the manifest, so leases carry the same
        // identity across a resume.
        let job_id = JobId(
            self.manifest
                .download_id
                .bytes()
                .fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64)),
        );
        let mut ledger = ChunkLedger::restore(job_id, total, self.manifest.committed.clone());
        ledger.set_stream_mode(self.cfg.continuous_streams);
        // The claims that came through the resume's check (`restored_checked`),
        // or none: everything this run writes adds its own.
        let book = self.manifest.blocks.as_ref().and_then(|b| crate::integrity::BlockBook::from_record(b, total)).unwrap_or_else(|| crate::integrity::BlockBook::new(total));
        let block = book.block();
        let already = ledger.durable_bytes();

        let limits = self.cfg.limits.sanitised();
        let remaining_at_start = total.saturating_sub(already);
        // What is left is one connection's work: the other adapters would
        // spend longer on their handshakes than the file takes.
        let small = self.cfg.boost == BoostMode::Auto
            && self.cfg.pin_connections.is_none()
            && remaining_at_start < SMALL_FILE_BYTES;
        if small {
            self.clients.truncate(1);
        }
        let mut links = BTreeMap::new();
        let base_uri: Option<http::Uri> = self.identity.final_url.as_str().parse().ok();
        for (i, c) in self.clients.iter().enumerate() {
            let mut st = LinkState::new(self.cfg.throughput_half_life);
            st.set_rejoin_after(self.cfg.link_rejoin_after);
            // A deadline the origin set this address, still in force (an
            // earlier session was told it): this link starts parked.
            if let Some(until) = base_uri.as_ref().and_then(|u| crate::net::deadlines::until(c.interface().id, u, Instant::now())) {
                st.on_throttle(until);
            }
            st.controller = match self.cfg.boost {
                BoostMode::SingleConnection => ConnectionController::fixed(1),
                BoostMode::Auto if self.cfg.pin_connections.is_some() => ConnectionController::fixed(
                    self.cfg.pin_connections.unwrap_or(1).clamp(1, limits.per_interface),
                ),
                BoostMode::Auto => ConnectionController::new(
                    initial_connections_learned(
                        remaining_at_start,
                        // The adapter that answered the probe (first) has
                        // shown it reaches the origin: it starts at the
                        // download's whole size-based level, as it would
                        // alone. The others share it until they deliver.
                        // Split evenly instead, a silent adapter beside a
                        // live one halved the live one's start: measured,
                        // 11 MB less in the first 10 s, and -1.39 s on an
                        // 8 + 1.5 MB/s pair once the split was dropped.
                        if i == 0 { 1 } else { self.clients.len() },
                        self.cfg.start_hints.get(&c.interface().id).copied(),
                        self.cfg.controller.min_segment,
                    ),
                    limits.per_interface,
                    self.cfg.controller,
                ),
            };
            if let Some(level) = held_learned(&self.cfg, c.interface().id) {
                st.controller.seed_learned(level, Instant::now());
            }
            if let Some(&level) = self.cfg.start_unsafe.get(&c.interface().id) {
                // A ceiling only: requests are sized as on the held path,
                // which held an origin that takes twelve at twelve with one
                // request a connection (c18, `learning_sequence`).
                if self.cfg.boost == BoostMode::Auto && self.cfg.pin_connections.is_none() {
                    st.controller.seed_unsafe(level, Instant::now());
                }
            }
            if let Some(&level) = self.cfg.start_ceilings.get(&c.interface().id) {
                if self.cfg.boost == BoostMode::Auto && self.cfg.pin_connections.is_none() {
                    st.controller.seed_ceiling(level, Instant::now());
                }
                // The origin refused an earlier download: it counts requests,
                // so this one's requests are long from the first (economy 2,
                // as after a refusal here; `next_request_size`).
                st.refusals = st.refusals.max(1);
            }
            if let Some(&pace) = self.cfg.start_pace.get(&c.interface().id) {
                // An earlier download found the origin paces requests: this
                // one's are spaced from the first, its climb goes one
                // connection at a time, and its requests are long.
                if let Some(u) = base_uri.as_ref() {
                    crate::net::pacing::seed(c.interface().id, u, pace, Instant::now());
                }
                if self.cfg.boost == BoostMode::Auto && self.cfg.pin_connections.is_none() {
                    st.controller.seed_paced(Instant::now());
                }
                st.refusals = st.refusals.max(1);
            }
            st.remembered_open = remembered_open(&self.cfg, c.interface().id);
            links.insert(c.interface().id, st);
        }
        // Join the origin's coordination, one membership per link, and
        // start within this download's share of a limit already known.
        let mut memberships = BTreeMap::new();
        for (id, st) in links.iter_mut() {
            if let Some(m) = join_origin(&self.cfg, &self.identity.final_url, *id, st) {
                memberships.insert(*id, m);
            }
        }
        // Mirror lanes: each adapter, downloading from each mirror, once the
        // mirror is proven to serve this file. None for what is left to one
        // connection.
        let lanes = if small || self.cfg.boost == BoostMode::SingleConnection || self.manifest.mirrors_refused {
            mirrors::Lanes::none()
        } else {
            mirrors::Lanes::for_request(&self.req)
        };
        let mut lane_links = lanes.links(&self.clients, &self.cfg, remaining_at_start, links.len(), &|iface| {
            let client = Arc::new(InterfaceClient::new(iface, self.tls.clone(), self.cfg.client.clone(), self.conn_counter.clone()));
            self.open_counters.lock().unwrap().push(client.open_connections());
            client
        });
        memberships.extend(mirrors::join_origins(&self.cfg, &lanes, &mut lane_links));
        let lane_clients: Vec<Arc<InterfaceClient>> = lane_links.iter().map(|(c, _)| c.clone()).collect();
        for (c, st) in lane_links {
            links.insert(c.interface().id, st);
        }

        let shared = Arc::new(Shared {
            ledger: Mutex::new(ledger),
            links: Mutex::new(links),
            writer,
            identity: self.identity.clone(),
            last_modified: self.last_modified.clone(),
            ctx: self.req.context.clone(),
            // Every HTTP download can get a network a link of its own: the
            // address followed again, the page it lands on or came from read,
            // the caller's resolver last. Only strong evidence ever asks it
            // (see `refresh_source`); an ordinary server never does.
            resolver: self.ftp.is_none().then(|| Arc::new(Self::universal_for(&self.req, Some(&self.identity)))),
            base_url: Arc::from(self.identity.final_url.as_str()),
            link_urls: Mutex::new(BTreeMap::new()),
            link_lives: Mutex::new(
                LinkLife::of(&self.identity.final_url)
                    .map(|life| self.clients.iter().map(|c| (c.interface().id, life)).collect())
                    .unwrap_or_default(),
            ),
            mirrors: lanes,
            link_validators: Mutex::new(BTreeMap::new()),
            outstanding_hint: AtomicU64::new(remaining_at_start),
            mirror_written: Mutex::new(self.manifest.mirror_written.clone()),
            seam: self.seam.clone(),
            witnesses_on: AtomicBool::new(self.unprotected_identity()),
            witness_budget: AtomicU64::new(witness_budget_for(self.identity.size)),
            witness_bytes: AtomicU64::new(0),
            cut_seams: Mutex::new(BTreeMap::new()),
            starts_checked: self.starts_checked(),
            wrote: Mutex::new(BTreeMap::new()),
            openings: Mutex::new(std::mem::take(&mut self.openings)),
            seam_damage: Mutex::new(Vec::new()),
            seam_witnesses_refused: AtomicBool::new(false),
            seam_tries: Mutex::new(BTreeMap::new()),
            verified: Mutex::new(self.verified.clone()),
            seam_witnesses: AtomicU64::new(0),
            seam_witness_bytes: AtomicU64::new(0),
            window_writers: self.unprotected_identity().then(|| {
                let windows = crate::source::spread_windows(self.identity.size, crate::source::SAMPLE_WINDOW);
                Mutex::new(windows.into_iter().map(|(s, l)| (ByteRange::new(s, s + l), BTreeSet::new())).collect())
            }),
            book: Mutex::new(book),
            block,
            memberships: Mutex::new(memberships),
            cfg: self.cfg.clone(),
            if_range_ignored: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            user_cancel: self.user_cancel.clone(),
            request_rows: self.request_rows.clone(),
            cancel_wake: self.cancel_wake.clone(),
            fatal: Mutex::new(None),
            inconsistent: Mutex::new(None),
            unheld: AtomicBool::new(false),
            digest_checked: self.has_digest(),
            live_workers: self.live_workers.clone(),
            disk_busy_seen: Mutex::new(None),
            peak_connections: AtomicU64::new(0),
            connection_changes: AtomicU64::new(0),
            last_change: Mutex::new(None),
            ninety_percent_at: Mutex::new(None),
            clients: Mutex::new(self.clients.iter().chain(&lane_clients).map(|c| (c.interface().id, c.clone())).collect()),
            all_clients: Mutex::new(self.clients.iter().chain(&lane_clients).cloned().collect()),
            wake: tokio::sync::Notify::new(),
            lease_splits: AtomicU64::new(0),
            tail_steals: AtomicU64::new(0),
            cuts: AtomicU64::new(0),
            started: Instant::now(),
            decisions: Mutex::new(Vec::new()),
            idle_polls: AtomicU64::new(0),
            permit_waits: AtomicU64::new(0),
            pace_waits: AtomicU64::new(0),
            pace_wait_micros: AtomicU64::new(0),
            assign_micros: AtomicU64::new(0),
            assign_count: AtomicU64::new(0),
            assign_worst: AtomicU64::new(0),
            admission: tokio::sync::Notify::new(),
            work_freed: tokio::sync::Notify::new(),
            admission_seen: Mutex::new(Vec::new()),
            stragglers_seen: Mutex::new(BTreeMap::new()),
            transfer: TransferCounters::default(),
            prefix: self.prefix.clone(),
            head: Mutex::new(None),
        });
        // Every place this run resumes from is a seam (B-28): what an earlier
        // run wrote up to it may have ended with a response cut there.
        {
            let written = shared.ledger.lock().unwrap().written().clone();
            let mut seams = shared.cut_seams.lock().unwrap();
            let verified = shared.verified.lock().unwrap();
            for r in written.iter() {
                // The file's end too where starts are checked (B-42): what an
                // earlier run held to compare with the bytes before the last
                // range went with that run.
                if r.end > r.start && (r.end < shared.identity.size || shared.starts_checked) && !verified.contains(&r.end) {
                    seams.insert(r.end, r.start);
                }
            }
        }
        // The probe's response, held open since the probe: the first request
        // of the run, leased before any worker asks.
        if let Some(held) = self.head.take() {
            spread_from_probe(&shared, &held.held);
            stage_head(&shared, held);
        }

        // Segmentation is only legitimate when the origin proved it serves
        // ranges, which is the only way to get here.
        let single_link_reason = if self.cfg.boost == BoostMode::SingleConnection {
            Some("Single connection was chosen for this download".to_string())
        } else if small {
            Some("Small enough that one connection is fastest".to_string())
        } else if self.clients.len() < 2 && lane_clients.is_empty() {
            Some("Only one network adapter is available".to_string())
        } else {
            None
        };

        // The checksums the finished file is checked against, hashed over
        // its gap-free start while it downloads (ENG-063), and its blocks
        // checked against what was written there in the same read (ENG-062):
        // one read for both, for every download.
        let blocks = BlockSource {
            block: shared.block,
            claims: {
                let shared = Arc::downgrade(&shared);
                Box::new(move |i| shared.upgrade().map(|s| s.book.lock().unwrap().claims_in(i)).unwrap_or_default())
            },
        };
        let mut hasher = PrefixHasher::start(
            part.clone(),
            total,
            checked_algorithms(&self.req, self.server_digest.as_ref()),
            shared.writer.write_watch(),
            {
                let prefix = self.prefix.clone();
                move || prefix.written.load(Ordering::Relaxed)
            },
            Some(blocks),
        );

        let (checkpoints, completed_at) = self.run_segmented(shared.clone(), &mut on_progress, single_link_reason.clone())
            .await?;
        // The last byte committed; finishing work is timed from here (RC2
        // issue 11). Seen in the loop, or at the latest now.
        let transfer_end = completed_at.unwrap_or_else(Instant::now);

        // A finished download and a paused one both come this way; only the
        // first goes on to a summary. Kept for the caller either way.
        {
            let links = shared.links.lock().unwrap();
            *self.learned.lock().unwrap() = Some(SessionLearning {
                // An adapter's own: a mirror's level says nothing about the
                // adapter's next download.
                levels: links.iter().filter(|(id, _)| !id.is_mirror()).filter_map(|(id, s)| Some((*id, s.controller.learned()?))).collect(),
                // A mirror lane's refusal is another host's answer, not this
                // origin's (76: it would hold the origin's next download).
                throttled: links.iter().any(|(id, s)| !id.is_mirror() && s.throttle_events > 0),
                pace: link_paces(links.keys(), &self.identity.final_url),
            });
        }

        let fatal = shared.fatal.lock().unwrap().take();
        let mixed = shared.inconsistent.lock().unwrap().take();
        if let Some(why) = mixed {
            // Two versions under one identity, seen while the download ran (a
            // boundary witness): every byte goes, as at publish — whatever
            // other fatal error came first. A user's cancel stays the answer.
            let _ = shared.writer.close().await;
            let rolled = self.let_every_byte_go(&shared, why).await;
            return Err(match fatal {
                Some(Error::Cancelled) => Error::Cancelled,
                _ => rolled,
            });
        }
        if let Some(e) = fatal {
            let _ = shared.writer.close().await;
            return Err(e);
        }

        // Completion is decided by the ledger, not by which flags are set. A
        // download that finished on its last chunk and one that was cancelled
        // look identical in the stop flag; only the ledger knows the truth.
        let complete = shared.ledger.lock().unwrap().is_complete();
        // A cancel whose files are deleted next (`SessionHandle::cancel_discard`,
        // RC2 issue 11 stop latency): nothing is made durable, neither the
        // sync below nor the checkpoint, and the file is let go unsynced.
        // Only short of the end: a complete download is published, synced.
        if !complete && self.discarding() {
            if let Some(h) = hasher.take() {
                h.stop().await;
            }
            let _ = shared.writer.release().await;
            return Err(Error::Cancelled);
        }

        // Everything the workers produced must be on the platter before any
        // claim is made about it.
        shared.writer.sync().await?;
        if let Some(err) = shared.writer.failure().await {
            return Err(Error::Integrity(format!("disk writer failed: {err}")));
        }

        if !complete {
            // Paused, or failed: the next run hashes from byte 0 again.
            if let Some(h) = hasher.take() {
                h.stop().await;
            }
            self.checkpoint(&shared).await?;
            // The next run opens the file again, and may start before
            // whatever still holds this run lets go of it (C1).
            let _ = shared.writer.close().await;
            if self.user_cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let missing = total.saturating_sub(shared.ledger.lock().unwrap().written_bytes());

            // Refusals benched the links while an origin's `Retry-After` is
            // still running: the attempt ends, and the wait goes with it, so
            // the next attempt does not ask before the origin said it may
            // (N-NET-06). The longest wait still running: any earlier and one
            // of the links would ask under its own.
            let now = Instant::now();
            let throttled = shared
                .links
                .lock()
                .unwrap()
                .values()
                .filter_map(|s| s.throttled_until.filter(|t| *t > now).map(|t| (t - now, s.last_status)))
                .max_by_key(|(wait, _)| *wait);
            if let Some((wait, status)) = throttled {
                return Err(Error::ThrottledTooLong {
                    status: status.filter(|s| matches!(s, 429 | 503)).unwrap_or(503),
                    // Whole seconds, rounded up: the app retry waits in seconds.
                    retry_after: Duration::from_secs(wait.as_secs() + u64::from(wait.subsec_nanos() > 0)),
                });
            }

            // Say *why* it stopped. An incomplete download almost always ends
            // because every link failed, and reporting only "N bytes missing"
            // sends the user looking at their disk when the real story is on
            // the network. Surface the per-link errors instead.
            let link_errors: Vec<String> = {
                let links = shared.links.lock().unwrap();
                shared
                    .clients
                    .lock()
                    .unwrap()
                    .values()
                    .filter_map(|c| {
                        let id = c.interface().id;
                        let st = links.get(&id)?;
                        let name = match id.lane {
                            0 => c.interface().name.clone(),
                            k => format!("{} (mirror {k})", c.interface().name),
                        };
                        st.last_error.as_ref().map(|e| format!("{name}: {e}"))
                    })
                    .collect()
            };
            if !link_errors.is_empty() {
                let (failure, status, resolve) = dominant_link_failure(&shared.links.lock().unwrap());
                return Err(Error::EveryLinkFailed {
                    failure,
                    status,
                    resolve,
                    detail: format!("download stopped with {missing} of {total} bytes outstanding; every link failed — {}", link_errors.join("; ")),
                });
            }
            return Err(Error::Integrity(format!(
                "download ended with {missing} bytes never committed"
            )));
        }

        shared.writer.close().await?;
        // From the first write to the rename no other program can write the
        // file (C1): the writer's handle shared no writing, and the guard
        // takes over at its close. Without both, nothing read beside the
        // transfer is trusted for the blocks.
        let guard = if shared.writer.guarded() {
            let p = part.clone();
            tokio::task::spawn_blocking(move || crate::disk::open_guard(&p)).await.ok().flatten()
        } else {
            None
        };
        if shared.writer.guarded() && guard.is_none() {
            tracing::info!("the part file could not be guarded after its writer closed; every block is checked again before publishing");
        }
        // The file that is checked, verified and published is the file this
        // run wrote (F15): the writer's own, the guard's, and the one at the
        // part path are one file, or nothing is published.
        let bound = bind_part(&part, shared.writer.identity(), guard.as_ref())?;

        // The read beside the transfer reads what is left, and gives the
        // digests (ENG-063) and the blocks it checked (ENG-062): one read for
        // both. What the hasher read while the file downloaded is used unless
        // a write landed in it; otherwise the whole file is hashed again, as
        // it always was.
        let finishing = Instant::now();
        let (digests, beside) = match hasher.take() {
            Some(h) => {
                let f = h.finish().await;
                (f.digests, Some(f.beside))
            }
            None => (None, None),
        };
        let hashed_beside = digests.is_some();
        let (pre, fallback) = match digests {
            Some(Ok(d)) => {
                tracing::info!(during_transfer = d.during_transfer, at_completion = d.at_completion, "the file's checksums were hashed while it downloaded");
                (Some(d), None)
            }
            Some(Err(f)) => {
                tracing::info!(reason = f.reason(), "the file's checksums are hashed again over the whole file");
                (None, Some(f.reason()))
            }
            None => (None, None),
        };

        // Every block not checked so, read once more and checked against
        // what was written there before the file can take its name
        // (ENG-062): blocks written again after the read passed them, blocks
        // whose claims changed since, and all of them when the file was not
        // guarded. A damaged block is fetched again, and only it.
        let book = shared.book.lock().unwrap().clone();
        let holding = match (&guard, &beside) {
            (Some(_), Some(b)) => b.holding(|i| book.claims_in(i)),
            _ => crate::scheduler::RangeSet::new(),
        };
        let mut checked = Self::check_before_publish(&part, &book, total, &holding, None, bound).await?;
        // The bytes before every cut, compared with the origin's (B-28):
        // what seam witnesses found, and the seams none reached.
        let seams = match self.check_seams(&shared, &part, total).await {
            Ok(mut c) => match check_openings(&shared, &mut c.damage, checked.damaged.as_deref().unwrap_or_default()).await {
                Ok(()) => c,
                Err(Error::InconsistentSource(why)) => return Err(self.let_every_byte_go(&shared, why).await),
                Err(e) => return Err(e),
            },
            Err(Error::InconsistentSource(why)) => return Err(self.let_every_byte_go(&shared, why).await),
            Err(e) => return Err(e),
        };
        let (seam_checks, seam_check_bytes, seam_unverified) = (seams.checks, seams.check_bytes, seams.unverified);
        let seam_damage = seams.damage;
        let from_seams = !seam_damage.is_empty();
        if from_seams {
            let block = book.block().max(1);
            let mut d = checked.damaged.take().unwrap_or_default();
            for r in seam_damage {
                d.push(ByteRange::new(r.start / block * block, r.end.div_ceil(block).saturating_mul(block).min(total)));
            }
            checked.damaged = Some(d);
            checked.digests = None;
        }
        if let Some(damaged) = checked.damaged {
            if self.damage_rounds >= MAX_DAMAGE_ROUNDS {
                return Err(Error::Integrity(if from_seams {
                    format!(
                        "bytes received before a broken connection were not the server's, in {} places, after {} rounds of fetching them again: something on the way damages this download",
                        damaged.len(),
                        self.damage_rounds
                    )
                } else {
                    format!(
                        "bytes on disk changed after they were written, in {} blocks, after {} rounds of fetching them again: the disk may be failing",
                        damaged.len(),
                        self.damage_rounds
                    )
                }));
            }
            let mut kept = crate::scheduler::RangeSet::new();
            kept.insert(ByteRange::new(0, total));
            let mut book = book;
            for r in &damaged {
                kept.remove(*r);
                book.forget(*r);
            }
            // What is still to compare goes with the next run; with nothing
            // left, every range up to the file's end was held to its start.
            // A range that is itself fetched again brings its own.
            self.openings = std::mem::take(&mut *shared.openings.lock().unwrap());
            self.openings.retain(|b, _| !damaged.iter().any(|r| r.start <= *b && *b < r.end));
            if shared.starts_checked && self.openings.is_empty() {
                shared.verified.lock().unwrap().insert(total);
            }
            // What matched stays matched in the next run, but next to bytes
            // it fetches again.
            self.verified = shared
                .verified
                .lock()
                .unwrap()
                .iter()
                .copied()
                .filter(|b| !damaged.iter().any(|r| r.start <= *b && b.saturating_sub(WITNESS_BYTES) < r.end))
                .collect();
            // What mirrors wrote stays known as theirs; the written journal
            // still counts the damaged blocks as written, so it goes.
            self.manifest.mirror_written = shared.mirror_written.lock().unwrap().clone();
            drop(shared);
            self.manifest.set_committed(kept);
            self.manifest.blocks = Some(book.to_record());
            self.resume.discard_written().await;
            self.resume.save(&self.manifest).await?;
            self.damage_rounds += 1;
            self.restored_bytes = self.manifest.bytes_committed;
            // The digests made in this run included the damaged blocks: the
            // next run hashes from byte 0 again (ENG-063).
            return Ok(Ran::Again(Box::new(self), on_progress));
        }
        // One version of the file, not two under one identity (IDM-REA
        // feature 1): what was received twice at seams, and for a download
        // nothing else can tell versions apart in, a spread fetched again.
        let (seam_bytes, spread) = match self.check_one_version(&shared, &part, total).await {
            Ok(c) => c,
            Err(why) => return Err(self.let_every_byte_go(&shared, why).await),
        };
        if self.user_cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let (spread_bytes, consistency) = match spread {
            SpreadOutcome::Same(bytes) => (bytes, Consistency::Sampled),
            SpreadOutcome::Unverifiable(why) => (0, Consistency::Unverified(why)),
            SpreadOutcome::NotNeeded if self.sampled_as_unprotected(&shared) => (0, Consistency::OneResponse),
            SpreadOutcome::NotNeeded => (0, Consistency::ValidatorHeld),
        };
        let mut integrity = IntegrityReport {
            checked_beside: holding.total_bytes(),
            read_at_publish: checked.bytes_read,
            guarded: guard.is_some(),
            seam_bytes,
            spread_bytes,
            witness_bytes: shared.witness_bytes.load(Ordering::Relaxed),
            seam_witnesses: shared.seam_witnesses.load(Ordering::Relaxed),
            seam_witness_bytes: shared.seam_witness_bytes.load(Ordering::Relaxed),
            seam_checks,
            seam_check_bytes,
            // A seam nothing could compare says so, whatever else held.
            consistency: match seam_unverified {
                Some(why) => Consistency::Unverified(why),
                None => consistency,
            },
        };

        let Verified { sha256, by: verified_by, mut report } = match verify_part(&part, &self.req, self.server_digest.as_ref(), pre.as_ref(), bound).await {
            Ok(v) => v,
            Err(e) => return Err(self.let_mirrors_go(&shared, e).await),
        };
        if self.has_digest() {
            integrity.consistency = Consistency::DigestVerified;
        }
        report.fallback = fallback;
        if hashed_beside {
            report.completion = finishing.elapsed();
        }

        // Only now does the file take its name. The manifest goes after: a
        // crash in between leaves a finished file and a manifest saying which
        // file it is, which the next attempt adopts at once (ENG-061).
        if self.req.publish_gate.is_some() {
            // Every byte is in: while it waits for the dialog it is no
            // download sharing its origins with others.
            shared.memberships.lock().unwrap().clear();
        }
        let gate_reached = Instant::now();
        let Some(destination) = publish_gate::destination(&self.req, &self.user_cancel).await else {
            return Err(Error::Cancelled);
        };
        // The wait for the Add window's decision is the user's, not the
        // download's finishing work (review D3).
        let held = if self.req.publish_gate.is_some() { gate_reached.elapsed() } else { Duration::ZERO };
        record_published(&self.resume, &mut self.manifest, &self.req.destination, &part, Some(self.identity.size), bound).await?;
        let finished = finalize(&self.req, destination, bound, &self.resume, &self.manifest).await?;
        // The file has its name: others may write it now.
        drop(guard);
        self.clear_receipt().await?;

        // Read under one lock, outside the literal below: two `lock()`
        // temporaries in one struct expression live to its end, and the
        // second deadlocks on the first.
        let (connections_opened, requests, retired_idle, retired_aged, (cuts_measured, cut_measured_bytes)) = {
            let clients = shared.all_clients.lock().unwrap();
            (
                clients.iter().map(|c| c.connections_opened()).sum(),
                clients.iter().map(|c| c.requests_sent()).sum(),
                clients.iter().map(|c| c.retired_idle()).sum(),
                clients.iter().map(|c| c.retired_aged()).sum(),
                clients.iter().map(|c| c.cut_overshoot()).fold((0, 0), |(n, b), (cn, cb)| (n + cn, b + cb)),
            )
        };
        let mut wire = shared.wire();
        wire.cuts_measured = cuts_measured;
        wire.cut_measured_bytes = cut_measured_bytes;
        let (per_interface_bytes, boost_report) = {
            let links = shared.links.lock().unwrap();
            // Per adapter, its mirror lanes included: what each network
            // carried. What each source delivered is `per_source_bytes`.
            let mut per: BTreeMap<InterfaceId, u64> = BTreeMap::new();
            for (id, s) in links.iter() {
                *per.entry(id.adapter()).or_default() += s.bytes_committed;
            }
            let received: u64 = links.values().map(|s| s.bytes_received).sum();
            let committed: u64 = links.values().map(|s| s.bytes_committed).sum();
            let report = BoostReport {
                mode: self.cfg.boost,
                peak_connections: shared.peak_connections.load(Ordering::Relaxed) as usize,
                connection_changes: shared.connection_changes.load(Ordering::Relaxed),
                redundant_bytes: received.saturating_sub(committed),
                wire,
                errors: links.values().map(|s| s.total_errors).sum(),
                unanswered: links.values().map(|s| s.unanswered).sum(),
                throttle_events: links.values().map(|s| s.throttle_events).sum(),
                tail: shared
                    .ninety_percent_at
                    .lock()
                    .unwrap()
                    .map(|t| t.elapsed()),
                connections_opened,
                requests,
                learned: links.iter().filter(|(id, _)| !id.is_mirror()).filter_map(|(id, s)| Some((*id, s.controller.learned()?))).collect(),
                decisions: shared.decisions.lock().unwrap().clone(),
                flight: links.iter().map(|(id, s)| (*id, s.controller.flight())).collect(),
                idle_polls: shared.idle_polls.load(Ordering::Relaxed),
                permit_waits: shared.permit_waits.load(Ordering::Relaxed),
                pace_waits: shared.pace_waits.load(Ordering::Relaxed),
                pace_wait_total: Duration::from_micros(shared.pace_wait_micros.load(Ordering::Relaxed)),
                rate_refusals: links.values().map(|s| s.rate_refusals).sum(),
                conn_refusals: links.values().map(|s| s.conn_refusals).sum(),
                cooldown_refusals: links.values().map(|s| s.cooldown_refusals).sum(),
                pace: link_paces(links.keys(), &self.identity.final_url),
                assignment_mean: Duration::from_micros(
                    shared.assign_micros.load(Ordering::Relaxed) / shared.assign_count.load(Ordering::Relaxed).max(1),
                ),
                assignment_worst: Duration::from_micros(shared.assign_worst.load(Ordering::Relaxed)),
                transfer: TransferReport {
                    retired_idle,
                    retired_aged,
                    ..shared.transfer.report(self.cfg.continuous_streams)
                },
            };
            (per, report)
        };
        // One reading for the log and the summary: a reading restarts the
        // per-reading worst write.
        let disk = shared.writer.timing();
        let elapsed_at_summary = started.elapsed();
        let transfer = transfer_end.saturating_duration_since(started);
        let finishing = elapsed_at_summary.saturating_sub(transfer).saturating_sub(held);
        log_download_summary(total, elapsed_at_summary, transfer, finishing, &boost_report, disk, shared.writer.sparse());
        let used_interfaces: Vec<String> =
            shared.clients.lock().unwrap().values().filter(|c| !c.interface().id.is_mirror()).map(|c| c.interface().name.clone()).collect();
        let per_source_bytes = {
            let mut per: BTreeMap<u16, u64> = BTreeMap::new();
            for (id, s) in shared.links.lock().unwrap().iter() {
                *per.entry(id.lane).or_default() += s.bytes_committed;
            }
            per
        };

        Ok(Ran::Done(Box::new(DownloadSummary {
            destination: finished,
            total_bytes: total,
            elapsed: started.elapsed(),
            per_interface_bytes,
            per_source_bytes,
            sha256,
            verified_by,
            range_support: self.range_support,
            used_interfaces,
            single_link_reason: if already == total { None } else { single_link_reason },
            boost: boost_report,
            checkpoints,
            verify: report,
            integrity,
            transfer_ms: transfer.as_millis() as u64,
            finishing_ms: finishing.as_millis() as u64,
            held_ms: held.as_millis() as u64,
            disk,
        })))
    }

    async fn run_segmented<F>(
        &self,
        shared: Arc<Shared>,
        on_progress: &mut F,
        fallback_reason: Option<String>,
    ) -> Result<(CheckpointStats, Option<Instant>)>
    where
        F: FnMut(ProgressSnapshot) + Send + 'static,
    {
        let mut stats = CheckpointStats::default();
        let mut manifest = self.manifest.clone();
        // A new download's manifest exists from its first byte, so the
        // journal has something to add to and the name is seen as taken.
        if !self.resume.manifest_path().exists() {
            self.save_checkpoint(&shared, &mut manifest).await?;
            stats.durable += 1;
        }
        let boot = if shared.cfg.written_journal { BootStamp::current() } else { None };
        let mut workers = Workers::new(shared.clone());
        let tasks = &mut workers.tasks;
        // A preview asked for before the run: its first requests go there.
        prefix_step(&shared);
        for client in &self.clients {
            spawn_workers(&shared, client, 0, tasks);
        }
        // Mirror lanes: their workers wait until their mirror is proven.
        let lanes: Vec<Arc<InterfaceClient>> =
            shared.clients.lock().unwrap().values().filter(|c| c.interface().id.is_mirror()).cloned().collect();
        for client in lanes {
            spawn_workers(&shared, &client, 0, tasks);
            tokio::spawn(mirrors::join_mirror(shared.clone(), client));
        }

        // Checkpoint + telemetry loop, driven here so the workers stay simple.
        let mut collector = TelemetryCollector::new(shared.cfg.telemetry_interval);
        let mut last_checkpoint = Instant::now();
        let mut durable_at_bytes = shared.ledger.lock().unwrap().written_bytes();
        let mut journal_at_bytes = durable_at_bytes;
        let mut next_tick = tokio::time::Instant::now() + shared.cfg.telemetry_interval;
        let journal_every = shared.cfg.journal_interval.max(Duration::from_millis(10));
        let mut next_journal = tokio::time::Instant::now() + journal_every;
        // When the ledger was first seen complete: the last byte committed
        // (RC2 issue 11, `DownloadSummary::transfer_ms`). A worker's last
        // commit wakes this loop, so it is seen at once, not a tick later.
        let mut completed_at: Option<Instant> = None;
        // The durable checkpoint in flight, if one is (RC2 issue 11 F2b),
        // and the bytes committed when it was asked for. It runs beside the
        // loop, never inside it: its sync holds the disk writer, and with
        // it every worker's next write, for as long as the device takes
        // (seconds on a 5,400 rpm disk), but no longer the ticks, the
        // progress the user sees, or the controller. At most one: a
        // checkpoint due while one runs is left to the next time one is due.
        let mut in_flight: Option<(CheckpointRun<'_>, u64)> = None;
        // What a sync costs on this disk, from the periodic checkpoints'
        // (RC2 issue 11 stop latency): with the flush budget, it decides
        // when the next is due where the interval would leave a stop more
        // to flush than the budget.
        let mut flush_cost = FlushCost::default();

        loop {
            // The tick keeps its cadence; a wake only ends the wait early
            // when there is something to end, so the controller is never
            // ticked off-cadence by a worker coming and going. The journal
            // has a timer of its own and does nothing else.
            enum Woke {
                Tick,
                Worker,
                Journal,
                Prefix,
                Checkpoint((Result<Option<SyncSample>>, ResumeManifest, Duration)),
            }
            let woke = tokio::select! {
                _ = tokio::time::sleep_until(next_tick) => Woke::Tick,
                _ = shared.wake.notified() => Woke::Worker,
                // A user's Pause or cancel: at once, not at the next tick (77).
                _ = shared.cancel_wake.supervisor.notified() => Woke::Worker,
                _ = tokio::time::sleep_until(next_journal), if boot.is_some() => Woke::Journal,
                _ = shared.prefix.asked.notified() => Woke::Prefix,
                done = async { (&mut in_flight.as_mut().expect("polled only while one runs").0).await }, if in_flight.is_some() => Woke::Checkpoint(done),
            };
            if let Woke::Checkpoint((saved, written_manifest, took)) = woke {
                let (_, asked_at) = in_flight.take().expect("it was running");
                // The manifest as that checkpoint saved it; the journal
                // sets its own claims before each of its saves.
                manifest = written_manifest;
                stats.busy_micros += took.as_micros() as u64;
                let sample = saved?;
                stats.durable += 1;
                if let Some(sample) = sample {
                    flush_cost.note(sample);
                }
                durable_at_bytes = durable_at_bytes.max(asked_at);
                journal_at_bytes = journal_at_bytes.max(asked_at);
                continue;
            }
            // A preview's start of the file: made room for the moment it is
            // asked for, and seen the moment it is written (a worker wakes
            // this loop), not a tick later.
            prefix_step(&shared);
            if let Woke::Prefix = woke {
                continue;
            }
            if let (Woke::Journal, Some(boot)) = (&woke, boot) {
                next_journal = tokio::time::Instant::now() + journal_every;
                let written = {
                    let l = shared.ledger.lock().unwrap();
                    (l.written_bytes() >= journal_at_bytes.saturating_add(JOURNAL_MIN_STEP)).then(|| l.written().clone())
                }
                // Nothing more is recorded once two versions were seen.
                .filter(|_| shared.inconsistent.lock().unwrap().is_none());
                if let Some(written) = written {
                    let began = Instant::now();
                    // After `written`: every byte in it has its claim here.
                    manifest.blocks = Some(shared.book.lock().unwrap().to_record());
                    let mirrored = shared.mirror_written.lock().unwrap().clone();
                    // Only ever extra progress: a failed save costs nothing but it.
                    match self.resume.save_written_from(&manifest, &written, &mirrored, boot).await {
                        Ok(()) => stats.journal += 1,
                        Err(e) => tracing::debug!(error = %e, "could not save the written journal"),
                    }
                    stats.busy_micros += began.elapsed().as_micros() as u64;
                    journal_at_bytes = written.total_bytes();
                }
                continue;
            }
            if let Woke::Worker = woke {
                let finished = shared.ledger.lock().unwrap().is_complete()
                    || shared.is_stopping()
                    || tasks.iter().all(|t| t.is_finished());
                if !finished {
                    continue;
                }
            } else {
                next_tick = next_tick_after(next_tick, tokio::time::Instant::now(), shared.cfg.telemetry_interval);
            }
            let now = Instant::now();
            // Two versions found at a moment a test chooses (a checkpoint's
            // sync held), recorded as a worker records a boundary witness's.
            #[cfg(feature = "test-session-hooks")]
            if test_hooks::two_versions_seen(shared.writer.path()) {
                let why = "two versions of the file (test seam)".to_string();
                shared.inconsistent.lock().unwrap().get_or_insert_with(|| why.clone());
                shared.set_fatal(Error::InconsistentSource(why));
            }

            // A user's Pause or cancel: this tick is the run's last (77),
            // woken at the cancel itself (`CancelWake`), no longer up to a
            // tick after it. The controller still hears what the origin
            // answered before it (a refusal and its `Retry-After` are kept
            // for the next download), over a window the stopping workers
            // have not yet thinned; nothing more is asked for (a refresh, a
            // mirror's recheck).
            let cancelled = self.user_cancel.load(Ordering::Relaxed);
            boost_tick(&shared, now);
            if !cancelled {
                // An adapter update can start a lane and its mirror's probe:
                // not after a Pause (77 review).
                self.apply_interface_update(&shared, tasks);
                refresh_ahead_due(&shared, now);
                mirrors::recheck_due(&shared, now);
            }

            // The per-request rows only while a window shows them (RC2 issue
            // 10): read under the lock this tick takes anyway, never across
            // an await.
            let want_rows = shared.request_rows.load(Ordering::Relaxed);
            let (committed, complete, leases, segments, range_map, requests) = {
                let l = shared.ledger.lock().unwrap();
                let map = crate::telemetry::RangeMap::of(shared.identity.size, l.written(), l.leases().map(|x| x.range.start + x.received));
                let requests = if want_rows { request_rows(&l, now) } else { Vec::new() };
                (l.written_bytes(), l.is_complete(), collect_leases(&l), l.leases().count(), map, requests)
            };
            if complete && completed_at.is_none() {
                completed_at = Some(now);
            }
            if committed.saturating_mul(10) >= shared.identity.size.saturating_mul(9) {
                let mut n = shared.ninety_percent_at.lock().unwrap();
                if n.is_none() {
                    *n = Some(now);
                }
            }

            let mut snapshot = collector.snapshot(
                now,
                shared.identity.size,
                committed,
                link_telemetry(&shared, &leases),
                fallback_reason.clone(),
            );
            snapshot.boost = boost_snapshot(&shared, &snapshot, segments, true);
            snapshot.range_map = range_map;
            snapshot.sources = mirrors::source_telemetry(&shared, &leases);
            snapshot.requests = requests;
            on_progress(snapshot);

            // A cancelled run saves its checkpoint once the workers are gone.
            // Started here and left running (F2b): the next ticks go on
            // while it syncs. Its sync covers what was written before it was
            // asked for, and only that is promised (`sync_durable`).
            let durable_due = !cancelled
                && checkpoint_due(&shared.cfg, now.duration_since(last_checkpoint), committed.saturating_sub(durable_at_bytes), &flush_cost);
            if durable_due && in_flight.is_some() {
                // Never two at once: this one is left to the next time a
                // checkpoint is due once that one is done.
                stats.skipped += 1;
            } else if durable_due {
                last_checkpoint = now;
                in_flight = Some((self.checkpoint_run(&shared, manifest.clone()), committed));
            }

            if complete || shared.is_stopping() {
                break;
            }
            if tasks.iter().all(|t| t.is_finished()) {
                break;
            }
            // Every link offline at once: there is nobody to carry a rejoin
            // attempt's evidence and nothing to wait for, so the download
            // ends and reports every link's failure — as it did before links
            // could rejoin. Rejoin only ever helps a download that a surviving
            // link is keeping alive.
            // An excluded link counts as gone: if the user took every adapter
            // away, nothing may carry the rest.
            // A link parked under a Retry-After longer than a session waits
            // (it parked because another link carried the file) can carry
            // nothing either once the others are gone: the attempt ends and
            // reports its remaining wait, for the retry layer to honour.
            let all_offline = {
                let links = shared.links.lock().unwrap();
                let now = Instant::now();
                !links.is_empty()
                    && links.values().all(|s| {
                        matches!(s.health, LinkHealth::Offline | LinkHealth::Excluded)
                            || s.throttled_until.is_some_and(|t| t.saturating_duration_since(now) > MAX_AUTO_THROTTLE_WAIT)
                    })
            };
            if all_offline {
                break;
            }
        }

        // Tell the workers to wind down. This is not a cancellation: the caller
        // decides what happened by looking at the ledger, below.
        shared.stop_workers();
        // A checkpoint still running ends before anything else is recorded
        // (F2b): its sync and then its manifest, before the final
        // checkpoint's, so a later manifest is never overwritten by an
        // earlier one, and none names bytes its own sync did not cover.
        // Waited for beside the workers, whose last writes may queue behind
        // its sync.
        let running = in_flight.take();
        let (_, finished) = tokio::join!(shut_down_workers(std::mem::take(tasks)), async move {
            match running {
                Some((run, asked_at)) => Some((run.await, asked_at)),
                None => None,
            }
        });
        if let Some(((saved, written_manifest, took), _)) = finished {
            manifest = written_manifest;
            stats.busy_micros += took.as_micros() as u64;
            saved?;
            stats.durable += 1;
        }
        // A user's Pause or cancel: the workers have let their responses go,
        // which over HTTP/2 only resets each stream on a connection that
        // stays open until the session is dropped, with what the origin had
        // already written still arriving. Its connections close now (c17),
        // their sockets reset (77). After the workers, never before: a
        // response still being read would end in an error, counted against
        // the link and its level.
        if self.user_cancel.load(Ordering::Relaxed) {
            let closed: usize = shared.all_clients.lock().unwrap().iter().map(|c| c.close_connections()).sum();
            tracing::debug!(closed, "cancelled: the download's connections closed");
        }
        // How much of the start is written, once more: the loop may have
        // said so just before the last writes landed and then seen the
        // download complete. Only ever more ([`SessionHandle::written_prefix`]).
        let have = shared.ledger.lock().unwrap().written_prefix();
        shared.prefix.written.fetch_max(have, Ordering::Relaxed);
        // Final checkpoint so an abrupt exit right after this still resumes.
        // Not for a cancel whose files are deleted next
        // (`SessionHandle::cancel_discard`, RC2 issue 11 stop latency): its
        // sync would flush, on a slow disk for seconds, what nobody reads.
        // The checkpoint in flight was still waited for, above.
        if self.discarding() && !shared.ledger.lock().unwrap().is_complete() {
            return Ok((stats, completed_at));
        }
        let began = Instant::now();
        self.save_checkpoint(&shared, &mut manifest).await?;
        stats.durable += 1;
        stats.busy_micros += began.elapsed().as_micros() as u64;
        Ok((stats, completed_at))
    }

    /// Apply the adapter list last pushed through
    /// [`SessionHandle::set_interfaces`]. See there for what each change does.
    fn apply_interface_update(&self, shared: &Arc<Shared>, tasks: &mut Vec<tokio::task::JoinHandle<()>>) {
        let Some(update) = self.interface_update.lock().unwrap().take() else {
            return;
        };
        let allowed: BTreeMap<InterfaceId, Arc<NetInterface>> = update.into_iter().map(|i| (i.id, i)).collect();
        let remaining = shared.ledger.lock().unwrap().outstanding_bytes();
        // Joining costs a handshake and a probe of its own; not worth it for
        // the last megabytes, and never for a single-connection download.
        let may_join = shared.cfg.boost == BoostMode::Auto && remaining >= SMALL_FILE_BYTES;
        let limits = shared.cfg.limits.sanitised();
        let new_client = |iface: &Arc<NetInterface>| {
            let client = Arc::new(InterfaceClient::new(
                iface.clone(),
                self.tls.clone(),
                shared.cfg.client.clone(),
                self.conn_counter.clone(),
            ));
            self.open_counters.lock().unwrap().push(client.open_connections());
            shared.all_clients.lock().unwrap().push(client.clone());
            client
        };
        let mut start: Vec<(Arc<InterfaceClient>, u64)> = Vec::new();
        let mut lanes_back: Vec<(Arc<InterfaceClient>, u64)> = Vec::new();
        {
            let mut clients = shared.clients.lock().unwrap();
            let mut links = shared.links.lock().unwrap();
            for (id, st) in links.iter_mut() {
                if !allowed.contains_key(&id.adapter()) && st.health != LinkHealth::Excluded {
                    tracing::info!(iface = %id, "adapter taken out of the download");
                    st.exclude("not allowed for this download any more");
                }
            }
            for (id, iface) in &allowed {
                match links.get_mut(id) {
                    Some(st) => {
                        let moved = clients
                            .get(id)
                            .is_none_or(|c| c.interface().ipv4 != iface.ipv4 || c.interface().ipv6 != iface.ipv6);
                        if moved || st.health == LinkHealth::Excluded {
                            // Sockets bound to an address the adapter no longer
                            // has are worthless; the same address keeps its pool.
                            let client = match clients.get(id) {
                                Some(c) if !moved => c.clone(),
                                _ => new_client(iface),
                            };
                            tracing::info!(iface = %id, moved, "adapter (re)admitted to the download");
                            clients.insert(*id, client.clone());
                            st.readmit();
                            start.push((client, st.epoch));
                        }
                    }
                    None if may_join => {
                        tracing::info!(iface = %id, "adapter joined the download");
                        let client = new_client(iface);
                        let mut st = LinkState::new(shared.cfg.throughput_half_life);
                        st.set_rejoin_after(shared.cfg.link_rejoin_after);
                        st.controller = ConnectionController::new(
                            initial_connections_learned(
                                remaining,
                                allowed.len(),
                                shared.cfg.start_hints.get(id).copied(),
                                shared.cfg.controller.min_segment,
                            ),
                            limits.per_interface,
                            shared.cfg.controller,
                        );
                        if let Some(level) = held_learned(&shared.cfg, *id) {
                            st.controller.seed_learned(level, Instant::now());
                        }
                        if let Some(&level) = shared.cfg.start_unsafe.get(id) {
                            st.controller.seed_unsafe(level, Instant::now());
                        }
                        if let Some(&level) = shared.cfg.start_ceilings.get(id) {
                            st.controller.seed_ceiling(level, Instant::now());
                            st.refusals = st.refusals.max(1);
                        }
                        if let Some(&pace) = shared.cfg.start_pace.get(id) {
                            if let Ok(u) = shared.base_url.parse::<http::Uri>() {
                                crate::net::pacing::seed(*id, &u, pace, Instant::now());
                            }
                            st.controller.seed_paced(Instant::now());
                            st.refusals = st.refusals.max(1);
                        }
                        st.remembered_open = remembered_open(&shared.cfg, *id);
                        if let Some(m) = join_origin(&shared.cfg, &shared.base_url, *id, &mut st) {
                            shared.memberships.lock().unwrap().insert(*id, m);
                        }
                        links.insert(*id, st);
                        clients.insert(*id, client.clone());
                        start.push((client, 0));
                    }
                    None => {}
                }
            }
            // An adapter's mirror lanes follow it: let back in with it, or
            // given new sockets when its address changed, and proven again
            // through it before they carry anything. A mirror that served
            // other bytes stays out.
            let lane_ids: Vec<InterfaceId> = links.keys().filter(|k| k.is_mirror()).copied().collect();
            for id in lane_ids {
                let Some(iface) = allowed.get(&id.adapter()) else { continue };
                let Some(st) = links.get_mut(&id) else { continue };
                let refused = shared.mirror(id).is_some_and(|m| m.refused.load(Ordering::Relaxed));
                let moved = clients
                    .get(&id)
                    .is_none_or(|c| c.interface().ipv4 != iface.ipv4 || c.interface().ipv6 != iface.ipv6);
                if refused || !(moved || st.health == LinkHealth::Excluded) {
                    continue;
                }
                let mut lane = (**iface).clone();
                lane.id = id;
                let client = new_client(&Arc::new(lane));
                tracing::info!(iface = %id, moved, "mirror lane (re)admitted with its adapter");
                clients.insert(id, client.clone());
                st.readmit();
                st.source = SourceState::Verifying;
                shared.link_urls.lock().unwrap().remove(&id);
                shared.link_validators.lock().unwrap().remove(&id);
                lanes_back.push((client, st.epoch));
            }
        }
        for (client, epoch) in start {
            spawn_workers(shared, &client, epoch, tasks);
        }
        for (client, epoch) in lanes_back {
            spawn_workers(shared, &client, epoch, tasks);
            tokio::spawn(mirrors::join_mirror(shared.clone(), client));
        }
    }

    /// A durable checkpoint of `manifest`, to run beside the supervisor loop
    /// (F2b): [`Self::save_checkpoint`], returning the manifest it saved and
    /// how long it took. Nothing happens until it is first polled; the
    /// written set it promises is taken then, before its sync is asked for.
    fn checkpoint_run<'a>(&'a self, shared: &'a Arc<Shared>, mut manifest: ResumeManifest) -> CheckpointRun<'a> {
        Box::pin(async move {
            let began = Instant::now();
            let saved = self.save_checkpoint(shared, &mut manifest).await;
            (saved, manifest, began.elapsed())
        })
    }

    /// A durable checkpoint: [`sync_durable`], then the manifest naming what
    /// it made durable. Returns what its sync cost, when it synced.
    async fn save_checkpoint(&self, shared: &Arc<Shared>, manifest: &mut ResumeManifest) -> Result<Option<SyncSample>> {
        // Two versions were seen (a boundary witness): no checkpoint of these
        // bytes is recorded any more, and none can fail and end the run before
        // `run_once` lets every byte go.
        if shared.inconsistent.lock().unwrap().is_some() {
            return Ok(None);
        }
        let (durable, blocks, sample) = sync_durable(&shared.writer, &shared.ledger, Some(&shared.book)).await?;
        // And while its sync ran (F2b review): beside the loop now, a
        // checkpoint's sync can be held for seconds while a boundary
        // witness finds two versions. What it covers is then no version's
        // for certain: nothing is published, and the rollback that follows
        // (`let_every_byte_go`) is the next manifest.
        if shared.inconsistent.lock().unwrap().is_some() {
            return Ok(None);
        }
        manifest.mirror_written = shared.mirror_written.lock().unwrap().clone();
        manifest.set_committed(durable);
        manifest.blocks = blocks;
        self.resume.save(manifest).await?;
        Ok(Some(sample))
    }

    /// The finished file failed its digest check (`e`). When mirrors wrote
    /// part of it, that part is let go: no longer committed, the written
    /// journal forgotten, and mirrors off for this download, so the next
    /// attempt fetches only that, from the download's own address. The file
    /// never took its name. Without mirror bytes, `e` as it was.
    async fn let_mirrors_go(&self, shared: &Arc<Shared>, e: Error) -> Error {
        if !matches!(e, Error::Integrity(_)) {
            return e;
        }
        let mirrored = shared.mirror_written.lock().unwrap().clone();
        let mut manifest = self.manifest.clone();
        let mut kept = shared.ledger.lock().unwrap().written().clone();
        let again = self.manifest.mirrors_refused;
        if again {
            // The bytes the mirrors wrote were already let go, and what is
            // left still fails: nothing on disk is proven any more. All of it
            // is fetched again.
            kept = crate::scheduler::RangeSet::new();
        } else if mirrored.is_empty() {
            return e;
        }
        for r in mirrored.iter() {
            kept.remove(*r);
        }
        let dropped = shared.ledger.lock().unwrap().written().total_bytes().saturating_sub(kept.total_bytes());
        manifest.set_committed(kept);
        // Their claims go with them; the claims of the bytes kept beside them
        // in the same blocks stay, checked and made again from the disk.
        manifest.blocks = if again {
            None
        } else {
            let (mut book, part, gone) = (shared.book.lock().unwrap().clone(), self.req.staging.part_path(&self.req.destination), mirrored.clone());
            match tokio::task::spawn_blocking(move || book.forget_keeping(&part, &gone).map(|()| book)).await {
                Ok(Ok(book)) => Some(book.to_record()),
                _ => None,
            }
        };
        manifest.mirror_written = crate::scheduler::RangeSet::new();
        manifest.mirrors_refused = true;
        self.resume.discard_written().await;
        // Twice: the save keeps the previous manifest as its backup, and a
        // backup that still committed the mirrors' bytes must not be one.
        for round in 0..2 {
            if let Err(save) = self.resume.save(&manifest).await {
                tracing::warn!(error = %save, "could not record that the mirrors' bytes were let go");
                // The first save went through, so the backup is the manifest
                // from before: it must not be there to fall back to.
                if round == 1 {
                    let _ = tokio::fs::remove_file(self.resume.backup_path()).await;
                }
                return e;
            }
        }
        if again {
            tracing::warn!(dropped, "the file failed its digest check again without mirrors; all of it is fetched again");
            return Error::Integrity(format!("{e}; nothing on disk is proven any more, so all of it is fetched again"));
        }
        tracing::warn!(dropped, "the finished file failed its digest check; what mirrors wrote is fetched again from the download's own address, without mirrors");
        Error::MirrorBytesDiscarded(format!("{e}; {dropped} bytes from mirrors were let go and are fetched again without mirrors"))
    }

    /// Whether the finished part holds one version of the file (IDM-REA
    /// feature 1): every seam sample equals what the file holds there, and,
    /// for a download nothing else tells versions apart in
    /// ([`Self::needs_spread_check`]), a spread of windows fetched again
    /// equals it too. `Ok((seam bytes, spread bytes))` compared; `Err(why)`
    /// when they differ. What cannot be read or fetched proves nothing either
    /// way and is logged: the block check has passed.
    /// The spans to fetch again because the bytes before a cut were not the
    /// origin's (B-28): what seam witnesses found while the download ran,
    /// and for each seam no request went on from (a resume's first gap,
    /// which the probe's own response fetched), the bytes before it fetched
    /// once more and compared now. No seam, no request. A seam the origin
    /// could not be asked about is logged and left, as before this check.
    async fn check_seams(&self, shared: &Arc<Shared>, part: &std::path::Path, total: u64) -> std::result::Result<SeamCheck, Error> {
        let mut out = SeamCheck { damage: std::mem::take(&mut *shared.seam_damage.lock().unwrap()), ..SeamCheck::default() };
        let open: Vec<(u64, u64)> = shared.cut_seams.lock().unwrap().iter().map(|(p, s)| (*p, *s)).filter(|(p, _)| *p <= total).collect();
        if open.is_empty() {
            return Ok(out);
        }
        let written = shared.ledger.lock().unwrap().written().clone();
        let mirrored = shared.mirror_written.lock().unwrap().clone();
        let windows: Vec<(u64, u64, u64)> = open
            .into_iter()
            .filter_map(|(p, s)| {
                let from = p.saturating_sub(WITNESS_BYTES);
                let span = ByteRange::new(from, p);
                (from < p && written.covers(&span) && !mirrored.intersects(&span)).then_some((from, p, s))
            })
            .collect();
        if windows.is_empty() {
            return Ok(out);
        }
        let client = {
            let links = shared.links.lock().unwrap();
            shared
                .clients
                .lock()
                .unwrap()
                .values()
                .find(|c| !c.interface().id.is_mirror() && links.get(&c.interface().id).is_some_and(|s| s.health.accepts_work()))
                .cloned()
        };
        // No link to ask now: kept to resume, never published unchecked.
        let Some(client) = client else {
            tracing::warn!(seams = windows.len(), "no link of the download's own address to compare the bytes before a cut with");
            return Err(Error::Http("the bytes before a broken response could not be compared with the server's now (no link); the download is kept to resume".into()));
        };
        let url = link_url(shared, client.interface().id);
        let ctx = shared.link_ctx(client.interface().id);
        let asks = [(client.as_ref(), ctx, url.as_ref())];
        let held = shared.link_validator(client.interface().id);
        for (from, p, s) in windows {
            let range = ByteRange::new(from, p);
            let fetch = async {
                let _permit = shared.cfg.permits.acquire_connection().await;
                crate::source::window_bytes(&asks, total, range).await
            };
            out.checks += 1;
            let remote = match until_cancelled(&self.user_cancel, fetch).await {
                None => return Err(Error::Cancelled),
                Some(Ok(r)) => r,
                Some(Err("size")) => return Err(Error::InconsistentSource(format!("the server now serves another length (checking the bytes before offset {p})"))),
                // The origin does not serve such a range at all (it answers
                // another slice, or the whole file): nothing can compare
                // these bytes, and the file says so (`Unverified`), never
                // that they were checked.
                Some(Err(why @ ("content_range" | "not_ranged" | "short_body" | "refused"))) => {
                    tracing::warn!(seam = p, why, "the origin does not serve the range the bytes before a cut are compared with; the file is published as unverified there");
                    out.unverified = Some("the server does not serve the ranges the bytes before a broken response are compared with");
                    continue;
                }
                // Asked and not answered now: kept to resume and asked again.
                Some(Err(why)) => {
                    tracing::warn!(seam = p, why, "the bytes before a cut could not be compared with the origin's now; the download is kept to resume");
                    return Err(Error::Http(format!("the bytes before a broken response could not be compared with the server's now ({why}); the download is kept to resume")));
                }
            };
            out.check_bytes += range.len();
            let local = {
                let part = part.to_path_buf();
                match tokio::task::spawn_blocking(move || crate::source::read_at(&part, from, p - from)).await {
                    Ok(Ok(b)) => b,
                    _ => return Err(Error::Http("the part file could not be read to compare the bytes before a broken response; the download is kept to resume".into())),
                }
            };
            let strong_held = matches!((&held, &remote.1), (Validator::Strong(a), Validator::Strong(b)) if a == b);
            match seam_diff(&local, &remote.0, strong_held) {
                SeamDiff::Same => {
                    shared.cut_seams.lock().unwrap().remove(&p);
                    shared.verified.lock().unwrap().insert(p);
                }
                SeamDiff::Shifted { at } => {
                    let at = from + at as u64;
                    let span = ByteRange::new(s.min(at), p);
                    tracing::warn!(seam = p, offset = at, from = span.start, "the bytes before a broken response's end are the origin's shifted by one place; they are fetched again");
                    out.damage.push(span);
                }
                SeamDiff::Other { at } => {
                    let at = from + at as u64;
                    tracing::warn!(seam = p, offset = at, "the bytes before a seam are not the origin's and not a one-byte shift of them: taken for another version");
                    return Err(Error::InconsistentSource(format!("the bytes before offset {p} differ from the origin's at offset {}", at)));
                }
            }
        }
        Ok(out)
    }

    async fn check_one_version(&self, shared: &Arc<Shared>, part: &std::path::Path, total: u64) -> std::result::Result<(u64, SpreadOutcome), String> {
        let written = shared.ledger.lock().unwrap().written().clone();
        let mirrored = shared.mirror_written.lock().unwrap().clone();
        let (samples, seen) = {
            let book = shared.seam.lock().unwrap();
            (book.comparable(&written, &mirrored), book.seen)
        };
        let mut seam_bytes = 0;
        if !samples.is_empty() {
            let p = part.to_path_buf();
            match tokio::task::spawn_blocking(move || seam::compare(&p, &samples)).await {
                Ok(Ok(c)) => {
                    if let Some(at) = c.differs_at {
                        return Err(format!("two of its requests received different bytes at offset {at}"));
                    }
                    seam_bytes = c.bytes;
                    tracing::debug!(seams = seen, compared = c.samples, bytes = c.bytes, "the bytes received twice at seams are the file's");
                }
                _ => tracing::info!("the seam samples could not be read back; published on the block check alone"),
            }
        }
        if !self.needs_spread_check(shared) {
            return Ok((seam_bytes, SpreadOutcome::NotNeeded));
        }
        // The links that carried part of this download and still take work. A
        // client is never removed, so one whose link was proven to serve
        // another file, or whose adapter was taken out of the download, is
        // still there: it is not asked to judge a file it did not help write.
        // None such (a resume that fetched nothing new): the first link of
        // the download's own address, as before.
        // Only links that still take work are ever asked, the fallback included:
        // an adapter the user took out, or a link proven to serve another
        // file, never judges (review of the Hybrid: the fallback once took the
        // first link whatever its state).
        let (carried, usable): (BTreeSet<InterfaceId>, BTreeSet<InterfaceId>) = {
            let links = shared.links.lock().unwrap();
            let usable: BTreeSet<InterfaceId> = links.iter().filter(|(id, s)| !id.is_mirror() && s.health.accepts_work()).map(|(id, _)| *id).collect();
            let carried = links.iter().filter(|(id, s)| usable.contains(*id) && s.bytes_committed > 0).map(|(id, _)| *id).collect();
            (carried, usable)
        };
        let own: Vec<Arc<InterfaceClient>> = shared.clients.lock().unwrap().values().filter(|c| usable.contains(&c.interface().id)).cloned().collect();
        let carriers: Vec<Arc<InterfaceClient>> = own.iter().filter(|c| carried.contains(&c.interface().id)).cloned().collect();
        let links: Vec<Arc<InterfaceClient>> = if carriers.is_empty() { own.into_iter().take(1).collect() } else { carriers };
        if links.is_empty() {
            tracing::warn!("no link of the download's own address to ask again; published as not verified");
            return Ok((seam_bytes, SpreadOutcome::Unverifiable("no_link")));
        }
        // Each window over an adapter that did not write it, when the download
        // had more than one (MultiWAN-aware): two paths serving two versions
        // are compared directly, whichever wrote what. A window every adapter
        // wrote some of, or one restored from an earlier run, goes over the
        // first link.
        let pick: Vec<usize> = shared.window_writers.as_ref().map_or_else(Vec::new, |w| {
            w.lock().unwrap().iter().map(|(_, by)| links.iter().position(|c| !by.contains(&c.interface().id.if_index)).unwrap_or(0)).collect()
        });
        // Each network's link as it is now, and its context, as its requests
        // used them: a link renewed during the download (a signed address
        // that expires) is not the probe's. Counted against the download's
        // connection caps (its site's and its origin's), as its requests were,
        // and given up the moment the user cancels.
        let urls: Vec<Arc<str>> = links.iter().map(|c| link_url(shared, c.interface().id)).collect();
        let asks: Vec<(&InterfaceClient, &crate::net::context::RequestContext, &str)> =
            links.iter().zip(&urls).map(|(c, u)| (c.as_ref(), shared.link_ctx(c.interface().id), u.as_ref())).collect();
        let check = async {
            let _permit = shared.cfg.permits.acquire_connection().await;
            crate::source::verify_spread_across(&asks, &pick, total, part).await
        };
        match until_cancelled(&self.user_cancel, check).await.unwrap_or(crate::source::Verdict::Unverifiable("cancelled")) {
            crate::source::Verdict::Same { bytes, .. } => Ok((seam_bytes, SpreadOutcome::Same(bytes))),
            crate::source::Verdict::Different(why) => Err(format!("a part of the file fetched again before publishing differs ({why})")),
            crate::source::Verdict::Unverifiable(why) => {
                tracing::warn!(why, "the origin could not be asked again before publishing; published as not verified");
                Ok((seam_bytes, SpreadOutcome::Unverifiable(why)))
            }
        }
    }

    /// A download whose responses carry nothing that tells one version of the
    /// file from another (no strong ETag, no Last-Modified) and whose file no
    /// digest checks.
    fn unprotected_identity(&self) -> bool {
        !matches!(self.identity.validator, Validator::Strong(_) | Validator::LastModified(_)) && !self.has_digest()
    }

    /// Whether each range's start is compared with the bytes before it
    /// (B-42, [`Shared::starts_checked`]).
    fn starts_checked(&self) -> bool {
        matches!(self.identity.validator, Validator::Strong(_) | Validator::LastModified(_)) && !self.has_digest()
    }

    /// A digest the user gave or the server sent will be checked on the file.
    fn has_digest(&self) -> bool {
        self.req.expected_sha256.is_some() || self.req.expected_digest.is_some() || self.server_digest.is_some()
    }

    /// A download nothing else tells one version of its file from another in:
    /// no strong validator and no Last-Modified to hold every response to, no
    /// digest to check the file against, more than one response (several
    /// requests, or a resume), and no mirror bytes (a mirror's are its
    /// digest's). Every other download costs nothing more.
    fn needs_spread_check(&self, shared: &Shared) -> bool {
        let responses = shared.ledger.lock().unwrap().leases_issued() > 1 || self.restored_bytes > 0;
        self.sampled_as_unprotected(shared) && responses && shared.mirror_written.lock().unwrap().is_empty()
    }

    /// Nothing tells versions apart in this download: unprotected from the
    /// probe on, or a response its validator did not hold (`Shared::unheld`),
    /// and no digest.
    fn sampled_as_unprotected(&self, shared: &Shared) -> bool {
        self.unprotected_identity() || (shared.unheld.load(Ordering::Relaxed) && !self.has_digest())
    }

    /// The source served two versions under one identity (`why`): nothing on
    /// disk is any version's for certain, so none of it is kept (no committed
    /// range, no block claim, no written journal), and the manifest says how
    /// the next attempt fetches the file (the ladder below). Saved twice, as
    /// [`Self::let_mirrors_go`] does, so the backup is not the manifest from
    /// before. The file never took its name.
    ///
    /// A bounded ladder, for this download only (MultiWAN and Volt Boost stay
    /// on for every other): the first time, the next attempt is segmented as
    /// usual — a one-off republish then finishes at full speed; the second
    /// time, one stream; the third, it stops, not fetched again by itself.
    /// If the rollback cannot be saved, the whole resume state goes: nothing
    /// known to hold two versions can be resumed (the app's retry counts these
    /// restarts too, so a lost count cannot unbound them).
    async fn let_every_byte_go(&self, shared: &Arc<Shared>, why: String) -> Error {
        let dropped = shared.ledger.lock().unwrap().written().total_bytes();
        let restarts = self.manifest.inconsistent_restarts.saturating_add(1);
        if restarts >= MAX_INCONSISTENT_RESTARTS {
            self.resume.discard_written().await;
            let _ = self.resume.clear().await;
            tracing::warn!(dropped, restarts, "the source served two versions of the file again; it is not fetched again by itself");
            return Error::ResourceChanged(format!(
                "{why}; the server served different versions of this file {restarts} times, so it is not fetched again by itself"
            ));
        }
        let mut manifest = self.manifest.clone();
        manifest.set_committed(crate::scheduler::RangeSet::new());
        manifest.blocks = None;
        manifest.mirror_written = crate::scheduler::RangeSet::new();
        manifest.inconsistent_restarts = restarts;
        manifest.single_stream = restarts >= 2;
        // The rollback is saved before the journal goes: a crash between the
        // two leaves the new manifest, and a journal that could not be removed
        // is from the rung before, which never applies to it.
        for _ in 0..2 {
            if let Err(save) = self.resume.save(&manifest).await {
                tracing::warn!(error = %save, "could not record that every byte was let go; the resume state is cleared instead");
                let _ = self.resume.clear().await;
                break;
            }
        }
        self.resume.discard_written().await;
        tracing::warn!(dropped, restarts, one_stream = manifest.single_stream, "the source served two versions of the file; every byte is fetched again");
        Error::InconsistentSource(format!("{why}; {dropped} bytes were let go"))
    }

    async fn checkpoint(&self, shared: &Arc<Shared>) -> Result<()> {
        let mut m = self.manifest.clone();
        self.save_checkpoint(shared, &mut m).await.map(|_| ())
    }

    /// The finished file has its name: the resume state goes, unless the
    /// caller keeps it until its own record is on disk
    /// ([`DownloadRequest::keep_receipt`]).
    async fn clear_receipt(&self) -> Result<()> {
        if self.req.keep_receipt {
            return Ok(());
        }
        self.resume.clear().await
    }

    /// The download had finished before the last stop: its file is at
    /// `finished` (ENG-061). Nothing is fetched or written; the resume state
    /// is cleared, and an expected checksum is still checked on the file.
    async fn already_finished(self, finished: PathBuf, started: Instant) -> Result<DownloadSummary> {
        // The user's checksum only: the server's was checked before the file
        // took its name, in the run that published it.
        let Verified { sha256, report: verify, .. } = verify_part(&finished, &self.req, None, None, None).await?;
        self.clear_receipt().await?;
        let total_bytes = tokio::fs::metadata(&finished).await.map_err(crate::error::storage(0))?.len();
        Ok(DownloadSummary {
            destination: finished,
            total_bytes,
            elapsed: started.elapsed(),
            per_interface_bytes: BTreeMap::new(),
            per_source_bytes: BTreeMap::new(),
            sha256,
            verified_by: None,
            range_support: self.range_support,
            used_interfaces: Vec::new(),
            single_link_reason: None,
            boost: BoostReport { mode: self.cfg.boost, ..Default::default() },
            checkpoints: CheckpointStats::default(),
            verify,
            integrity: IntegrityReport::default(),
            transfer_ms: 0,
            finishing_ms: 0,
            held_ms: 0,
            disk: crate::disk::DiskTiming::default(),
        })
    }

    /// One stream, first byte to last, for an origin that cannot serve
    /// ranges or did not say how long the resource is.
    ///
    /// Such a download cannot be resumed: without ranges the origin can only
    /// send the whole thing again. So every attempt starts from zero — the
    /// file is truncated and any resume manifest from an earlier attempt is
    /// discarded — rather than trusting committed ranges that the next body
    /// would overwrite from byte 0. That mismatch used to end every resumed
    /// range-less download with "bytes never committed".
    ///
    /// The length is whatever the response says, if it says: a `Content-Length`
    /// is checked against what arrived, and a body without one (chunked, or
    /// ended by the connection closing) is complete at its end. A chunked body
    /// that stops short is an error from the HTTP layer; a close-delimited one
    /// cannot be told apart from a finished one, which is HTTP/1.0's own limit.
    async fn run_stream<F>(mut self, started: Instant, mut on_progress: F) -> Result<Ran<F>>
    where
        F: FnMut(ProgressSnapshot) + Send + 'static,
    {
        use tokio::io::AsyncWriteExt;

        self.clients.truncate(1);
        let client = self
            .clients
            .first()
            .cloned()
            .ok_or_else(|| Error::NoUsableInterface("no adapter for single-stream download".into()))?;
        self.resume.clear().await?;

        let uri: http::Uri = self
            .identity
            .final_url
            .parse()
            .map_err(|_| Error::InvalidUrl(self.identity.final_url.clone()))?;
        let request = self
            .req
            .context
            .request_builder(&uri)?
            .body(Full::default())
            .map_err(|e| Error::Http(e.to_string()))?;

        let cancelled = || self.user_cancel.load(Ordering::Relaxed);
        let response = {
            let send = client.send(request);
            tokio::pin!(send);
            loop {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                if let Ok(r) = tokio::time::timeout(WAIT_TICK, send.as_mut()).await {
                    break r?.response;
                }
            }
        };
        self.req.context.take_cookies(&uri, response.headers());
        if response.status() == StatusCode::UNAUTHORIZED && self.req.context.answer_challenge(&uri, response.headers()) {
            // A new nonce since the probe: the next attempt answers it.
            return Err(Error::Http("the server asked for the login again".into()));
        }
        if response.status() != StatusCode::OK {
            if let Some(e) = throttled(response.status(), response.headers()) {
                return Err(e);
            }
            return Err(Error::Status { status: response.status().as_u16(), context: "single-stream download".into() });
        }
        if let Some(coding) = encoded_body(response.headers(), &uri) {
            return Err(Error::EncodedBody(coding));
        }
        let announced = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        // The probe's length, when it had one, must be this body's too: a
        // different one is a different resource.
        if let Some(len) = announced {
            if self.identity.size > 0 && len != self.identity.size {
                return Err(Error::ResourceChanged(format!(
                    "the origin now says {len} bytes where it said {}",
                    self.identity.size
                )));
            }
        }
        let total = announced.or((self.identity.size > 0).then_some(self.identity.size));

        let part = self.req.staging.part_path(&self.req.destination);
        // Never through a link, and emptied only once the handle is known to
        // be on the file at the part path (`disk::open_part`).
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(false);
        let (mut file, written_to) = crate::disk::open_part_async(options, &part).await.map_err(crate::error::storage(0))?;
        file.set_len(0).await.map_err(crate::error::storage(0))?;
        let mut out = tokio::io::BufWriter::with_capacity(256 * 1024, &mut file);

        let reason = if self.cfg.boost == BoostMode::SingleConnection {
            "Single connection was chosen for this download".to_string()
        } else {
            self.range_support.user_reason().to_string()
        };
        let iface = client.interface().clone();
        let mut body = response.into_body();
        let idle_limit = self.cfg.body_idle_timeout;
        let interval = self.cfg.telemetry_interval.max(Duration::from_millis(50));
        let mut written = 0u64;
        // What every write put where (ENG-062), checked before the file
        // takes its name.
        let mut book = crate::integrity::BlockBook::sequential(total);
        let block = book.block();
        let mut last_data = Instant::now();
        let mut last_report = Instant::now();
        let mut reported = 0u64;
        // The download's current speed, as everywhere else (`SPEED_WINDOW`).
        let mut speed = crate::telemetry::RateWindow::new(crate::telemetry::SPEED_WINDOW);
        speed.push(Instant::now(), 0);
        let step = self.cfg.rate.slice().max(1);

        loop {
            let frame = match tokio::time::timeout(WAIT_TICK, body.frame()).await {
                Ok(Some(frame)) => frame.map_err(|e| Error::Http(e.to_string()))?,
                Ok(None) => break,
                Err(_) => {
                    if cancelled() {
                        out.flush().await?;
                        return Err(Error::Cancelled);
                    }
                    if last_data.elapsed() >= idle_limit {
                        return Err(Error::Stalled(idle_limit));
                    }
                    continue;
                }
            };
            if cancelled() {
                out.flush().await?;
                return Err(Error::Cancelled);
            }
            let Ok(data) = frame.into_data() else { continue };
            if data.is_empty() {
                continue;
            }
            last_data = Instant::now();
            if let Some(t) = total {
                if written + data.len() as u64 > t {
                    return Err(Error::Integrity(format!("the origin sent more than the {t} bytes it announced")));
                }
            }
            // Paced a slice at a time under a speed limit, as the segmented
            // path is.
            let mut pos = 0usize;
            while pos < data.len() {
                let n = (data.len() - pos).min(step as usize);
                if self.cfg.rate.is_limited() {
                    let acquire = self.cfg.rate.acquire(n as u64);
                    tokio::pin!(acquire);
                    loop {
                        if tokio::time::timeout(WAIT_TICK, acquire.as_mut()).await.is_ok() {
                            break;
                        }
                        if cancelled() {
                            out.flush().await.map_err(crate::error::storage(written))?;
                            return Err(Error::Cancelled);
                        }
                    }
                    last_data = Instant::now();
                }
                book.record(crate::integrity::claims_of(block, written, &data[pos..pos + n]));
                out.write_all(&data[pos..pos + n]).await.map_err(crate::error::storage(written))?;
                written += n as u64;
                pos += n;
            }

            let since = last_report.elapsed();
            if since >= interval {
                let instant = ((written - reported) as f64 / since.as_secs_f64()) as u64;
                speed.push(Instant::now(), written);
                let rate_bps = speed.rate();
                reported = written;
                last_report = Instant::now();
                on_progress(stream_snapshot(&iface, total, written, written, rate_bps, instant, started, &reason, self.range_support.boost_reason(), self.cfg.boost));
            }
        }
        // The last byte is in (RC2 issue 11): said at once, as the segmented
        // path's last report says it, so what follows (the flush, the sync,
        // the checks, the publish; on a slow disk, seconds) is seen as
        // finishing, not as a transfer gone quiet. Only at the length the
        // origin announced: a body short of it is an error below.
        if total == Some(written) && reported < written {
            let since = last_report.elapsed().max(Duration::from_millis(1));
            let instant = ((written - reported) as f64 / since.as_secs_f64()) as u64;
            speed.push(Instant::now(), written);
            on_progress(stream_snapshot(&iface, total, written, written, speed.rate(), instant, started, &reason, self.range_support.boost_reason(), self.cfg.boost));
        }
        out.flush().await.map_err(crate::error::storage(written))?;
        drop(out);
        file.sync_all().await.map_err(crate::error::storage(written))?;
        drop(file);

        if let Some(t) = total {
            if written != t {
                return Err(Error::Http(format!("the connection closed after {written} of {t} bytes")));
            }
        }
        // From here to its name no other program can write the file, and
        // it is the file this run wrote (F15).
        let (guard, bound) = guard_and_bind(&part, written_to).await?;

        // Every block read once and checked against what was written there
        // before the file can take its name (ENG-062). A stream cannot fetch
        // one block again: a damaged one means the whole stream again.
        let algorithms = checked_algorithms(&self.req, self.server_digest.as_ref());
        let digests = (!algorithms.is_empty()).then(|| Digests::new(&algorithms));
        let checked = Self::check_before_publish(&part, &book, written, &crate::scheduler::RangeSet::new(), digests, bound).await?;
        if checked.damaged.is_some() {
            if self.damage_rounds >= MAX_DAMAGE_ROUNDS {
                return Err(Error::Integrity(format!(
                    "bytes on disk changed after they were written, after {} rounds of fetching the stream again: the disk may be failing",
                    self.damage_rounds
                )));
            }
            self.damage_rounds += 1;
            return Ok(Ran::Again(Box::new(self), on_progress));
        }

        // The digests were made in the check's read when it read the whole
        // file in order; otherwise they are read again, as before.
        let pre = checked.digests.map(|d| d.finish(0, written));
        let Verified { sha256, by: verified_by, report: verify } = verify_part(&part, &self.req, self.server_digest.as_ref(), pre.as_ref(), bound).await?;
        let integrity = IntegrityReport {
            checked_beside: 0,
            read_at_publish: checked.bytes_read,
            guarded: false,
            consistency: if self.has_digest() { Consistency::DigestVerified } else { Consistency::OneResponse },
            ..IntegrityReport::default()
        };
        let Some(destination) = publish_gate::destination(&self.req, &self.user_cancel).await else {
            return Err(Error::Cancelled);
        };
        // Which file this is, before it takes its name, as on every other
        // path: a stop between the two and the caller's own record would
        // otherwise fetch the whole stream again, to `name (1)`.
        let mut record = ResumeManifest::new(self.manifest.download_id.clone(), self.manifest.source_url.clone(), self.manifest.identity.clone(), self.req.destination.clone());
        record_published(&self.resume, &mut record, &self.req.destination, &part, None, bound).await?;
        let finished = finalize(&self.req, destination, bound, &self.resume, &record).await?;
        drop(guard);
        self.clear_receipt().await?;

        Ok(Ran::Done(Box::new(DownloadSummary {
            destination: finished,
            total_bytes: written,
            elapsed: started.elapsed(),
            per_interface_bytes: BTreeMap::from([(iface.id, written)]),
            per_source_bytes: BTreeMap::from([(0, written)]),
            sha256,
            verified_by,
            range_support: self.range_support,
            used_interfaces: vec![iface.name.clone()],
            single_link_reason: Some(reason),
            // One stream reads every byte it is sent and keeps it, as its
            // progress readings said.
            boost: BoostReport { mode: self.cfg.boost, peak_connections: 1, wire: WireStats { useful_bytes: written, received_bytes: written, network: traffic_of(&self.clients), ..Default::default() }, ..Default::default() },
            checkpoints: CheckpointStats::default(),
            verify,
            integrity,
            transfer_ms: 0,
            finishing_ms: 0,
            held_ms: 0,
            disk: crate::disk::DiskTiming::default(),
        })))
    }

    /// An FTP download: one connection, resumed with `REST` from where the
    /// part file and its manifest say it got to.
    ///
    /// The manifest is kept as for any download — the committed prefix, the
    /// file's size and modification time — and checkpointed as the bytes are
    /// synced, so a pause, a crash or a dropped connection resumes rather than
    /// starting over. A server that cannot resume (`REST` refused) starts
    /// again from zero, with the part file truncated first.
    async fn run_ftp<F>(mut self, started: Instant, mut on_progress: F) -> Result<DownloadSummary>
    where
        F: FnMut(ProgressSnapshot) + Send + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let url = self.ftp.clone().expect("run_ftp is only called for FTP");
        self.clients.truncate(1);
        let client = self
            .clients
            .first()
            .cloned()
            .ok_or_else(|| Error::NoUsableInterface("no adapter for an FTP download".into()))?;
        let iface = client.interface().clone();
        let local = self.req.context.local_destinations;
        let timeout = self.cfg.client.request_timeout;
        let part = self.req.staging.part_path(&self.req.destination);
        let cancelled = || self.user_cancel.load(Ordering::Relaxed);

        // Where to start: the prefix the manifest vouches for, if the part
        // file really holds it.
        let on_disk = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        let claimed = self.manifest.committed.iter().next().filter(|r| r.start == 0).map(|r| r.end).unwrap_or(0);
        let mut offset = claimed.min(on_disk);

        // A large file from a server that resumes: several sessions at once
        // (ENG-055), resuming every range the manifest vouches for.
        if self.identity.size > 0 {
            let mut done = crate::scheduler::RangeSet::new();
            for r in self.manifest.committed.iter() {
                let end = r.end.min(on_disk).min(self.identity.size);
                if end > r.start {
                    done.insert(ByteRange::new(r.start, end));
                }
            }
            let missing = self.identity.size - done.total_bytes().min(self.identity.size);
            if let Some(n) = self.ftp_sessions(missing) {
                match self.run_ftp_segmented(url.clone(), client.clone(), n, done, started, &mut on_progress).await {
                    Err(Error::RangeIgnored) => {
                        tracing::info!("the FTP server refused REST to a session; the file is fetched whole on one");
                        offset = 0;
                    }
                    other => return other,
                }
            }
        }

        // Each of the server's answers has its time limit; a stop ends the
        // wait for any of them (A-08).
        let connect = async {
            let mut session = crate::ftp::FtpSession::open(&client, &url, local, timeout).await?;
            let data = match session.retrieve(&client, local, offset).await {
                Err(Error::RangeIgnored) if offset > 0 => {
                    tracing::info!("the FTP server cannot resume; starting over");
                    offset = 0;
                    session.quit().await;
                    session = crate::ftp::FtpSession::open(&client, &url, local, timeout).await?;
                    session.retrieve(&client, local, 0).await?
                }
                other => other?,
            };
            Ok::<_, Error>((session, data))
        };
        let (mut session, mut data) = until_cancelled(&self.user_cancel, connect).await.unwrap_or(Err(Error::Cancelled))?;

        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(false);
        let (file, written_to) = crate::disk::open_part_async(options, &part).await.map_err(crate::error::storage(0))?;
        file.set_len(offset).await.map_err(crate::error::storage(offset))?;
        let mut file = tokio::io::BufWriter::with_capacity(256 * 1024, file);
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(offset)).await.map_err(crate::error::storage(offset))?;

        let total = (self.identity.size > 0).then_some(self.identity.size);
        let reason = RangeSupport::OneConnection.user_reason().to_string();
        let interval = self.cfg.telemetry_interval.max(Duration::from_millis(50));
        let checkpoint_every = self.cfg.checkpoint_interval.max(Duration::from_millis(100));
        let idle_limit = self.cfg.body_idle_timeout;
        let step = self.cfg.rate.slice().max(1) as usize;
        let mut buf = vec![0u8; 64 * 1024];
        let mut written = offset;
        let mut last_data = Instant::now();
        let mut last_report = Instant::now();
        let mut last_checkpoint = Instant::now();
        // What the last checkpoint synced, and what a sync costs here (RC2
        // issue 11 stop latency): the same rule as the segmented path's.
        let mut synced_at = written;
        let mut flush_cost = FlushCost::default();
        let flush = FlushRule::of(&self.cfg);
        let mut reported = written;
        // The download's current speed, as everywhere else (`SPEED_WINDOW`).
        let mut speed = crate::telemetry::RateWindow::new(crate::telemetry::SPEED_WINDOW);
        speed.push(Instant::now(), 0);
        let mut manifest = self.manifest.clone();

        loop {
            let read = tokio::time::timeout(WAIT_TICK, data.read(&mut buf)).await;
            let n = match read {
                Ok(Ok(n)) => n,
                // The data connection failed (a reset, a TLS session cut
                // without its close_notify): what was read before it is the
                // server's, in order, and is recorded as the cancel and
                // stall paths record it. Without it the retry, which starts
                // from the manifest, refetched everything since the last
                // periodic checkpoint, up to `checkpoint_interval` (10 s
                // since RC2 issue 11), and FTP has no written journal to
                // cover it (RC2 issue 11 review). The connection's own
                // error is the one returned.
                Ok(Err(e)) => {
                    let _ = ftp_checkpoint(&self.resume, &mut file, &mut manifest, written).await;
                    return Err(e.into());
                }
                Err(_) => {
                    if cancelled() {
                        if !self.discarding() {
                            ftp_checkpoint(&self.resume, &mut file, &mut manifest, written).await?;
                        }
                        return Err(Error::Cancelled);
                    }
                    if last_data.elapsed() >= idle_limit {
                        ftp_checkpoint(&self.resume, &mut file, &mut manifest, written).await?;
                        return Err(Error::Stalled(idle_limit));
                    }
                    continue;
                }
            };
            if n == 0 {
                break;
            }
            if cancelled() {
                if !self.discarding() {
                    ftp_checkpoint(&self.resume, &mut file, &mut manifest, written).await?;
                }
                return Err(Error::Cancelled);
            }
            last_data = Instant::now();
            if let Some(t) = total {
                if written + n as u64 > t {
                    return Err(Error::Integrity(format!("the FTP server sent more than the {t} bytes it announced")));
                }
            }
            let mut pos = 0usize;
            while pos < n {
                let len = (n - pos).min(step);
                if self.cfg.rate.is_limited() {
                    let acquire = self.cfg.rate.acquire(len as u64);
                    tokio::pin!(acquire);
                    loop {
                        if tokio::time::timeout(WAIT_TICK, acquire.as_mut()).await.is_ok() {
                            break;
                        }
                        if cancelled() {
                            if !self.discarding() {
                                ftp_checkpoint(&self.resume, &mut file, &mut manifest, written).await?;
                            }
                            return Err(Error::Cancelled);
                        }
                    }
                    last_data = Instant::now();
                }
                file.write_all(&buf[pos..pos + len]).await.map_err(crate::error::storage(written))?;
                written += len as u64;
                pos += len;
            }
            if last_checkpoint.elapsed() >= checkpoint_every || flush.due(written - synced_at, &flush_cost) {
                let took = ftp_checkpoint(&self.resume, &mut file, &mut manifest, written).await?;
                flush_cost.note(SyncSample { took, covered: written - synced_at });
                synced_at = written;
                last_checkpoint = Instant::now();
            }
            let since = last_report.elapsed();
            if since >= interval {
                let instant = ((written - reported) as f64 / since.as_secs_f64()) as u64;
                // From this attempt's first byte: a resumed transfer's earlier
                // bytes were not transferred now.
                speed.push(Instant::now(), written - offset);
                let rate_bps = speed.rate();
                reported = written;
                last_report = Instant::now();
                on_progress(stream_snapshot(&iface, total, written, written - offset, rate_bps, instant, started, &reason, RangeSupport::OneConnection.boost_reason(), self.cfg.boost));
            }
        }
        drop(data);
        // The transfer is complete only when the server says so, and only at
        // the size it announced.
        let finished = match until_cancelled(&self.user_cancel, session.finish()).await {
            Some(finished) => finished,
            None if self.discarding() => return Err(Error::Cancelled),
            None => Err(Error::Cancelled),
        };
        ftp_checkpoint(&self.resume, &mut file, &mut manifest, written).await?;
        finished?;
        session.quit().await;
        if let Some(t) = total {
            if written != t {
                return Err(Error::Http(format!("the FTP transfer ended after {written} of {t} bytes")));
            }
        }
        let file = file.into_inner();
        file.sync_all().await?;
        drop(file);

        let (guard, bound) = guard_and_bind(&part, written_to).await?;
        let Verified { sha256, report: verify, .. } = verify_part(&part, &self.req, None, None, bound).await?;
        let Some(destination) = publish_gate::destination(&self.req, &self.user_cancel).await else {
            return Err(Error::Cancelled);
        };
        record_published(&self.resume, &mut manifest, &self.req.destination, &part, Some(written), bound).await?;
        let finished = finalize(&self.req, destination, bound, &self.resume, &manifest).await?;
        drop(guard);
        self.clear_receipt().await?;
        Ok(DownloadSummary {
            destination: finished,
            total_bytes: written,
            elapsed: started.elapsed(),
            per_interface_bytes: BTreeMap::from([(iface.id, written - offset)]),
            per_source_bytes: BTreeMap::from([(0, written - offset)]),
            sha256,
            verified_by: None,
            range_support: RangeSupport::OneConnection,
            used_interfaces: vec![iface.name.clone()],
            single_link_reason: Some(reason),
            // This attempt's bytes on the wire, as its progress readings said.
            boost: BoostReport { mode: self.cfg.boost, peak_connections: 1, wire: WireStats { useful_bytes: written - offset, received_bytes: written - offset, network: traffic_of(&self.clients), ..Default::default() }, ..Default::default() },
            checkpoints: CheckpointStats::default(),
            verify,
            integrity: IntegrityReport::default(),
            transfer_ms: 0,
            finishing_ms: 0,
            held_ms: 0,
            disk: crate::disk::DiskTiming::default(),
        })
    }
}

/// Flush and sync what an FTP download has written, then record it as the
/// committed prefix: data first, then the promise about the data.
/// Say in the manifest what the finished part file is, whole, before it
/// takes its name (ENG-061): the part keeps its file id when it is linked or
/// renamed to the destination, so a start after a crash that came before the
/// manifest was cleared finds its file ([`crate::partial::find_published`])
/// instead of downloading it again beside itself. Where the file system has
/// no file id there is nothing to record, as before.
/// One INFO line for each finished segmented download (c12): what it asked of
/// the origin and what that cost, so the log of every run, the app's
/// included, carries the numbers a benchmark is read by (audit §6.1). Counts
/// and times only: never an address.
fn log_download_summary(total: u64, elapsed: Duration, transfer: Duration, finishing: Duration, b: &BoostReport, disk: crate::disk::DiskTiming, sparse: bool) {
    let t = &b.transfer;
    let ms = |d: Duration| d.as_millis() as u64;
    let on = |v: crate::net::HttpVersion| t.connections.iter().filter(|c| c.protocol == v).count();
    let protocols = format!(
        "h1:{} h2:{} h3:{}",
        on(crate::net::HttpVersion::Http1),
        on(crate::net::HttpVersion::Http2),
        on(crate::net::HttpVersion::Http3)
    );
    let refusals = format!("rate:{} conn:{} cooldown:{}", b.rate_refusals, b.conn_refusals, b.cooldown_refusals);
    tracing::info!(
        total_bytes = total,
        elapsed_ms = ms(elapsed),
        transfer_ms = ms(transfer),
        finishing_ms = ms(finishing),
        requests = b.requests,
        range_requests = t.range_requests,
        connections_opened = b.connections_opened,
        sockets_used = t.sockets_used,
        protocols = %protocols,
        peak_connections = b.peak_connections,
        level_changes = b.connection_changes,
        exact_ends = t.ends.exact,
        ended_short = t.ends.short,
        tail_taken = t.ends.tail_taken,
        above_level = t.ends.above_level,
        lease_lost = t.ends.lease_lost,
        stopping = t.ends.stopping,
        commit_refused = t.ends.commit_refused,
        failed = t.ends.failed,
        splits = b.wire.lease_splits,
        released = t.placements.released,
        cuts = b.wire.cuts,
        cut_estimate_bytes = b.wire.abandoned_estimate_bytes,
        cuts_measured = b.wire.cuts_measured,
        cut_measured_bytes = b.wire.cut_measured_bytes,
        redundant_bytes = b.redundant_bytes,
        tail_ms = b.tail.map_or(0, ms),
        idle_connection_ms = (t.idle_connection_seconds * 1000.0) as u64,
        pace_waits = b.pace_waits,
        pace_wait_ms = ms(b.pace_wait_total),
        refusals = %refusals,
        disk_writes = disk.writes,
        disk_write_ms = disk.write_micros / 1000,
        disk_worst_write_ms = disk.worst_write_micros / 1000,
        disk_run_worst_write_ms = disk.run_worst_write_micros / 1000,
        disk_syncs = disk.syncs,
        disk_sync_ms = disk.sync_micros / 1000,
        part_sparse = sparse,
        "download summary"
    );
}

/// The file a part path named when a run wrote it, as far as the file
/// system can say (audit run 3, F15).
type Bound = Option<crate::file_id::Identity>;

fn part_replaced(part: &std::path::Path, when: &str) -> Error {
    tracing::warn!(part = %part.display(), when, "the unfinished file is not the file this download wrote; it is not published");
    Error::Integrity(format!("{} ({when})", crate::partial::Replaced))
}

/// A part file's I/O error as the session reports it: the file not being
/// the one this run wrote ([`crate::partial::was_replaced`]) is an
/// integrity failure, never retried; anything else a disk error, as before.
fn storage_or_replaced(part: &std::path::Path, when: &str, e: std::io::Error) -> Error {
    if crate::partial::was_replaced(&e) {
        part_replaced(part, when)
    } else {
        crate::error::storage(0)(e)
    }
}

/// Bind a finished part file to the file this run wrote, before it is
/// checked and verified (F15). The session checks and verifies by path and
/// then publishes by path; a file put under the part's name in between, by
/// whoever can reach its folder, would take the download's name. So the
/// three views of the file have to agree now: the handle the bytes were
/// written through (`written`), the guard that keeps other programs from
/// writing it until it has its name, and the part path itself, asked
/// without following a link. The identity that comes back is checked again
/// where the manifest records the published file and where the name is
/// given ([`crate::partial::finalize_bound`]).
///
/// `None` where the file system has no file ids, and on a network share
/// ([`crate::file_id::binds`]): then the publish is by path, as it always
/// was there (no staging folder outside the data folder
/// is used on such a file system: `storage::own_volume_staging`).
fn bind_part(part: &std::path::Path, written: Bound, guard: Option<&std::fs::File>) -> Result<Bound> {
    if crate::file_id::is_link(part) {
        return Err(part_replaced(part, "a link stands under its name"));
    }
    if !crate::file_id::binds(part) {
        return Ok(None);
    }
    let held = guard.and_then(crate::file_id::Identity::of_open);
    let named = crate::file_id::Identity::of_path(part);
    let bound = written.or(held).or(named);
    if [held, named].into_iter().flatten().any(|seen| Some(seen) != bound) {
        return Err(part_replaced(part, "after its last byte was written"));
    }
    Ok(bound)
}

/// For the paths that write through a file of their own (one stream, FTP):
/// the guard the segmented path holds from its writer's close, and the
/// binding ([`bind_part`]). `written`: the file the bytes went into.
async fn guard_and_bind(part: &std::path::Path, written: Bound) -> Result<(Option<std::fs::File>, Bound)> {
    let p = part.to_path_buf();
    let guard = tokio::task::spawn_blocking(move || crate::disk::open_guard(&p)).await.ok().flatten();
    let bound = bind_part(part, written, guard.as_ref())?;
    Ok((guard, bound))
}

/// The file a download published before a stop, by the receipt its resume
/// state is ([`DownloadRequest::keep_receipt`]): where it is now, and its
/// size. `None`: nothing was published, or that file is not there any more.
pub async fn published_file(staging: &crate::storage::Staging, destination: &std::path::Path) -> Option<(PathBuf, u64)> {
    DownloadSession::published_before(staging, destination).await.map(|(m, path)| (path, m.identity.size))
}

/// Say in the manifest which file is about to take the finished name, before
/// it does (ENG-061). `total`: every byte of it is committed. `None` for one
/// stream, which claims no bytes: they could not be resumed from. The name it
/// is about to take (`destination`) goes with it: the origin may have given
/// it, and the caller's own record not say so yet.
async fn record_published(resume: &ResumeStore, manifest: &mut ResumeManifest, destination: &std::path::Path, part: &std::path::Path, total: Option<u64>, bound: Bound) -> Result<()> {
    // What is recorded as published is the bound file, or nothing is. A part
    // file that could not be looked at is a disk error, not a replaced file
    // (102): the download was whole and failed as damaged.
    if let Some(bound) = bound {
        let path = part.to_path_buf();
        tokio::task::spawn_blocking(move || crate::partial::still(&path, &bound))
            .await
            .map_err(|e| Error::Other(format!("looking at the finished part file panicked: {e}")))?
            .map_err(|e| storage_or_replaced(part, "before it took its name", e))?;
    }
    let path = part.to_path_buf();
    let published = tokio::task::spawn_blocking(move || crate::resume::PublishedFile::of(&path)).await.ok().flatten();
    let Some(published) = published else { return Ok(()) };
    let mut all = crate::scheduler::RangeSet::new();
    if let Some(total) = total.filter(|t| *t > 0) {
        all.insert(ByteRange::new(0, total));
    }
    manifest.set_committed(all);
    manifest.published = Some(published);
    manifest.destination = destination.to_path_buf();
    resume.save(manifest).await
}

/// An FTP download's durable checkpoint: everything read so far flushed and
/// synced, then claimed. Returns how long the sync itself took.
async fn ftp_checkpoint(
    resume: &ResumeStore,
    file: &mut tokio::io::BufWriter<tokio::fs::File>,
    manifest: &mut ResumeManifest,
    upto: u64,
) -> Result<Duration> {
    use tokio::io::AsyncWriteExt;
    file.flush().await.map_err(crate::error::storage(upto))?;
    let began = Instant::now();
    file.get_ref().sync_data().await.map_err(crate::error::storage(upto))?;
    let took = began.elapsed();
    let mut set = crate::scheduler::RangeSet::new();
    if upto > 0 {
        set.insert(ByteRange::new(0, upto));
    }
    manifest.set_committed(set);
    resume.save(manifest).await?;
    Ok(took)
}

/// Sessions a large FTP download is split across (ENG-055).
const FTP_SESSIONS: usize = 4;
/// Below this an FTP download is one session: four logins cost more than a
/// split saves.
const FTP_SPLIT_MIN: u64 = 8 * 1024 * 1024;
/// No segment is split below this.
const FTP_MIN_SEGMENT: u64 = 2 * 1024 * 1024;
/// Failures in a row after which a session gives its segment back and stops.
const FTP_SESSION_TRIES: u32 = 3;

/// What an FTP download's sessions share (ENG-055).
struct FtpSplit {
    /// Segments no session has yet; the lowest offset is taken first.
    queue: Mutex<Vec<ByteRange>>,
    /// Bytes on disk and synced, which the manifest may claim.
    done: Mutex<crate::scheduler::RangeSet>,
    /// Bytes written, synced or not: what progress shows.
    written: AtomicU64,
    /// Sessions open now, and the most at once.
    open: AtomicU64,
    peak: AtomicU64,
    manifest: tokio::sync::Mutex<ResumeManifest>,
    /// When the sessions' next checkpoint is due (RC2 issue 11 stop
    /// latency), for the file as a whole: a session's `sync_data` flushes
    /// the file's cached writes, every session's, not its own alone.
    flush: Mutex<FtpFlush>,
}

/// The flush budget's state for an FTP download split across sessions
/// ([`FtpSplit::flush`]). The rule ([`FlushRule`]) is applied to the file's
/// bytes written since the last sync any session asked for, and each sync
/// is measured over those: timed over its own session's bytes, a sync just
/// after another's found most of them flushed already, and its cheap sample
/// pulled the shared cost down (RC2 issue 11 review). A session's own bytes
/// that another's sync flushed are claimed in the manifest at its own next
/// checkpoint: its interval at the latest, or when its segment ends.
#[derive(Debug, Default)]
struct FtpFlush {
    cost: FlushCost,
    /// [`FtpSplit::written`] when the last sync was asked for.
    asked_at: u64,
}

impl FtpSplit {
    /// Whether a session's checkpoint is due, `own_due` by its own interval
    /// or else by the file's unsynced bytes; if so, the sync is counted as
    /// asked for now, and what it newly covers is returned for its sample.
    fn checkpoint_due(&self, rule: &FlushRule, own_due: bool) -> Option<u64> {
        let mut f = self.flush.lock().unwrap();
        let written = self.written.load(Ordering::Relaxed);
        let unsynced = written.saturating_sub(f.asked_at);
        if !own_due && !rule.due(unsynced, &f.cost) {
            return None;
        }
        f.asked_at = f.asked_at.max(written);
        Some(unsynced)
    }
}

impl FtpSplit {
    /// Claim `r` as on disk and synced, and record it.
    async fn commit(&self, resume: &ResumeStore, r: ByteRange) -> Result<()> {
        if r.is_empty() {
            return Ok(());
        }
        let all = {
            let mut d = self.done.lock().unwrap();
            d.insert(r);
            d.clone()
        };
        let mut m = self.manifest.lock().await;
        m.set_committed(all);
        resume.save(&m).await
    }
}

/// What one FTP session needs, owned: it runs on a task of its own.
#[derive(Clone)]
struct FtpWorker {
    client: Arc<InterfaceClient>,
    url: crate::ftp::FtpUrl,
    local: crate::net::context::LocalDestinations,
    timeout: Duration,
    idle_limit: Duration,
    checkpoint_every: Duration,
    /// When a checkpoint is due before `checkpoint_every`.
    flush: FlushRule,
    part: PathBuf,
    resume: ResumeStore,
    rate: crate::limiter::RateLimits,
    permits: ConnectionPermits,
    cancelled: Arc<AtomicBool>,
    /// The cancel discards the files ([`SessionHandle::cancel_discard`]).
    discard: Arc<AtomicBool>,
}

impl FtpWorker {
    /// Take segments until none is left. Each is fetched on a session of its
    /// own (`REST` to its start, read to its end, the data connection then
    /// closed), so a session the server cuts loses only its own segment's
    /// unsynced tail. A session that cannot be opened (a server that takes
    /// fewer sessions than four) gives its segment back for the others.
    async fn run(self, split: Arc<FtpSplit>) -> Result<()> {
        let mut failures = 0;
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let Some(seg) = split.queue.lock().unwrap().pop() else { return Ok(()) };
            match self.segment(&split, seg).await {
                Ok(()) => failures = 0,
                Err((rest, e)) => {
                    if let Some(rest) = rest.filter(|r| !r.is_empty()) {
                        let mut q = split.queue.lock().unwrap();
                        q.push(rest);
                        q.sort_by_key(|r| std::cmp::Reverse(r.start));
                    }
                    if matches!(e, Error::Cancelled | Error::RangeIgnored | Error::DiskWrite { .. }) || matches!(e, Error::Status { status: 530 | 404, .. }) {
                        return Err(e);
                    }
                    failures += 1;
                    tracing::debug!(error = %e, failures, "an FTP session failed; its segment is given back");
                    if failures >= FTP_SESSION_TRIES {
                        return Err(e);
                    }
                    // Not at once: a server that takes few sessions counts the
                    // ones it is still closing (the probe's, a finished
                    // segment's), and every session tried again in the same
                    // instant was refused alike, the last one too (C1: the
                    // download failed 3 runs in 20 on a one-session server).
                    let until = Instant::now() + retry_backoff_jittered(failures, rand::random());
                    while Instant::now() < until && !self.cancelled.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    /// Fetch `seg`. On failure, what of it is still to fetch.
    async fn segment(&self, split: &FtpSplit, seg: ByteRange) -> std::result::Result<(), (Option<ByteRange>, Error)> {
        let whole = |e: Error| (Some(seg), e);
        // A stop ends the wait for a connection and for each of the server's
        // answers, as in `run_ftp` (A-08).
        let connect = async {
            let permit = self.permits.acquire_connection().await;
            let mut session = crate::ftp::FtpSession::open(&self.client, &self.url, self.local, self.timeout).await?;
            let data = session.retrieve(&self.client, self.local, seg.start).await?;
            Ok::<_, Error>((permit, session, data))
        };
        let (_permit, session, mut data) = until_cancelled(&self.cancelled, connect).await.unwrap_or(Err(Error::Cancelled)).map_err(whole)?;
        split.peak.fetch_max(split.open.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        let result = self.read_into(split, seg, &mut data).await;
        split.open.fetch_sub(1, Ordering::Relaxed);
        drop(data);
        // The data connection was closed at the segment's end, before the
        // file's: the server answers that with 426, and the session is done.
        drop(session);
        result
    }

    /// Sync what was written of `from..to` and claim it in the manifest.
    /// Returns how long the sync itself took.
    async fn claim(&self, split: &FtpSplit, file: &mut tokio::io::BufWriter<tokio::fs::File>, from: u64, to: u64) -> Result<Duration> {
        use tokio::io::AsyncWriteExt;
        file.flush().await.map_err(crate::error::storage(to))?;
        let began = Instant::now();
        file.get_ref().sync_data().await.map_err(crate::error::storage(to))?;
        let took = began.elapsed();
        split.commit(&self.resume, ByteRange::new(from, to)).await?;
        Ok(took)
    }

    /// Read `seg` from `data` into the part file. On failure, what of the
    /// segment is still to fetch: from the last byte synced and claimed
    /// when even that failed, else from where reading stopped.
    async fn read_into(&self, split: &FtpSplit, seg: ByteRange, data: &mut crate::ftp::DataStream) -> std::result::Result<(), (Option<ByteRange>, Error)> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        let (file, _) = crate::disk::open_part_async(options, &self.part).await.map_err(|e| (Some(seg), crate::error::storage(seg.start)(e)))?;
        let mut file = tokio::io::BufWriter::with_capacity(256 * 1024, file);
        file.seek(std::io::SeekFrom::Start(seg.start)).await.map_err(|e| (Some(seg), crate::error::storage(seg.start)(e)))?;
        let mut pos = seg.start;
        let mut synced = seg.start;
        let mut buf = vec![0u8; 64 * 1024];
        let mut last_data = Instant::now();
        let mut last_sync = Instant::now();
        let step = self.rate.slice().max(1) as usize;
        let stopped = loop {
            if pos >= seg.end {
                break None;
            }
            let want = ((seg.end - pos) as usize).min(buf.len());
            let n = match tokio::time::timeout(WAIT_TICK, data.read(&mut buf[..want])).await {
                Ok(Ok(0)) => break Some(Error::Http(format!("the FTP data connection ended at {pos}, short of {}", seg.end))),
                // Cancelled while bytes flow: what just came is not written.
                Ok(Ok(_)) if self.cancelled.load(Ordering::Relaxed) => break Some(Error::Cancelled),
                Ok(Ok(n)) => n,
                Ok(Err(e)) => break Some(Error::from(e)),
                Err(_) if self.cancelled.load(Ordering::Relaxed) => break Some(Error::Cancelled),
                Err(_) if last_data.elapsed() >= self.idle_limit => break Some(Error::Stalled(self.idle_limit)),
                Err(_) => continue,
            };
            last_data = Instant::now();
            let mut at = 0usize;
            while at < n {
                let len = (n - at).min(step);
                if self.rate.is_limited() {
                    self.rate.acquire(len as u64).await;
                    last_data = Instant::now();
                }
                file.write_all(&buf[at..at + len]).await.map_err(|e| (Some(ByteRange::new(synced, seg.end)), crate::error::storage(pos)(e)))?;
                at += len;
                pos += len as u64;
                split.written.fetch_add(len as u64, Ordering::Relaxed);
            }
            if let Some(covered) = split.checkpoint_due(&self.flush, last_sync.elapsed() >= self.checkpoint_every) {
                let took = self.claim(split, &mut file, synced, pos).await.map_err(|e| (Some(ByteRange::new(synced, seg.end)), e))?;
                split.flush.lock().unwrap().cost.note(SyncSample { took, covered });
                synced = pos;
                last_sync = Instant::now();
            }
        };
        // A cancel whose files are deleted next claims nothing more: its sync
        // would flush what nobody reads (RC2 issue 11 stop latency).
        let discarding = matches!(stopped, Some(Error::Cancelled)) && self.discard.load(Ordering::SeqCst);
        if !discarding {
            self.claim(split, &mut file, synced, pos).await.map_err(|e| (Some(ByteRange::new(synced, seg.end)), e))?;
        }
        match stopped {
            None => Ok(()),
            Some(e) => Err((Some(ByteRange::new(pos, seg.end)), e)),
        }
    }
}

impl DownloadSession {
    /// How many sessions this FTP download is split across, when more than
    /// one (ENG-055): Automatic mode, a server that says it resumes (`REST`
    /// in `FEAT`), a size it states, and enough still to fetch.
    fn ftp_sessions(&self, missing: u64) -> Option<usize> {
        if self.cfg.boost != BoostMode::Auto || !self.identity.range_capable || self.identity.size < FTP_SPLIT_MIN {
            return None;
        }
        let n = FTP_SESSIONS.min(self.cfg.limits.sanitised().per_download).min((missing / FTP_MIN_SEGMENT).max(1) as usize);
        (n > 1).then_some(n)
    }

    /// An FTP download over several sessions at once, each fetching its own
    /// segment from `REST` (ENG-055). Many servers cap each session's
    /// rate rather than the client's; this is IDM's answer to that, and
    /// FTP's only one, as a session carries one transfer.
    ///
    /// Each session is a login and a data connection of its own, made by the
    /// download's adapter and counted against the connection caps. What a
    /// session synced is claimed in the manifest as the ranges it covers, so
    /// a pause, a crash or a cut session resumes every segment where it was.
    /// A server that takes fewer sessions is simply given fewer: segments a
    /// refused session gave back are fetched by the others. One that says it
    /// resumes and then refuses `REST` gets [`Error::RangeIgnored`] back, for
    /// the caller to fetch the file whole on one session.
    async fn run_ftp_segmented<F>(&self, url: crate::ftp::FtpUrl, client: Arc<InterfaceClient>, sessions: usize, done: crate::scheduler::RangeSet, started: Instant, on_progress: &mut F) -> Result<DownloadSummary>
    where
        F: FnMut(ProgressSnapshot) + Send + 'static,
    {
        let iface = client.interface().clone();
        let total = self.identity.size;
        let part = self.req.staging.part_path(&self.req.destination);
        let already = done.total_bytes();
        let written_to = {
            // At its full length, so each session writes at its own offsets.
            let mut options = std::fs::OpenOptions::new();
            options.create(true).write(true).truncate(false);
            let (f, written_to) = crate::disk::open_part_async(options, &part).await.map_err(crate::error::storage(0))?;
            f.set_len(total).await.map_err(crate::error::storage(0))?;
            written_to
        };
        // What is missing, the largest piece halved until each session has one.
        let mut queue = done.gaps_within(total);
        while queue.len() < sessions {
            let Some((i, r)) = queue.iter().copied().enumerate().max_by_key(|(_, r)| r.len()) else { break };
            if r.len() < 2 * FTP_MIN_SEGMENT {
                break;
            }
            let mid = r.start + r.len() / 2;
            queue[i] = ByteRange::new(r.start, mid);
            queue.push(ByteRange::new(mid, r.end));
        }
        queue.sort_by_key(|r| std::cmp::Reverse(r.start));
        tracing::info!(sessions, segments = queue.len(), already, "an FTP download split across sessions");
        let split = Arc::new(FtpSplit {
            queue: Mutex::new(queue),
            done: Mutex::new(done),
            written: AtomicU64::new(already),
            open: AtomicU64::new(0),
            peak: AtomicU64::new(0),
            manifest: tokio::sync::Mutex::new(self.manifest.clone()),
            flush: Mutex::new(FtpFlush { cost: FlushCost::default(), asked_at: already }),
        });
        let worker = FtpWorker {
            client: client.clone(),
            url,
            local: self.req.context.local_destinations,
            timeout: self.cfg.client.request_timeout,
            idle_limit: self.cfg.body_idle_timeout,
            checkpoint_every: self.cfg.checkpoint_interval.max(Duration::from_millis(100)),
            flush: FlushRule::of(&self.cfg),
            part: part.clone(),
            resume: self.resume.clone(),
            rate: self.cfg.rate.clone(),
            permits: self.cfg.permits.clone(),
            cancelled: self.user_cancel.clone(),
            discard: self.discard_on_cancel.clone(),
        };
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..sessions {
            set.spawn(worker.clone().run(split.clone()));
        }
        let reason = format!("FTP, {sessions} sessions");
        let interval = self.cfg.telemetry_interval.max(Duration::from_millis(50));
        let mut speed = crate::telemetry::RateWindow::new(crate::telemetry::SPEED_WINDOW);
        speed.push(Instant::now(), 0);
        let (mut last_report, mut reported) = (Instant::now(), already);
        let mut failure: Option<Error> = None;
        loop {
            match tokio::time::timeout(interval, set.join_next()).await {
                Ok(None) => break,
                Ok(Some(joined)) => match joined {
                    Ok(Ok(())) => {}
                    Ok(Err(Error::RangeIgnored)) => {
                        set.abort_all();
                        return Err(Error::RangeIgnored);
                    }
                    Ok(Err(e)) => {
                        // A session that could not go on; the others may
                        // still finish what it gave back.
                        if failure.is_none() || matches!(e, Error::Cancelled) {
                            failure = Some(e);
                        }
                    }
                    Err(e) => failure = Some(Error::Other(format!("an FTP session panicked: {e}"))),
                },
                Err(_) => {}
            }
            if last_report.elapsed() >= interval {
                let written = split.written.load(Ordering::Relaxed);
                let since = last_report.elapsed();
                let instant = (written.saturating_sub(reported) as f64 / since.as_secs_f64()) as u64;
                speed.push(Instant::now(), written - already);
                let open = split.open.load(Ordering::Relaxed).max(1) as usize;
                let mut snap = stream_snapshot(&iface, Some(total), written, written - already, speed.rate(), instant, started, &reason, Some(&reason), self.cfg.boost);
                snap.boost.active_connections = open;
                snap.boost.target_connections = sessions;
                snap.boost.active_segments = open;
                if let Some(l) = snap.links.first_mut() {
                    l.active_connections = open;
                    l.target_connections = sessions;
                }
                on_progress(snap);
                (last_report, reported) = (Instant::now(), written);
            }
        }
        let missing = total - split.done.lock().unwrap().total_bytes().min(total);
        if missing > 0 {
            return Err(failure.unwrap_or_else(|| Error::Integrity(format!("the FTP download ended with {missing} bytes never fetched"))));
        }
        let mut manifest = split.manifest.lock().await.clone();
        let (guard, bound) = guard_and_bind(&part, written_to).await?;
        let Verified { sha256, report: verify, .. } = verify_part(&part, &self.req, None, None, bound).await?;
        let Some(destination) = publish_gate::destination(&self.req, &self.user_cancel).await else {
            return Err(Error::Cancelled);
        };
        record_published(&self.resume, &mut manifest, &self.req.destination, &part, Some(total), bound).await?;
        let finished = finalize(&self.req, destination, bound, &self.resume, &manifest).await?;
        drop(guard);
        self.clear_receipt().await?;
        let fetched = total - already;
        Ok(DownloadSummary {
            destination: finished,
            total_bytes: total,
            elapsed: started.elapsed(),
            per_interface_bytes: BTreeMap::from([(iface.id, fetched)]),
            per_source_bytes: BTreeMap::from([(0, fetched)]),
            sha256,
            verified_by: None,
            range_support: RangeSupport::OneConnection,
            used_interfaces: vec![iface.name.clone()],
            single_link_reason: Some(reason),
            boost: BoostReport {
                mode: self.cfg.boost,
                peak_connections: split.peak.load(Ordering::Relaxed) as usize,
                wire: WireStats { useful_bytes: fetched, received_bytes: fetched, network: traffic_of(&self.clients), ..Default::default() },
                ..Default::default()
            },
            checkpoints: CheckpointStats::default(),
            verify,
            integrity: IntegrityReport::default(),
            transfer_ms: 0,
            finishing_ms: 0,
            held_ms: 0,
            disk: crate::disk::DiskTiming::default(),
        })
    }
}

/// What an FTP server says about the file, as a probe outcome: its size, its
/// modification time as the validator, never the login in the URL.
/// How much an adapter's failed probe says about the download, for choosing
/// which failure to report when no adapter succeeded.
///
/// The origin's own answer on one adapter (a refused login, 404, a
/// `Retry-After`, a redirect it may not follow) says more than another
/// adapter failing to reach it at all: a refused login stays the reason,
/// rather than becoming "connection refused" from a link that cannot route
/// there and being retried as a network fault. A proxy refusing VoltGet's
/// sign-in is an answer too. A request that cannot be made on any adapter
/// (a URL it cannot use) is answered before any network is involved.
fn probe_answer_rank(e: &Error) -> u8 {
    match e {
        Error::Status { .. }
        | Error::ThrottledTooLong { .. }
        | Error::ProxyAuth
        | Error::TooManyRedirects(_)
        | Error::InsecureRedirect(_)
        | Error::BlockedDestination(_)
        | Error::InvalidUrl(_)
        | Error::UnsupportedScheme(_)
        | Error::RangeIgnored
        | Error::ContentRangeMismatch { .. } => 1,
        _ => 0,
    }
}

/// After an adapter's probe gets the origin's answer, how long the others
/// still have to succeed: twice what the answer took, at least a second.
///
/// An origin can answer adapters differently (an address-based block, a
/// regional CDN), so one refusal does not end the race at once; but an
/// adapter that cannot reach the origin no longer holds the answer up for
/// its connect timeout either.
fn answer_grace(answered_after: Duration) -> Duration {
    (answered_after * 2).max(Duration::from_secs(1))
}

/// How long a probe runs alone before the next adapter's joins it.
///
/// Long enough that an adapter which can reach the origin answers first
/// almost always, so the origin sees one probe connection (it may allow only
/// one per user: that is why Single Connection exists); short enough that
/// an adapter which cannot reach it costs a moment, not a timeout.
pub const PROBE_STAGGER: Duration = Duration::from_millis(300);

/// Probe the adapters in a staggered race and take the first to succeed,
/// cancelling the rest (the "happy eyeballs" shape of RFC 8305). The first
/// adapter starts alone; the next joins after [`PROBE_STAGGER`] without an
/// answer, or at once when a probe fails. Before, adapters were probed one
/// strictly after another, so an adapter that could not reach the origin
/// held the download (or the origin's refusal of its login, found on the
/// next adapter) up for its whole connect timeout.
///
/// Each probe has login state of its own (`with_own_auth`), so two probes
/// challenged at once do not take each other's challenge for a refused
/// login; the winner's is returned for the download to use.
///
/// When none succeeds: the best-ranked failure ([`probe_answer_rank`]),
/// the first of its rank to arrive. Once one adapter has the origin's
/// answer, the others have [`answer_grace`] left to do better.
pub async fn probe_http_at_once(
    clients: &[Arc<InterfaceClient>],
    url: &str,
    ctx: &RequestContext,
) -> Result<(crate::probe::ProbeOutcome, usize, RequestContext)> {
    probe_http_at_once_from(clients, url, ctx, None).await.map(|(outcome, i, ctx, _)| (outcome, i, ctx))
}

/// [`probe_http_at_once`], each adapter asking from byte `from` to the end
/// of the file, or to the end given, when `from` is given
/// ([`crate::probe::http::probe_from`]):
/// the winner's response comes back with its body unread, for the
/// download's first worker. A probe that loses the race is dropped with its
/// response, unread.
pub(crate) async fn probe_http_at_once_from(
    clients: &[Arc<InterfaceClient>],
    url: &str,
    ctx: &RequestContext,
    from: Option<(u64, Option<u64>)>,
) -> Result<(crate::probe::ProbeOutcome, usize, RequestContext, Option<crate::probe::http::HeldResponse>)> {
    let started = Instant::now();
    let mut set = tokio::task::JoinSet::new();
    let mut next = 0usize;
    let start_next = |set: &mut tokio::task::JoinSet<_>, next: &mut usize| {
        let i = *next;
        *next += 1;
        let (c, url, ctx) = (clients[i].clone(), url.to_string(), ctx.with_own_auth());
        set.spawn(async move {
            // The probe is a request to the origin too: it passes the
            // origin's gate (`net::pacing`), so a resume or a second download
            // does not spend a paced origin's burst before its workers do.
            let ticket = admit_probe(c.interface().id, &url).await;
            let probed = match from {
                None => crate::probe::probe(&c, &url, &ctx).await.map(|o| (o, None)),
                Some((n, to)) => crate::probe::http::probe_from(&c, &url, &ctx, n, to).await,
            };
            if let Some(t) = ticket {
                match &probed {
                    Ok(_) => t.granted(Instant::now()),
                    // The download's first request, refused with a wait named
                    // and nothing served: the origin refusing everything for
                    // now, as the session reads a lone request refused while
                    // nothing is served. Its wait is honoured as it is, and
                    // the origin opened again by acknowledgement (a gate
                    // already paced is paced harder, as before). Read as
                    // request pressure, it paced the whole download at one
                    // request per 2 s and remembered that for six hours: a
                    // 503 outage at the start of a 40 MiB download from an
                    // open origin took 19.2 s, and the next downloads were
                    // paced too (77, `learning_sequence`).
                    Err(Error::ThrottledTooLong { retry_after, .. }) => t.cooled_down(Instant::now(), *retry_after),
                    // A bare 503 is overload, as the session reads it: no
                    // pace (77: one paced the download, remembered 6 h).
                    Err(Error::Status { status: 429, .. }) => t.refused(Instant::now(), None),
                    Err(_) => {}
                }
            }
            (i, ctx, probed)
        });
    };
    if clients.is_empty() {
        return Err(Error::NoUsableInterface("no adapter is available for this download".into()));
    }
    start_next(&mut set, &mut next);
    let mut join_at = tokio::time::Instant::now() + PROBE_STAGGER;
    let mut kept: Option<Error> = None;
    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        if set.is_empty() {
            if next < clients.len() {
                start_next(&mut set, &mut next);
                join_at = tokio::time::Instant::now() + PROBE_STAGGER;
                continue;
            }
            break;
        }
        let wake = match (deadline, next < clients.len()) {
            (Some(d), true) => Some(d.min(join_at)),
            (Some(d), false) => Some(d),
            (None, true) => Some(join_at),
            (None, false) => None,
        };
        let joined = match wake {
            Some(w) => match tokio::time::timeout_at(w, set.join_next()).await {
                Ok(j) => j,
                Err(_) => {
                    let now = tokio::time::Instant::now();
                    if deadline.is_some_and(|d| now >= d) {
                        tracing::info!("the origin answered; not waiting longer for the other adapters");
                        break;
                    }
                    if next < clients.len() && now >= join_at {
                        start_next(&mut set, &mut next);
                        join_at = now + PROBE_STAGGER;
                    }
                    continue;
                }
            },
            None => set.join_next().await,
        };
        let Some(joined) = joined else { continue };
        let (i, ctx, probed) = match joined {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "an adapter's probe task failed");
                continue;
            }
        };
        match probed {
            // Dropping the set cancels the probes still running.
            Ok((outcome, held)) => return Ok((outcome, i, ctx, held)),
            Err(e) => {
                tracing::warn!(adapter = %clients[i].interface().name, error = %e, "probe failed on this adapter");
                let rank = probe_answer_rank(&e);
                if rank > 0 && deadline.is_none() {
                    deadline = Some(tokio::time::Instant::now() + answer_grace(started.elapsed()));
                }
                if kept.as_ref().is_none_or(|k| rank > probe_answer_rank(k)) {
                    kept = Some(e);
                }
                // A failure is no reason to wait out the stagger.
                if next < clients.len() {
                    start_next(&mut set, &mut next);
                    join_at = tokio::time::Instant::now() + PROBE_STAGGER;
                }
            }
        }
    }
    Err(kept.unwrap_or_else(|| Error::Other("probe failed on every adapter".into())))
}

/// Wait for the origin's gate to admit a probe over `iface`
/// ([`crate::net::pacing::admit_waiting`]).
async fn admit_probe(iface: InterfaceId, url: &str) -> Option<crate::net::pacing::Ticket> {
    let uri: http::Uri = url.parse().ok()?;
    crate::net::pacing::admit_waiting(iface, &uri).await
}

/// FTP is probed one adapter after another, as before: a probe is a login,
/// and a server that allows one session per user (or per address) would
/// refuse the others, or the download itself behind a probe not yet gone.
async fn probe_ftp_in_turn(
    clients: &[Arc<InterfaceClient>],
    u: &crate::ftp::FtpUrl,
    req: &DownloadRequest,
    cfg: &SessionConfig,
) -> Result<(crate::probe::ProbeOutcome, usize)> {
    let mut kept: Option<Error> = None;
    for (i, c) in clients.iter().enumerate() {
        match ftp_probe(c, u, req, cfg).await {
            Ok(o) => return Ok((o, i)),
            Err(e) => {
                tracing::warn!(adapter = %c.interface().name, error = %e, "probe failed on this adapter");
                if kept.as_ref().is_none_or(|k| probe_answer_rank(&e) >= probe_answer_rank(k)) {
                    kept = Some(e);
                }
            }
        }
    }
    Err(kept.unwrap_or_else(|| Error::Other("probe failed on every adapter".into())))
}

async fn ftp_probe(
    client: &InterfaceClient,
    url: &crate::ftp::FtpUrl,
    req: &DownloadRequest,
    cfg: &SessionConfig,
) -> Result<crate::probe::ProbeOutcome> {
    let mut s = crate::ftp::FtpSession::open(client, url, req.context.local_destinations, cfg.client.request_timeout).await?;
    let facts = s.facts().await?;
    s.quit().await;
    let name = url.path.rsplit('/').next().filter(|n| !n.is_empty()).map(str::to_string);
    Ok(crate::probe::ProbeOutcome {
        identity: ResourceIdentity {
            final_url: url.display(),
            size: facts.size.unwrap_or(0),
            validator: facts.modified.map(Validator::LastModified).unwrap_or(Validator::None),
            content_type: None,
            range_capable: facts.rest,
        },
        range_support: RangeSupport::OneConnection,
        redirect_chain: vec![url.display()],
        suggested_file_name: name,
        last_modified: None,
        server_digest: None,
    })
}

/// Give the finished part file its name, off the async threads. A download
/// to be marked as from the Internet is marked first (ENG-067): the mark is
/// the file's, so the name it takes never appears without it. Then once more
/// where it landed, a no-op when it carried the same mark there.
///
/// `bound`: the file this run wrote and verified ([`bind_part`]). No other
/// file takes the name, whatever stands at the part path by now (F15).
///
/// `record` in `resume`: what [`record_published`] wrote. Across volumes the
/// finished file is a copy, another file than the part, and it is written
/// there in the part's place once it is whole and before it takes the name.
async fn finalize(req: &DownloadRequest, destination: PathBuf, bound: Bound, resume: &ResumeStore, record: &ResumeManifest) -> Result<PathBuf> {
    // The part is where the transfer put it, by the request's destination,
    // whatever destination a publish gate opened to (RC2 issue 12).
    let part = req.staging.part_path(&req.destination);
    let mark = req.mark_of_the_web.clone();
    let (resume, mut record) = (resume.clone(), record.clone());
    let finished = tokio::task::spawn_blocking(move || {
        let marked = |path: &std::path::Path| {
            if let Some(Err(e)) = mark.as_ref().map(|m| m.write(path)) {
                tracing::debug!(error = %e, "a downloaded file could not be marked as from the Internet");
            }
        };
        // Linux: the part is still a regular file of this user's (never a
        // link, which `link()` would publish as the link itself) in a folder
        // that is still private (F2 item 3). Nothing to check elsewhere.
        crate::storage::publishable(&part)?;
        // Before the mark is written to it: only ever to the bound file.
        if let Some(bound) = &bound {
            crate::partial::still(&part, bound)?;
        }
        marked(&part);
        let finished = crate::partial::finalize_telling(&part, &destination, bound, &mut |copy| {
            if let Some(published) = crate::resume::PublishedFile::of(copy) {
                record.published = Some(published);
                resume.save_now(&record).map_err(|e| std::io::Error::other(format!("the finished copy could not be recorded: {e}")))?;
            }
            Ok(())
        })?;
        marked(&finished);
        Ok::<_, std::io::Error>(finished)
    })
    .await
    .map_err(|e| Error::Other(format!("finishing task panicked: {e}")))?
    .map_err(|e| if crate::partial::was_replaced(&e) { part_replaced(&req.staging.part_path(&req.destination), "as it took its name") } else { crate::error::storage(0)(e) })?;
    // Until its resume state is cleared, a stop now leaves a finished file
    // the next start adopts (ENG-061, `tests/published_crash.rs`).
    tracing::info!(file = %finished.display(), "the finished file took its name");
    Ok(finished)
}

/// A progress reading for the single stream: one link, one connection, and a
/// total only when the origin gave one. `reason` is why Multi-Link is not in
/// use, `boost_reason` why Volt Boost is not; chosen off, Volt Boost gives no
/// reason, as in [`boost_snapshot`].
#[allow(clippy::too_many_arguments)]
fn stream_snapshot(
    iface: &NetInterface,
    total: Option<u64>,
    written: u64,
    this_attempt: u64,
    smoothed_bps: u64,
    instant_bps: u64,
    started: Instant,
    reason: &str,
    boost_reason: Option<&str>,
    mode: BoostMode,
) -> ProgressSnapshot {
    let eta = match total {
        Some(t) if smoothed_bps > 0 => Some(Duration::from_secs(t.saturating_sub(written) / smoothed_bps)),
        _ => None,
    };
    ProgressSnapshot {
        total_bytes: total.unwrap_or(0),
        length_known: total.is_some(),
        committed_bytes: written,
        aggregate_bps: smoothed_bps,
        // One stream reads every byte it keeps.
        wire_bps: smoothed_bps,
        instant_bps,
        links: vec![LinkTelemetry {
            interface_id: iface.id.if_index,
            name: iface.name.clone(),
            local_ip: iface.primary_ipv4().map(|a| a.to_string()),
            kind: iface.kind.as_str().to_string(),
            health: LinkHealth::Healthy,
            active_connections: 1,
            target_connections: 1,
            bytes_committed: written,
            bytes_received: written,
            smoothed_bps,
            instant_bps,
            rate_bps: smoothed_bps,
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
        }],
        multi_link_active: false,
        multi_link_reason: Some(reason.to_string()),
        elapsed: started.elapsed(),
        eta,
        boost: BoostSnapshot {
            mode,
            state: if mode == BoostMode::SingleConnection { BoostState::SingleConnection } else { BoostState::Unavailable },
            active_connections: 1,
            target_connections: 1,
            active_segments: 1,
            contributing_interfaces: 1,
            disk_pressure: Default::default(),
            reason: boost_reason.filter(|_| mode != BoostMode::SingleConnection).map(str::to_string),
            // One stream reads every byte it is sent and keeps it.
            wire: WireStats { useful_bytes: this_attempt, received_bytes: this_attempt, ..Default::default() },
            disk: Default::default(),
            last_change: None,
            transport: Default::default(),
        },
        range_map: None,
        sources: Vec::new(),
        // One stream, no segments: nothing for the per-request rows.
        requests: Vec::new(),
    }
}

/// One Volt Boost step: sample every link, let its controller decide, then
/// enforce the per-download budget across links.
///
/// Runs on the supervisor's tick, never on a worker, so a decision can never
/// race the measurement it was based on.
/// Join a link to its origin's coordination (`SessionConfig::coordinator`),
/// starting it within its share of a limit the origin has already given.
fn join_origin(
    cfg: &SessionConfig,
    final_url: &str,
    id: InterfaceId,
    st: &mut LinkState,
) -> Option<crate::scheduler::coordinator::Membership> {
    let coord = cfg.coordinator.as_ref()?;
    let origin = crate::net::context::Origin::parse(final_url).ok()?;
    let m = coord.join(&origin.to_string(), id);
    if let Some(share) = m.start_share(st.controller.target()) {
        st.controller.set_budget(Some(share), Instant::now());
    }
    Some(m)
}

/// Once a tick, not per write: each link's new deliveries are recorded for
/// the process, and each link learns when its origin last delivered to its
/// network in any download (`net::deadlines`). That is what tells a refusal
/// on the download's only path from an origin that is gone (W2 F14/F16,
/// `LinkState::REFUSED_PATH_HOLD`). The links are not held while the
/// addresses and the process record are looked at.
fn refresh_origin_service(shared: &Shared, now: Instant) {
    let committed: Vec<(InterfaceId, u64, bool)> = shared
        .links
        .lock()
        .unwrap()
        .iter()
        .map(|(id, st)| (*id, st.bytes_committed, st.bytes_committed > st.served_noted))
        .collect();
    let mut seen = Vec::with_capacity(committed.len());
    for (id, bytes, fresh) in committed {
        let Ok(uri) = link_url(shared, id).parse::<http::Uri>() else { continue };
        if fresh {
            crate::net::deadlines::note_served(id, &uri, now);
        }
        seen.push((id, bytes, crate::net::deadlines::last_served(id, &uri)));
    }
    let mut links = shared.links.lock().unwrap();
    for (id, bytes, at) in seen {
        if let Some(st) = links.get_mut(&id) {
            st.served_noted = st.served_noted.max(bytes);
            st.origin_served_at = at;
        }
    }
}

/// Whether the disk, not the network, held the bytes over the window since
/// the previous tick (RC2 issue 11 F3): the disk writer was busy, writing
/// or syncing, for at least [`DISK_BOUND_BUSY`] of it, the operation still
/// running included (a sync of several seconds counts in every window it
/// spans). The first tick has no window and is not.
fn disk_bound(shared: &Shared, now: Instant) -> bool {
    let read = shared.writer.busy_micros(now);
    next_busy_window(&mut shared.disk_busy_seen.lock().unwrap(), now, read)
}

/// [`disk_bound`]'s step at a tick, from the writer's busy time `read` at
/// `now`: the baseline kept for the next window (never below the stored
/// one, [`monotone_busy`]) and whether the window since the last was the
/// disk's ([`is_disk_bound`]).
fn next_busy_window(seen: &mut Option<(Instant, u64)>, now: Instant, read: u64) -> bool {
    let busy = monotone_busy(*seen, read);
    let before = seen.replace((now, busy));
    is_disk_bound(before, (now, busy))
}

/// A reading of the writer's busy time, never below the one stored before
/// it (F3 review). A reading taken as an operation ends, gone from
/// `op_started` and its time not yet added, is low by what of it ran.
/// Stored as it was, it lowered the baseline, and the next window counted
/// that time again and could look disk-bound on time already counted. The
/// baseline only ever grows.
fn monotone_busy(before: Option<(Instant, u64)>, read: u64) -> u64 {
    before.map_or(read, |(_, was)| read.max(was))
}

/// [`disk_bound`]'s rule, from two readings of the writer's busy time.
fn is_disk_bound(before: Option<(Instant, u64)>, (now, busy): (Instant, u64)) -> bool {
    let Some((then, was)) = before else { return false };
    let window = now.saturating_duration_since(then).as_micros() as u64;
    window > 0 && busy.saturating_sub(was) as f64 >= DISK_BOUND_BUSY * window as f64
}

fn boost_tick(shared: &Arc<Shared>, now: Instant) {
    refresh_origin_service(shared, now);
    let remaining = shared.ledger.lock().unwrap().outstanding_bytes();
    shared.outstanding_hint.store(remaining, Ordering::Relaxed);
    // Diagnostics: what each link holds on lease, for the transfer report.
    let reserved = shared.ledger.lock().unwrap().reserved_by_iface();
    shared.transfer.sample_reserved(now, reserved);
    let disk = shared.writer.pressure();
    let disk_bound = disk_bound(shared, now);
    if disk_bound {
        tracing::debug!("the disk held the bytes this window: volt boost judges nothing (only a saturated queue sheds)");
    }
    let limits = shared.cfg.limits.sanitised();

    let base_uri: Option<http::Uri> = shared.base_url.parse().ok();
    // Each link's HTTP/2 cut meter, read before the links are locked (c16).
    let mut meters: BTreeMap<InterfaceId, (u64, u64)> = BTreeMap::new();
    for c in shared.all_clients.lock().unwrap().iter() {
        let (cuts, bytes) = c.cut_overshoot_settled();
        let m = meters.entry(c.interface().id).or_default();
        *m = (m.0 + cuts, m.1 + bytes);
    }
    let mut links = shared.links.lock().unwrap();
    let mut wants: Vec<(InterfaceId, usize, f64)> = Vec::with_capacity(links.len());
    let mut refused_now: Vec<InterfaceId> = Vec::new();
    for (id, st) in links.iter_mut() {
        // An origin the process paces (refused in this download or another,
        // or remembered) counts requests: this link's are long from now,
        // whether or not it was refused itself (`request_economy`).
        if st.refusals == 0 && !id.is_mirror() && base_uri.as_ref().is_some_and(|u| crate::net::pacing::is_paced(*id, u)) {
            st.refusals = 1;
        }
        // An adapter that went away may have come back. It rejoins on
        // probation — one connection, new sockets bound to its own source
        // address — and a single failure benches it again for twice as long.
        // Nothing already bound to another adapter is ever moved onto it.
        // A mirror lane not yet proven is checked again instead
        // (`mirrors::recheck_due`): probation would send it work first.
        if st.due_for_rejoin(now) && !(id.is_mirror() && st.source != SourceState::Own) {
            // Why it was benched, never the message: a status and a kind,
            // no address or URL.
            tracing::info!(
                iface = %id,
                failure = st.last_failure.map(LinkFailure::as_str),
                status = st.last_status,
                failed_in_a_row = st.consecutive_errors,
                "retrying an offline link on probation"
            );
            st.begin_recovery();
        }
        st.sample(now);
        if let Some(m) = meters.get(id) {
            st.cut_meter = *m;
        }
        // A new refusal since the last tick is an answer; a `Retry-After`
        // still running only stops the link climbing (and sending).
        let refused = st.throttle_events > st.throttle_events_seen;
        let refusal = st.take_refusal();
        let served_cooldown = st.pending_cooldown_served.take();
        let served_at_refusal = match refusal {
            RefusalKind::Cooldown => served_cooldown,
            _ => st.pending_served.take(),
        };
        // The coordinator shares a *connection* total: only a refusal that
        // answered the level is its business.
        if refused && refusal == RefusalKind::Connections {
            refused_now.push(*id);
        }
        let throttled = refused || st.is_throttled(now);
        st.throttle_events_seen = st.throttle_events;
        let usable = st.health.accepts_work() && st.health != LinkHealth::Recovering && !st.source.is_pending();
        // Pressure the current level drew itself: answers to requests it
        // issued, as against late answers to an earlier level's.
        let (hard_at_level, unanswered_at_level) = st.pressure_at(st.controller.changes());
        let decision = st.controller.tick(LinkSignals {
            now,
            committed_bytes: st.bytes_committed,
            errors: st.pressure_errors(),
            hard_at_level,
            unanswered: st.unanswered,
            unanswered_at_level,
            throttled,
            refusal,
            disk,
            disk_bound,
            remaining_bytes: remaining,
            usable,
            active_connections: Some(st.active_connections),
            cut_bytes: st.trusted_cut_bytes(),
            served_at_refusal,
        });
        if let Decision::Change { from, to, reason } = decision {
            shared.connection_changes.fetch_add(1, Ordering::Relaxed);
            *shared.last_change.lock().unwrap() = Some((from, to, reason, now));
            tracing::debug!(iface = %id, from, to, ?reason, "volt boost changed a link's connections");
        }
        let want = if st.health.accepts_work() {
            st.controller.target()
        } else {
            0
        };
        wants.push((*id, want, st.throughput.bps()));
    }

    // The per-download budget. Links earned their levels independently; if
    // together they exceed it, share by measured throughput.
    let pairs: Vec<(usize, f64)> = wants.iter().map(|(_, w, b)| (*w, *b)).collect();
    let alloc = allocate_budget(&pairs, rate_budget(&shared.cfg.rate, limits.per_download));
    for ((id, want, _), got) in wants.iter().zip(alloc) {
        if got < *want {
            if let Some(st) = links.get_mut(id) {
                if let Decision::Change { .. } = st.controller.clamp_to(got, now) {
                    shared.connection_changes.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    // The origin's shared limit, if any download on this origin and network
    // learned one: each link reports, and is held to its share. A refusal
    // this tick is the origin's answer, at the level the link keeps.
    {
        let memberships = shared.memberships.lock().unwrap();
        if !memberships.is_empty() {
            let preview = shared.prefix.wanted.load(Ordering::Relaxed) > shared.prefix.written.load(Ordering::Relaxed);
            for (id, st) in links.iter_mut() {
                let Some(m) = memberships.get(id) else { continue };
                let target = st.controller.target();
                // Held at its share, it may want more than it shows.
                let want = match st.controller.budget() {
                    Some(b) if target >= b => b + 1,
                    _ => target,
                };
                let budget = m.tick(crate::scheduler::coordinator::Report {
                    now,
                    want,
                    active: st.active_connections,
                    refused_at: refused_now.contains(id).then_some(target),
                    preview,
                });
                if let Decision::Change { .. } = st.controller.set_budget(budget, now) {
                    shared.connection_changes.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    // The decision log: every new decision on every link, into the report
    // and the debug log. Counts and rates only.
    let mut log = shared.decisions.lock().unwrap();
    for (id, st) in links.iter_mut() {
        let logged = st.controller.decisions_logged();
        let new = logged.saturating_sub(st.decisions_seen) as usize;
        st.decisions_seen = logged;
        let recent: Vec<_> = st.controller.decisions().copied().collect();
        for d in &recent[recent.len().saturating_sub(new)..] {
            tracing::debug!(
                iface = %id,
                state = ?d.state,
                from = d.from,
                to = d.to,
                why = ?d.why,
                mean_bps = d.mean_bps.map(|b| b as u64),
                best_bps = d.best_bps.map(|b| b as u64),
                high_water = d.high_water,
                active = st.active_connections,
                errors = st.total_errors,
                "volt boost decision"
            );
            if log.len() < DECISION_LOG_CAP {
                log.push(DecisionEntry {
                    at: d.at.saturating_duration_since(shared.started),
                    interface: *id,
                    state: d.state,
                    from: d.from,
                    to: d.to,
                    why: d.why,
                    mean_bps: d.mean_bps,
                    best_bps: d.best_bps,
                    high_water: d.high_water,
                    active_connections: st.active_connections,
                    errors: st.total_errors,
                    unanswered: st.unanswered,
                });
            }
        }
    }
    drop(log);

    let active: usize = links.values().map(|s| s.active_connections).sum();
    shared
        .peak_connections
        .fetch_max(active as u64, Ordering::Relaxed);

    // Continuous streams: parked workers wait for this instead of polling.
    // Everything their admission reads, per link; any change wakes them.
    // Read only: nothing here changes a level or a decision.
    if shared.cfg.continuous_streams {
        let seen: Vec<_> = links
            .iter()
            .map(|(id, st)| {
                (
                    *id,
                    target_connections(st, now),
                    st.health.accepts_work(),
                    st.source.is_pending(),
                    st.epoch,
                    stands_down_for_tail(shared, &links, *id, st),
                )
            })
            .collect();
        let mut last = shared.admission_seen.lock().unwrap();
        if *last != seen {
            *last = seen;
            shared.admission.notify_waiters();
        }
        drop(last);

        // Continuous streams: future work owned by a request that has fallen
        // behind leaves it (`ChunkLedger::release_stragglers`). Everything
        // read from the links is read first: the ledger is never locked while
        // they are.
        let aggregate: f64 = links
            .values()
            .filter(|s| s.health.accepts_work())
            .map(|s| s.throughput.bps())
            .filter(|b| b.is_finite() && *b > 0.0)
            .sum();
        let on_the_wire: BTreeMap<InterfaceId, u64> =
            links.iter().filter_map(|(id, s)| Some((*id, s.in_flight_estimate()?))).collect();
        let latency: BTreeMap<InterfaceId, Duration> = links.iter().filter_map(|(id, s)| Some((*id, s.response_latency?))).collect();
        // How long a request may deliver nothing before it is given back:
        // as long as a takeover waits (`takeover_graces`), and on a link with
        // no latency measured only while another link delivers.
        let silent: BTreeMap<InterfaceId, Duration> = links
            .iter()
            .filter_map(|(id, s)| {
                let others_deliver = links.iter().any(|(o, t)| o != id && t.throughput.bps() > 0.0);
                match s.response_latency {
                    Some(l) => Some((*id, (l * 3).max(SILENT_LEASE_GRACE))),
                    None => others_deliver.then_some((*id, 2 * SILENT_LEASE_GRACE)),
                }
            })
            .collect();
        // Links another one outpaces by the straggler factor: only their
        // pieces of a preview's start are given back to be fetched sooner.
        let rates: BTreeMap<InterfaceId, f64> = links
            .iter()
            .filter(|(_, s)| s.health.accepts_work())
            .map(|(id, s)| (*id, s.throughput.bps()))
            .filter(|(_, b)| b.is_finite())
            .collect();
        let outpaced: BTreeSet<InterfaceId> = rates
            .iter()
            .filter(|(id, r)| rates.iter().any(|(o, f)| o != *id && *f > 0.0 && *f >= STRAGGLER_FACTOR * **r))
            .map(|(id, _)| *id)
            .collect();
        // Links an origin has told to wait (`Retry-After`): what they have in
        // flight was granted and is all they may carry until the deadline.
        let parked: BTreeSet<InterfaceId> = links.iter().filter(|(_, s)| s.is_throttled(now)).map(|(id, _)| *id).collect();
        drop(links);
        // The only link that takes work: a request's future given back for
        // its rate comes back to the same worker, which continues from where
        // its lease now ends (`Placement::Continued`), on the same
        // connection: one more request, what the cut threw away, and nothing
        // gained. ENG-044 found it on one connection (a renewal's proof
        // shares the link for a moment, the one request's rate dips, and it
        // was cut and asked again on every renewal). c13: on any number of
        // connections. Since c12 each asks once for its whole share, so any
        // flow at under half the others' rate looked a straggler; B5
        // (cdn.kernel.org) gave back 11-47 futures a download, each re-asked
        // by its own worker, received 1.10-1.17 times the file where IDM
        // received 1.05-1.07, and ran 41-95 requests on 16-32 connections.
        // A slow flow's work moves only to a worker that has none: the end
        // of the download is shared out by splits and takeovers
        // (`ChunkLedger::reclaim_economical`), priced at what they cost. Not
        // judged by rate on one link then; a silent request is still given
        // back, and with a second link everything is as before.
        let one_link = rates.len() <= 1;
        let aggregate = if one_link { 0.0 } else { aggregate };
        release_stragglers(shared, now, remaining, aggregate, &on_the_wire, &latency, &silent, &outpaced, &parked);
        note_stragglers(shared);
    }
}

/// Wake parked workers when a link has a straggler it did not have at the
/// last tick (102). What a request is judged by ([`ChunkLedger::observe_rates`])
/// moves here, at a tick, and it is what lets a parked worker in to replace
/// it ([`straggler_room`]); nothing else of its admission has to change. A
/// parked worker was told nothing then and looked again when
/// [`PARK_FALLBACK`] ran out: at the end of a download on one link a request
/// that had collapsed trickled on for up to a second more before an idle
/// worker took it over. Seen by a worker with no rate of its own, so by its
/// link's average; one that judges otherwise still looks by itself, as before.
fn note_stragglers(shared: &Arc<Shared>) {
    if shared.cfg.boost != BoostMode::Auto || !in_tail(&shared.cfg, shared.ledger.lock().unwrap().outstanding_bytes()) {
        return;
    }
    let ids: Vec<InterfaceId> = shared.links.lock().unwrap().keys().copied().collect();
    let mut more = false;
    for id in ids {
        // Read before the ledger is locked.
        let mut terms = split_terms(shared, id);
        terms.tail = true;
        let found = shared.ledger.lock().unwrap().stragglers_on(id, WorkerId(u64::MAX), &terms);
        more |= found > shared.stragglers_seen.lock().unwrap().insert(id, found).unwrap_or(0);
    }
    if more {
        shared.admission.notify_waiters();
    }
}

/// While a preview waits for the start of the file, the least of it one
/// request is given: a smaller piece costs more in its request than it
/// saves.
pub const PREFIX_PIECE_MIN: u64 = 128 * 1024;

/// A preview waits for the start of the file ([`SessionHandle::want_prefix`]).
///
/// Says how much of the start is written, every time. When the start is
/// first asked for, makes room for it ([`ChunkLedger::yield_to_prefix`]):
/// requests past it give back their future and their workers come back for
/// a piece of the start each ([`ChunkLedger::acquire_prefix`]), so the
/// start arrives at the download's pace rather than one request's share of
/// it. Once it is written, placement goes on exactly as before.
///
/// The pieces are the missing start shared among the connections every
/// link runs now, at least [`PREFIX_PIECE_MIN`]. A request giving back keeps
/// what one of its link's responses has on the wire, as a straggler does.
/// While the start is fetched, when it is due at every link's measured rate
/// is kept up to date, and a piece that would arrive long after it is
/// given back ([`release_stragglers`]). Continuous streams only.
fn prefix_step(shared: &Arc<Shared>) {
    let p = &shared.prefix;
    let wanted = p.wanted.load(Ordering::Relaxed);
    let asked = shared.cfg.continuous_streams && wanted > 0 && p.served.load(Ordering::Relaxed) != wanted;
    let fetching = shared.cfg.continuous_streams && wanted > 0 && p.active_end.load(Ordering::Relaxed) > 0;
    // Everything read from the links is read first: the ledger is never
    // locked while they are.
    let rate = (asked || fetching).then(|| {
        let links = shared.links.lock().unwrap();
        links.values().filter(|s| s.health.accepts_work()).map(|s| s.throughput.bps()).filter(|b| b.is_finite() && *b > 0.0).sum::<f64>()
    });
    let room = asked.then(|| {
        let links = shared.links.lock().unwrap();
        let now = Instant::now();
        let streams: u64 = links
            .values()
            .filter(|s| s.health.accepts_work())
            .map(|s| target_connections(s, now) as u64)
            .sum();
        let wire: BTreeMap<InterfaceId, u64> = links.iter().filter_map(|(id, s)| Some((*id, s.in_flight_estimate()?))).collect();
        (streams.max(1), wire)
    });
    let mut l = shared.ledger.lock().unwrap();
    let have = l.written_prefix();
    p.written.fetch_max(have, Ordering::Relaxed);
    if !shared.cfg.continuous_streams || wanted == 0 {
        return;
    }
    let end = wanted.min(l.total());
    // When what is missing of the start is due, at the rate measured now.
    let due = rate.filter(|r| *r > 0.0).map_or(0, |r| ((end.saturating_sub(have)) as f64 / r * 1000.0).ceil() as u64);
    p.due_ms.store(due, Ordering::Relaxed);
    if have >= end {
        p.served.store(wanted, Ordering::Relaxed);
        if p.active_end.swap(0, Ordering::Relaxed) > 0 {
            drop(l);
            tracing::debug!(bytes = end, "the start of the file a preview waits for is written; placement goes on as before");
        }
        return;
    }
    let Some((streams, wire)) = room else { return };
    let piece = (end - have).div_ceil(streams).max(PREFIX_PIECE_MIN).next_multiple_of(PLACEMENT_ALIGN);
    let keep = |i: InterfaceId| wire.get(&i).copied().unwrap_or(LinkState::MIN_IN_FLIGHT);
    let released = l.yield_to_prefix(end, piece, &keep);
    p.piece.store(piece, Ordering::Relaxed);
    p.active_end.store(end, Ordering::Relaxed);
    p.served.store(wanted, Ordering::Relaxed);
    drop(l);
    let bytes: u64 = released.iter().map(|r| r.range.len()).sum();
    shared.transfer.prefix_released.fetch_add(released.len() as u64, Ordering::Relaxed);
    shared.transfer.prefix_released_bytes.fetch_add(bytes, Ordering::Relaxed);
    tracing::info!(bytes = end, written = have, piece, gave_back = released.len(), "a preview waits for the start of the file: it is fetched first");
    shared.freed(bytes);
}

/// Continuous streams: how long a request's delivery rate is measured over.
/// Two Volt Boost ticks, so a window always spans whole ticks.
fn lease_rate_window(cfg: &SessionConfig) -> Duration {
    (cfg.telemetry_interval * 2).max(Duration::from_millis(200))
}

/// Whether a download with `outstanding` bytes not yet written is in its
/// tail ([`ChunkPolicy::tail_threshold`]).
fn in_tail(cfg: &SessionConfig, outstanding: u64) -> bool {
    outstanding < cfg.chunk_policy.tail_threshold
}

/// The least work worth moving from one request to another: a split's
/// remainder and steal, and a straggler's release. In the tail, a small
/// request on a slow flow is exactly the straggler worth taking, so it
/// shrinks to an eighth, never below 16 KiB. The release used the whole
/// 512 KiB there too, which a resumed download's sub-1 MB holes never reach
/// (RC2 tail stall, F3).
fn min_steal(cfg: &SessionConfig, tail: bool) -> u64 {
    if tail {
        (cfg.min_steal_bytes / 8).max(16 * 1024)
    } else {
        cfg.min_steal_bytes
    }
}

/// Continuous streams: measure each request's own rate, then free the future
/// of any that would finish long after the download is expected to
/// (`remaining` bytes at `aggregate_bps`). Such a request keeps only what its
/// response has on the wire, by its own rate at its link's `latency` where it
/// has one (F1), and its worker asks again; a release is at least the
/// smallest steal ([`min_steal`]: in the tail, the tail's, F3), and twice
/// that in-flight amount.
///
/// A `parked` link (under an origin's `Retry-After`) gives nothing back:
/// its worker could not ask for the rest before the deadline, and cutting a
/// response the origin granted only throws away what it is still sending.
/// With one link the caller passes no `aggregate_bps` (c13): only silence is
/// judged, since the future would come back to the same worker.
#[allow(clippy::too_many_arguments)]
fn release_stragglers(
    shared: &Arc<Shared>,
    now: Instant,
    remaining: u64,
    aggregate_bps: f64,
    on_the_wire: &BTreeMap<InterfaceId, u64>,
    latency: &BTreeMap<InterfaceId, Duration>,
    silent: &BTreeMap<InterfaceId, Duration>,
    outpaced: &BTreeSet<InterfaceId>,
    parked: &BTreeSet<InterfaceId>,
) {
    let window = lease_rate_window(&shared.cfg);
    let mut l = shared.ledger.lock().unwrap();
    l.observe_rates(now, window);
    // With nothing to measure the download by, no request is judged by rate.
    let eta = (remaining > 0 && aggregate_bps.is_finite() && aggregate_bps > 0.0)
        .then(|| Duration::from_secs_f64(remaining as f64 / aggregate_bps));
    let tail = in_tail(&shared.cfg, l.outstanding_bytes());
    let floor = min_steal(&shared.cfg, tail);
    let wire = |r: &Lease| {
        r.in_flight(latency.get(&r.iface).copied())
            .or_else(|| on_the_wire.get(&r.iface).copied())
            .unwrap_or(LinkState::MIN_IN_FLIGHT)
    };
    let least = |r: &Lease| if parked.contains(&r.iface) { u64::MAX } else { floor.max(wire(r).saturating_mul(2)) };
    let grace = |i: InterfaceId| if parked.contains(&i) { None } else { silent.get(&i).copied() };
    let outpaced = |i: InterfaceId| outpaced.contains(&i);
    let start = shared.prefix.due().map(|(end, due, least)| StartDue { end, due, least, outpaced: &outpaced });
    let released = l.release_stragglers_with(now, eta, start, tail, &wire, &least, &grace);
    drop(l);
    let bytes: u64 = released.iter().map(|r| r.range.len()).sum();
    if bytes > 0 {
        shared.transfer.released.fetch_add(released.len() as u64, Ordering::Relaxed);
        shared.transfer.released_untouched.fetch_add(released.iter().filter(|r| r.whole).count() as u64, Ordering::Relaxed);
        shared.transfer.released_bytes.fetch_add(bytes, Ordering::Relaxed);
        shared.freed(bytes);
    }
    // A request given back whole had not answered at all, past its link's
    // silence grace: counted as a failure on the link, as a timed-out one
    // is. A link that answers nothing is then benched by its run of them,
    // instead of taking fresh work again and again. Measured: a silent
    // adapter beside a healthy one gave back 47 requests in a download,
    // was never benched, and cost it 1.1 s. A link still delivering is only
    // ever made Degraded by this (`LinkState::on_error`).
    let unanswered: Vec<(InterfaceId, u64)> = released.iter().filter(|r| r.whole).map(|r| (r.iface, r.level_epoch)).collect();
    if !unanswered.is_empty() {
        let names: BTreeMap<InterfaceId, String> = shared
            .all_clients
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.interface().id, c.interface().name.clone()))
            .collect();
        let causal = shared.cfg.controller.pressure_rule == PressureRule::Causal;
        let mut links = shared.links.lock().unwrap();
        for (iface, epoch) in unanswered {
            // Causal rule: a link that is delivering right now answered its
            // other requests; this one waited behind the origin's served
            // width, not behind a failing link. Pressure on the level that
            // sent it (`LinkState::on_unanswered`), never a failure: the
            // link's health, its error count and its failure streak do not
            // move. A link delivering nothing is as silent as before, and
            // benched by its run of failures as before (Multi-WAN's dead
            // adapter, the only path gone quiet).
            if causal && links.get(&iface).is_some_and(LinkState::delivering) {
                if let Some(st) = links.get_mut(&iface) {
                    st.on_unanswered(epoch);
                }
                continue;
            }
            let waited = grace(iface).unwrap_or(SILENT_LEASE_GRACE);
            let name = names.get(&iface).map_or("", String::as_str);
            record_link_failure(&mut links, &Error::Timeout(waited), name, iface, Some(epoch));
        }
    }
}

/// Connections worth opening under a speed limit: one per 256 KiB/s of what
/// this download can expect, at least one: its own cap, or its share of a
/// queue's or the global budget among the downloads charging it now.
///
/// Volt Boost would find this on its own, since extra connections under a
/// ceiling add nothing, but it probes one level at a time. Meanwhile many
/// connections sharing a low limit each commit so rarely that their leases
/// look idle and are taken over, which is churn rather than speed. Sized by
/// a shared budget's whole rate, each of eight downloads under one global
/// limit was allowed the connections of the whole limit (IDM-REA feature 4).
fn rate_budget(rate: &RateLimits, per_download: usize) -> usize {
    match rate.tightest_share() {
        None => per_download,
        Some(bps) => ((bps / (256 * 1024)) as usize).clamp(1, per_download),
    }
}

/// Truthful Volt Boost state for the UI.
///
/// "Active" requires evidence that acceleration is actually happening *now*:
/// more than one connection open, or more than one adapter committing bytes in
/// this interval. Auto mode running on one connection is Standby — the feature
/// is on, and it is not accelerating anything.
fn boost_snapshot(
    shared: &Arc<Shared>,
    snap: &ProgressSnapshot,
    segments: usize,
    segmented: bool,
) -> BoostSnapshot {
    let links = shared.links.lock().unwrap();
    let active_connections: usize = links.values().map(|s| s.active_connections).sum();
    let now = Instant::now();
    let target_connections: usize = links.values().map(|s| target_connections(s, now)).sum();
    // The longest wait an origin has asked of a link, while every link is
    // under one: the download is waiting on the server, not on Volt Boost.
    let waiting = links
        .values()
        .filter(|s| s.health.accepts_work())
        .map(|s| s.throttled_until.filter(|t| *t > now).map(|t| t - now))
        .collect::<Option<Vec<_>>>()
        .and_then(|w| w.into_iter().max());
    drop(links);
    let contributing = snap.contributing_links();

    let (state, reason) = if shared.cfg.boost == BoostMode::SingleConnection {
        (BoostState::SingleConnection, None)
    } else if !segmented {
        (
            BoostState::Unavailable,
            RangeSupport::IgnoresRange.boost_reason().map(str::to_string),
        )
    } else if let Some(wait) = waiting.filter(|_| active_connections <= 1 && contributing <= 1) {
        // Not "using a single connection": the server asked for a pause
        // (429/503 with `Retry-After`) and nothing new is sent until it ends.
        let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        (BoostState::Standby, Some(format!("The server asked VoltGet to wait {secs} s before asking again.")))
    } else if active_connections > 1 || contributing > 1 {
        (BoostState::Active, None)
    } else {
        (BoostState::Standby, Some("Using a single connection.".to_string()))
    };

    BoostSnapshot {
        mode: shared.cfg.boost,
        state,
        active_connections,
        target_connections,
        active_segments: segments,
        contributing_interfaces: contributing,
        disk_pressure: shared.writer.pressure(),
        reason,
        wire: shared.wire(),
        disk: shared.writer.timing(),
        last_change: shared.last_change.lock().unwrap().map(|(from, to, reason, at)| crate::telemetry::LevelChange {
            from,
            to,
            reason,
            ago_ms: at.elapsed().as_millis() as u64,
        }),
        transport: {
            let clients = shared.all_clients.lock().unwrap();
            crate::telemetry::TransportSnapshot {
                open: clients.iter().map(|c| c.open_connections().load(Ordering::Relaxed)).sum(),
                warm: clients.iter().map(|c| c.warm_connections()).sum(),
                opened: clients.iter().map(|c| c.connections_opened()).sum(),
                requests: clients.iter().map(|c| c.requests_sent()).sum(),
                retired_idle: clients.iter().map(|c| c.retired_idle()).sum(),
                retired_aged: clients.iter().map(|c| c.retired_aged()).sum(),
            }
        },
    }
}

/// The per-request rows (RC2 issue 10): each lease in the ledger, a segment
/// one worker is fetching, in file order and at most
/// [`crate::telemetry::MAX_REQUEST_ROWS`]. Numbers and the protocol's name
/// only: a lease holds no address, so none can reach a row.
fn request_rows(l: &ChunkLedger, now: Instant) -> Vec<crate::telemetry::RequestTelemetry> {
    let mut leases: Vec<&Lease> = l.leases().collect();
    leases.sort_unstable_by_key(|x| (x.range.start, x.id));
    leases.truncate(crate::telemetry::MAX_REQUEST_ROWS);
    leases
        .into_iter()
        .map(|x| crate::telemetry::RequestTelemetry {
            interface_id: x.iface.if_index,
            range_start: x.range.start,
            range_end: x.range.end,
            received_bytes: x.received,
            bps: x.observed_bps.filter(|r| r.is_finite() && *r >= 0.0).map(|r| r as u64),
            http: x.via.map(|v| match v {
                crate::net::HttpVersion::Http1 => "http/1.1",
                crate::net::HttpVersion::Http2 => "h2",
                crate::net::HttpVersion::Http3 => "h3",
            }),
            age_ms: now.saturating_duration_since(x.issued_at).as_millis() as u64,
            idle_ms: now.saturating_duration_since(x.last_progress).as_millis() as u64,
        })
        .collect()
}

fn collect_leases(l: &ChunkLedger) -> BTreeMap<InterfaceId, u64> {
    let mut out: BTreeMap<InterfaceId, u64> = BTreeMap::new();
    for lease in l.leases() {
        *out.entry(lease.iface).or_default() += lease.remaining();
    }
    out
}

fn link_telemetry(shared: &Arc<Shared>, leases: &BTreeMap<InterfaceId, u64>) -> Vec<LinkTelemetry> {
    let clients: Vec<Arc<InterfaceClient>> = shared.clients.lock().unwrap().values().cloned().collect();
    let links = shared.links.lock().unwrap();
    let rows: Vec<(InterfaceId, LinkTelemetry)> = clients
        .iter()
        .map(|c| {
            let iface = c.interface();
            let st = links.get(&iface.id);
            let row = LinkTelemetry {
                interface_id: iface.id.if_index,
                name: iface.name.clone(),
                local_ip: iface.primary_ipv4().map(|a| a.to_string()),
                kind: iface.kind.as_str().to_string(),
                health: st.map(|s| s.health).unwrap_or(LinkHealth::Offline),
                active_connections: st.map(|s| s.active_connections).unwrap_or(0),
                // What this link may actually run now, including standing down
                // for the tail — a parked link reporting an allowance it will
                // not use would overstate what Volt Boost is doing.
                target_connections: st
                    .map(|s| {
                        if stands_down_for_tail(shared, &links, iface.id, s) {
                            0
                        } else {
                            target_connections(s, Instant::now())
                        }
                    })
                    .unwrap_or(0),
                bytes_committed: st.map(|s| s.bytes_committed).unwrap_or(0),
                bytes_received: st.map(|s| s.bytes_received).unwrap_or(0),
                smoothed_bps: st.map(|s| s.throughput.bps() as u64).unwrap_or(0),
                instant_bps: 0, // filled in by the collector
                rate_bps: 0,    // and this
                errors: st.map(|s| s.total_errors).unwrap_or(0),
                last_error: st.and_then(|s| s.last_error.clone()),
                failure: st.and_then(|s| s.last_failure),
                http_status: st.and_then(|s| s.last_status),
                consecutive_errors: st.map(|s| s.consecutive_errors).unwrap_or(0),
                source: st.map(|s| s.source).filter(|s| *s != SourceState::Shared),
                assigned_bytes: leases.get(&iface.id).copied().unwrap_or(0),
                failovers: st.map(|s| s.failovers).unwrap_or(0),
                rejoins: st.map(|s| s.rejoins).unwrap_or(0),
                refreshes: st.map(|s| s.refreshes).unwrap_or(0),
            };
            (iface.id, row)
        })
        .collect();
    // One row per adapter, as the person looking at the download knows them:
    // its mirror lanes' traffic counts in it. Health, errors and source are
    // the adapter's own.
    let mut out: Vec<LinkTelemetry> = Vec::with_capacity(rows.len());
    let mut lanes = Vec::new();
    for (id, row) in rows {
        if id.is_mirror() {
            lanes.push(row);
        } else {
            out.push(row);
        }
    }
    for lane in lanes {
        if let Some(row) = out.iter_mut().find(|r| r.interface_id == lane.interface_id) {
            row.active_connections += lane.active_connections;
            row.target_connections += lane.target_connections;
            row.bytes_committed += lane.bytes_committed;
            row.bytes_received += lane.bytes_received;
            row.smoothed_bps += lane.smoothed_bps;
            row.assigned_bytes += lane.assigned_bytes;
        }
    }
    out
}

/// How long the probe's response may wait, its body unread, for the run to
/// begin. A run starts within moments of its preparation unless the caller
/// held it; an origin's own patience with a reader that has stopped is far
/// longer (a minute is common), but a response held past this is let go
/// rather than found closed by the first worker.
const HEAD_FRESH: Duration = Duration::from_secs(10);

/// Lease the probe's response as the first request of its link (c12), before
/// any worker asks: the part it asked for (a resume's first missing bytes),
/// or from the first byte as much as that link's first request asks for
/// ([`next_request_size`]). The link's first worker carries on with it
/// ([`Shared::take_head`]). Let go, unread, when it waited too long, its link
/// is not in this run, or its first byte is no longer free (a prefix the
/// caller wrote ahead of the run).
fn stage_head(shared: &Arc<Shared>, head: Head) {
    let held = &head.held;
    let iface = held.bound.proof.interface_id;
    let waited = held.answered_at.elapsed();
    let level_epoch = shared.links.lock().unwrap().get(&iface).map(|s| s.controller.changes());
    let (Some(level_epoch), true) = (level_epoch, waited <= HEAD_FRESH) else {
        tracing::debug!(waited_ms = waited.as_millis() as u64, "the probe's response is not this run's first request; let go unread");
        return;
    };
    let want = match held.to {
        Some(to) => to.saturating_sub(held.from),
        // The first of its burst: the probe was.
        None if shared.cfg.continuous_streams => next_request_size(shared, iface, 1).0,
        None => next_chunk_size(shared, iface),
    };
    let mut l = shared.ledger.lock().unwrap();
    let Some(mut lease) = l.acquire_at(iface, WorkerId(0), held.from, want, Instant::now()) else {
        tracing::debug!(from = held.from, "the probe's response starts at bytes already written; let go unread");
        return;
    };
    l.set_level_epoch(lease.id, level_epoch);
    lease.level_epoch = level_epoch;
    drop(l);
    *shared.head.lock().unwrap() = Some((lease, head));
}

/// Address spreading (77, `net::steer`): the download's own origin, its
/// identity held by a validator (a strong `ETag` or `Last-Modified`), may
/// have its connections spread over the host's addresses, from the address
/// the probe's answer came from; each part from another address is held to
/// that validator itself (`fetch_range`). Otherwise, and for a mirror, they
/// are not spread.
fn spread_from_probe(shared: &Shared, held: &crate::probe::http::HeldResponse) {
    let iface = held.bound.proof.interface_id;
    if iface.is_mirror() || !matches!(shared.link_validator(iface), Validator::Strong(_) | Validator::LastModified(_)) {
        return;
    }
    let client = shared.clients.lock().unwrap().get(&iface).cloned();
    if let (Some(client), Ok(uri)) = (client, link_url(shared, iface).parse::<http::Uri>()) {
        client.spread_from(&uri, held.bound.proof.dest);
    }
}

/// One worker: pull a range, fetch it, write it, repeat.
/// Start one link's workers for `epoch`.
///
/// The maximum complement, up front. Sizing the pool from the link's state at
/// startup would freeze it at the warming-up value of one connection, and
/// since nothing re-spawned workers later the link could never scale up
/// however fast it turned out to be. Each worker instead re-checks on every
/// iteration whether its slot is within the link's *current* target, so
/// concurrency tracks measured throughput in both directions.
///
/// "Maximum" is the per-interface limit, further capped by how many
/// minimum-size segments the file could ever need: a 3 MiB file never spawns
/// 32 idle tasks.
fn spawn_workers(
    shared: &Arc<Shared>,
    client: &Arc<InterfaceClient>,
    epoch: u64,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    // A link's workers starting again (a new epoch): what the old ones
    // measured says nothing of them. Not at a link's first start, where the
    // held probe's request, staged before, is worker 0's own (78 review).
    if epoch > 0 {
        shared.ledger.lock().unwrap().forget_worker_rates(client.interface().id);
    }
    let limits = shared.cfg.limits.sanitised();
    let by_size = (shared.identity.size / shared.cfg.controller.min_segment.max(1)).max(1);
    let slots = match shared.cfg.boost {
        BoostMode::SingleConnection => 1,
        BoostMode::Auto => limits.per_interface.min(usize::try_from(by_size).unwrap_or(usize::MAX)),
    };
    for slot in 0..slots {
        let shared = shared.clone();
        let client = client.clone();
        // Counted here rather than inside the task, so a task aborted before
        // its first poll is still counted and uncounted.
        let alive = LiveWorker::new(shared.live_workers.clone());
        tasks.push(tokio::spawn(async move {
            let _alive = alive;
            worker(shared.clone(), client, slot, epoch).await;
            shared.wake.notify_one();
        }));
    }
}

async fn worker(shared: Arc<Shared>, client: Arc<InterfaceClient>, slot: usize, epoch: u64) {
    let iface_id = client.interface().id;
    let stream = shared.cfg.continuous_streams;
    let mut idle_rounds = 0u32;
    // The connection this worker's last request ran on (78).
    let mut last_connection: Option<u64> = None;
    // When this worker's last request ended, while it has gone straight on
    // looking for the next: the gap is how long its connection had no work.
    let mut finished_at: Option<Instant> = None;
    // Continuous streams: where this worker's last request ended, when the
    // origin ended it exactly there, for the next one to go straight on from.
    let mut after: Option<u64> = None;
    // Since when this worker has been waiting for the origin's request pace.
    let mut pace_waited_since: Option<Instant> = None;

    loop {
        if shared.is_stopping() {
            return;
        }
        // Registered before admission is read, so a change made between the
        // read and the wait still wakes this worker.
        let admission_changed = shared.admission.notified();
        tokio::pin!(admission_changed);
        admission_changed.as_mut().enable();

        // A link that has been declared offline stops asking for work, and a
        // worker whose slot is outside the link's current concurrency target
        // parks instead of competing. This is how concurrency adapts: as the
        // measured throughput rises the target grows and parked workers join;
        // as errors or throttling appear it shrinks and they stand down.
        // Decide inside a scope so the lock is released before any await; a
        // std MutexGuard held across one would make this future non-Send.
        enum Admission {
            /// With the link's connection level epoch, stamped on the request
            /// so what it later says is attributed to that level.
            Work(u64),
            /// Outside the level, admitted only to replace a request of this
            /// link that has made no progress for the takeover threshold
            /// (W2-F13): it takes such a request's bytes over, or nothing.
            Replace(u64),
            Park,
            Retire,
        }
        // W2-F13: this link's requests stuck on their responses: waiting for
        // bytes (not held by the disk or a speed limit) with no progress for
        // the takeover threshold. Each still holds one of the level's
        // connections and carries nothing; counted against the level, they left a link
        // whose only admitted slot was the stuck one (the tail sheds a link to
        // one connection) with nobody to take it over, and the download
        // waited for the body idle limit instead. Read before the links are
        // locked.
        let stuck_here = if shared.cfg.boost == BoostMode::Auto {
            shared.ledger.lock().unwrap().stale_on(iface_id, shared.cfg.lease_idle_timeout, Instant::now()).0
        } else {
            0
        };
        // 81: and those the straggler rule (F2) would take over. A request
        // that collapsed to a trickle still makes progress, so it never
        // reached the takeover threshold: on the only link, once the tail had
        // shed the level to the one request left, every other worker stayed
        // parked and it trickled to the end (30 s for the last 300 KiB at
        // 10 kB/s, 3 single-link runs in 40).
        let stragglers_here = if shared.cfg.boost == BoostMode::Auto && stream {
            let mut terms = split_terms(&shared, iface_id);
            let l = shared.ledger.lock().unwrap();
            terms.tail = in_tail(&shared.cfg, l.outstanding_bytes());
            l.stragglers_on(iface_id, WorkerId(slot as u64), &terms)
        } else {
            0
        };
        let admission = {
            let links = shared.links.lock().unwrap();
            match links.get(&iface_id) {
                None => Admission::Retire,
                // Replaced: excluded, let back in, or moved to a new address.
                Some(st) if st.epoch != epoch => Admission::Retire,
                // Offline workers park rather than exit: a link that comes back
                // needs workers to carry its new work. The session still ends
                // when every link is offline at once — see `run_segmented`.
                Some(st) if !st.health.accepts_work() => Admission::Park,
                // Its own link is being fetched or checked: nothing is asked
                // for, and nothing written, until it is proven.
                Some(st) if st.source.is_pending() => Admission::Park,
                Some(st) => {
                    let target = target_connections(st, Instant::now());
                    if stands_down_for_tail(&shared, &links, iface_id, st) {
                        Admission::Park
                    } else if slot < target {
                        Admission::Work(st.controller.changes())
                    } else if target > 0 && slot < target + stuck_here + straggler_room(&shared, &links, st, target, stragglers_here) {
                        // A link sending nothing (target 0: offline or under
                        // a Retry-After) replaces nothing either.
                        Admission::Replace(st.controller.changes())
                    } else {
                        Admission::Park
                    }
                }
            }
        };
        // The link's connection level now (`Lease::level_epoch`): not the
        // link's own `epoch`, which says whether this worker still belongs.
        let (level_epoch, replacing) = match admission {
            Admission::Retire => return,
            Admission::Park => {
                // Parked by the level, not starved: not an assignment gap,
                // and not a wait at the origin's gate either.
                finished_at = None;
                pace_waited_since = None;
                if stream {
                    // Woken the moment admission changes (see `boost_tick`),
                    // or stopping; the timer only guards a missed event, and
                    // the moment a request of this link reaches the takeover
                    // threshold, which no event marks (W2-F13).
                    wait_for_event(&shared, admission_changed, park_wait(&shared, iface_id)).await;
                } else {
                    sleep_unless_stopping(&shared, Duration::from_millis(100)).await;
                }
                continue;
            }
            Admission::Work(level) => (level, false),
            Admission::Replace(level) => (level, true),
        };

        // The probe's response, its body unread, and its lease: this link's
        // first request, from the first byte the download needs (c12). The
        // origin's gate admitted it as the probe; nothing is asked again.
        let (head, head_permits) = match if slot == 0 && !replacing { shared.take_head(iface_id) } else { None } {
            Some((lease, Head { held, permits })) => (Some((lease, held)), Some(permits)),
            None => (None, None),
        };

        // The origin's request pace (`net::pacing`): a new request starts
        // only when the origin's gate admits it. An origin that has not
        // refused opens a few requests per round trip; one that has is asked
        // one request per interval. Waiting here holds no lease and no
        // connection, so nothing is reserved while nothing moves, and the
        // level is read again each time, so a worker whose slot was shed
        // meanwhile parks instead.
        let pace_uri: Option<http::Uri> = if head.is_some() { None } else { link_url(&shared, iface_id).parse().ok() };
        let ticket = match pace_uri.as_ref().map(|u| crate::net::pacing::admit(iface_id, u, Instant::now())) {
            None => None,
            Some(crate::net::pacing::Admission::Go(t)) => Some(t),
            Some(crate::net::pacing::Admission::Wait(until)) => {
                pace_waited_since.get_or_insert_with(Instant::now);
                let wait = until.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(1), Duration::from_millis(250));
                sleep_unless_stopping(&shared, wait).await;
                continue;
            }
        };
        if let Some(since) = pace_waited_since.take() {
            shared.pace_waits.fetch_add(1, Ordering::Relaxed);
            shared.pace_wait_micros.fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
        }

        // Global and per-origin permits, held for this request only. Waiting
        // here is how the limits that span downloads are enforced; the loop
        // keeps the wait responsive to the session stopping. The probe's
        // response brings its own, held since the probe.
        let _permits = if let Some(p) = head_permits { p } else { loop {
            if shared.is_stopping() {
                return;
            }
            match tokio::time::timeout(Duration::from_millis(100), shared.cfg.permits.acquire()).await {
                Ok(Some(p)) => break p,
                Ok(None) => return,
                Err(_) => {
                    shared.permit_waits.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
        } };

        // Everything read from the links is read before the ledger is locked.
        let chunk = if stream { 0 } else { next_chunk_size(&shared, iface_id) };
        let stream_ask = stream.then(|| {
            let (want, sizing) = next_request_size(&shared, iface_id, ticket.as_ref().map_or(1, |t| t.burst()));
            (want, sizing, placement_window(&shared, want), takeover_graces(&shared))
        });
        let worker_id = WorkerId(slot as u64);
        let mut terms = split_terms(&shared, iface_id);
        // Registered before the ledger is asked, so bytes freed after the
        // answer still wake this worker if it has to wait.
        let work_freed = shared.work_freed.notified();
        tokio::pin!(work_freed);
        work_freed.as_mut().enable();
        let mut placement = None;
        let prefix = if stream { shared.prefix.active() } else { None };
        let mut held = None;
        let lease = if let Some((lease, h)) = head {
            held = Some(h);
            if stream {
                placement = Some(Placement::GapStart);
            } else {
                shared.transfer.earliest_free.fetch_add(1, Ordering::Relaxed);
            }
            Some(lease)
        } else if replacing {
            let want = stream_ask.as_ref().map_or(chunk, |a| a.0);
            replace_stuck(&shared, iface_id, worker_id, want, level_epoch, stream, &mut placement)
        } else {
            let mut l = shared.ledger.lock().unwrap();
            // A preview waits for the start of the file: a piece of it first.
            let first = prefix.and_then(|(end, piece)| l.acquire_prefix(iface_id, worker_id, end, piece));
            let placed = match (&stream_ask, first) {
                (Some(_), Some(lease)) => {
                    placement = Some(Placement::Prefix);
                    Ok(lease)
                }
                (Some((want, sizing, window, graces)), None) => {
                    let grace = |i: InterfaceId| graces.get(&i).copied().unwrap_or(2 * SILENT_LEASE_GRACE);
                    // A gap is split only if both parts can hold a whole
                    // request: splitting smaller leaves fragments that each
                    // cost a request, and a turnaround, of their own. A
                    // whole share is never placed in a gap's middle: the
                    // request that ends where the gap begins will not go on
                    // into its front half, so that half would be a fragment
                    // too. Whole shares tile what is free from its start. A
                    // share cut to `max_chunk` is placed as before, so each
                    // connection goes straight on through its own part of
                    // the file (and its requests carry boundary witnesses
                    // over the bytes it wrote).
                    let min_split = if matches!(sizing, RequestSizing::Share { whole: true }) { u64::MAX } else { *want };
                    l.acquire_stream(iface_id, worker_id, *want, after, *window, min_split, &grace, Instant::now())
                    .map(|(lease, p)| {
                        placement = Some(p);
                        lease
                    })
                }
                (None, _) => l.acquire(iface_id, worker_id, chunk),
            };
            match placed {
                Ok(mut lease) => {
                    l.set_level_epoch(lease.id, level_epoch);
                    lease.level_epoch = level_epoch;
                    if !stream {
                        shared.transfer.earliest_free.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(lease)
                }
                Err(NoWork::Complete) => return,
                Err(NoWork::AllLeased) => {
                    // Nothing free. Reclaim from the safest available source;
                    // splitting a live lease is a last resort and is reported
                    // as contended.
                    // In the tail, a small lease on a slow link is exactly the
                    // straggler worth taking, so the minimum steal shrinks,
                    // and a straggler is taken over whole (F2).
                    terms.tail = in_tail(&shared.cfg, l.outstanding_bytes());
                    l.reclaim_economical(
                        iface_id,
                        worker_id,
                        min_steal(&shared.cfg, terms.tail),
                        shared.cfg.lease_idle_timeout,
                        true,
                        Instant::now(),
                        &terms,
                    )
                    .map(|(mut lease, source)| {
                        l.set_level_epoch(lease.id, level_epoch);
                        lease.level_epoch = level_epoch;
                        if source.contended() {
                            shared.lease_splits.fetch_add(1, Ordering::Relaxed);
                            tracing::debug!(?source, "reclaimed by splitting a live lease");
                        } else {
                            shared.tail_steals.fetch_add(1, Ordering::Relaxed);
                        }
                        shared.transfer.reclaimed.fetch_add(1, Ordering::Relaxed);
                        shared.transfer.reclaimed_bytes.fetch_add(lease.range.len(), Ordering::Relaxed);
                        lease
                    })
                }
            }
        };
        if let (Some(lease), Some(p)) = (&lease, placement) {
            shared.transfer.placed(p);
            if p == Placement::TookOver {
                shared.transfer.took_over_bytes.fetch_add(lease.range.len(), Ordering::Relaxed);
                // What the takeover did not keep is free again.
                shared.freed(1);
            }
            if let Some((_, sizing, _, _)) = stream_ask {
                let mut s = shared.transfer.sizing.lock().unwrap();
                if s.len() < SIZING_SAMPLE_CAP {
                    s.push(SizingSample { at: shared.started.elapsed(), iface: iface_id, bytes: lease.range.len(), sizing });
                }
            }
        }

        let Some(lease) = lease else {
            // Nothing to ask for: the admission goes back to the gate.
            if let Some(t) = ticket {
                t.unused();
            }
            // Nothing free and nothing worth stealing right now: the rest is in
            // flight on other workers. Wait rather than exit — a worker that
            // gives up here is gone for good, and if the in-flight lease it was
            // waiting on is later released (a slow link finally timing out, for
            // instance) there would be nobody left to pick the bytes up. The
            // download would then stall a few KB short of done.
            //
            // The loop is bounded by the session's own stop signal, which the
            // supervisor sets on completion, cancellation or fatal error.
            idle_rounds = idle_rounds.saturating_add(1);
            shared.idle_polls.fetch_add(1, Ordering::Relaxed);
            finished_at = None;
            let backoff = Duration::from_millis(20 * u64::from(idle_rounds.min(10)));
            if stream {
                // Woken the moment bytes are given back. The timer still runs
                // for what no event marks: a lease going stale, or growing
                // splittable, with time.
                wait_for_event(&shared, work_freed, backoff).await;
            } else {
                sleep_unless_stopping(&shared, backoff).await;
            }
            continue;
        };
        idle_rounds = 0;
        let went_straight_on = finished_at;
        if let Some(t) = finished_at.take() {
            let gap = t.elapsed().as_micros() as u64;
            shared.assign_micros.fetch_add(gap, Ordering::Relaxed);
            shared.assign_count.fetch_add(1, Ordering::Relaxed);
            shared.assign_worst.fetch_max(gap, Ordering::Relaxed);
        }

        let mut delivered = 0u64;
        let mut trace = FetchTrace { prefer: last_connection, ..FetchTrace::default() };
        let url = link_url(&shared, iface_id);
        let outcome = {
            let mut connection = ActiveConnection::new(&shared, iface_id);
            let outcome = fetch_range(&shared, &client, &url, &lease, epoch, &mut delivered, &mut trace, ticket, held).await;
            // A refused request was counted out at its refusal (81).
            connection.counted = !trace.left_open;
            #[cfg(feature = "test-session-hooks")]
            test_hooks::linger_after_refusal(&outcome).await;
            outcome
        };
        shared.transfer.request_ended(lease.range.len(), &trace, delivered);
        // The connection to ask for next: this one, if its request carried
        // the file (not one that failed, or whose answer was withdrawn).
        last_connection = if outcome.is_ok() && delivered > 0 { trace.connection.map(|(id, _)| id).or(last_connection) } else { None };
        if outcome.is_err() && trace.sent_at.is_some() {
            shared.transfer.failed.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(ended) = went_straight_on {
            shared.transfer.turnaround(ended, &trace);
        }
        // Where the next request goes straight on from: only where the origin
        // ended this one exactly, all of it this worker's.
        after = (outcome.is_ok() && trace.ended_exact).then_some(lease.range.end);

        match outcome {
            Ok(()) => {
                // An origin may serve less than the range we asked for — many
                // CDNs cap range length. Whatever is left on this lease has to
                // go back to the pool, or those bytes stay marked "in flight"
                // forever and the download can never complete. If the lease was
                // fully satisfied, commit() already removed it and this is a
                // no-op.
                let freed = {
                    let mut l = shared.ledger.lock().unwrap();
                    l.release_freed(lease.id)
                };
                shared.freed(freed);
                finished_at = Some(Instant::now());
            }
            Err(e) => {
                // Whatever was not committed goes back to the pool so another
                // link can pick it up. Committed bytes stay committed.
                let freed = {
                    let mut l = shared.ledger.lock().unwrap();
                    l.release_freed(lease.id)
                };
                shared.freed(freed);

                // Two requests received different bytes for the same offsets
                // (a boundary witness): not this link's failure to retry, the
                // download's. It ends, and every byte is let go (`run`).
                if let Error::InconsistentSource(why) = &e {
                    shared.inconsistent.lock().unwrap().get_or_insert_with(|| why.clone());
                    shared.set_fatal(e);
                    return;
                }

                // Turned away (401, 403, 451, a redirect, a page where the
                // file was), or the link is gone (404, 410; a mirror lane's
                // "gone" is `mirrors::source_gone`'s, below). The answer to
                // a link this network no longer uses counts for nothing;
                // otherwise, with evidence the link is the problem and not
                // the network, it asks for its own. A gone link that cannot
                // be refreshed while another network carries the file is this
                // network's problem alone: it stands down and the others carry
                // on; while another network is in the download but has not
                // delivered yet, the answer is counted as a refusal is (a run
                // of them benches the link). Alone, the answer is the
                // origin's, and final, as it always was.
                let gone = !iface_id.is_mirror() && matches!(e, Error::Status { status: 404 | 410, .. });
                if e.link_failure() == LinkFailure::Refused || gone {
                    if *link_url(&shared, iface_id) != *url {
                        continue;
                    }
                    if refresh_source(&shared, &client, e.http_status()) {
                        continue;
                    }
                    if gone {
                        if stand_down_gone_link(&shared, &client, &e) {
                            continue;
                        }
                        let attempts = {
                            let mut links = shared.links.lock().unwrap();
                            if !others_present(&links, iface_id) {
                                None
                            } else {
                                record_link_failure(&mut links, &e, &client.interface().name, iface_id, Some(lease.level_epoch));
                                Some(links.get(&iface_id).map(|st| st.consecutive_errors).unwrap_or(1))
                            }
                        };
                        if let Some(attempts) = attempts {
                            // Backed off as a redirect's refusal is: the strikes
                            // that bench the link take seconds, so the partner's
                            // first bytes come first and the next answer refreshes.
                            sleep_unless_stopping(&shared, retry_backoff_jittered(attempts, rand::random())).await;
                            continue;
                        }
                    }
                }

                let retry = e.retryability();
                tracing::debug!(
                    adapter = %client.interface().name,
                    slot,
                    lease = %lease.id,
                    error = %e,
                    ?retry,
                    "range attempt failed"
                );

                match retry {
                    Retryability::Fatal => {
                        // With mirrors, a source can end without the
                        // download: see `mirrors::source_gone`.
                        if mirrors::source_gone(&shared, iface_id, &e) {
                            continue;
                        }
                        shared.set_fatal(e);
                        return;
                    }
                    Retryability::SwitchInterface => {
                        let mut links = shared.links.lock().unwrap();
                        record_link_failure(&mut links, &e, &client.interface().name, iface_id, Some(lease.level_epoch));
                    }
                    Retryability::Transient => {
                        let attempts = {
                            let mut links = shared.links.lock().unwrap();
                            // A response cut after delivering a useful amount
                            // is not pressure (`productive_cuts`): attributed
                            // to no level.
                            let pressure = (delivered < PRODUCTIVE_CUT).then_some(lease.level_epoch);
                            record_link_failure(&mut links, &e, &client.interface().name, iface_id, pressure);
                            match links.get_mut(&iface_id) {
                                Some(st) => {
                                    if delivered >= PRODUCTIVE_CUT {
                                        st.productive_cuts += 1;
                                    }
                                    st.consecutive_errors
                                }
                                None => 1,
                            }
                        };
                        // A response that delivered a useful amount before
                        // it broke was a working connection cut short, not a
                        // link refusing: ask for the rest at once. One that
                        // delivered a trickle still backs off, so an origin
                        // cutting every response after a few bytes is not
                        // answered with a storm of requests.
                        // One cut right after a witness that matched is not
                        // waited on either: its boundary is never witnessed
                        // again in this run, so the next request carries no
                        // witness and this cannot repeat (B-28: an origin that
                        // cuts every response as many bytes in as a witness).
                        if delivered < PRODUCTIVE_CUT && !trace.witnessed {
                            sleep_unless_stopping(&shared, retry_backoff_jittered(attempts, rand::random())).await;
                        }
                    }
                }
            }
        }
    }
}

/// A request on this link failed: count it, and when that takes the link
/// out of the download — benched after a run of failures, or again on
/// probation — say so in the log with why. Only the adapter's name, the kind
/// of failure, its HTTP status and counts: never the URL, a header or an
/// address.
///
/// `issued_at_level`: the connection level that issued the failed request
/// (`Lease::level_epoch`), when the failure is pressure on it; `None` for a
/// failure that is not (a response cut after delivering a useful amount).
fn record_link_failure(links: &mut BTreeMap<InterfaceId, LinkState>, e: &Error, adapter: &str, iface: InterfaceId, issued_at_level: Option<u64>) {
    // The download's only path: every other link is out of it.
    let alone = links
        .iter()
        .all(|(id, s)| *id == iface || matches!(s.health, LinkHealth::Offline | LinkHealth::Excluded));
    let Some(st) = links.get_mut(&iface) else { return };
    let was = st.health;
    let health = st.on_failure_alone(e, alone);
    if let Some(epoch) = issued_at_level {
        st.attribute_hard(epoch);
    }
    if health == LinkHealth::Offline && was != LinkHealth::Offline {
        tracing::info!(
            iface = %iface,
            adapter = %adapter,
            failure = e.link_failure().as_str(),
            status = e.http_status(),
            failed_in_a_row = st.consecutive_errors,
            on_probation = was == LinkHealth::Recovering,
            retry_in_s = st.rejoin_after.as_secs(),
            "a link was benched: its work moves to the other links"
        );
    }
}

/// Whether a part file begins as an HTML page does: a page being saved on
/// purpose, not a file whose link now lands on one.
/// Bytes of a file (not of a page someone is saving) already on disk at the
/// request's destination.
fn has_part_on_disk(req: &DownloadRequest) -> bool {
    let part = req.staging.part_path(&req.destination);
    part.exists() && !starts_like_html(&part)
}

fn starts_like_html(part: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 512];
    let n = crate::disk::no_follow(std::fs::OpenOptions::new().read(true)).open(part).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    let text = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
    let text = text.trim_start_matches('\u{feff}').trim_start();
    text.starts_with("<!doctype html") || text.starts_with("<html") || (text.starts_with('<') && text.contains("<html"))
}

fn is_html_type(t: &str) -> bool {
    t.eq_ignore_ascii_case("text/html") || t.eq_ignore_ascii_case("application/xhtml+xml")
}

/// Whether another link of the download carries the file: it has committed
/// bytes and is not out of the download. The evidence that a failure on this
/// network is this network's, not the file's.
fn others_carry(links: &BTreeMap<InterfaceId, LinkState>, id: InterfaceId) -> bool {
    links.iter().any(|(k, s)| *k != id && s.bytes_committed > 0 && !matches!(s.health, LinkHealth::Offline | LinkHealth::Excluded))
}

/// Whether another link is in the download at all (not out of it), whether
/// or not it has delivered yet.
fn others_present(links: &BTreeMap<InterfaceId, LinkState>, id: InterfaceId) -> bool {
    links.iter().any(|(k, s)| *k != id && !matches!(s.health, LinkHealth::Offline | LinkHealth::Excluded))
}

/// A 200 answering a range request that is not the file: a page, or a body
/// of another length than the file's. `None`: it may be the whole file.
fn not_the_file(headers: &http::HeaderMap, size: u64) -> Option<&'static str> {
    let content_type = headers.get(http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if content_type.trim_start().get(..9).is_some_and(|t| t.eq_ignore_ascii_case("text/html")) {
        return Some("a page");
    }
    let length = headers.get(http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    (length.is_some_and(|n| n != size)).then_some("a body of another length")
}

/// The content coding that makes a body of `uri` something other than the
/// file's bytes ([`crate::probe::http::transformed_coding`]), judged on the
/// response's own suggested name and the URL's path.
fn encoded_body(headers: &http::HeaderMap, uri: &http::Uri) -> Option<String> {
    let suggested = crate::probe::content_disposition::suggested_file_name(headers.get(http::header::CONTENT_DISPOSITION));
    crate::probe::http::transformed_coding(headers, &[suggested.as_deref().unwrap_or(""), uri.path()])
}

/// A link answered 404 or 410 on this network while another network carries
/// the file: this network's link is gone, not the file. It stands down with
/// that reason (probation tries it again later, as any benched link), and
/// the download carries on. `false`: no other network carries the file, so
/// the answer is the origin's and the caller decides as before.
fn stand_down_gone_link(shared: &Shared, client: &InterfaceClient, e: &Error) -> bool {
    let id = client.interface().id;
    let mut links = shared.links.lock().unwrap();
    if !others_carry(&links, id) {
        return false;
    }
    let Some(st) = links.get_mut(&id) else { return false };
    if st.health == LinkHealth::Excluded {
        return false;
    }
    // A request still in flight when the link stood down gets the same
    // answer: not another failure, not another bench.
    if st.health == LinkHealth::Offline {
        return true;
    }
    let was = st.health;
    st.mark_offline(e.to_string());
    st.last_failure = Some(e.link_failure());
    st.last_status = e.http_status();
    tracing::info!(
        iface = %id,
        adapter = %client.interface().name,
        failure = e.link_failure().as_str(),
        status = e.http_status(),
        failed_in_a_row = st.consecutive_errors,
        on_probation = was == LinkHealth::Recovering,
        retry_in_s = st.rejoin_after.as_secs(),
        "a link was benched: its work moves to the other links"
    );
    true
}

/// What the links saw, as one reason, once every link failed: the resolver's
/// reason that says most (a sign-in page over no link over a busy page),
/// else a link that serves another file, else a refusal, else an origin's
/// other answer, else a link that got the whole file, else a connection
/// failure; with the status that link recorded. The download's own links
/// say what happened to the download; a mirror lane's failure (its own
/// file's) stands only when no own link recorded one.
fn dominant_link_failure(links: &BTreeMap<InterfaceId, LinkState>) -> (LinkFailure, Option<u16>, Option<ResolveError>) {
    fn pick<'a>(set: impl Iterator<Item = &'a LinkState> + Clone) -> Option<(LinkFailure, Option<u16>, Option<ResolveError>)> {
        if let Some((why, status)) = set.clone().filter_map(|s| s.last_resolve.map(|e| (e, s.last_status))).max_by_key(|(e, _)| e.weight()) {
            return Some((LinkFailure::SourceUnavailable, status, Some(why)));
        }
        let rank = |f: LinkFailure| match f {
            LinkFailure::SourceMismatch => 5,
            LinkFailure::Refused => 4,
            LinkFailure::Unavailable => 3,
            LinkFailure::NoRanges => 2,
            LinkFailure::SourceUnavailable => 1,
            LinkFailure::ConnectionFailed => 0,
        };
        set.filter_map(|s| s.last_failure.map(|f| (f, s.last_status))).max_by_key(|(f, _)| rank(*f)).map(|(f, s)| (f, s, None))
    }
    pick(links.iter().filter(|(k, _)| !k.is_mirror()).map(|(_, s)| s))
        .or_else(|| pick(links.values()))
        .unwrap_or((LinkFailure::ConnectionFailed, None, None))
}

/// The pace each adapter's origin is held to, if it is paced (`net::pacing`),
/// for the report and the next download's hint. Mirror lanes are left out: an
/// adapter's own origin is the download's.
fn link_paces<'a>(ids: impl Iterator<Item = &'a InterfaceId>, url: &str) -> BTreeMap<InterfaceId, crate::net::pacing::PaceHint> {
    let Ok(uri) = url.parse::<http::Uri>() else {
        return BTreeMap::new();
    };
    ids.filter(|id| !id.is_mirror()).filter_map(|id| Some((*id, crate::net::pacing::pace_of(*id, &uri)?))).collect()
}

/// The link this network downloads from: its own, once proven, else the
/// download's.
fn link_url(shared: &Shared, iface: InterfaceId) -> Arc<str> {
    if let Some(url) = shared.link_urls.lock().unwrap().get(&iface) {
        return url.clone();
    }
    // A mirror lane is never the download's own address, even before its
    // mirror is proven (its workers wait until then).
    shared.mirror(iface).map_or_else(|| shared.base_url.clone(), |m| m.url.clone())
}

/// A network was turned away. With evidence that the link, not the network,
/// is the problem — another network delivers this file, or this one's link
/// had worked and has expired — start looking for a link of its own, through
/// it, unless one is already being looked for or the budget is spent. `true`:
/// a refresh is under way and this failure is expected.
fn refresh_source(shared: &Arc<Shared>, client: &Arc<InterfaceClient>, status: Option<u16>) -> bool {
    let id = client.interface().id;
    // A mirror that turns this network away is benched at once and checked
    // again later from its address as given (a signed mirror link may lead
    // to a fresh one); no resolver reads pages for it.
    if id.is_mirror() {
        if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
            if !st.source.is_pending() && st.health != LinkHealth::Excluded {
                st.source_failed(LinkFailure::Refused, status);
                tracing::info!(iface = %id, status, "a mirror turned this network away; it is checked again later");
            }
        }
        return true;
    }
    let Some(resolver) = shared.resolver.clone() else { return false };
    if !resolver.can_refresh(&link_url(shared, id)) {
        return false;
    }
    let others_deliver;
    {
        let mut links = shared.links.lock().unwrap();
        others_deliver = others_carry(&links, id);
        let Some(st) = links.get_mut(&id) else { return false };
        if st.source.is_pending() {
            return true;
        }
        if !(others_deliver || st.bytes_committed > 0) {
            return false;
        }
        if !st.begin_source_refresh(Instant::now()) {
            tracing::info!(iface = %id, "this network's link was refreshed too often without working; not refreshing it again for now");
            return false;
        }
    }
    tracing::info!(
        iface = %id,
        adapter = %client.interface().name,
        status,
        expired = !others_deliver,
        "the server turned this network away; refreshing its link"
    );
    tokio::spawn(resolve_link(shared.clone(), client.clone(), resolver));
    true
}

/// Longest the resolver is given to find a link.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(45);
/// Longest a fresh link waits for enough of the file on disk to compare with.
const VERIFY_WAIT: Duration = Duration::from_secs(10);

/// Find this network's own link, through it; prove it serves this file; and
/// only then let the network download with it.
async fn resolve_link(shared: Arc<Shared>, client: Arc<InterfaceClient>, resolver: Arc<UniversalResolver>) {
    let id = client.interface().id;
    let adapter = client.interface().name.clone();
    let failed = |why: LinkFailure, reason: &'static str, status: Option<u16>, resolve: Option<ResolveError>| {
        if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
            st.source_failed(why, status);
            st.last_resolve = resolve;
        }
        if why == LinkFailure::SourceMismatch {
            tracing::warn!(iface = %id, adapter = %adapter, reason, "source identity mismatch: this network's link serves another file; it will not be used");
        } else {
            tracing::info!(iface = %id, adapter = %adapter, reason, status, "a network could not refresh its link; the others carry on");
        }
    };
    // The link this network was turned away from: a hint for reading pages,
    // never an answer on its own.
    let current = link_url(&shared, id).to_string();
    let resolved = tokio::time::timeout(RESOLVE_TIMEOUT, resolver.resolve_through(&client, &shared.ctx, Need::Verifiable, std::slice::from_ref(&current))).await;
    if shared.is_stopping() {
        return;
    }
    let found = match resolved {
        Ok(Ok(found)) => found,
        // The address turns this network away as well: it is refused, as it
        // was before a refresh was tried.
        Ok(Err(ResolveError::Refused(status))) => return failed(LinkFailure::Refused, "refused", status, Some(ResolveError::Refused(status))),
        Ok(Err(e)) => return failed(LinkFailure::SourceUnavailable, e.as_str(), e.status(), Some(e)),
        Err(_) => return failed(LinkFailure::SourceUnavailable, "timeout", None, None),
    };
    let stage = found.stage;
    tracing::info!(iface = %id, adapter = %adapter, stage, confidence = found.confidence.as_str(), "source resolved for this network");
    let life = found.expires_in;
    let link = found.url;
    if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
        st.source = SourceState::Verifying;
    }
    // Something on disk to compare with: the network that delivers is
    // writing it now.
    let deadline = Instant::now() + VERIFY_WAIT;
    let committed = loop {
        let c = shared.ledger.lock().unwrap().written().clone();
        let enough = crate::source::sample_windows(&c, crate::source::SAMPLE_WINDOW, 2, 1).len() >= 2;
        if enough || Instant::now() >= deadline || shared.is_stopping() {
            break c;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let verdict = crate::source::verify_source(&client, &shared.ctx, &link, &shared.identity, &committed, shared.writer.path(), rand::random()).await;
    if shared.is_stopping() {
        return;
    }
    match verdict {
        crate::source::Verdict::Same { windows, bytes } => {
            shared.link_urls.lock().unwrap().insert(id, Arc::from(link.as_str()));
            LinkLife::record(&shared, id, life);
            if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
                st.source_joined();
            }
            tracing::info!(iface = %id, adapter = %adapter, stage, windows, bytes, "source identity verified: the same length and the same bytes as on disk");
            tracing::info!(iface = %id, adapter = %adapter, "a network joined the download with its own link");
        }
        crate::source::Verdict::Different(why) => failed(LinkFailure::SourceMismatch, why, None, None),
        crate::source::Verdict::Unverifiable(why) => failed(LinkFailure::SourceUnavailable, why, None, None),
    }
}

/// A network's link that says when it expires ([`Shared::link_lives`]).
#[derive(Debug, Clone, Copy)]
struct LinkLife {
    obtained: Instant,
    /// How long it said it had left when it was obtained.
    life: Duration,
    /// Its replacement has been asked for ahead of expiry: once per link,
    /// whatever came of it (a refusal still refreshes it, as before).
    asked: bool,
}

impl LinkLife {
    fn new(life: Duration) -> Self {
        Self { obtained: Instant::now(), life, asked: false }
    }

    /// The lifetime `url` names (`source::classify::expires_in`), from now.
    fn of(url: &str) -> Option<Self> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        crate::source::classify::expires_in(url, now).map(|s| Self::new(Duration::from_secs(s)))
    }

    /// `id` now downloads from a link that said it had `life` left.
    fn record(shared: &Shared, id: InterfaceId, life: Option<Duration>) {
        let mut lives = shared.link_lives.lock().unwrap();
        match life {
            Some(life) => lives.insert(id, Self::new(life)),
            None => lives.remove(&id),
        };
    }
}

/// Links due to be replaced before they expire (ENG-044): for each network
/// whose link said how long it lasts and is carrying the file, once
/// [`crate::source::expiry::refresh_due`] says so, its next link is asked
/// for in the background ([`refresh_ahead`]). Unlike a refusal-driven
/// refresh, nothing waits for it: the network keeps downloading from the
/// link it has until the new one is proven.
fn refresh_ahead_due(shared: &Arc<Shared>, now: Instant) {
    let Some(resolver) = shared.resolver.clone() else { return };
    if shared.is_stopping() {
        return;
    }
    let due: Vec<InterfaceId> = shared
        .link_lives
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, l)| {
            !l.asked
                && !id.is_mirror()
                && crate::source::expiry::refresh_due(Some(l.life), now.saturating_duration_since(l.obtained), u64::from(id.if_index))
        })
        .map(|(id, _)| *id)
        .collect();
    for id in due {
        if let Some(l) = shared.link_lives.lock().unwrap().get_mut(&id) {
            l.asked = true;
        }
        let carrying = shared
            .links
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|st| st.health.accepts_work() && !st.source.is_pending() && st.source != SourceState::Failed);
        if !carrying || !resolver.can_refresh(&link_url(shared, id)) {
            continue;
        }
        let Some(client) = shared.clients.lock().unwrap().get(&id).cloned() else { continue };
        tokio::spawn(refresh_ahead(shared.clone(), client, resolver.clone()));
    }
}

/// Ask for this network's next link before the one it uses expires, prove it
/// serves the same bytes, and only then put it in place of the old one. On
/// any failure the old link stays, until it expires and is refreshed on the
/// refusal as before.
async fn refresh_ahead(shared: Arc<Shared>, client: Arc<InterfaceClient>, resolver: Arc<UniversalResolver>) {
    let id = client.interface().id;
    let adapter = client.interface().name.clone();
    tracing::info!(iface = %id, adapter = %adapter, "this network's link expires soon; asking for the next one ahead of time");
    let current = link_url(&shared, id).to_string();
    let resolved = tokio::time::timeout(RESOLVE_TIMEOUT, resolver.resolve_through(&client, &shared.ctx, Need::Verifiable, std::slice::from_ref(&current))).await;
    if shared.is_stopping() {
        return;
    }
    let found = match resolved {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => {
            tracing::info!(iface = %id, adapter = %adapter, reason = e.as_str(), "no next link ahead of expiry; this one is refreshed if the server turns it away");
            return;
        }
        Err(_) => {
            tracing::info!(iface = %id, adapter = %adapter, reason = "timeout", "no next link ahead of expiry; this one is refreshed if the server turns it away");
            return;
        }
    };
    let committed = shared.ledger.lock().unwrap().written().clone();
    let verdict = crate::source::verify_source(&client, &shared.ctx, &found.url, &shared.identity, &committed, shared.writer.path(), rand::random()).await;
    if shared.is_stopping() {
        return;
    }
    match verdict {
        crate::source::Verdict::Same { windows, bytes } => {
            shared.link_urls.lock().unwrap().insert(id, Arc::from(found.url.as_str()));
            LinkLife::record(&shared, id, found.expires_in);
            if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
                if st.source == SourceState::Shared {
                    st.source = SourceState::Own;
                }
            }
            tracing::info!(iface = %id, adapter = %adapter, stage = found.stage, windows, bytes, "this network's link was renewed ahead of expiry: the same bytes as on disk");
        }
        crate::source::Verdict::Different(why) => {
            tracing::warn!(iface = %id, adapter = %adapter, reason = why, "source identity mismatch: the next link serves another file; this one is kept");
        }
        crate::source::Verdict::Unverifiable(why) => {
            tracing::info!(iface = %id, adapter = %adapter, reason = why, "the next link could not be proven ahead of expiry; this one is kept");
        }
    }
}

/// Continuous streams: the longest a parked worker waits without an event,
/// against one being missed. The event, not this, is how it wakes.
const PARK_FALLBACK: Duration = Duration::from_secs(1);

/// Past the moment a request reaches the takeover threshold, so a parked
/// worker that looks then finds it there.
const STUCK_LOOK_SLACK: Duration = Duration::from_millis(10);

/// How many of a link's `stragglers` its parked workers may replace (81):
/// within what the link has served at once, and never at a
/// level the origin refused or answered with a wait, above a ceiling the
/// controller holds (pressure, a clamp), past the share the coordinator
/// gives it, or past the download's own limit (its per-download cap, or a
/// speed limit's budget) across all its links. A level the tail shed leaves
/// room; one the origin, the user or a limit set leaves none. Only a link in
/// good health: one on probation runs one connection, one erroring no more.
///
/// Served at once: the highest level proven, or what the origin was serving
/// together ([`LinkState::served_at_once`]) where none has been. Bounded by
/// the proven level alone, a download that reached its tail before its first
/// level was judged had no room at all, and its collapsed last request
/// trickled to the end: the stall 81 fixed, in short downloads and, when the
/// first judgement came late, in longer ones (RC3).
fn straggler_room(shared: &Shared, links: &BTreeMap<InterfaceId, LinkState>, st: &LinkState, target: usize, stragglers: usize) -> usize {
    if stragglers == 0 || !matches!(st.health, LinkHealth::Healthy | LinkHealth::Warming) {
        return 0;
    }
    let now = Instant::now();
    let c = &st.controller;
    let mut most = c.high_water().max(st.served_at_once);
    for bound in [c.refused_at(), c.unsafe_at().map(|u| u.saturating_sub(1)), c.budget(), c.ceiling(now)].into_iter().flatten() {
        most = most.min(bound);
    }
    let in_use: usize = links.values().map(|s| target_connections(s, now)).sum();
    let download = rate_budget(&shared.cfg.rate, shared.cfg.limits.sanitised().per_download).saturating_sub(in_use);
    stragglers.min(most.saturating_sub(target)).min(download)
}

/// How long a parked worker of `iface` waits for an event: [`PARK_FALLBACK`],
/// or until the next request of its link reaches the takeover threshold if
/// that comes sooner. A request stuck that long admits a parked worker to
/// replace it (W2-F13), and no event marks the moment.
fn park_wait(shared: &Shared, iface: InterfaceId) -> Duration {
    if shared.cfg.boost != BoostMode::Auto {
        return PARK_FALLBACK;
    }
    let now = Instant::now();
    let next = shared.ledger.lock().unwrap().stale_on(iface, shared.cfg.lease_idle_timeout, now).1;
    next.map_or(PARK_FALLBACK, |at| at.saturating_duration_since(now).saturating_add(STUCK_LOOK_SLACK).min(PARK_FALLBACK))
}

/// What a worker admitted only as a replacement takes (W2-F13): the request
/// of its link that has made no progress for the takeover threshold, taken
/// over ([`ChunkLedger::take_over_stuck`]), or else a straggler of its link
/// (81, [`ChunkLedger::take_over_straggler`]), or nothing. Counted as a
/// reclaim of a stale lease is.
fn replace_stuck(
    shared: &Arc<Shared>,
    iface: InterfaceId,
    worker: WorkerId,
    want: u64,
    level_epoch: u64,
    stream: bool,
    placement: &mut Option<Placement>,
) -> Option<Lease> {
    // Read before the ledger is locked.
    let mut terms = stream.then(|| split_terms(shared, iface));
    let mut lease = {
        let mut l = shared.ledger.lock().unwrap();
        let now = Instant::now();
        let lease = match l.take_over_stuck(iface, worker, want, shared.cfg.lease_idle_timeout, now) {
            Some(lease) => lease,
            None => {
                let terms = terms.as_mut()?;
                terms.tail = in_tail(&shared.cfg, l.outstanding_bytes());
                l.take_over_straggler(iface, worker, now, terms)?
            }
        };
        l.set_level_epoch(lease.id, level_epoch);
        lease
    };
    lease.level_epoch = level_epoch;
    shared.transfer.reclaimed.fetch_add(1, Ordering::Relaxed);
    shared.transfer.reclaimed_bytes.fetch_add(lease.range.len(), Ordering::Relaxed);
    if stream {
        // Counted, and what it did not keep freed, below as a takeover is.
        *placement = Some(Placement::TookOver);
    } else {
        shared.freed(1);
    }
    Some(lease)
}

/// Continuous streams: wait for `event`, the session stopping, or `fallback`,
/// whichever comes first. No polling: stopping notifies too.
async fn wait_for_event(
    shared: &Shared,
    event: std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>,
    fallback: Duration,
) {
    if shared.is_stopping() {
        return;
    }
    tokio::select! {
        _ = event => {
            // Stopping notifies too; only a wake with work to go back to
            // counts as an admission or freed-bytes event.
            if !shared.is_stopping() {
                shared.transfer.event_wakes.fetch_add(1, Ordering::Relaxed);
            }
        }
        _ = tokio::time::sleep(fallback) => {
            shared.transfer.fallback_wakes.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The learned start link `id` holds as a knee: its origin refused an
/// earlier download ([`SessionConfig::start_held`]) and left neither a
/// ceiling nor a pace still fresh, which have rules of their own. An unsafe
/// level ([`SessionConfig::start_unsafe`]) is no such rule: the start is
/// held under it (77). Volt Boost Auto only.
fn held_learned(cfg: &SessionConfig, id: InterfaceId) -> Option<usize> {
    let auto = cfg.boost == BoostMode::Auto && cfg.pin_connections.is_none();
    let other = cfg.start_ceilings.contains_key(&id) || cfg.start_pace.contains_key(&id);
    (auto && !other && cfg.start_held.contains(&id)).then(|| cfg.start_hints.get(&id).copied()).flatten()
}

/// Whether an earlier download from this origin, over link `id`'s kind of
/// link, found its level and was neither refused nor paced
/// ([`LinkState::remembered_open`]).
fn remembered_open(cfg: &SessionConfig, id: InterfaceId) -> bool {
    cfg.start_hints.contains_key(&id)
        && !cfg.start_ceilings.contains_key(&id)
        && !cfg.start_pace.contains_key(&id)
        && !cfg.start_unsafe.contains_key(&id)
}

/// Continuous streams: how much the next request on this link asks for, and
/// why. The connection's whole share of what is free on a download that
/// runs on one link, or from an origin that refused ([`RequestSizing::Share`]);
/// otherwise the horizon ([`stream_request_size`]) once the link's
/// per-connection rate and request latency are measured, and until then
/// exactly the size the production loop would use. `burst_position`: this
/// request's place in its burst at the origin's gate ([`Ticket::burst`]:
/// requests started within the last second, itself included).
///
/// [`Ticket::burst`]: crate::net::pacing::Ticket::burst
fn next_request_size(shared: &Arc<Shared>, iface: InterfaceId, burst_position: u32) -> (u64, RequestSizing) {
    let (remaining, reserved, carrying) = {
        let l = shared.ledger.lock().unwrap();
        (l.outstanding_bytes(), l.reserved_by_iface().values().sum::<u64>(), l.open_lease_count())
    };
    if shared.cfg.boost == BoostMode::SingleConnection {
        return (remaining.max(1), RequestSizing::WarmUp);
    }
    let links = shared.links.lock().unwrap();
    let now = Instant::now();
    let one_link = links.len() == 1;
    let (link_bps, conns, latency, measured, economy, free_rate, open, room) = links
        .get(&iface)
        .map(|s| {
            // What the link carries, for whether the climb's next step can
            // still pay: its smoothed rate, once trusted.
            let carried = if s.throughput.is_warming_up() { 0.0 } else { s.throughput.bps() };
            (
                s.throughput.bps(),
                target_connections(s, now).max(1),
                s.response_latency,
                !s.throughput.is_warming_up(),
                s.request_economy(),
                s.controller.free_rate(),
                s.remembered_open && !s.controller.is_paced(),
                s.controller.climb_room(remaining, carried, now),
            )
        })
        .unwrap_or((0.0, 1, None, false, 1.0, 0.0, false, 0));
    let per_connection = link_bps / conns as f64;
    let aggregate: f64 = links.values().map(|s| s.throughput.bps()).sum();
    let workers: usize = links.values().map(|s| target_connections(s, now)).sum::<usize>().max(1);
    let active: usize = links.values().map(|s| s.active_connections).sum();
    drop(links);

    let policy = &shared.cfg.chunk_policy;
    // An origin that has refused is counting requests (perf/v2-speed-recovery,
    // measured on nbg1-speed.hetzner.com: nginx `limit_req`, a burst of about
    // six, then about one request every 2-4 s, 429 with no `Retry-After`).
    // There every request is a cost the download pays in stalls: Build 12
    // spent 5 requests on 94 MB at one connection (32 MiB cap, then the tail
    // shrink) and its last two met 429s, 4.8 s of nothing at 93.8 %, then
    // 2.3 s more at the start. So once refused (here, or remembered from an
    // earlier download: `seed_ceiling`), a request asks for its connection's
    // equal share of all that remains, the way IDM asks: one request per
    // connection. Splitting a live request is still there for a worker that
    // runs dry, priced by the same economy (`split_terms`).
    //
    // A download on one link asks that way from its first request (c12).
    // Every further request costs a turnaround, and on an origin that counts
    // requests a place in its count: horizon-sized pieces were 31-66
    // requests per CDN download (B2, B3), 10-17 per 48 MiB at first contact
    // with a limiter, where IDM asks once per connection. The level's steps
    // and the end of the download take their work by splitting live
    // requests (`split_terms`), as IDM's do. Two or more links keep the
    // horizon, sized by each link's own rate.
    if economy > 1.0 || one_link {
        // What is not yet leased, shared among the workers not yet carrying
        // a request (this one included): each connection asks once for its
        // whole share, as a client that keeps to a request budget does. A
        // share of all that remains shrank with every ask, since the bytes
        // the other connections were already fetching counted again. A
        // request is carried from its lease on (the probe's response
        // included, leased before its worker starts), not only once its
        // connection is active.
        let idle = workers.saturating_sub(active.max(carrying)).max(1) as u64;
        let free = remaining.saturating_sub(reserved);
        // A paced origin admits one request per interval once its burst is
        // spent: the connections that will join start a pace apart, so the
        // first asker takes more, and the split is among no more than the
        // origin's burst (what it serves at once): beyond that, a request
        // would wait longer to start than the others take to finish.
        // The burst's requests start together: one that is not the first of
        // its burst shares what is free with those still to come in it, not
        // with the whole burst again, since the first took its part already
        // (with c12, that first is often the probe's own response).
        let pace = link_url(shared, iface).parse::<http::Uri>().ok().and_then(|u| crate::net::pacing::pace_of(iface, &u));
        // c14: an origin an earlier download found neither refusing nor
        // pacing (`LinkState::remembered_open`), not refused here either. A
        // connection asks for its share of all that is left at the level the
        // link may run once the climb's next step is taken
        // (`ConnectionController::climb_room`), never more than is free. The
        // step's new connections then start on free bytes, and a connection
        // whose request ends asks for its share of what is left then, where
        // with every byte leased from the first requests on a new connection
        // had to cut a live response in two. A cut throws away what the
        // origin had already sent past it: 0.4-0.95 MB measured on a real
        // line (audit E4), against one turnaround for a request on a warm
        // connection. Locally (B5's line, a 512 KiB pipe) c13 cut all 16
        // live requests at a remembered 16's step to 32 and the origin sent
        // 1.09 times the file. Not at first contact: room asked for again
        // later doubles the requests, and an edge that counts them (B2's
        // 429 with a 10 s `Retry-After`) refuses and paces the origin
        // (`request_pacing`'s window, 2 blocks where one request per
        // connection meets one). A paced or refused origin keeps one request
        // per connection: there each request waits for its pace.
        if economy <= 1.0 && pace.is_none() && open {
            let level = (workers + room).max(1) as u64;
            let share = (remaining / level).min(free.max(policy.min_chunk)).max(policy.min_chunk).min(remaining.max(1)).max(1);
            let whole = share <= policy.max_chunk.max(policy.min_chunk);
            let share = if whole { share } else { policy.max_chunk.max(policy.min_chunk) };
            return (share, RequestSizing::Share { whole });
        }
        let earlier = u64::from(burst_position.saturating_sub(1));
        let splitters = pace.map_or(idle, |p| idle.min(u64::from(p.burst.max(1)).saturating_sub(earlier).max(1)));
        // A connection's rate for the stagger: what one has shown it can
        // carry, since the smoothed link rate is near nothing right after a
        // refusal parked the link.
        let rate = per_connection.max(free_rate);
        let stagger = match pace {
            Some(p) if rate > 0.0 && splitters > 1 => (rate * p.interval.as_secs_f64() * (splitters - 1) as f64 / 2.0) as u64,
            _ => 0,
        };
        let share = (free / splitters).saturating_add(stagger).min(free.max(policy.min_chunk)).max(policy.min_chunk).min(remaining.max(1)).max(1);
        // An origin that never refused holds no request longer than the
        // policy's `max_chunk` (32 MiB by default: a 100 MB file's shares are
        // well under it); one that refused is asked once per connection
        // whatever the size, since every request waits for its pace.
        let whole = economy > 1.0 || share <= policy.max_chunk.max(policy.min_chunk);
        let share = if whole { share } else { policy.max_chunk.max(policy.min_chunk) };
        return (share, RequestSizing::Share { whole });
    }
    if let (true, Some(latency)) = (measured, latency) {
        if let Some(size) = stream_request_size(per_connection, Some(latency), remaining.max(1), workers, economy, policy) {
            return (size, RequestSizing::Horizon { per_connection_bps: per_connection, latency });
        }
    }
    (chunk_size_for(per_connection, aggregate, remaining.max(1), workers, policy), RequestSizing::WarmUp)
}

/// Continuous streams: how far past the first free byte a new request may be
/// placed. As many requests as every link's current level runs, so the
/// requests in flight spread over about one round of work; never less than
/// two requests. Writes stay near the data already on disk: NTFS zero-fills
/// a file up to any write beyond what it has written, synchronously, and on
/// this project's development disk that measured 0.3 s per GiB.
fn placement_window(shared: &Arc<Shared>, request: u64) -> u64 {
    let links = shared.links.lock().unwrap();
    let now = Instant::now();
    let streams: u64 = links.values().map(|s| target_connections(s, now) as u64).sum::<u64>().max(1);
    streams.saturating_mul(request).max(request.saturating_mul(2))
}

/// Continuous streams: how long a request on each link may have delivered
/// nothing before a neighbour takes it over. Three of that link's request
/// latencies, and never under [`SILENT_LEASE_GRACE`]: time for a healthy
/// connection to have answered, handshake included. Links with no latency
/// measured are left to the caller's default.
fn takeover_graces(shared: &Arc<Shared>) -> BTreeMap<InterfaceId, Duration> {
    shared
        .links
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(id, s)| Some((*id, (s.response_latency? * 3).max(SILENT_LEASE_GRACE))))
        .collect()
}

fn next_chunk_size(shared: &Arc<Shared>, iface: InterfaceId) -> u64 {
    let remaining = shared.ledger.lock().unwrap().outstanding_bytes();
    if shared.cfg.boost == BoostMode::SingleConnection {
        // One lease for everything: no segmentation, exactly one request.
        return remaining.max(1);
    }

    let links = shared.links.lock().unwrap();
    let now = Instant::now();
    // Equal-time sizing needs the rate of *one connection*, not the link: a
    // link doing 80 MB/s over eight connections gives each worker 10 MB/s of
    // capacity, and sizing its chunk for 80 would make every one of them hold
    // eight times too much.
    let (link_bps, conns) = links
        .get(&iface)
        .map(|s| (s.throughput.bps(), target_connections(s, now).max(1)))
        .unwrap_or((0.0, 1));
    let per_connection = link_bps / conns as f64;
    let aggregate: f64 = links.values().map(|s| s.throughput.bps()).sum();
    let workers: usize = links
        .values()
        .map(|s| target_connections(s, now))
        .sum::<usize>()
        .max(1);
    drop(links);

    chunk_size_for(
        per_connection,
        aggregate,
        remaining.max(1),
        workers,
        &shared.cfg.chunk_policy,
    )
}

/// Whether a link should take no *new* work because the download is in its
/// tail and the link is far slower than the fastest one.
///
/// During the bulk of a download every link's bytes help. Near the end they
/// can only hurt: whatever a slow link picks up now, the fast link would have
/// finished sooner, and the download waits for the slower of the two.
///
/// "Near the end" is measured in **time**, not bytes: the tail begins when the
/// fastest link could finish everything outstanding on its own within a few
/// chunk durations. A byte threshold was tried first and was wrong in a way
/// that mattered — with the default 64 MiB threshold every download smaller
/// than that is "all tail", so a second adapter that was still warming up
/// would have stood down for the whole download and Multi-Link would have
/// silently never engaged on medium files.
///
/// A link is never stood down while it is still warming up: it has not had
/// the chance to show its speed. The fastest link never stands down, so the
/// download always has a link able to finish it.
fn stands_down_for_tail(
    shared: &Arc<Shared>,
    links: &BTreeMap<InterfaceId, LinkState>,
    id: InterfaceId,
    me: &LinkState,
) -> bool {
    if links.len() < 2 || shared.cfg.boost == BoostMode::SingleConnection {
        return false;
    }
    let fastest = links
        .values()
        .filter(|s| s.health.accepts_work())
        .map(|s| s.throughput.bps())
        .fold(0.0_f64, f64::max);
    let remaining = match shared.ledger.try_lock() {
        Ok(l) => l.outstanding_bytes(),
        // Contended: an adapter's link errs towards working, as it always has.
        // A mirror lane uses what the last tick saw (what is outstanding only
        // shrinks, so it still errs towards working) instead of letting every
        // worker that meets a busy ledger start a request. Measured: a 128
        // KiB/s mirror joining near the end, its four workers meeting the
        // ledger busy with the fast link's, took 352 KiB the fast link would
        // have finished in a twentieth of the time. Applied to every link
        // (MP3 Phase F2), the same change cost a 300 ms link beside a 20 ms
        // one about 2 s (mw-12m-hirtt, +1965 ms [+277, +3653]): that link's
        // stand-down had been held off by this leak, so it stays for them.
        Err(_) if id.is_mirror() => shared.outstanding_hint.load(Ordering::Relaxed),
        Err(_) => return false,
    };
    crate::scheduler::policy::tail_standdown(
        fastest,
        me.throughput.bps(),
        me.throughput.is_warming_up(),
        remaining,
        shared.cfg.chunk_policy.target_chunk_duration * 4,
    )
}

/// What a split of a live lease is judged by, for a worker on `iface`
/// ([`ChunkLedger::reclaim_economical`]): useful bytes/sec one connection on
/// each link delivers, the bytes one response there has in flight and its
/// response latency, where measured; and on the worker's own link, a split
/// worth a request only when it takes about a second of the victim's time
/// (RC2 request economy). Read before the ledger is locked; the tail is the
/// caller's to set.
fn split_terms(shared: &Arc<Shared>, iface: InterfaceId) -> SplitTerms {
    let links = shared.links.lock().unwrap();
    let mut terms = SplitTerms::default();
    for (id, s) in links.iter() {
        terms.rates.insert(*id, s.throughput.bps() / s.rate_connections(Instant::now()) as f64);
        if let Some(bytes) = s.in_flight_estimate() {
            terms.in_flight.insert(*id, bytes);
        }
        if let Some(latency) = s.response_latency {
            terms.latency.insert(*id, latency);
        }
        if let Some(bytes) = s.measured_cut_bytes() {
            terms.cut_cost.insert(*id, bytes);
        }
    }
    let economy = links.get(&iface).map_or(1.0, LinkState::request_economy);
    // An origin that has never refused gets the tail shared out finer: a
    // split worth half a second of the thief's own rate, not a whole one
    // (perf/v2-speed-recovery). Measured on dl.google.com (82 MB, 16-18
    // connections at ~1.1 MB/s each): splits were refused for the last 17 %,
    // idle connections sat out and the tail ran at ~4.6 MB/s for 3 s, where
    // IDM keeps every connection busy to the end (B3: IDM 6.7-7.3 s, c1
    // 8.6-9.3 s). Once the origin refuses, the RC2 economy holds in full.
    // With one request per connection (c12) the end of the download is all
    // splits, so a split is priced at what it costs: a few of the link's
    // turnarounds (`SPLIT_TURNAROUNDS`), never more than that half second.
    terms.own_link_secs = if economy > 1.0 {
        crate::scheduler::policy::TAIL_REQUEST_SECS * economy
    } else {
        let half = crate::scheduler::policy::TAIL_REQUEST_SECS / 2.0;
        links
            .get(&iface)
            .and_then(|s| s.response_latency)
            .map_or(half, |l| (l.as_secs_f64() * crate::scheduler::policy::SPLIT_TURNAROUNDS).min(half))
    };
    // The straggler rule judges the thief by its own rate (78).
    terms.thief_own = true;
    terms
}

/// Whether a response carries the very validator `probed` names: the same
/// strong ETag, or with none the same `Last-Modified`. Absent evidence is not
/// "the same" here: only a response that proves the file unchanged counts.
fn answers_with_the_same_validator(probed: &Validator, headers: &http::HeaderMap) -> bool {
    let observed = Validator::from_headers(
        headers.get(http::header::ETAG).and_then(|v| v.to_str().ok()),
        headers.get(http::header::LAST_MODIFIED).and_then(|v| v.to_str().ok()),
    );
    match (probed, &observed) {
        (Validator::Strong(a), Validator::Strong(b)) => a == b,
        (Validator::LastModified(a), Validator::LastModified(b)) => a == b,
        _ => false,
    }
}

/// How much a boundary witness compares (Hybrid Integrity Guard).
pub const WITNESS_BYTES: u64 = 16 * 1024;
/// A download's witnesses ask for at most a 256th of the file, and never less
/// than this much in all.
const WITNESS_BUDGET_SHARE: u64 = 256;
const WITNESS_BUDGET_FLOOR: u64 = 512 * 1024;

/// The most a download of `size` bytes asks for again as boundary witnesses
/// in one attempt: a 256th of the file, at least 512 KiB.
pub const fn witness_budget_for(size: u64) -> u64 {
    let share = size / WITNESS_BUDGET_SHARE;
    if share > WITNESS_BUDGET_FLOOR {
        share
    } else {
        WITNESS_BUDGET_FLOOR
    }
}

/// How much before each of its ranges a download of `size` bytes asks for
/// (B-42): a 4096th of the file, so a small file asked for in many parts stays
/// cheap, between 1 KiB, enough to tell one place of a file from another, and
/// [`WITNESS_BYTES`].
pub const fn opening_bytes(size: u64) -> u64 {
    let share = size / 4096;
    if share < 1024 {
        1024
    } else if share > WITNESS_BYTES {
        WITNESS_BYTES
    } else {
        share
    }
}

/// What a request's boundary witness expects: the bytes at `from`, as written.
struct Witness {
    from: u64,
    /// How many bytes it compares.
    len: usize,
    /// Empty for an opening (B-42), whose bytes are compared once written.
    expected: Vec<u8>,
    opening: bool,
    seen: usize,
    /// A seam witness (B-28): where the bytes before the seam began. A
    /// difference is then bytes damaged on the way, fetched again, not two
    /// versions of the file.
    seam: Option<u64>,
    /// A seam witness's bytes as received: judged once all are in.
    got: Vec<u8>,
    /// The response carried the strong ETag the download is held to.
    strong_held: bool,
}

/// The bytes before a range as its own response sent them (B-42).
#[derive(Debug, Clone)]
struct Opening {
    bytes: Vec<u8>,
    strong_held: bool,
}

/// What the publish check found at the seams (B-28).
#[derive(Default)]
struct SeamCheck {
    /// Spans to fetch again: what witnesses and this check found shifted.
    damage: Vec<ByteRange>,
    checks: u64,
    check_bytes: u64,
    /// Why some seam could not be compared at all, if one could not.
    unverified: Option<&'static str>,
}

/// Witnesses a seam is sent with before it is left to the publish check.
const SEAM_WITNESS_TRIES: u32 = 2;

/// Bytes after the first difference that must all agree with a shift of one
/// place before a difference is taken for a byte lost or repeated on the way.
const SHIFT_EVIDENCE: usize = 64;

/// How the bytes before a seam differ from the origin's (B-28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeamDiff {
    Same,
    /// From `at` on, the local bytes are the origin's one place early (a lost
    /// byte) or late (a repeated one), and only that, over at least
    /// [`SHIFT_EVIDENCE`] bytes, under the same strong validator: damage on
    /// the way, fetched again.
    Shifted { at: usize },
    /// Anything else: another version, or what cannot be told apart from one.
    /// Never repaired piecemeal: the two-versions path.
    Other { at: usize },
}

fn seam_diff(local: &[u8], remote: &[u8], strong_held: bool) -> SeamDiff {
    let n = local.len().min(remote.len());
    let Some(i) = local[..n].iter().zip(&remote[..n]).position(|(a, b)| a != b) else {
        return if local.len() == remote.len() { SeamDiff::Same } else { SeamDiff::Other { at: n } };
    };
    if strong_held && n - i > SHIFT_EVIDENCE {
        let early = local[i..n - 1] == remote[i + 1..n];
        let late = local[i + 1..n] == remote[i..n - 1];
        if early || late {
            return SeamDiff::Shifted { at: i };
        }
    }
    SeamDiff::Other { at: i }
}

/// The witness a request for `asked` can carry, if any: witnesses are on for
/// the download, the request is the download's own address, the
/// [`WITNESS_BYTES`] before it were written by its own address (never a
/// mirror's), the budget has room, and they read back from the part file.
async fn witness_for(shared: &Shared, client: &InterfaceClient, asked: ByteRange) -> Option<Witness> {
    if client.interface().id.is_mirror() {
        return None;
    }
    // A seam's witness (B-28) is asked whatever the identity and the budget:
    // it is the only check of the bytes before a cut.
    // A boundary already found to match in this run is not asked again.
    if shared.verified.lock().unwrap().contains(&asked.start) {
        return None;
    }
    let seam = if shared.seam_witnesses_refused.load(Ordering::Relaxed) || shared.seam_tries.lock().unwrap().get(&asked.start).is_some_and(|t| *t >= SEAM_WITNESS_TRIES) {
        None
    } else {
        shared.cut_seams.lock().unwrap().get(&asked.start).copied()
    };
    let opening = seam.is_none() && shared.starts_checked && !shared.seam_witnesses_refused.load(Ordering::Relaxed);
    if seam.is_none() && !opening && (!shared.witnesses_on.load(Ordering::Relaxed) || asked.start < WITNESS_BYTES) {
        return None;
    }
    let from = asked.start.saturating_sub(if opening { opening_bytes(shared.identity.size) } else { WITNESS_BYTES });
    if from == asked.start {
        return None;
    }
    let span = ByteRange::new(from, asked.start);
    let written = shared.ledger.lock().unwrap().written().covers(&span);
    let mirrored = shared.mirror_written.lock().unwrap().intersects(&span);
    if mirrored {
        return None;
    }
    // Whatever the bytes before it, whose response may still be on its way.
    if opening {
        // Held already: its response was cut right after it, and asking for
        // it again each time could go on without end.
        if shared.openings.lock().unwrap().contains_key(&asked.start) {
            return None;
        }
        return Some(Witness { from, len: (asked.start - from) as usize, expected: Vec::new(), opening: true, seen: 0, seam: None, got: Vec::new(), strong_held: false });
    }
    if !written {
        return None;
    }
    if seam.is_none() && shared.witness_budget.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |b| b.checked_sub(WITNESS_BYTES)).is_err() {
        return None;
    }
    let path = shared.writer.path().to_path_buf();
    let len = asked.start - from;
    match tokio::task::spawn_blocking(move || crate::source::read_at(&path, from, len)).await {
        Ok(Ok(expected)) if expected.len() as u64 == len => {
            if seam.is_some() {
                *shared.seam_tries.lock().unwrap().entry(asked.start).or_insert(0) += 1;
            }
            Some(Witness { from, len: expected.len(), expected, opening: false, seen: 0, seam, got: Vec::new(), strong_held: false })
        }
        _ => None,
    }
}

/// A response of the download's own address stopped at `at`, before its end,
/// having written from `start` (B-28): a seam to check.
fn note_cut(shared: &Shared, client: &InterfaceClient, start: u64, at: u64) {
    if at > start && at < shared.identity.size && !client.interface().id.is_mirror() {
        shared.cut_seams.lock().unwrap().insert(at, start);
    }
}

/// A response of the download's own address wrote from `start` to `at`
/// (B-42): where a difference before `at` would have begun.
fn note_wrote(shared: &Shared, client: &InterfaceClient, start: u64, at: u64) {
    if shared.starts_checked && at > start && !client.interface().id.is_mirror() {
        shared.wrote.lock().unwrap().insert(at, start);
    }
}

/// Compare the opening at `boundary` (B-42), if there is one, with the bytes
/// before it, if they are written. The same: the boundary is verified. Shifted
/// by one place: a byte lost before the boundary, its response's bytes fetched
/// again as at a cut (B-28). Anything else: one of the two responses carried
/// another offset's bytes or another version's, and nothing says which.
/// Bytes a cut damaged, or may have, wait for what the cut's own check finds.
async fn settle_opening(shared: &Shared, boundary: u64, publishing: bool) -> Result<()> {
    let Some(opening) = shared.openings.lock().unwrap().get(&boundary).cloned() else { return Ok(()) };
    let from = boundary - opening.bytes.len() as u64;
    let span = ByteRange::new(from, boundary);
    if !shared.ledger.lock().unwrap().written().covers(&span) || shared.mirror_written.lock().unwrap().intersects(&span) {
        return Ok(());
    }
    if !publishing {
        let cut = shared.cut_seams.lock().unwrap().range(from + 1..=boundary).next().is_some();
        let damaged = shared.seam_damage.lock().unwrap().iter().any(|r| r.intersects(&span));
        if cut || damaged {
            return Ok(());
        }
    }
    let path = shared.writer.path().to_path_buf();
    let local = match tokio::task::spawn_blocking(move || crate::source::read_at(&path, from, boundary - from)).await {
        Ok(Ok(b)) => b,
        _ if !publishing => return Ok(()),
        _ => return Err(Error::Http("the part file could not be read to compare the bytes before a range; the download is kept to resume".into())),
    };
    let began = shared.wrote.lock().unwrap().get(&boundary).copied();
    let at = match (seam_diff(&local, &opening.bytes, opening.strong_held), began) {
        (SeamDiff::Same, _) => {
            shared.openings.lock().unwrap().remove(&boundary);
            shared.verified.lock().unwrap().insert(boundary);
            return Ok(());
        }
        (SeamDiff::Shifted { at }, Some(began)) => {
            let at = from + at as u64;
            let span = ByteRange::new(began.min(at), boundary);
            tracing::warn!(offset = at, boundary, from = span.start, "the bytes before a range are the origin's shifted by one place; they are fetched again before publishing");
            shared.openings.lock().unwrap().remove(&boundary);
            shared.seam_damage.lock().unwrap().push(span);
            return Ok(());
        }
        // Its response has not said yet where it began: asked again when it has.
        (SeamDiff::Shifted { .. }, None) if !publishing => return Ok(()),
        (SeamDiff::Shifted { at } | SeamDiff::Other { at }, _) => from + at as u64,
    };
    tracing::warn!(offset = at, boundary, "two responses disagree about the bytes before a range: one carried another offset's, or another version's");
    Err(Error::InconsistentSource(format!("the bytes before offset {boundary} differ from the ones the range from there was sent with, at offset {at}")))
}

/// Before publishing (B-42): every opening not compared yet. Those touching
/// bytes that are fetched again wait for the next round; `damage` gains what a
/// shift here shows.
async fn check_openings(shared: &Shared, damage: &mut Vec<ByteRange>, blocks: &[ByteRange]) -> Result<()> {
    let open: Vec<(u64, u64)> = shared.openings.lock().unwrap().iter().map(|(b, o)| (*b, b - o.bytes.len() as u64)).collect();
    for (boundary, from) in open {
        let span = ByteRange::new(from, boundary);
        if damage.iter().chain(blocks).any(|r| r.intersects(&span)) {
            continue;
        }
        settle_opening(shared, boundary, true).await?;
        // Next to a mirror's bytes: a digest's to check, not an opening's.
        shared.openings.lock().unwrap().remove(&boundary);
    }
    damage.append(&mut shared.seam_damage.lock().unwrap());
    Ok(())
}

/// Wait for the answers of the requests sent beside one just refused (103):
/// while the origin is asked again after a wait it named, before it has served
/// anything since, two requests go at once, and what the refusal of one says
/// depends on the other. Served, the origin took one of the two: request
/// pressure. Refused too, the door is still shut. Judged before the other
/// answer was in, the refusal was read as an answer about connections
/// whenever it happened to arrive first, and cut the level of an origin that
/// limits requests. Costs nothing: the link sends nothing until `until`
/// anyway, and the gate admits nothing while a refusal is judged.
async fn hear_the_others(shared: &Shared, id: InterfaceId, uri: &http::Uri, until: Instant) {
    let from = Instant::now();
    let limit = until.min(from + crate::net::pacing::HEAR_AT_MOST);
    let after_a_wait = |now: Instant| {
        shared
            .links
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|st| st.cooled_until.is_some_and(|u| from >= u && from < u + COOLDOWN_EDGE && st.last_granted.map_or(true, |g| g < u)) && now < limit)
    };
    while after_a_wait(Instant::now()) && crate::net::pacing::awaiting(id, uri) > 0 && !shared.is_stopping() {
        sleep_unless_stopping(shared, Duration::from_millis(5)).await;
    }
}

/// Fetch one lease's range and commit what arrives.
async fn fetch_range(
    shared: &Arc<Shared>,
    client: &Arc<InterfaceClient>,
    url: &str,
    lease: &crate::scheduler::Lease,
    epoch: u64,
    delivered: &mut u64,
    trace: &mut FetchTrace,
    mut ticket: Option<crate::net::pacing::Ticket>,
    head: Option<crate::probe::http::HeldResponse>,
) -> Result<()> {
    let uri: http::Uri = url.parse().map_err(|_| Error::InvalidUrl(url.to_string()))?;

    let asked = ByteRange::new(lease.next_offset(), lease.range.end);
    if asked.to_http_range().is_none() {
        return Ok(());
    }
    // A mirror lane's requests carry its mirror's destination policy and are
    // held to its own validator, never the download's or another mirror's.
    let ctx = shared.link_ctx(client.interface().id);
    let validator = shared.link_validator(client.interface().id);
    let own_origin = !client.interface().id.is_mirror();
    let (mut witness, requested, if_range, bound, sent_at, latency) = match head {
        // The probe's response (c12): asked from its first byte to the end
        // of the file (or to the end of a resume's first gap), already
        // answered with a part from there. What follows holds it to
        // everything any response is held to.
        Some(h) => {
            let requested = ByteRange::new(h.from, h.to.unwrap_or(shared.identity.size).min(shared.identity.size));
            let latency = h.answered_at.saturating_duration_since(h.sent_at);
            (None, requested, None, h.bound, h.sent_at, latency)
        }
        None => {
            // A boundary witness (Hybrid Integrity Guard): for a download
            // nothing else tells versions apart in, the request starts
            // `WITNESS_BYTES` early, over bytes already written, and those
            // are compared as they arrive and dropped. No request,
            // connection or lease more.
            let witness = witness_for(shared, client, asked).await;
            let requested = witness.as_ref().map_or(asked, |w| ByteRange::new(w.from, asked.end));
            let Some(range_header) = requested.to_http_range() else {
                return Ok(());
            };
            let mut builder = ctx.request_builder(&uri)?;
            builder = builder.header(http::header::RANGE, range_header);
            // If-Range makes the origin itself refuse a stale range, turning
            // a silent mix of two versions into a clean 200 we can detect.
            let if_range = validator.if_range_value().filter(|_| !(own_origin && shared.if_range_ignored.load(Ordering::Relaxed)));
            if let Some(v) = if_range {
                builder = builder.header(http::header::IF_RANGE, v);
            }
            // The worker's own last connection, as part of judging it by its
            // own rate.
            if let Some(id) = trace.prefer {
                builder = builder.extension(crate::net::client::PreferConnection(id));
            }

            let req = builder
                .body(Full::default())
                .map_err(|e| Error::Http(e.to_string()))?;

            // Waiting for the response head is guarded too: a worker whose
            // lease was taken over while it waited has nothing left to ask
            // for, and dropping the request here closes its connection
            // instead of holding a slot for up to `request_timeout`.
            let sent_at = Instant::now();
            trace.sent_at = Some(sent_at);
            // Not sent at all once the session stops while its connection
            // opens (77): stopped, as a wait interrupted here is, and the
            // origin's gate gets its admission back.
            let stopped = || shared.is_stopping();
            let bound = match guarded_wait(shared, Some((lease, asked.start)), client.send_unless(req, &stopped), None, Some(WAIT_TICK)).await {
                Ok(Err(Error::Cancelled)) => {
                    if let Some(t) = ticket.take() {
                        t.unused();
                    }
                    return Ok(());
                }
                Ok(r) => r?,
                Err(_) => return Ok(()),
            };
            (witness, requested, if_range, bound, sent_at, sent_at.elapsed())
        }
    };
    trace.sent_at = Some(sent_at);
    trace.connection = Some((bound.proof.connection_id, bound.request_on_connection));
    // Not the connection this worker's last request ran on (that one gone,
    // busy or failed): what the worker kept was that one's rate, and only a
    // rate measured on this one counts now (78 review).
    if trace.prefer != Some(bound.proof.connection_id) {
        shared.ledger.lock().unwrap().forget_worker_rate(client.interface().id, lease.worker);
    }
    trace.via = Some(ConnVia { protocol: bound.version, quic_id: bound.quic_id, adapter: bound.proof.interface_id });
    let version = bound.version;
    // Its row says what carries it, while rows are asked for (RC2 issue 10):
    // otherwise nothing is noted and no lock taken.
    if shared.request_rows.load(Ordering::Relaxed) {
        shared.ledger.lock().unwrap().set_via(lease.id, version);
    }
    let dest = bound.proof.dest;
    let resp = bound.response;
    ctx.take_cookies(&uri, resp.headers());
    let status = resp.status();
    if status == StatusCode::PARTIAL_CONTENT {
        if let Some(st) = shared.links.lock().unwrap().get_mut(&client.interface().id) {
            st.observe_latency(latency);
            st.note_response(version);
            st.last_granted = Some(Instant::now());
            // This request is no longer awaiting its answer, though its
            // ticket still counts it until just below.
            let awaiting = crate::net::pacing::awaiting(client.interface().id, &uri);
            st.note_granted(awaiting.saturating_sub(usize::from(ticket.is_some())));
        }
        if let Some(t) = ticket.take() {
            t.granted(Instant::now());
        }
    }

    match status {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::OK => {
            // The whole body under the very validator the probe saw, answering
            // a range that carried If-Range: the origin ignores If-Range (some
            // CDN edges answer 200 to any), the file did not change. Nothing
            // of this body is taken; the range goes back to the pool and is
            // asked for again without If-Range, each 206 still held to the
            // validator below. Only once: an origin that also ignores a plain
            // Range ends here as before.
            if own_origin && if_range.is_some() && answers_with_the_same_validator(&validator, resp.headers()) {
                if !shared.if_range_ignored.swap(true, Ordering::Relaxed) {
                    tracing::info!(adapter = %client.interface().name, "the origin ignores If-Range; asking for ranges without it");
                }
                return Ok(());
            }
            // Address spreading (77, `net::steer`): a whole body from an
            // address other than the probe's is not taken; the range is asked
            // for again and the host pinned to the probe's address, which
            // alone can fail the download.
            if own_origin && client.spread_withdrawn(&uri, dest) {
                return Ok(());
            }
            // A page where the file was, or a body of another length: the
            // link no longer leads to the file. Told from an origin that
            // stopped honouring ranges, whose 200 is the whole file.
            // (A mirror lane keeps `RangeIgnored`: a mirror that stops serving
            // the file is refused on every adapter, `mirrors::source_gone`.)
            if !client.interface().id.is_mirror() {
                if let Some(what) = not_the_file(resp.headers(), shared.identity.size) {
                    return Err(Error::NotTheFile { status: 200, what });
                }
            }
            // If-Range failed, or the origin stopped honouring ranges. Either
            // way this body is the whole file, not our slice.
            return Err(Error::RangeIgnored);
        }
        StatusCode::RANGE_NOT_SATISFIABLE => {
            if own_origin && client.spread_withdrawn(&uri, dest) {
                return Ok(());
            }
            return Err(Error::RangeNotSatisfiable);
        }
        // A Digest nonce the server has rotated: answered afresh, and the
        // range is asked for again. A login refused outright falls through
        // to the fatal status below.
        StatusCode::UNAUTHORIZED if ctx.answer_challenge(&uri, resp.headers()) => {
            return Err(Error::Http("the server asked for the login again".into()));
        }
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            let asked_for = parse_retry_after(
                resp.headers().get(http::header::RETRY_AFTER),
                SystemTime::now(),
            );

            // A wait longer than we are prepared to hold the download open for
            // stops the attempt outright. Retrying sooner is not an option the
            // header leaves us, so the choice is between waiting hours and
            // saying so — and a fatal error carrying the deadline is the one
            // the user can act on.
            if let Some(wait) = asked_for {
                if wait > MAX_AUTO_THROTTLE_WAIT {
                    // The wait is this network's alone while another carries
                    // the file: it parks for it, and the attempt ends with the
                    // remaining wait only once no link can carry on (the
                    // supervisor's exit). Alone, the attempt ends now, as before.
                    let id = client.interface().id;
                    let now = Instant::now();
                    let mut links = shared.links.lock().unwrap();
                    if others_carry(&links, id) {
                        // A request still in flight when the link parked gets
                        // the same answer: the park stands (to the later
                        // deadline), logged once.
                        let parked = links
                            .get(&id)
                            .is_some_and(|st| st.throttled_until.is_some_and(|t| t.saturating_duration_since(now) > MAX_AUTO_THROTTLE_WAIT));
                        if let Some(st) = links.get_mut(&id) {
                            st.on_throttle(now + wait);
                        }
                        drop(links);
                        crate::net::deadlines::note(id, &uri, now + wait);
                        if let Some(t) = ticket.take() {
                            t.refused(now, Some(wait));
                        }
                        if !parked {
                            tracing::info!(
                                iface = %id,
                                adapter = %client.interface().name,
                                status = status.as_u16(),
                                wait_s = wait.as_secs(),
                                "the origin asked this network to wait longer than a session waits; it parks while the others carry on"
                            );
                        }
                        return Err(Error::Status {
                            status: status.as_u16(),
                            context: format!("origin asked us to back off for {}s", wait.as_secs()),
                        });
                    }
                    drop(links);
                    crate::net::deadlines::note(id, &uri, now + wait);
                    if let Some(t) = ticket.take() {
                        t.refused(now, Some(wait));
                    }
                    return Err(Error::ThrottledTooLong {
                        status: status.as_u16(),
                        retry_after: wait,
                    });
                }
            }

            // No usable header: our own backoff applies, because a malformed
            // `Retry-After` is not an instruction to obey, and treating it as
            // zero would hammer an origin that has just asked us to stop.
            let told = asked_for.unwrap_or(DEFAULT_THROTTLE_BACKOFF);
            let wait = told.max(MIN_REFUSAL_PARK);

            // Parking the link is what enforces the deadline: `target_connections`
            // returns 0 while throttled, so every worker on this link waits it
            // out. The transient error below only releases the lease.
            let heard = Instant::now();
            let until = heard + wait;
            // A 503 that names no wait is an overload, not a refusal
            // (ENG-010): the link backs off just the same, but Volt Boost's
            // level and the request size are left alone unless such answers
            // keep coming (`LinkState::on_overload`).
            let overload = status == StatusCode::SERVICE_UNAVAILABLE && asked_for.is_none();
            if !overload {
                if let Some(t) = ticket.as_mut() {
                    t.refusal_heard();
                }
                hear_the_others(shared, client.interface().id, &uri, until).await;
            }
            // What this refusal said (`RefusalKind`). A lone request with
            // nothing served is the origin refusing everything for now. One
            // of a burst of requests while the origin served others, with a
            // wait named, is the origin's own answer about when (a cooldown:
            // honoured, and the origin opened again by acknowledgement after
            // it), the first time on this link and for the refusals inside
            // that wait; without a wait named, or again later, it is
            // pressure on the request budget, answered by spacing requests
            // (`net::pacing`). A lone request refused on a paced origin says
            // the pace is still too fast, once; a lone request refused while
            // others were served otherwise is the origin's answer to how
            // many connections it takes. The burst is the gate's count of
            // this client's requests to the origin within the last second;
            // what is served is this link's other responses in flight.
            let burst = ticket.as_ref().map_or(1, |t| t.burst());
            let paced = ticket.as_ref().is_some_and(|t| t.paced());
            let mut links = shared.links.lock().unwrap();
            let (refused, kind, cooldown, served, granted) = match links.get_mut(&client.interface().id) {
                Some(st) => {
                    let served = st.active_connections.saturating_sub(1);
                    let refused = if overload {
                        st.on_overload(until)
                    } else {
                        st.on_throttle(until);
                        true
                    };
                    let now = Instant::now();
                    let same_wait = st.cooled_until.is_some_and(|u| now < u);
                    // Answering the first requests sent as an honoured wait
                    // ended, before the origin served anything again (D-b).
                    // After a cooldown the gate opens the origin two requests
                    // per round trip, so the second of them counts as a burst
                    // of two whatever the origin limits: refused before any
                    // was served, that burst is the opening's and the door is
                    // still shut, not request pressure. c16 read it as
                    // pressure and paced the origin at one request per 2.2 s
                    // for the rest of the download (19 s against 8.6). Judged
                    // as a lone request instead: refused while the origin
                    // served others, it is the answer about connections (cut
                    // to what was served); with nothing served, the wait it
                    // names is honoured again. Once the origin has served a
                    // request after the wait, a burst refused is pressure as
                    // before (a request-rate limiter naming its wait: its
                    // first request after the wait is served, the next
                    // refused; reading that as connections cut its level).
                    //
                    // What the origin serves at the edge is what it granted:
                    // the opening's other request, still awaiting its answer
                    // or refused as well, was counted as served, and a door
                    // that was simply still shut was read as an answer about
                    // connections (103).
                    let edge = st.cooled_until.is_some_and(|u| heard >= u && heard < u + COOLDOWN_EDGE && st.last_granted.map_or(true, |g| g < u));
                    let granted = served.saturating_sub(crate::net::pacing::unserved(client.interface().id, &uri).saturating_sub(1));
                    let kind = if !refused {
                        RefusalKind::None
                    } else if served == 0 || (edge && granted == 0) {
                        RefusalKind::Cooldown
                    } else if burst >= 2 && !edge {
                        if asked_for.is_some() && (st.cooldowns == 0 || same_wait) {
                            RefusalKind::Cooldown
                        } else {
                            RefusalKind::Rate
                        }
                    } else if paced && st.lone_paced_refusals == 0 {
                        st.lone_paced_refusals += 1;
                        RefusalKind::Rate
                    } else {
                        RefusalKind::Connections
                    };
                    // At the edge the other requests of the reopening are
                    // live too, awaiting their heads: not responses the
                    // origin is serving. Counted as served they set the
                    // ceiling one above an origin that takes three (74).
                    let served = if edge { granted } else { served };
                    if kind == RefusalKind::Connections {
                        st.pending_served = Some(st.pending_served.map_or(served, |p| p.max(served)));
                    }
                    // A cooldown named while the origin served (77): what it
                    // had granted, without the requests of the same burst
                    // still awaiting their heads, for Volt Boost to judge
                    // whether it answered a step up. The other refusals of
                    // the burst inside the wait count too: several of a
                    // step's requests refused while serving corroborate the
                    // answer, where one refused request may be a passing
                    // 503. Not at a reopening's edge: those requests were
                    // asked after the wait, not by the step.
                    if kind == RefusalKind::Cooldown && !edge && granted >= 1 {
                        st.pending_cooldown_served = Some(st.pending_cooldown_served.map_or(granted, |p| p.max(granted)));
                    }
                    // A request refused with nothing served, inside an honoured
                    // wait or as it ends, with a wait named (D-b): the link
                    // parked for the wait, so nothing was in flight when the
                    // door was tried again. That wait once more, honoured as
                    // such, not a reason to pace (with the edge judged above
                    // alone, the gate still paced it this way: 18.9 s).
                    let again = same_wait || edge;
                    let cooldown = kind == RefusalKind::Cooldown && (served > 0 || (again && asked_for.is_some()));
                    if cooldown {
                        if !again {
                            st.cooldowns += 1;
                        }
                        st.cooled_until = Some(until);
                    }
                    st.on_refusal_kind(kind);
                    if refused {
                        st.note_refused_beside(granted);
                    }
                    // Not a response the origin serves: it leaves the link's
                    // open connections here, under the lock the next
                    // refusal's `served` is counted under, not when its
                    // worker gets round to it (81). Counted until then, a
                    // refusal answered a moment later read it as served, and
                    // an origin taking three was held, and remembered, at
                    // four.
                    st.active_connections = st.active_connections.saturating_sub(1);
                    trace.left_open = true;
                    (refused, kind, cooldown, served, granted)
                }
                None => (!overload, RefusalKind::None, false, 0, 0),
            };
            // Settled before the links are let go, for the same reason: no
            // longer awaiting its head, and not yet out of the count, it was
            // neither (81).
            if refused {
                if let Some(t) = ticket.take() {
                    match kind {
                        // The origin counts connections, not requests: the
                        // controller answers that; a pace would only hold
                        // back the connections it does serve.
                        RefusalKind::Connections => t.connection_limited(),
                        // The origin named a wait for a burst while serving:
                        // the gate waits it out and opens the origin again.
                        RefusalKind::Cooldown if cooldown => t.cooled_down(Instant::now(), wait),
                        _ => t.refused(Instant::now(), asked_for),
                    }
                }
            }
            drop(links);
            if refused {
                // At info (77), with what the link was serving: the GUI log
                // shows whether a sitting's cooldowns came while the origin
                // served, which is what tells a step's answer from an outage.
                tracing::info!(
                    adapter = %client.interface().name,
                    status = status.as_u16(),
                    ?kind,
                    burst,
                    served,
                    granted,
                    retry_after_s = asked_for.map(|d| d.as_secs()),
                    "refusal classified"
                );
            }
            // Kept past this session: a resumed or later one does not ask
            // before it either (`net::deadlines`).
            crate::net::deadlines::note(client.interface().id, &uri, until);
            return Err(Error::Status {
                status: status.as_u16(),
                context: if refused {
                    format!("origin asked us to back off for {}s", told.as_secs())
                } else {
                    format!("origin overloaded; backing off for {}s", wait.as_secs())
                },
            });
        }
        s => {
            // Address spreading (77, `net::steer`): any other answer from an
            // address other than the probe's (a machine without the file, one
            // that redirects or refuses ranges, one failing) is not taken as
            // the download's: the range is asked for again and the host pinned
            // to the probe's address, which alone can fail the download. 429
            // and 503 above hold the whole host, whatever address answered.
            // (78: narrowed to "not the file here" answers, a refusing address
            // was asked again and again on its own connection, and a 400 there
            // failed the download; reverted.)
            if own_origin && client.spread_withdrawn(&uri, dest) {
                return Ok(());
            }
            return Err(Error::Status {
                status: s.as_u16(),
                context: format!("range request {asked}"),
            });
        }
    }

    // A compressed slice at the file's offsets would corrupt it silently: the
    // probe saw the plain bytes, and this range did not (ENG-036).
    if let Some(coding) = encoded_body(resp.headers(), &uri) {
        if own_origin && client.spread_withdrawn(&uri, dest) {
            return Ok(());
        }
        return Err(Error::EncodedBody(coding));
    }

    // Does this response still describe the resource we started downloading?
    //
    // `If-Range` covers the strong-validator case by making the origin itself
    // refuse a stale range, but RFC 9110 forbids using a weak ETag there, and
    // plenty of origins send only `Last-Modified` or a weak tag. For those, an
    // origin that republished the file mid-download answers our old offsets
    // with the *new* version's bytes, as a perfectly well-formed 206. Nothing
    // else catches it: the size check passes whenever the new version is the
    // same length, and the ranges line up by construction. The result is one
    // file containing parts of two versions and a hash of something that never
    // existed.
    //
    // Absent evidence is not evidence of change: an origin that sent an ETag
    // for the probe and omits it on a 206 is common and legitimate, so only a
    // validator that is *present and different* fails the download.
    {
        let observed = Validator::from_headers(
            resp.headers()
                .get(http::header::ETAG)
                .and_then(|v| v.to_str().ok()),
            resp.headers()
                .get(http::header::LAST_MODIFIED)
                .and_then(|v| v.to_str().ok()),
        );
        // Address spreading (77, `net::steer`): from an address other than
        // the probe's, any part that does not carry the probe's validator is
        // not taken but asked for again, the host pinned to the probe's
        // address (here and below).
        if let Some(why) = validator.contradicted_by(&observed) {
            if own_origin && client.spread_withdrawn(&uri, dest) {
                return Ok(());
            }
            return Err(Error::ResourceChanged(why));
        }
        // A response from the download's own origin that no longer carries
        // an ETag is held to the Last-Modified the probe saw beside it: an
        // origin that republished the file, dropped the tag and ignores
        // `If-Range` would otherwise join the new version's ranges to the
        // old one's (N-NET-07). A response that still has an ETag is judged
        // on it alone: edge nodes can disagree on Last-Modified for one tag.
        // A mirror is held to its own validator only.
        if !client.interface().id.is_mirror() && resp.headers().get(http::header::ETAG).is_none() {
            let now = resp.headers().get(http::header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(str::trim);
            if let (Some(then), Some(now)) = (shared.last_modified.as_deref(), now) {
                if then != now {
                    if client.spread_withdrawn(&uri, dest) {
                        return Ok(());
                    }
                    return Err(Error::ResourceChanged(format!(
                        "the resource's ETag went away and its Last-Modified changed from {then} to {now} while downloading"
                    )));
                }
            }
        }
        // A part of the file from the download's own address that nothing held
        // to the probe's validator: no If-Range sent (a Last-Modified, or an
        // origin that ignores it), and the response carries neither the
        // probe's strong ETag nor its Last-Modified. Then the download is not
        // validator-held after all (design §3, "every response carried it"):
        // from here on it is treated as unprotected — boundary witnesses on,
        // the end check at publish, never reported `ValidatorHeld` (review of
        // the Hybrid). A digest still protects the whole file on its own.
        if status == StatusCode::PARTIAL_CONTENT && own_origin {
            let lm = resp.headers().get(http::header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(str::trim);
            // Only what the response itself carries holds it: an `If-Range`
            // sent proves nothing from an origin that ignores it (O5 side
            // finding, S3 2026-10-21: a part with no validator from such an
            // origin was counted held, so a republish could be published as
            // `ValidatorHeld`).
            let held = match &validator {
                Validator::Strong(tag) => {
                    matches!(&observed, Validator::Strong(t) if t == tag) || shared.last_modified.as_deref().is_some_and(|then| lm == Some(then.trim()))
                }
                Validator::LastModified(then) => lm == Some(then.trim()),
                // Weak or none: unprotected from the start, witnessed already.
                _ => true,
            };
            if !held && client.spread_withdrawn(&uri, dest) {
                return Ok(());
            }
            // The first part that carries a strong ETag or the Last-Modified
            // anchors the spreading where no held probe did
            // (`spread_from_probe`): a download prepared from the Add
            // dialog's probe.
            if held && matches!(&validator, Validator::Strong(_) | Validator::LastModified(_)) {
                client.spread_from(&uri, dest);
            }
            if !held && !shared.unheld.swap(true, Ordering::Relaxed) {
                if !shared.digest_checked {
                    shared.witnesses_on.store(true, Ordering::Relaxed);
                }
                tracing::info!(adapter = %client.interface().name, "a response from the origin carried none of the probe's validators; the download is sampled as unprotected from here on");
            }
        }
    }

    let content_range = resp
        .headers()
        .get(http::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_length = resp
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    // Refuse anything that does not describe exactly the slice we asked for.
    let served = match validate_partial_response(requested, shared.identity.size, content_range.as_deref(), content_length) {
        Ok(served) => served,
        // A witnessed request answered with another slice (an origin that
        // aligns the start it serves): not this link's failure, the witness's.
        // Witnesses are off for this download, as below, and the range goes
        // back to the pool for a request without one (review of the Hybrid:
        // each witnessed request failed, up to the budget, benching a lone link).
        Err(Error::ContentRangeMismatch { .. }) if witness.is_some() => {
            if witness.as_ref().is_some_and(|w| w.seam.is_some() || w.opening) && !shared.seam_witnesses_refused.swap(true, Ordering::Relaxed) {
                tracing::info!(adapter = %client.interface().name, "the origin answers a witnessed range with another slice; seams are compared before publishing instead");
            }
            if shared.witnesses_on.swap(false, Ordering::Relaxed) {
                tracing::info!(adapter = %client.interface().name, "the origin answers a witnessed range with another slice; boundary witnesses are off for this download");
            }
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    // An origin that serves less of a range than a witness: witnesses are off
    // for this download, and this range goes back to the pool for a request
    // without one.
    if witness.is_some() && served.end <= asked.start {
        if witness.as_ref().is_some_and(|w| w.seam.is_some() || w.opening) && !shared.seam_witnesses_refused.swap(true, Ordering::Relaxed) {
            tracing::info!(adapter = %client.interface().name, "the origin serves too little of a witnessed range; seams are compared before publishing instead");
        }
        if shared.witnesses_on.swap(false, Ordering::Relaxed) {
            tracing::info!(adapter = %client.interface().name, "the origin serves too little of a range for boundary witnesses; they are off for this download");
        }
        return Ok(());
    }

    if let Some(w) = witness.as_mut() {
        let tag = resp.headers().get(http::header::ETAG).and_then(|v| v.to_str().ok()).map(str::trim);
        w.strong_held = matches!(&validator, Validator::Strong(v) if tag == Some(v.as_str()));
    }
    // A witness that compared all its bytes and matched: verification made,
    // not a failed request, even when the response ended with it.
    let mut witnessed = false;
    let mut body = resp.into_body();
    let mut offset = asked.start;
    let mut moved = 0u64;
    // Set when this worker stopped because the work stopped being its own,
    // which is not a failure of the response.
    let mut superseded = false;
    // Whether the origin ended the body, rather than this worker walking away.
    let mut ended = false;
    let idle_limit = shared.cfg.body_idle_timeout;
    // How the response was left, when not read to its end, for the debug log.
    let mut left = "";
    let mut last_data = tokio::time::Instant::now();

    loop {
        let next = guarded_wait(
            shared,
            Some((lease, offset)),
            body.frame(),
            Some(last_data + idle_limit),
            None,
        )
        .await;
        let frame = match next {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                ended = true;
                break;
            }
            Err(Interrupted::Stopping) => {
                left = "stopping";
                superseded = true;
                break;
            }
            Err(Interrupted::LeaseLost) => {
                left = "lease lost";
                superseded = true;
                break;
            }
            // Committed bytes stay committed; the worker's error path releases
            // the rest of the lease so any link can pick it up.
            Err(Interrupted::Idle) => {
                note_cut(shared, client, asked.start, offset);
                return Err(Error::Stalled(idle_limit));
            }
        };
        if shared.is_stopping() {
            left = "stopping";
            superseded = true;
            break;
        }
        let frame = match frame {
            Ok(f) => f,
            Err(e) => {
                note_cut(shared, client, asked.start, offset);
                return Err(Error::Http(e.to_string()));
            }
        };
        let Ok(data) = frame.into_data() else { continue };
        if data.is_empty() {
            continue;
        }
        last_data = tokio::time::Instant::now();
        if trace.first_byte_at.is_none() {
            trace.first_byte_at = Some(Instant::now());
        }
        // Whether Volt Boost has since lowered this link below this worker's
        // slot. Checked on every frame, because finishing the lease first is
        // what used to keep a lowered level running at its old width for
        // seconds — long enough for the controller to measure the old level
        // under the new one's name. The worker writes what it has and gives
        // the unstarted rest of its range back to the pool.
        let over_target = {
            let mut links = shared.links.lock().unwrap();
            match links.get_mut(&client.interface().id) {
                Some(st) => {
                    st.on_receive(data.len() as u64);
                    // An excluded or replaced link stops now: an adapter the
                    // user took away carries nothing more, whatever it was in
                    // the middle of. Otherwise only the Volt Boost level;
                    // Retry-After and a link going offline have their own,
                    // deliberate handling, and a response already in flight
                    // under them is left to finish.
                    // Above the level, a worker leaves mid-response only
                    // when the change asked for that (pressure, or a lower
                    // level about to be measured); otherwise it finishes this
                    // response, so its connection returns to the pool warm,
                    // and parks before taking another.
                    st.epoch != epoch
                        || (shared.cfg.boost == BoostMode::Auto
                            && st.health.accepts_work()
                            && lease.worker.0 as usize >= st.controller.target().max(1)
                            && st.controller.stand_down() == StandDown::Immediate)
                }
                None => true,
            }
        };

        // A witness's bytes come first: compared with what is on disk there,
        // charged to the speed limit like any byte, and dropped — never
        // written, never committed.
        let data = if let Some(w) = witness.as_mut() {
            let k = (w.len - w.seen).min(data.len());
            if w.seam.is_some() || w.opening {
                // A seam's witness is judged on all its bytes (B-28): a shift
                // needs the bytes after the first difference.
                w.got.extend_from_slice(&data[..k]);
            } else if let Some(i) = data[..k].iter().zip(&w.expected[w.seen..w.seen + k]).position(|(a, b)| a != b) {
                let at = w.from + (w.seen + i) as u64;
                tracing::warn!(offset = at, adapter = %client.interface().name, "two requests received different bytes for the same offsets");
                return Err(Error::InconsistentSource(format!("two requests received different bytes at offset {at}")));
            }
            w.seen += k;
            if k > 0 {
                shared.ledger.lock().unwrap().note_progress(lease.id);
            }
            if w.seen == w.len && w.opening {
                // A range's own start (B-42): compared with the bytes before
                // it now, or once they are written.
                let boundary = w.from + w.len as u64;
                shared.witness_bytes.fetch_add(w.len as u64, Ordering::Relaxed);
                let opening = Opening { bytes: std::mem::take(&mut w.got), strong_held: w.strong_held };
                shared.openings.lock().unwrap().insert(boundary, opening);
                witness = None;
                // Never asked again from here (`witness_for`): progress, as a
                // compared witness is.
                witnessed = true;
                trace.witnessed = true;
                settle_opening(shared, boundary, false).await?;
            } else if w.seen == w.len {
                let n = w.len as u64;
                let boundary = w.from + n;
                shared.witness_bytes.fetch_add(n, Ordering::Relaxed);
                if let Some(began) = w.seam {
                    shared.seam_witnesses.fetch_add(1, Ordering::Relaxed);
                    shared.seam_witness_bytes.fetch_add(n, Ordering::Relaxed);
                    shared.cut_seams.lock().unwrap().remove(&boundary);
                    match seam_diff(&w.expected, &w.got, w.strong_held) {
                        SeamDiff::Same => {}
                        // Bytes before a cut damaged on the way (B-28): what
                        // the cut response wrote is fetched again before
                        // publishing; this response's own bytes go on.
                        SeamDiff::Shifted { at } => {
                            let at = w.from + at as u64;
                            let span = ByteRange::new(began.min(at), boundary);
                            tracing::warn!(offset = at, seam = boundary, from = span.start, adapter = %client.interface().name, "the bytes before a broken response's end are the origin's shifted by one place; they are fetched again before publishing");
                            shared.seam_damage.lock().unwrap().push(span);
                        }
                        // Not a clean shift under the same strong validator:
                        // never patched, the two-versions path.
                        SeamDiff::Other { at } => {
                            let at = w.from + at as u64;
                            tracing::warn!(offset = at, seam = boundary, adapter = %client.interface().name, "the bytes before a seam are not the origin's and not a one-byte shift of them: taken for another version");
                            return Err(Error::InconsistentSource(format!("the bytes before offset {boundary} differ from the origin's at offset {at}")));
                        }
                    }
                }
                shared.verified.lock().unwrap().insert(boundary);
                witness = None;
                witnessed = true;
                trace.witnessed = true;
            }
            // Charged a slice at a time, as the bytes written below are, and
            // the idle clock kept with each grant: a witness paced by a tight
            // limit is not taken for a stalled response.
            if shared.cfg.rate.is_limited() {
                let step = shared.cfg.rate.slice().max(1);
                let mut charged = 0u64;
                let mut lost = false;
                while charged < k as u64 {
                    let n = (k as u64 - charged).min(step);
                    if guarded_wait(shared, Some((lease, offset)), shared.cfg.rate.acquire(n), None, None).await.is_err() {
                        lost = true;
                        break;
                    }
                    last_data = tokio::time::Instant::now();
                    shared.ledger.lock().unwrap().note_progress(lease.id);
                    charged += n;
                }
                if lost {
                    left = "lease lost under the speed limit";
                    superseded = true;
                    break;
                }
            }
            if k == data.len() {
                continue;
            }
            data.slice(k..)
        } else {
            data
        };

        // Ask before writing: the lease may have been shortened by a steal.
        // What is granted is recorded as cleared until committed.
        let want = {
            let mut l = shared.ledger.lock().unwrap();
            l.claim(
                lease.id,
                lease.generation,
                lease.worker,
                offset,
                data.len() as u64,
            )
        };
        if want == 0 {
            // Our tail was taken, or the lease is gone. Stop and drop the rest
            // of the response rather than writing bytes we no longer own.
            // Another request fetches these offsets again: kept to compare.
            if !client.interface().id.is_mirror() {
                shared.seam.lock().unwrap().note(offset, &data);
            }
            left = "tail taken";
            superseded = true;
            break;
        }
        // Under a speed limit the bytes are charged, written and committed a
        // slice at a time, so a paced worker keeps committing and is never
        // taken for a stalled one. Unlimited, the slice is the whole read.
        let step = shared.cfg.rate.slice().max(1);
        let mut pos = 0u64;
        let mut stand_down = false;
        while pos < want {
            let n = (want - pos).min(step);
            if shared.cfg.rate.is_limited() {
                if guarded_wait(shared, Some((lease, offset)), shared.cfg.rate.acquire(n), None, None)
                    .await
                    .is_err()
                {
                    left = "lease lost under the speed limit";
                    superseded = true;
                    stand_down = true;
                    break;
                }
                last_data = tokio::time::Instant::now();
            }
            let slice: Bytes = data.slice(pos as usize..(pos + n) as usize);
            // What these bytes are, from the buffer itself (ENG-062).
            let claims = crate::integrity::claims_of(shared.block, offset, &slice);

            // Await the write. Committing before this would let progress run
            // ahead of the disk, which is how a failed write becomes a "done"
            // file.
            shared.writer.write_at(offset, slice.clone()).await?;
            // Claimed before it is committed: every committed byte has a
            // claim in the next checkpoint.
            shared.book.lock().unwrap().record(claims);
            if client.interface().id.is_mirror() {
                shared.mirror_written.lock().unwrap().insert(ByteRange::new(offset, offset + n));
            } else if let Some(writers) = &shared.window_writers {
                let written = ByteRange::new(offset, offset + n);
                for (window, by) in writers.lock().unwrap().iter_mut() {
                    if window.intersects(&written) {
                        by.insert(client.interface().id.if_index);
                    }
                }
            }

            let accepted = {
                let mut l = shared.ledger.lock().unwrap();
                let outcome = l.commit(lease.id, lease.generation, lease.worker, n);
                if outcome.newly_written() > 0 && l.is_complete() {
                    shared.wake.notify_one();
                }
                // The start a preview waits for is written: the run hears
                // at once, and placement goes on as before.
                if outcome.newly_written() > 0 && shared.prefix.active().is_some_and(|(end, _)| l.written_prefix() >= end) {
                    shared.wake.notify_one();
                }
                if outcome.is_rejected() {
                    // Ownership moved on while this write was in flight. The
                    // bytes on disk are still correct, but they are no longer
                    // ours to claim, so stop rather than keep fetching a range
                    // we do not own.
                    tracing::debug!(?outcome, lease = %lease.id, "commit refused; standing down");
                    // Their new owner writes these offsets again.
                    if !client.interface().id.is_mirror() {
                        shared.seam.lock().unwrap().note(offset, &slice);
                    }
                    left = "commit refused";
                    stand_down = true;
                    break;
                }
                outcome.newly_written()
            };

            // Credit what the ledger accepted, not what we wrote. A steal can
            // shorten this lease between `clamp` and `commit`; the ledger then
            // records only up to the new end, and the rest belongs to the
            // thief, who commits it too. Crediting the written length counted
            // those bytes on both links, so per-adapter totals could exceed the
            // file — a 4 MiB download reported 4.125 MiB of adapter credit.
            if accepted > 0 {
                let mut links = shared.links.lock().unwrap();
                if let Some(st) = links.get_mut(&client.interface().id) {
                    if st.on_commit(accepted) {
                        tracing::info!(
                            iface = %client.interface().id,
                            adapter = %client.interface().name,
                            "a link on probation delivered and rejoined the download"
                        );
                    }
                }
            }
            if accepted > 0 && trace.first_commit_at.is_none() {
                trace.first_commit_at = Some(Instant::now());
            }
            offset += accepted;
            moved += accepted;
            *delivered = moved;
            pos += n;
            if accepted < n {
                // Our tail was taken mid-write: nothing further in this
                // response is ours. The thief writes the rest of this slice
                // again (`offset` is already where it begins).
                if !client.interface().id.is_mirror() {
                    shared.seam.lock().unwrap().note(offset, &slice[accepted as usize..]);
                }
                left = "tail taken mid-write";
                stand_down = true;
                break;
            }
        }
        if stand_down {
            break;
        }
        // Granted less than was read: the lease now ends inside this read,
        // and the rest is a thief's to fetch again. The worker stops here:
        // `offset` is the lease's end, no longer where the response is, so a
        // later frame noted (or claimed) at it would be put a dropped tail too
        // early — a seam sample at the wrong offset, read at publish as "two
        // versions" from an origin that serves one (verification sprint).
        if (want as usize) < data.len() {
            if !client.interface().id.is_mirror() {
                shared.seam.lock().unwrap().note(offset, &data[want as usize..]);
            }
            left = "tail taken";
            superseded = true;
            break;
        }
        if over_target {
            left = "above the level";
            superseded = true;
            break;
        }
    }

    trace.ended_exact = ended && offset == asked.end;
    // A seam is a body that stopped before its own end. One that delivered
    // all of the slice the origin chose to serve (an origin that caps the
    // length of a range) is complete: the rest is asked for as any range is.
    if ended && offset < served.end {
        note_cut(shared, client, asked.start, offset);
    }
    note_wrote(shared, client, asked.start, offset);
    settle_opening(shared, offset, false).await?;
    if !trace.ended_exact {
        // Counts only: the lease, how it was left and what it carried.
        tracing::debug!(lease = %lease.id, moved, ended, left = if ended { "ended short" } else { left }, "range response left before its end");
        shared.transfer.left(ended, left);
    }
    // A response that carried only its witness (cut right after it) verified
    // its boundary, which is never asked again in this run: the next request
    // from here carries none, so this cannot repeat.
    if moved == 0 && !superseded && !witnessed {
        return Err(Error::Http("range response delivered no bytes".into()));
    }
    // Cut short: whatever the origin had already sent past here is dropped
    // with the response. What that comes to is counted where the connection
    // closes (`net::traffic`), and on HTTP/2, whose connection goes on, as it
    // arrives.
    if !ended && offset < asked.end {
        shared.cuts.fetch_add(1, Ordering::Relaxed);
        // On HTTP/2, measured apart: what the connection receives from here
        // to its next response's head (`InterfaceClient::cut_overshoot`).
        bound.busy.note_cut();
    }
    Ok(())
}

// ── Stall and inactivity policy ────────────────────────────────────────────
//
// Found by the real two-link validation: a connection that stops delivering
// without closing produces no error, no EOF and no timeout, so nothing noticed
// it. Three mechanisms cover it. Each measures *inactivity*, never total
// duration, so a slow body that keeps moving is never cut off.
//
// 1. Lease takeover: `lease_idle_timeout`, default 6 s. A lease that has
//    committed nothing for that long may be taken over by a worker with no
//    other work. Safe (generations refuse the old owner's commits; written
//    bytes are never reclaimed), so it is the fast path: when another healthy
//    worker can finish the range, it starts within 6 s. Sooner for a lease
//    that has received nothing on a link with no measured rate: a link that
//    is delivering takes it whole after `SILENT_LEASE_GRACE` (1 s), however
//    small it is (a link that cannot reach the origin at all, found by the
//    A13 black-box run).
// 2. Body inactivity: `body_idle_timeout`, default 20 s. No body bytes for
//    that long abandons the response with `Error::Stalled` and returns its
//    unwritten range to the pool. Covers the case with nobody to take over (a
//    single link, Volt Boost off) and frees the connection. 20 s outlasts a
//    Wi-Fi roam or mobile handover and TCP retransmission back-off
//    (1 + 2 + 4 + 8 s); high latency adds only an RTT to it.
// 3. Supersession: every blocked wait checks, every 200 ms, whether the
//    session is stopping and whether the lease is still this worker's. A
//    worker whose work was taken over, finished elsewhere or cancelled leaves
//    at once and drops its connection instead of waiting on its own socket.
//
// Shutdown waits a short grace for workers to leave, then aborts any that have
// not (one blocked on a full disk queue, say). Abort only drops futures:
// completion is still decided by the ledger, and the final sync still runs
// after it, ordered behind every write already queued.

/// A response cut short after at least this much is followed at once by the
/// next request, without the error backoff.
const PRODUCTIVE_CUT: u64 = 64 * 1024;

/// How often a blocked wait checks whether it should still be waiting.
const WAIT_TICK: Duration = Duration::from_millis(200);

/// How long shutdown waits for workers before aborting them.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Why a guarded wait ended without its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interrupted {
    /// The session is stopping: completion, cancellation or a fatal error.
    Stopping,
    /// The lease was taken over or finished by someone else.
    LeaseLost,
    /// The inactivity deadline passed.
    Idle,
}

/// Await `fut`, giving up if the session stops, the lease stops being ours,
/// or `deadline` passes.
///
/// `lease` pairs the lease with the offset its next byte would be written at.
/// Ownership is checked with the same `clamp` a write uses, so "lost" means
/// exactly "a write here would be refused". Dropping `fut` on the way out is
/// what closes an obsolete connection.
async fn guarded_wait<F: std::future::Future>(
    shared: &Shared,
    lease: Option<(&crate::scheduler::Lease, u64)>,
    fut: F,
    deadline: Option<tokio::time::Instant>,
    head_grace: Option<Duration>,
) -> std::result::Result<F::Output, Interrupted> {
    tokio::pin!(fut);
    // Taken before the flag is read: a user's cancel ends the wait at once,
    // not at the next tick (77).
    let cancelled = shared.cancel_wake.workers.notified();
    tokio::pin!(cancelled);
    // A response head already asked for is still read for `head_grace` after
    // a user's cancel, as the 200 ms tick read it on c18: a 429 or 503 on the
    // wire is classified and its `Retry-After` kept (`net::deadlines`), so
    // the resumed download does not ask inside the origin's wait (77
    // review). A request not yet sent is still not sent (`send_unless`).
    let mut grace_until: Option<tokio::time::Instant> = None;
    loop {
        let now = tokio::time::Instant::now();
        let tick = now + WAIT_TICK;
        let until = match deadline {
            Some(d) if d <= now => return Err(Interrupted::Idle),
            Some(d) => d.min(tick),
            None => tick,
        };
        // Already cancelled: `fut` is looked at once, not waited for (a
        // head, for its grace).
        let user_cancel = shared.user_cancel.load(Ordering::Relaxed);
        let until = match (user_cancel, head_grace) {
            (false, _) => until,
            (true, None) => now,
            (true, Some(g)) => *grace_until.get_or_insert(now + g),
        };
        let out = tokio::select! {
            biased;
            out = tokio::time::timeout_at(until, fut.as_mut()) => out.ok(),
            () = cancelled.as_mut(), if !user_cancel => None,
        };
        // Woken by the cancel during a head's wait: its grace starts now.
        if out.is_none() && head_grace.is_some() && shared.user_cancel.load(Ordering::Relaxed) && grace_until.is_none_or(|g| tokio::time::Instant::now() < g) {
            continue;
        }
        if let Some(out) = out {
            return Ok(out);
        }
        if shared.is_stopping() {
            return Err(Interrupted::Stopping);
        }
        if let Some((lease, offset)) = lease {
            let owned = shared
                .ledger
                .lock()
                .unwrap()
                .clamp(lease.id, lease.generation, lease.worker, offset, 1);
            if owned == 0 {
                return Err(Interrupted::LeaseLost);
            }
        }
    }
}

/// Sleep, waking early if the session starts stopping (at once for a
/// user's cancel, 77).
async fn sleep_unless_stopping(shared: &Shared, total: Duration) {
    let end = tokio::time::Instant::now() + total;
    let cancelled = shared.cancel_wake.workers.notified();
    tokio::pin!(cancelled);
    while !shared.is_stopping() {
        let now = tokio::time::Instant::now();
        if now >= end {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(end.min(now + WAIT_TICK)) => {}
            () = cancelled.as_mut() => {}
        }
    }
}

/// Wait for workers to leave, aborting any still running after the grace.
///
/// Workers notice the stop signal within one `WAIT_TICK`, so the grace is
/// normally unused. It bounds the one wait that is not guarded, a disk write
/// blocked on a full queue, so no task can hold a download open forever.
async fn shut_down_workers(tasks: Vec<tokio::task::JoinHandle<()>>) {
    let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
    let mut aborted = 0usize;
    for mut task in tasks {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
            aborted += 1;
        }
    }
    if aborted > 0 {
        tracing::warn!(aborted, "workers did not stop within the grace period and were aborted");
    }
}

/// A segmented download's worker tasks, stopped with the future that runs
/// them.
///
/// A spawned task outlives the future that spawned it. Before this guard, a
/// session whose `run` was dropped (the Core aborting a download that did
/// not stop in time for its removal or for shutdown, or an error returned
/// from the supervisor loop) left every worker running: they kept fetching
/// at full speed and kept the part file open, so a removal could not delete
/// it and a download started again beside them was sent every byte twice.
/// The two-link resume test measured that as 1.75x the missing bytes and
/// took it for the cost of splitting leases.
struct Workers {
    shared: Arc<Shared>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Workers {
    fn new(shared: Arc<Shared>) -> Self {
        Self { shared, tasks: Vec::new() }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.shared.stop_workers();
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Counts a worker task as alive until it is dropped, including by abort.
struct LiveWorker(Arc<AtomicU64>);

impl LiveWorker {
    fn new(counter: Arc<AtomicU64>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for LiveWorker {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Counts one request against its link's active connections while it lives.
struct ActiveConnection<'a> {
    shared: &'a Shared,
    iface: InterfaceId,
    /// Still among the link's open connections: not when its request was
    /// refused, which counted it out then (`FetchTrace::left_open`, 81).
    counted: bool,
}

impl<'a> ActiveConnection<'a> {
    fn new(shared: &'a Shared, iface: InterfaceId) -> Self {
        if let Some(st) = shared.links.lock().unwrap().get_mut(&iface) {
            st.active_connections = st.active_connections.saturating_add(1);
            st.note_connection_opened(Instant::now());
        }
        Self { shared, iface, counted: true }
    }
}

impl Drop for ActiveConnection<'_> {
    fn drop(&mut self) {
        if !self.counted {
            return;
        }
        if let Some(st) = self.shared.links.lock().unwrap().get_mut(&self.iface) {
            st.active_connections = st.active_connections.saturating_sub(1);
        }
    }
}

/// Test-only seams in the session (`test-session-hooks`). Nothing in the
/// product enables the feature.
#[cfg(feature = "test-session-hooks")]
pub mod test_hooks {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static LINGER_AFTER_REFUSAL_MS: AtomicU64 = AtomicU64::new(0);

    /// Hold each refused request's worker this long after its refusal,
    /// before its connection guard is let go: the moment a busy machine
    /// leaves between the two, made long enough to meet (81).
    pub fn set_linger_after_refusal(d: Duration) {
        LINGER_AFTER_REFUSAL_MS.store(d.as_millis() as u64, Ordering::Relaxed);
    }

    pub(super) async fn linger_after_refusal(outcome: &crate::Result<()>) {
        let ms = LINGER_AFTER_REFUSAL_MS.load(Ordering::Relaxed);
        if ms > 0 && matches!(outcome, Err(crate::Error::Status { status: 429 | 503, .. })) {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }

    /// A step of a durable checkpoint, as [`checkpoint_events`] lists them
    /// (RC2 issue 11 F2b).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CheckpointEvent {
        /// A sync of the part file was asked of its disk writer.
        SyncAsked,
        /// That sync returned.
        SyncDone,
        /// A resume manifest was published (renamed into place).
        ManifestSaved,
    }

    static KERNEL_WRITEBACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Leave the start of write-back to the kernel (`disk::start_writeback`
    /// does nothing), for a measurement of what starting it early gains.
    pub fn leave_writeback_to_the_kernel(on: bool) {
        KERNEL_WRITEBACK.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn writeback_is_left_to_the_kernel() -> bool {
        KERNEL_WRITEBACK.load(std::sync::atomic::Ordering::Relaxed)
    }

    type Events = Vec<(String, std::time::Instant, CheckpointEvent)>;
    static SYNC_HOLDS: std::sync::Mutex<Vec<(String, Duration)>> = std::sync::Mutex::new(Vec::new());
    static EVENTS: std::sync::Mutex<Events> = std::sync::Mutex::new(Vec::new());

    fn marked<'a>(path: &std::path::Path, markers: impl Iterator<Item = &'a String>) -> Option<String> {
        let p = path.to_string_lossy();
        markers.into_iter().find(|m| p.contains(m.as_str())).cloned()
    }

    /// Hold every sync of a part file whose path contains `marker` this
    /// long on the disk writer's thread, before it runs: a slow device's
    /// flush, made as long as a test needs. Writes queue behind it as they
    /// do behind a real one. Zero ends the hold. Its checkpoint steps are
    /// recorded from now on ([`checkpoint_events`]). Other downloads
    /// running in the same test binary are not touched.
    pub fn hold_syncs(marker: &str, hold: Duration) {
        let mut holds = SYNC_HOLDS.lock().unwrap();
        holds.retain(|(m, _)| m != marker);
        holds.push((marker.to_string(), hold));
    }

    /// The checkpoint steps recorded for paths containing `marker` since
    /// [`hold_syncs`] named it, in order.
    pub fn checkpoint_events(marker: &str) -> Vec<(std::time::Instant, CheckpointEvent)> {
        EVENTS.lock().unwrap().iter().filter(|(m, _, _)| m == marker).map(|(_, t, e)| (*t, *e)).collect()
    }

    pub(crate) fn note(path: &std::path::Path, event: CheckpointEvent) {
        let holds = SYNC_HOLDS.lock().unwrap();
        if let Some(m) = marked(path, holds.iter().map(|(m, _)| m)) {
            drop(holds);
            EVENTS.lock().unwrap().push((m, std::time::Instant::now(), event));
        }
    }

    /// What a checkpoint step named, in bytes, as [`checkpoint_bytes`]
    /// lists them beside [`checkpoint_events`] (F2b review).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CheckpointBytes {
        /// The written bytes a durable checkpoint's sync covers: the
        /// ledger's, taken just before that sync is asked for
        /// (`sync_durable`).
        Covered(u64),
        /// The written bytes when that sync has returned and the durable
        /// set its manifest will name is built (`sync_durable`): above
        /// `Covered` when writes queued behind the sync were committed
        /// meanwhile, which the manifest must leave out.
        Built(u64),
        /// The committed bytes a published resume manifest names.
        Published(u64),
    }

    type Amounts = Vec<(String, std::time::Instant, CheckpointBytes)>;
    static BYTES: std::sync::Mutex<Amounts> = std::sync::Mutex::new(Vec::new());
    static TWO_VERSIONS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    /// The bytes recorded for paths containing `marker` since
    /// [`hold_syncs`] named it, in order.
    pub fn checkpoint_bytes(marker: &str) -> Vec<(std::time::Instant, CheckpointBytes)> {
        BYTES.lock().unwrap().iter().filter(|(m, _, _)| m == marker).map(|(_, t, b)| (*t, *b)).collect()
    }

    pub(crate) fn note_bytes(path: &std::path::Path, bytes: CheckpointBytes) {
        let holds = SYNC_HOLDS.lock().unwrap();
        if let Some(m) = marked(path, holds.iter().map(|(m, _)| m)) {
            drop(holds);
            BYTES.lock().unwrap().push((m, std::time::Instant::now(), bytes));
        }
    }

    /// The next supervisor tick of the download whose part file's path
    /// contains `marker` finds two versions of the file, as a boundary
    /// witness does (`Error::InconsistentSource`): the download ends and
    /// lets every byte go. Once.
    pub fn witness_two_versions(marker: &str) {
        TWO_VERSIONS.lock().unwrap().push(marker.to_string());
    }

    /// Whether [`witness_two_versions`] named the download writing `path`;
    /// the mark is used up.
    pub(crate) fn two_versions_seen(path: &std::path::Path) -> bool {
        let mut marks = TWO_VERSIONS.lock().unwrap();
        let p = path.to_string_lossy();
        match marks.iter().position(|m| p.contains(m.as_str())) {
            Some(i) => {
                marks.remove(i);
                true
            }
            None => false,
        }
    }

    static SYNC_LINGERS: std::sync::Mutex<Vec<(String, Duration)>> = std::sync::Mutex::new(Vec::new());

    /// After each sync of a part file whose path contains `marker` returns,
    /// the checkpoint waits this long before it reads the ledger to build
    /// its durable set: the workers whose writes were queued behind the
    /// sync are acknowledged and commit theirs first, as they may on a busy
    /// machine (F2b review). Zero ends it.
    pub fn linger_after_syncs(marker: &str, linger: Duration) {
        let mut lingers = SYNC_LINGERS.lock().unwrap();
        lingers.retain(|(m, _)| m != marker);
        lingers.push((marker.to_string(), linger));
    }

    pub(crate) async fn linger_after_sync(path: &std::path::Path) {
        let linger = {
            let lingers = SYNC_LINGERS.lock().unwrap();
            let p = path.to_string_lossy();
            lingers.iter().find(|(m, _)| p.contains(m.as_str())).map(|(_, d)| *d)
        };
        if let Some(d) = linger.filter(|d| !d.is_zero()) {
            tokio::time::sleep(d).await;
        }
    }

    static CLOSES: std::sync::Mutex<Vec<(String, bool)>> = std::sync::Mutex::new(Vec::new());

    /// How the disk writer of each part file whose path contains `marker`
    /// let go of it since [`hold_syncs`] named it, in order: `true` synced
    /// first (`DiskWriter::close`), `false` not (`DiskWriter::release`, a
    /// cancel that discards the file).
    pub fn closes(marker: &str) -> Vec<bool> {
        CLOSES.lock().unwrap().iter().filter(|(m, _)| m == marker).map(|(_, s)| *s).collect()
    }

    pub(crate) fn note_close(path: &std::path::Path, synced: bool) {
        let holds = SYNC_HOLDS.lock().unwrap();
        if let Some(m) = marked(path, holds.iter().map(|(m, _)| m)) {
            drop(holds);
            CLOSES.lock().unwrap().push((m, synced));
        }
    }

    /// On the disk writer's thread, before a sync: blocks it for the hold
    /// its path is under, if any.
    pub(crate) fn hold_sync(path: &std::path::Path) {
        let hold = {
            let holds = SYNC_HOLDS.lock().unwrap();
            let p = path.to_string_lossy();
            holds.iter().find(|(m, _)| p.contains(m.as_str())).map(|(_, d)| *d)
        };
        if let Some(d) = hold.filter(|d| !d.is_zero()) {
            std::thread::sleep(d);
        }
    }
}

/// How long to wait when an origin rate-limits us but says nothing useful.
const DEFAULT_THROTTLE_BACKOFF: Duration = Duration::from_secs(2);

/// The shortest a refusal parks its link, whatever `Retry-After` says. A
/// `Retry-After: 0` parked it until "now", so the answers to the requests
/// already in flight each counted as one more refusal in a row
/// (`LinkState::on_failure_alone` dedupes only while parked) and the link
/// was benched within half a second (W2 F16, `max_concurrent` 1). One
/// refusal is one answer however many requests it answers; asking again a
/// second later is still asking at once, and never earlier than told.
const MIN_REFUSAL_PARK: Duration = Duration::from_secs(1);
/// How long after an honoured cooldown ends a refusal still answers that
/// same wait (D-b): the first requests sent as it ends, answered within a
/// round trip or so.
const COOLDOWN_EDGE: Duration = Duration::from_secs(1);

/// The longest server-requested pause we will sit through automatically.
///
/// This is a bound on *waiting*, not on the deadline itself. A `Retry-After`
/// is an instruction — we may never retry before it expires — so a long one
/// cannot be shortened into an early retry. `Retry-After: 604800` used to be
/// clamped to five minutes and then retried, which is precisely the thing the
/// header forbids. What a bound may legitimately do is refuse to hold a
/// download open for a week: past this threshold the attempt stops with
/// `ThrottledTooLong`, carrying the real deadline, and the user decides.
const MAX_AUTO_THROTTLE_WAIT: Duration = Duration::from_secs(300);

/// Parse RFC 9110 `Retry-After`, which comes in two forms.
///
/// `delay-seconds` is the common one; `HTTP-date` is legal and some CDNs do
/// send it. A date already in the past means "now", not an error. Anything
/// unparseable returns `None` so the caller can apply its own default rather
/// than treat a malformed header as zero delay and hammer the origin.
/// A 429 or 503 that says when to ask again, as the error that carries the
/// wait. `None` for anything else, including a throttle with no usable
/// header (the caller's own backoff applies then).
pub(crate) fn throttled(status: StatusCode, headers: &http::HeaderMap) -> Option<Error> {
    if !matches!(status, StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE) {
        return None;
    }
    let wait = parse_retry_after(headers.get(http::header::RETRY_AFTER), SystemTime::now())?;
    Some(Error::ThrottledTooLong { status: status.as_u16(), retry_after: wait })
}

/// The longest wait a `Retry-After` is read as. Far past every limit that
/// decides anything (a session sits out 300 s, the app retry 24 h), and small
/// enough to add to any `Instant`: an origin's `Retry-After:
/// 18446744073709551615` made `Instant::now() + wait` panic.
const MAX_READ_RETRY_AFTER: Duration = Duration::from_secs(366 * 24 * 60 * 60);

pub(crate) fn parse_retry_after(value: Option<&http::HeaderValue>, now: SystemTime) -> Option<Duration> {
    let raw = value?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }

    let wait = if let Ok(secs) = raw.parse::<u64>() {
        Duration::from_secs(secs)
    } else {
        let when = httpdate::parse_http_date(raw).ok()?;
        // Saturating: a date in the past is a request to retry immediately.
        when.duration_since(now).unwrap_or(Duration::ZERO)
    };

    Some(wait.min(MAX_READ_RETRY_AFTER))
}

/// A checksum to verify, in an algorithm other than SHA-256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedDigest {
    pub algorithm: DigestAlgorithm,
    /// Hex, any case.
    pub hex: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestAlgorithm {
    Sha256,
    Sha512,
    /// Only for old checksum lists: it catches accidents, not tampering.
    Md5,
}

impl DigestAlgorithm {
    pub fn name(self) -> &'static str {
        match self {
            DigestAlgorithm::Sha256 => "SHA-256",
            DigestAlgorithm::Sha512 => "SHA-512",
            DigestAlgorithm::Md5 => "MD5",
        }
    }
}

/// What [`verify_part`] proved about a finished file.
struct Verified {
    /// The file's SHA-256, when one was checked (the user's, or the
    /// server's).
    sha256: Option<String>,
    /// The server's digest the file matched ([`DownloadSummary::verified_by`]).
    by: Option<String>,
    report: VerifyReport,
}

/// The algorithms [`verify_part`] will need for `req` and the server's
/// digest: what a [`PrefixHasher`] hashes while the file downloads.
fn checked_algorithms(req: &DownloadRequest, server: Option<&crate::probe::ServerDigest>) -> Vec<DigestAlgorithm> {
    let mut out = Vec::new();
    let wanted = [
        req.expected_sha256.as_ref().map(|_| DigestAlgorithm::Sha256),
        req.expected_digest.as_ref().map(|d| d.algorithm),
        server.map(|s| s.algorithm),
    ];
    for a in wanted.into_iter().flatten() {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

/// `part`'s digest in `algorithm`: the one hashed while it downloaded, when
/// there is one, or the whole file read now (counted in `report`).
async fn digest_of(part: &std::path::Path, algorithm: DigestAlgorithm, pre: Option<&PrefixDigests>, report: &mut VerifyReport, bound: Bound) -> Result<String> {
    if let Some(hex) = pre.and_then(|p| p.get(algorithm)) {
        return Ok(hex.to_string());
    }
    let got = digest_file_bound(part, algorithm, bound).await?;
    report.read_at_completion += tokio::fs::metadata(part).await.map_or(0, |m| m.len());
    Ok(got)
}

/// Check a finished part file against the request's checksums, and then
/// against the digest the server stated for it (ENG-035), before it takes
/// its name. A file that fails either stays a part file. `pre`: the digests
/// hashed while it downloaded ([`PrefixHasher`]), used in place of reading
/// it again. `bound`: the file this run wrote ([`bind_part`]); what is read
/// for a digest is read from that file or not at all (F15).
async fn verify_part(part: &std::path::Path, req: &DownloadRequest, server: Option<&crate::probe::ServerDigest>, pre: Option<&PrefixDigests>, bound: Bound) -> Result<Verified> {
    let began = Instant::now();
    let mut report = VerifyReport {
        hashed_during_transfer: pre.map_or(0, |p| p.during_transfer),
        read_at_completion: pre.map_or(0, |p| p.at_completion),
        fallback: None,
        completion: Duration::ZERO,
    };
    let mut sha256 = match &req.expected_sha256 {
        Some(expected) => {
            let got = digest_of(part, DigestAlgorithm::Sha256, pre, &mut report, bound).await?;
            if !got.eq_ignore_ascii_case(expected) {
                return Err(Error::Integrity(format!("SHA-256 mismatch: expected {expected}, got {got}")));
            }
            Some(got)
        }
        None => None,
    };
    if let Some(d) = &req.expected_digest {
        let got = digest_of(part, d.algorithm, pre, &mut report, bound).await?;
        if !got.eq_ignore_ascii_case(&d.hex) {
            return Err(Error::Integrity(format!("{} mismatch: expected {}, got {got}", d.algorithm.name(), d.hex)));
        }
    }
    let Some(stated) = server else {
        if req.expected_sha256.is_some() || req.expected_digest.is_some() {
            report.completion = began.elapsed();
        }
        return Ok(Verified { sha256, by: None, report });
    };
    let got = match (&sha256, stated.algorithm) {
        (Some(known), DigestAlgorithm::Sha256) => known.clone(),
        _ => digest_of(part, stated.algorithm, pre, &mut report, bound).await?,
    };
    if !got.eq_ignore_ascii_case(&stated.hex) {
        return Err(Error::Integrity(format!(
            "the file does not match the {} the server stated: expected {}, got {got}",
            stated.describe(),
            stated.hex
        )));
    }
    tracing::info!(digest = %stated.describe(), "the finished file matches the digest its server stated");
    if stated.algorithm == DigestAlgorithm::Sha256 {
        sha256 = Some(got);
    }
    report.completion = began.elapsed();
    Ok(Verified { sha256, by: Some(stated.describe()), report })
}

/// A file's digest in `algorithm`, hex, off the async threads.
pub async fn digest_file(path: &std::path::Path, algorithm: DigestAlgorithm) -> Result<String> {
    digest_file_bound(path, algorithm, None).await
}

/// Open a part file to read it for a check, and fail unless it is `bound`
/// (F15): the file that is checked is the file that is published.
fn open_bound(path: &std::path::Path, bound: Bound) -> Result<std::fs::File> {
    let f = std::fs::File::open(path).map_err(crate::error::storage(0))?;
    crate::partial::opened_is(&f, bound.as_ref()).map_err(|e| storage_or_replaced(path, "while it was checked", e))?;
    Ok(f)
}

/// [`digest_file`] of the file `bound` names only ([`open_bound`]).
async fn digest_file_bound(path: &std::path::Path, algorithm: DigestAlgorithm, bound: Bound) -> Result<String> {
    if algorithm == DigestAlgorithm::Sha256 {
        return sha256_file(path, bound).await;
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut f = open_bound(&path, bound)?;
        let mut buf = vec![0u8; 1024 * 1024];
        let mut read = |update: &mut dyn FnMut(&[u8])| -> std::io::Result<()> {
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                update(&buf[..n]);
            }
        };
        Ok(match algorithm {
            DigestAlgorithm::Sha512 => {
                use sha2::{Digest, Sha512};
                let mut h = Sha512::new();
                read(&mut |b| h.update(b)).map_err(crate::error::storage(0))?;
                hex::encode(h.finalize())
            }
            DigestAlgorithm::Md5 => {
                use md5::{Digest, Md5};
                let mut h = Md5::new();
                read(&mut |b| h.update(b)).map_err(crate::error::storage(0))?;
                hex::encode(h.finalize())
            }
            DigestAlgorithm::Sha256 => unreachable!("handled above"),
        })
    })
    .await
    .map_err(|e| Error::Other(format!("hash task panicked: {e}")))?
}

async fn sha256_file(path: &std::path::Path, bound: Bound) -> Result<String> {
    use sha2::{Digest, Sha256};
    // Owned: the blocking task outlives this call's borrow.
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut f = open_bound(&path, bound)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(crate::error::storage(0))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(|e| Error::Other(format!("hash task panicked: {e}")))?
}

fn new_download_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("dl-{nanos:x}")
}

/// Whether a durable checkpoint is due: `since` the last one was asked for,
/// with `unsynced` bytes committed beyond what the last one covered, a sync
/// costing `cost` seconds per byte on this disk as measured so far (`None`
/// before the first measurement). By the product's defaults, after
/// [`SessionConfig::checkpoint_interval`], or sooner once a sync of what is
/// unsynced would take longer than [`SessionConfig::checkpoint_flush_budget`]
/// ([`FlushRule`]).
fn checkpoint_due(cfg: &SessionConfig, since: Duration, unsynced: u64, cost: &FlushCost) -> bool {
    since >= cfg.checkpoint_interval || FlushRule::of(cfg).due(unsynced, cost)
}

/// The bytes' side of when a durable checkpoint is due, for every path that
/// checkpoints on time (the segmented supervisor, FTP on one session and on
/// several): [`SessionConfig::checkpoint_bytes`],
/// [`SessionConfig::checkpoint_flush_budget`] and
/// [`SessionConfig::checkpoint_probe_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlushRule {
    bytes: u64,
    budget: Duration,
    probe_bytes: u64,
}

impl FlushRule {
    fn of(cfg: &SessionConfig) -> Self {
        Self { bytes: cfg.checkpoint_bytes, budget: cfg.checkpoint_flush_budget, probe_bytes: cfg.checkpoint_probe_bytes }
    }

    /// Due with `unsynced` bytes not yet covered by a sync, at the `cost`
    /// measured so far ([`FlushCost`]): at the byte trigger; with the budget
    /// on, once they are at least a sample ([`FLUSH_SAMPLE_MIN`], so the
    /// cost is measured again) and flushing them would take the budget at
    /// the measured cost per byte, or they are more than the window may
    /// grow to ([`Self::window`]); unmeasured, at the probe's bytes.
    fn due(&self, unsynced: u64, cost: &FlushCost) -> bool {
        if unsynced >= self.bytes {
            return true;
        }
        if self.budget.is_zero() {
            return false;
        }
        match cost.per_byte() {
            Some(c) => unsynced >= FLUSH_SAMPLE_MIN && (unsynced as f64 * c >= self.budget.as_secs_f64() || unsynced >= self.window(cost)),
            None => unsynced >= self.probe_bytes,
        }
    }

    /// The most a checkpoint waits for whatever the measured cost: twice
    /// what the last sync newly covered, never less than the probe's bytes.
    /// A sample's cost per byte rests on how much Windows had written back
    /// beforehand, so a cheap one is trusted for one doubling at a time.
    fn window(&self, cost: &FlushCost) -> u64 {
        self.probe_bytes.max(cost.last_covered.saturating_mul(2))
    }
}

/// Sync the data file, then promote to durable what that sync covers, and
/// return the durable set.
///
/// Data first, then the promise about the data: only the durable set is ever
/// persisted, and a manifest naming page-cache bytes is exactly the lie this
/// ordering exists to prevent. What the sync covers is what was written
/// before it was asked for. Workers queued behind it are acknowledged as soon
/// as it returns, often before this task runs again, and their bytes have not
/// been synced.
///
/// With `book`, also the claims of what the sync covers (ENG-062), taken
/// between the two: after the written set, so each of its bytes has its
/// claim, and before the sync, so each claim is of bytes it makes durable.
///
/// Also what the sync cost ([`SyncSample`]): the sync alone, timed, and the
/// bytes it newly covers, the written set less what was durable when it was
/// taken.
async fn sync_durable(
    writer: &DiskWriter,
    ledger: &Mutex<ChunkLedger>,
    book: Option<&Mutex<crate::integrity::BlockBook>>,
) -> Result<(crate::scheduler::RangeSet, Option<crate::integrity::BlockRecord>, SyncSample)> {
    let (synced, durable_before) = {
        let l = ledger.lock().unwrap();
        (l.written().clone(), l.durable().total_bytes())
    };
    let blocks = book.map(|b| b.lock().unwrap().to_record());
    #[cfg(feature = "test-session-hooks")]
    test_hooks::note_bytes(writer.path(), test_hooks::CheckpointBytes::Covered(synced.total_bytes()));
    let began = Instant::now();
    writer.sync().await?;
    let sample = SyncSample { took: began.elapsed(), covered: synced.total_bytes().saturating_sub(durable_before) };
    #[cfg(feature = "test-session-hooks")]
    test_hooks::linger_after_sync(writer.path()).await;
    let mut l = ledger.lock().unwrap();
    #[cfg(feature = "test-session-hooks")]
    test_hooks::note_bytes(writer.path(), test_hooks::CheckpointBytes::Built(l.written().total_bytes()));
    l.mark_durable(&synced);
    Ok((l.durable().clone(), blocks, sample))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ENG-006: what every production caller starts from runs the transfer
    /// path; the earlier loop is for tests that ask for it.
    #[test]
    fn production_runs_continuous_streams() {
        assert!(SessionConfig::default().continuous_streams);
    }

    /// RC2 issue 10: the per-request rows are each segment in file order, at
    /// most 256, with the network, the range, the protocol once noted, the
    /// ages, and nothing that could name where the file comes from.
    #[test]
    fn request_rows_are_each_segment_in_file_order_capped_and_without_an_address() {
        let mut l = ChunkLedger::new(JobId(1), 300 * 1024);
        let (a, b) = (InterfaceId::new(7), InterfaceId::new(9));
        let ids: Vec<_> = (0..300u64).map(|i| l.acquire(if i % 2 == 0 { a } else { b }, WorkerId(i), 1024).unwrap().id).collect();
        l.set_via(ids[1], crate::net::HttpVersion::Http2);
        l.set_via(ids[2], crate::net::HttpVersion::Http1);
        let now = Instant::now() + Duration::from_millis(1500);
        let rows = request_rows(&l, now);
        assert_eq!(rows.len(), crate::telemetry::MAX_REQUEST_ROWS, "300 segments, 256 rows");
        assert!(rows.windows(2).all(|w| w[0].range_start < w[1].range_start), "file order");
        assert_eq!(rows.last().map(|r| r.range_start), Some(255 * 1024), "the first 256 in file order");
        assert_eq!((rows[0].interface_id, rows[0].range_start, rows[0].range_end, rows[0].received_bytes, rows[0].http, rows[0].bps), (7, 0, 1024, 0, None, None));
        assert_eq!((rows[1].interface_id, rows[1].http), (9, Some("h2")));
        assert_eq!(rows[2].http, Some("http/1.1"));
        assert!(rows[0].age_ms >= 1500 && rows[0].idle_ms >= 1500, "{:?}", rows[0]);
        // numbers and the protocol's name only
        let json = serde_json::to_value(&rows[1]).unwrap();
        let mut keys: Vec<&str> = json.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["age_ms", "bps", "http", "idle_ms", "interface_id", "range_end", "range_start", "received_bytes"]);
        // a ledger without leases has none
        assert!(request_rows(&ChunkLedger::new(JobId(2), 1024), now).is_empty());
    }

    /// F3: in the tail the least work moved, a split's and a straggler's
    /// release alike, is an eighth of the minimum steal, never below 16 KiB:
    /// a resumed download's sub-1 MB holes are then releasable.
    #[test]
    fn in_the_tail_the_least_work_moved_shrinks_for_split_and_release_alike() {
        let cfg = SessionConfig::default();
        assert_eq!(cfg.min_steal_bytes, 512 * 1024);
        assert!(!in_tail(&cfg, cfg.chunk_policy.tail_threshold));
        assert!(in_tail(&cfg, cfg.chunk_policy.tail_threshold - 1));
        assert_eq!(min_steal(&cfg, false), 512 * 1024);
        assert_eq!(min_steal(&cfg, true), 64 * 1024);
        let small = SessionConfig { min_steal_bytes: 64 * 1024, ..SessionConfig::default() };
        assert_eq!(min_steal(&small, true), 16 * 1024);
    }

    /// RC2 issue 11: the product's durable checkpoint is every 10 s with no
    /// byte trigger, or sooner by a 4 s flush budget, probing at 1 GiB.
    #[test]
    fn the_durable_checkpoint_is_every_ten_seconds_or_a_flush_budget() {
        let cfg = SessionConfig::default();
        assert_eq!(cfg.checkpoint_interval, Duration::from_secs(10));
        assert_eq!(cfg.checkpoint_bytes, u64::MAX, "no byte trigger");
        assert_eq!(cfg.checkpoint_flush_budget, Duration::from_millis(4000));
        assert_eq!(cfg.checkpoint_probe_bytes, 1 << 30);
    }

    /// RC2 issue 11 (e3dcbae): with the flush budget off, however much a
    /// fast download wrote since the last checkpoint, none is due before the
    /// interval, whatever a sync was measured to cost; one is at it. A byte
    /// trigger set by a measurement build still works.
    #[test]
    fn without_the_budget_a_large_fast_write_takes_no_checkpoint_before_the_interval() {
        let cfg = SessionConfig { checkpoint_flush_budget: Duration::ZERO, ..SessionConfig::default() };
        let i = cfg.checkpoint_interval;
        let slow = measured(10.0 / (1u64 << 30) as f64);
        let none = FlushCost::default();
        // A cheap sample's window is no trigger with the budget off either.
        let narrow = FlushCost { per_byte: Some(1e-12), last_covered: 16 << 20 };
        for unsynced in [64 << 20, 4 << 30, 1u64 << 40, u64::MAX - 1] {
            for cost in [none, slow, narrow] {
                assert!(!checkpoint_due(&cfg, Duration::ZERO, unsynced, &cost), "{unsynced} bytes at once");
                assert!(!checkpoint_due(&cfg, i - Duration::from_millis(1), unsynced, &cost), "{unsynced} bytes just before the interval");
            }
        }
        assert!(checkpoint_due(&cfg, i, 0, &none));
        assert!(checkpoint_due(&cfg, i + Duration::from_secs(1), 1 << 30, &slow));
        let bytes = SessionConfig { checkpoint_bytes: 64 << 20, ..cfg.clone() };
        assert!(checkpoint_due(&bytes, Duration::ZERO, 64 << 20, &none));
        assert!(!checkpoint_due(&bytes, Duration::ZERO, (64 << 20) - 1, &none));
    }

    /// RC2 issue 11 stop latency: by the defaults a checkpoint is due before
    /// the interval once flushing what is unsynced would take the 4 s
    /// budget at the measured cost. At an NVMe drive's 0.3 s per GiB that
    /// is 13.3 GiB, so the interval decides; at 5 s per GiB (a 5,400 rpm
    /// disk with a lot cached) about 820 MiB. Unmeasured, at the 1 GiB
    /// probe. Never for less than a sample (8 MiB), however dear the cost.
    #[test]
    fn the_flush_budget_brings_a_checkpoint_forward_on_a_slow_disk() {
        let cfg = SessionConfig::default();
        let gib = (1u64 << 30) as f64;
        let (nvme, hdd) = (measured(0.3 / gib), measured(5.0 / gib));
        for unsynced in [64 << 20, 1 << 30, 4 << 30, 13 << 30] {
            assert!(!checkpoint_due(&cfg, Duration::ZERO, unsynced, &nvme), "{unsynced} bytes on the NVMe drive");
        }
        assert!(checkpoint_due(&cfg, Duration::ZERO, 14 << 30, &nvme), "14 GiB is 4.2 s on the NVMe drive");
        assert!(!checkpoint_due(&cfg, Duration::ZERO, 800 << 20, &hdd), "800 MiB is 3.91 s on the slow disk");
        assert!(checkpoint_due(&cfg, Duration::ZERO, 820 << 20, &hdd), "820 MiB is 4.00 s on the slow disk");
        let none = FlushCost::default();
        assert!(!checkpoint_due(&cfg, Duration::ZERO, (1 << 30) - 1, &none));
        assert!(checkpoint_due(&cfg, Duration::ZERO, 1 << 30, &none), "the probe");
        let dear = measured(1.0 / (1u64 << 20) as f64);
        assert!(!checkpoint_due(&cfg, Duration::ZERO, FLUSH_SAMPLE_MIN - 1, &dear), "less than a sample");
        assert!(checkpoint_due(&cfg, Duration::ZERO, FLUSH_SAMPLE_MIN, &dear));
        assert!(!checkpoint_due(&cfg, Duration::ZERO, 0, &dear));
        // The interval still decides by itself.
        assert!(checkpoint_due(&cfg, cfg.checkpoint_interval, 0, &hdd));
    }

    /// A measured cost of `per_byte`, its window as wide as it gets: the
    /// budget alone decides.
    fn measured(per_byte: f64) -> FlushCost {
        FlushCost { per_byte: Some(per_byte), last_covered: u64::MAX }
    }

    /// RC2 issue 11 review: a cheap first sample (the probe's 1 GiB
    /// written slowly while the connections ramped, Windows writing it back
    /// as it came: 200 ms) puts the budget's point at about 20 GiB. The
    /// window still grows by one doubling at a time from what the last sync
    /// covered, so the next checkpoint is due at 2 GiB, then at twice what
    /// that one covered, until the budget comes first. Never below the
    /// probe's bytes, so a small sync (an interval's on a slow download)
    /// leaves the probe's window, not a smaller one.
    #[test]
    fn a_cheap_sample_lets_the_window_grow_one_doubling_at_a_time() {
        let cfg = SessionConfig::default();
        let mib = 1u64 << 20;
        let at = |cost: &FlushCost, unsynced: u64| checkpoint_due(&cfg, Duration::ZERO, unsynced, cost);
        let mut c = FlushCost::default();
        c.note(SyncSample { took: Duration::from_millis(200), covered: 1024 * mib });
        let budget_point = cfg.checkpoint_flush_budget.as_secs_f64() / c.per_byte().unwrap();
        assert!(budget_point > (16u64 << 30) as f64, "the budget alone would wait {} MiB", budget_point as u64 / mib);
        assert!(!at(&c, 2048 * mib - 1));
        assert!(at(&c, 2048 * mib), "one doubling of the 1 GiB the sample covered");
        c.note(SyncSample { took: Duration::from_millis(400), covered: 2048 * mib });
        assert!(!at(&c, 4096 * mib - 1));
        assert!(at(&c, 4096 * mib));
        // A sync the interval took on a slow stretch: 20 MiB in 10 s, cheap.
        c.note(SyncSample { took: Duration::from_millis(10), covered: 20 * mib });
        assert!(!at(&c, 1024 * mib - 1), "the window falls back to the probe's, no lower");
        assert!(at(&c, 1024 * mib));
        // A sync too small to be a sample still sets the window.
        c.note(SyncSample { took: Duration::ZERO, covered: mib });
        assert!(at(&c, 1024 * mib));
        // Where the budget comes first, it decides.
        let mut slow = FlushCost::default();
        slow.note(SyncSample { took: Duration::from_millis(1250), covered: 256 * mib });
        assert!(!at(&slow, 800 * mib), "800 MiB is 3.91 s at 5 s per GiB");
        assert!(at(&slow, 820 * mib), "820 MiB is 4.00 s");
    }

    /// The measured cost: samples under 8 MiB ignored, the first taken as
    /// it is, a dearer one at once, a cheaper one only halfway.
    #[test]
    fn the_flush_cost_is_conservative() {
        let s = |ms: u64, mib: u64| SyncSample { took: Duration::from_millis(ms), covered: mib << 20 };
        let per_mib = |c: &FlushCost| c.per_byte().map(|b| b * (1u64 << 20) as f64 * 1000.0);
        let mut c = FlushCost::default();
        c.note(s(5000, 7));
        assert_eq!(c.per_byte(), None, "under 8 MiB");
        c.note(s(400, 100));
        assert!((per_mib(&c).unwrap() - 4.0).abs() < 1e-9, "{:?}", per_mib(&c));
        c.note(s(1000, 100));
        assert!((per_mib(&c).unwrap() - 10.0).abs() < 1e-9, "dearer at once: {:?}", per_mib(&c));
        c.note(s(200, 100));
        assert!((per_mib(&c).unwrap() - 6.0).abs() < 1e-9, "cheaper halfway: {:?}", per_mib(&c));
        c.note(s(0, 100));
        assert!((per_mib(&c).unwrap() - 3.0).abs() < 1e-9, "{:?}", per_mib(&c));
    }

    /// A write queued behind a checkpoint's sync is acknowledged, and
    /// committed, before the checkpoint reads the ledger again. It was not
    /// synced, so it must not be promised durable.
    #[tokio::test]
    async fn a_checkpoint_promises_only_what_its_sync_covered() {
        use std::future::Future;
        let dir = std::env::temp_dir().join(format!("voltget-sync-durable-{}", std::process::id()));
        let path = dir.join("part.bin");
        let writer = DiskWriter::create(&path, 2 * 4096, DEFAULT_QUEUE_DEPTH).await.unwrap();
        let ledger = Mutex::new(ChunkLedger::new(JobId(1), 2 * 4096));
        let (eth, w) = (InterfaceId::new(1), WorkerId(1));
        let lease = |l: &Mutex<ChunkLedger>| l.lock().unwrap().acquire(eth, w, 4096).unwrap();
        let commit = |l: &Mutex<ChunkLedger>, lease: &crate::scheduler::ledger::Lease| {
            l.lock().unwrap().commit(lease.id, lease.generation, w, 4096);
        };

        let a = lease(&ledger);
        writer.write_at(a.range.start, Bytes::from(vec![1u8; 4096])).await.unwrap();
        commit(&ledger, &a);

        // The checkpoint takes its first step: the sync is asked for.
        let mut checkpoint = std::pin::pin!(sync_durable(&writer, &ledger, None));
        let first = std::future::poll_fn(|cx| std::task::Poll::Ready(checkpoint.as_mut().poll(cx))).await;
        assert!(first.is_pending(), "the checkpoint waits for its sync");

        // A worker's write, queued behind the sync, lands and is committed
        // before the checkpoint task runs again.
        let b = lease(&ledger);
        writer.write_at(b.range.start, Bytes::from(vec![2u8; 4096])).await.unwrap();
        commit(&ledger, &b);

        let (durable, _, sample) = checkpoint.await.unwrap();
        assert_eq!(durable.total_bytes(), 4096, "only the write before the sync is durable");
        assert_eq!(sample.covered, 4096, "the sync's sample is of what it covered");
        assert!(durable.covers(&a.range) && !durable.intersects(&b.range));
        assert_eq!(ledger.lock().unwrap().written_bytes(), 2 * 4096);
        writer.close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RC2 issue 11 review: a sync's sample ([`FlushCost`]) is of the bytes
    /// it newly covered, the written set less what an earlier sync already
    /// made durable, not of every byte written. Counted whole, each later
    /// sample read cheaper the further the download got (a 1.5 s sync of
    /// 300 MiB at 3 GiB written as 1.5 s over 3 GiB), and the budget's
    /// checkpoints drifted back toward the interval's.
    #[tokio::test]
    async fn a_sync_samples_only_what_it_newly_covered() {
        let dir = std::env::temp_dir().join(format!("voltget-sync-sample-{}", std::process::id()));
        let path = dir.join("part.bin");
        let writer = DiskWriter::create(&path, 4 * 4096, DEFAULT_QUEUE_DEPTH).await.unwrap();
        let ledger = Mutex::new(ChunkLedger::new(JobId(1), 4 * 4096));
        let (eth, w) = (InterfaceId::new(1), WorkerId(1));
        let write = |n: u64| {
            let lease = ledger.lock().unwrap().acquire(eth, w, n * 4096).unwrap();
            assert_eq!(lease.range.len(), n * 4096);
            let writer = &writer;
            let ledger = &ledger;
            async move {
                writer.write_at(lease.range.start, Bytes::from(vec![7u8; (n * 4096) as usize])).await.unwrap();
                ledger.lock().unwrap().commit(lease.id, lease.generation, w, n * 4096);
            }
        };

        write(1).await;
        let (durable, _, first) = sync_durable(&writer, &ledger, None).await.unwrap();
        assert_eq!((durable.total_bytes(), first.covered), (4096, 4096));
        write(3).await;
        let (durable, _, second) = sync_durable(&writer, &ledger, None).await.unwrap();
        assert_eq!(durable.total_bytes(), 4 * 4096, "everything written is durable");
        assert_eq!(second.covered, 3 * 4096, "the second sync newly covered the three blocks after the first's");
        // Nothing new: a sync of nothing more covers nothing.
        let (_, _, third) = sync_durable(&writer, &ledger, None).await.unwrap();
        assert_eq!(third.covered, 0);
        writer.close().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F3: a window is the disk's when its writer was busy for half of it
    /// or more; the first tick has no window.
    #[test]
    fn a_window_is_disk_bound_from_half_busy() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(400);
        assert!(!is_disk_bound(None, (t1, 10_000_000)));
        assert!(!is_disk_bound(Some((t0, 1_000)), (t1, 1_000 + 199_000)));
        assert!(is_disk_bound(Some((t0, 1_000)), (t1, 1_000 + 200_000)));
        // A sync spanning the whole window.
        assert!(is_disk_bound(Some((t0, 1_000)), (t1, 1_000 + 400_000)));
        // No time passed: no window.
        assert!(!is_disk_bound(Some((t1, 0)), (t1, 400_000)));
    }

    /// F3 review: a reading taken as an operation ends (gone from
    /// `op_started`, its time not yet added) is low by it. The baseline does
    /// not fall to it, so the next window counts only time not yet counted.
    #[test]
    fn the_disk_busy_baseline_never_falls() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        // At 400 ms, a sync that began at 100 ms is running: 300 ms busy.
        let first = (ms(400), 300_000);
        // At 800 ms it has ended (at 450 ms) and its time is not in yet: 0.
        let low = monotone_busy(Some(first), 0);
        assert_eq!(low, 300_000, "the baseline did not fall");
        assert!(!is_disk_bound(Some(first), (ms(800), low)));
        // At 1200 ms its 350 ms are in: 50 ms of it is new.
        let next = monotone_busy(Some((ms(800), low)), 350_000);
        assert_eq!(next, 350_000);
        assert!(!is_disk_bound(Some((ms(800), low)), (ms(1200), next)), "time already counted made a window the disk's");
        // From the fallen baseline the same window looked disk-bound.
        assert!(is_disk_bound(Some((ms(800), 0)), (ms(1200), 350_000)));
        // Nothing stored: the reading is the baseline; and it still grows.
        assert_eq!(monotone_busy(None, 7), 7);
        assert_eq!(monotone_busy(Some((ms(0), 7)), 9), 9);

        // The same readings through the step `disk_bound` takes at each
        // tick, so its use of the rule is what is tested (F3 review).
        let mut seen = None;
        assert!(!next_busy_window(&mut seen, ms(400), 300_000), "the first tick has no window");
        assert_eq!(seen, Some((ms(400), 300_000)));
        assert!(!next_busy_window(&mut seen, ms(800), 0));
        assert_eq!(seen, Some((ms(800), 300_000)), "the stored baseline did not fall");
        assert!(!next_busy_window(&mut seen, ms(1200), 350_000), "time already counted made a window the disk's");
        // And a window the writer really was busy for is still the disk's.
        assert!(next_busy_window(&mut seen, ms(1600), 350_000 + 200_000));
    }

    /// F2b: a tick that woke on time keeps the cadence; one that woke late
    /// (the loop held up, a busy machine) is followed one interval later,
    /// never by catch-up ticks fired back to back.
    #[test]
    fn a_late_wake_does_not_burst_ticks() {
        let i = Duration::from_millis(400);
        let t0 = tokio::time::Instant::now();
        // On time, or a little late: the next one stays on the cadence.
        assert_eq!(next_tick_after(t0, t0, i), t0 + i);
        assert_eq!(next_tick_after(t0, t0 + Duration::from_millis(30), i), t0 + i);
        // 8 s late (a sync awaited inside the loop on a 5,400 rpm disk):
        // 20 ticks were owed; the next is one interval from now.
        let now = t0 + Duration::from_secs(8);
        let next = next_tick_after(t0, now, i);
        assert_eq!(next, now + i);
        // Walking the wakes after it: never two closer than an interval.
        let (mut due, mut at) = (next, next);
        for late_ms in [0u64, 900, 0, 5, 1_600, 0] {
            at = due.max(at) + Duration::from_millis(late_ms);
            let n = next_tick_after(due, at, i);
            assert!(n > at, "the next tick is in the future");
            assert!(n - at <= i && (n - at >= i || late_ms < i.as_millis() as u64), "{late_ms} ms late: next in {:?}", n - at);
            due = n;
        }
    }

    /// ENG-063 through the real disk writer: a write that lands in bytes the
    /// hasher already read (a request's late write into bytes that changed
    /// hands, a mirror's bytes fetched again) means its digest is not the
    /// file's, and it is not used; a write past them is hashed as written.
    #[tokio::test]
    async fn a_write_into_bytes_already_hashed_is_never_trusted() {
        const MB: usize = 1024 * 1024;
        let dir = std::env::temp_dir().join(format!("voltget-prefix-writer-{}", std::process::id()));
        for late in [true, false] {
            let path = dir.join(format!("part-{late}.bin"));
            let total = (3 * MB) as u64;
            let writer = DiskWriter::create(&path, total, DEFAULT_QUEUE_DEPTH).await.unwrap();
            let written = Arc::new(AtomicU64::new(0));
            let w = written.clone();
            let hasher = PrefixHasher::start(path.clone(), total, vec![DigestAlgorithm::Sha256], writer.write_watch(), move || w.load(Ordering::Relaxed), None).unwrap();
            let mut truth = vec![7u8; 3 * MB];
            writer.write_at(0, Bytes::from(truth[..2 * MB].to_vec())).await.unwrap();
            written.store((2 * MB) as u64, Ordering::Relaxed);
            // The hasher reads what is written.
            let watch = writer.write_watch();
            for _ in 0..400 {
                if hasher_read_to(&watch) >= (2 * MB) as u64 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(hasher_read_to(&watch), (2 * MB) as u64);
            let at = if late { 4096 } else { 2 * MB };
            truth[at] = 9;
            writer.write_at(at as u64, Bytes::from(vec![9u8])).await.unwrap();
            writer.write_at((2 * MB + 1) as u64, Bytes::from(truth[2 * MB + 1..].to_vec())).await.unwrap();
            writer.close().await.unwrap();
            match hasher.finish().await.digests.expect("a digest was asked for") {
                Err(f) => assert!(late, "a write past what was hashed fell back: {f:?}"),
                Ok(d) => {
                    assert!(!late, "a write into bytes already hashed was trusted");
                    use sha2::Digest as _;
                    assert_eq!(d.get(DigestAlgorithm::Sha256), Some(hex::encode(sha2::Sha256::digest(&truth)).as_str()));
                    assert_eq!((d.during_transfer, d.at_completion), ((2 * MB) as u64, MB as u64));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hasher_read_to(w: &WriteWatch) -> u64 {
        w.read_to()
    }

    #[test]
    fn summary_counts_only_links_that_moved_bytes() {
        let mut per = BTreeMap::new();
        per.insert(InterfaceId::new(3), 1_000_000u64);
        per.insert(InterfaceId::new(12), 0);
        let s = DownloadSummary {
            destination: PathBuf::from("x"),
            total_bytes: 1_000_000,
            elapsed: Duration::from_secs(1),
            per_interface_bytes: per,
            per_source_bytes: BTreeMap::new(),
            sha256: None,
            verified_by: None,
            range_support: RangeSupport::Supported,
            used_interfaces: vec!["Ethernet".into(), "Wi-Fi".into()],
            single_link_reason: None,
            boost: BoostReport::default(),
            checkpoints: CheckpointStats::default(),
            verify: VerifyReport::default(),
            integrity: IntegrityReport::default(),
            transfer_ms: 0,
            finishing_ms: 0,
            held_ms: 0,
            disk: crate::disk::DiskTiming::default(),
        };
        // Two adapters were opened, but only one carried the file.
        assert_eq!(s.contributing_interfaces(), 1);
        assert_eq!(s.average_bps() as u64, 1_000_000);
    }

    #[test]
    fn download_request_scopes_credentials_to_its_own_origin() {
        let r = DownloadRequest::new("https://example.com/f.bin", "out.bin").unwrap();
        assert_eq!(
            r.context.credential_origin.as_ref().unwrap().host,
            "example.com"
        );
    }

    #[test]
    fn retry_after_accepts_delay_seconds() {
        let now = SystemTime::now();
        let h = http::HeaderValue::from_static("30");
        assert_eq!(
            parse_retry_after(Some(&h), now),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn retry_after_accepts_the_http_date_form() {
        // RFC 9110 allows a date, and some CDNs send one. Parsing only
        // delay-seconds would silently fall back to the default backoff and
        // retry far earlier than the origin asked.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = httpdate::fmt_http_date(now + Duration::from_secs(45));
        let h = http::HeaderValue::from_str(&at).unwrap();
        assert_eq!(
            parse_retry_after(Some(&h), now),
            Some(Duration::from_secs(45))
        );
    }

    /// An origin's absurd `Retry-After` is read as the longest wait, which any
    /// `Instant` can carry: it used to panic the worker that added it.
    #[test]
    fn an_absurd_retry_after_is_capped_and_never_overflows_an_instant() {
        let now = SystemTime::now();
        let h = http::HeaderValue::from_static("18446744073709551615");
        let wait = parse_retry_after(Some(&h), now).unwrap();
        assert_eq!(wait, MAX_READ_RETRY_AFTER);
        assert!(Instant::now().checked_add(wait).is_some());
        assert!(tokio::time::Instant::now().checked_add(wait).is_some());
        assert!(wait > MAX_AUTO_THROTTLE_WAIT, "still longer than a session waits");
    }

    #[test]
    fn a_retry_after_date_in_the_past_means_now() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = httpdate::fmt_http_date(now - Duration::from_secs(600));
        let h = http::HeaderValue::from_str(&at).unwrap();
        assert_eq!(parse_retry_after(Some(&h), now), Some(Duration::ZERO));
    }

    #[test]
    fn a_long_retry_after_is_reported_in_full_not_shortened() {
        // The parser must not clamp. Clamping is indistinguishable from lying:
        // whatever the cap is, a caller that trusts the returned duration would
        // retry before the origin's deadline.
        let now = SystemTime::now();
        let week = http::HeaderValue::from_static("604800");
        assert_eq!(
            parse_retry_after(Some(&week), now),
            Some(Duration::from_secs(604_800))
        );

        let far = httpdate::fmt_http_date(now + Duration::from_secs(86_400));
        let h = http::HeaderValue::from_str(&far).unwrap();
        let got = parse_retry_after(Some(&h), now).unwrap();
        // The date form loses sub-second precision in formatting.
        assert!(
            got.as_secs().abs_diff(86_400) <= 1,
            "expected ~86400s, got {got:?}"
        );
        assert!(got > MAX_AUTO_THROTTLE_WAIT);
    }

    #[test]
    fn a_wait_we_will_not_sit_through_stops_instead_of_retrying_early() {
        // The invariant is "never retry before the deadline". Given a deadline
        // we are unwilling to wait for, the only conforming outcomes are to
        // keep waiting or to stop. Stopping must therefore be fatal — if this
        // were retryable the retry layer would fire long before the deadline,
        // which is the exact bug the clamp used to introduce.
        let e = Error::ThrottledTooLong {
            status: 429,
            retry_after: Duration::from_secs(604_800),
        };
        assert_eq!(e.retryability(), Retryability::Fatal);
        // The deadline has to survive into the message; "try later" is useless
        // to a user without a number.
        assert!(e.to_string().contains("604800"), "{e}");
    }

    // The gate that enforces the deadline lives in `scheduler::policy`; see
    // `a_throttled_link_issues_no_requests_until_the_deadline` there.

    #[test]
    fn an_unparseable_retry_after_defers_to_our_own_backoff() {
        // Returning None rather than zero: a malformed header must not be read
        // as "retry immediately" and turn a rate limit into a hot loop.
        let now = SystemTime::now();
        for bad in ["", "   ", "soon", "-5", "2 seconds", "Tuesday"] {
            let h = http::HeaderValue::from_str(bad).unwrap();
            assert_eq!(parse_retry_after(Some(&h), now), None, "{bad:?}");
        }
        assert_eq!(parse_retry_after(None, now), None);
    }

    #[test]
    fn the_origins_answer_outranks_an_adapter_that_cannot_reach_it() {
        let status = Error::Status { status: 401, context: "probe".into() };
        let refused = Error::Io(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "no route"));
        let timeout = Error::Timeout(Duration::from_secs(15));
        assert!(probe_answer_rank(&status) > probe_answer_rank(&refused));
        assert!(probe_answer_rank(&status) > probe_answer_rank(&timeout));
        assert!(probe_answer_rank(&Error::ProxyAuth) > probe_answer_rank(&Error::Proxy("unreachable".into())));
        assert_eq!(answer_grace(Duration::from_millis(50)), Duration::from_secs(1));
        assert_eq!(answer_grace(Duration::from_secs(3)), Duration::from_secs(6));
    }

    /// Every link failed: the download's own links give the reason; a
    /// mirror lane's (its own file's) only when no own link recorded one;
    /// the resolver's reason outranks a status.
    #[test]
    fn the_reason_every_link_failed_comes_from_the_downloads_own_links_first() {
        let fresh = || LinkState::new(Duration::from_secs(3));
        let mut links = BTreeMap::new();
        let mut own = fresh();
        own.last_failure = Some(LinkFailure::ConnectionFailed);
        links.insert(InterfaceId::new(1), own);
        let mut mirror = fresh();
        mirror.last_failure = Some(LinkFailure::SourceMismatch);
        links.insert(InterfaceId::new(1).with_lane(1), mirror);
        assert_eq!(dominant_link_failure(&links).0, LinkFailure::ConnectionFailed);
        links.get_mut(&InterfaceId::new(1)).unwrap().last_failure = None;
        assert_eq!(dominant_link_failure(&links).0, LinkFailure::SourceMismatch);
        let mut refused = fresh();
        refused.last_failure = Some(LinkFailure::Refused);
        refused.last_status = Some(403);
        links.insert(InterfaceId::new(2), refused);
        assert_eq!(dominant_link_failure(&links), (LinkFailure::Refused, Some(403), None));
        let mut no_link = fresh();
        no_link.last_failure = Some(LinkFailure::SourceUnavailable);
        no_link.last_resolve = Some(ResolveError::AuthRequired);
        links.insert(InterfaceId::new(3), no_link);
        assert_eq!(dominant_link_failure(&links), (LinkFailure::SourceUnavailable, None, Some(ResolveError::AuthRequired)));
        assert_eq!(dominant_link_failure(&BTreeMap::new()), (LinkFailure::ConnectionFailed, None, None));
    }
}
