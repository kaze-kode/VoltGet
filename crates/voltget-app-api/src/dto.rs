// SPDX-License-Identifier: AGPL-3.0-only
//! The UI-facing contract.
//!
//! These types are **deliberately not** the engine's internal structures. The
//! temptation is to derive `Serialize` on `ChunkLedger` or `LinkState` and be
//! done, and it is a trap: the moment the UI depends on an internal shape, that
//! shape can no longer be refactored without breaking the client. Everything
//! here is a projection chosen for the UI's needs, and the mapping is written
//! out by hand so the coupling is visible and intentional.
//!
//! # Versioning
//!
//! [`CONTRACT_VERSION`] changes when a field is removed or its meaning changes.
//! Adding an optional field is backwards compatible and does not bump it. The
//! shell should read the version at startup and refuse to run against a
//! contract it does not understand, rather than misinterpreting fields.
//!
//! # Units
//!
//! Every quantity is explicit in its name. `bytes` are bytes, `bps` is *bytes*
//! per second (never bits — the 8x confusion is a recurring source of wrong
//! numbers in download UIs), and timestamps are Unix seconds UTC.

use serde::{Deserialize, Serialize};

/// A download's priority. See `voltget_core::limiter::policy`: it orders
/// starts within a queue and weights bandwidth under contention; it never
/// changes how many connections a download opens.
pub use voltget_core::limiter::{Direction, Priority};

/// Bumped only on a breaking change to any type in this module.
pub const CONTRACT_VERSION: u32 = 3;

/// Stable identifier for one download, unique for the life of the state store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DownloadId(pub u64);

impl std::fmt::Display for DownloadId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dl-{}", self.0)
    }
}

/// Lifecycle of a download as the UI sees it.
///
/// `Verifying` is separate from `Downloading` and from `Completed` on purpose:
/// a file whose bytes have arrived but whose hash has not been checked is not
/// finished, and offering to open it would be the same mistake the previous
/// engine made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    /// Accepted, not yet started.
    Queued,
    /// Asking the origin about size, ranges and identity.
    Probing,
    Downloading,
    /// Stopped by the user; progress is on disk and resumable.
    Paused,
    /// Bytes are all present; hashing or post-checks are running.
    Verifying,
    Completed,
    Failed,
    /// Abandoned by the user. Partial data may have been discarded.
    Cancelled,
}

impl DownloadState {
    /// Whether the engine is actively working on this download.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            DownloadState::Probing | DownloadState::Downloading | DownloadState::Verifying
        )
    }

    /// Whether this download will not change again without user action.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled
        )
    }
}

/// What the UI needs to render one row in a list.
///
/// Kept deliberately small: a list of ten thousand downloads should not carry
/// per-interface telemetry for every row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub id: DownloadId,
    pub url: String,
    /// File name only, for display.
    pub file_name: String,
    pub destination: String,
    pub state: DownloadState,
    /// `None` when the origin never reported a length.
    pub total_bytes: Option<u64>,
    /// Bytes durably on disk. Never bytes merely received.
    pub downloaded_bytes: u64,
    /// Current aggregate rate in bytes per second.
    pub speed_bps: u64,
    /// Seconds remaining, when a rate is known.
    pub eta_seconds: Option<u64>,
    pub created_at_unix: u64,
    /// Present when the state is `Failed`.
    pub error: Option<DownloadError>,
    /// Present while the download waits for the user to confirm it.
    #[serde(default)]
    pub hold: Option<DownloadHold>,
    /// Still `Downloading`, but nothing has arrived for a while and the
    /// engine is retrying failed connections. See [`RETRY_NOTICE_AFTER`].
    #[serde(default)]
    pub retrying: bool,
    /// The queue this download belongs to.
    #[serde(default)]
    pub queue_id: crate::queues::QueueId,
    /// Set while the user wants this download to run and its queue is not
    /// letting it start yet. The state is `Queued`.
    #[serde(default)]
    pub waiting: Option<crate::queues::WaitReason>,
    /// Until when it waits, when that is known: the scheduled start of its
    /// queue, a quota's reset, the next retry. Milliseconds since 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_until_unix_ms: Option<u64>,
    /// A preview of what has arrived can be asked for (`preview`): audio or
    /// video, written in one file from its start, or a torrent with a chosen
    /// media file; not yet finished.
    #[serde(default)]
    pub previewable: bool,
    /// Category id, see [`crate::categories`].
    #[serde(default)]
    pub category: String,
    /// This attempt left out a metered adapter that could have joined it,
    /// because [`MeteredPolicy::Ask`] is in force and the user has not
    /// answered for this download. The UI offers to allow it.
    #[serde(default)]
    pub metered_available: bool,
    /// Normal unless the user chose otherwise.
    #[serde(default)]
    pub priority: Priority,
    /// Set for a streamed-media download (HLS/DASH or a video page); absent
    /// for a plain file. Lets a UI say what kind of transfer a row is
    /// without guessing from the URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaKind>,
    /// This download's own speed cap in bytes per second, as set at creation
    /// or by `set_download_limit`. Absent when it has none (unlimited), so a
    /// UI can show and change it. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bps: Option<u64>,
    /// A torrent's own upload cap; absent when it follows the global one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_limit_bps: Option<u64>,
    /// Set for a torrent: what a row shows that a file download has no
    /// equivalent of. Absent for everything else. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentSummary>,
    /// Set when a debrid account is doing part of the work. Additive to
    /// contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debrid: Option<DebridSummary>,
    /// Set once a completed download is found to hold an archive. A second
    /// operation with its own state and its own progress; the download's
    /// own numbers never move again. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveSummary>,
    /// Set once a completed download has been handed to the malware
    /// scanner: a third post-download facet, never a download state and
    /// never a percentage. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanSummary>,
    /// Its exports to cloud destinations, each with its own state and
    /// progress; never part of the download's. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<crate::cloud::ExportSummary>,
    /// The Cloud account file it downloads (the File Explorer). Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_file: Option<crate::cloud_explorer::CloudFileSource>,
    /// Waiting to try again after a failure that may pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetrySummary>,
    /// Its tags, as the user or a rule gave them. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Resuming this download will start it over: it has bytes on disk, but
    /// the server does not accept byte ranges or gave no length, so no part
    /// of the file can be fetched on its own. (A server with ranges and no
    /// validator is resumed once sampled bytes match.) Said before the user
    /// presses Resume, not discovered after. HTTP and FTP only; streams and torrents resume on
    /// their own terms.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restarts_on_resume: bool,
    /// Who serves it and how that source is doing, as a person reads it
    /// (see `source_view`). Never a URL. Additive to contract 3.
    #[serde(default)]
    pub source: crate::source_view::SourcePresentation,
    /// Where the file stood on disk when its transfer last reported, in
    /// slices (`voltget_core::telemetry::RangeMap`): kept in memory for a
    /// paused download's bar, never persisted. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_map: Option<Vec<u8>>,
    /// Set for a live stream being captured, or captured: what it holds.
    /// While it is capturing `total_bytes` is `None`: a live stream has no
    /// size to reach. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureSummary>,
}

/// What a live stream's capture holds (MP3 Phase J): counts and media time
/// only, never an address. While capturing, `end` is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CaptureSummary {
    /// Media time kept, in seconds.
    pub captured_secs: f64,
    /// Segments kept: each one whole on disk before it counted.
    pub segments: u64,
    /// Segments the stream no longer offered when VoltGet looked again (HLS
    /// counts them; DASH measures `missed_secs` instead).
    #[serde(default)]
    pub missed_segments: u64,
    /// Media time the stream no longer offered when VoltGet looked again.
    #[serde(default)]
    pub missed_secs: f64,
    /// Segments it offered that could not be fetched, and so are missing.
    #[serde(default)]
    pub failed_segments: u64,
    /// The stream started again from the beginning of its numbering.
    #[serde(default)]
    pub restarts: u32,
    /// Times the capture was started again after a pause or after VoltGet
    /// closed: each is a break in what was captured, never a seamless
    /// continuation.
    #[serde(default)]
    pub resumes: u32,
    /// Why it ended; `None` while it is capturing or paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<CaptureEndReason>,
}

/// Why a live capture ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureEndReason {
    /// The stream ended.
    Ended,
    /// The user stopped it and kept what was captured.
    Stopped,
    /// The stream stopped sending anything new for long enough.
    Stalled,
    /// It reached the longest capture VoltGet makes (24 hours).
    LimitReached,
    /// The stream could not be read any more; what came before is kept.
    Failed,
}

/// A torrent's own state, as often as progress is reported.
///
/// Small on purpose: this rides along with every progress event, so it holds
/// what a row and the status bar show and nothing else. Files, trackers and
/// the rest are in [`TorrentDetails`], fetched only when a window asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentSummary {
    pub phase: TorrentPhase,
    /// The torrent's identity, hex-encoded.
    pub info_hash: String,
    /// Sent to other peers during this download.
    pub uploaded_bytes: u64,
    pub upload_bps: u64,
    /// Peers exchanging data now, and peers the swarm has offered at all.
    pub peers_connected: u32,
    pub peers_known: u32,
    /// How long it has seeded since it finished, over every session.
    #[serde(default)]
    pub seeded_secs: u64,
    /// Finished and due to seed by the rule, waiting for a seeding slot.
    /// Additive to contract 3.
    #[serde(default)]
    pub seed_waiting: bool,
}

/// Where a torrent is in its own life, which is not the same question as
/// [`DownloadState`].
///
/// A torrent can be `Downloading` in VoltGet's terms while it is really
/// asking the swarm for its file list, hashing what is already on disk, or
/// waiting for a peer to appear. The state stays what the queue and the user
/// understand; this says what is actually happening inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentPhase {
    /// A magnet link with no file list yet: asking the swarm for it. What a
    /// torrent is until anything is known about it.
    #[default]
    FetchingMetadata,
    /// Hashing what is on disk, before transferring anything.
    Checking,
    /// Connected to peers and transferring.
    Downloading,
    /// Running, but no peer has anything to give yet.
    WaitingForPeers,
    /// Every selected file is complete and verified.
    Complete,
    /// Complete, and sharing with other peers. The download is Completed;
    /// seeding is something done with it (see `torrent_seed`).
    Seeding,
}

/// What happens when a torrent finishes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedMode {
    /// Stop sharing the moment it is complete. The default: VoltGet is a
    /// download manager.
    #[default]
    Stop,
    /// Share until as much has been uploaded as `ratio` times its size.
    Ratio,
    /// Share for `minutes`.
    Time,
    /// Share until the user stops it.
    Forever,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SeedPolicy {
    pub mode: SeedMode,
    #[serde(default = "default_ratio")]
    pub ratio: f64,
    #[serde(default = "default_seed_minutes")]
    pub minutes: u32,
    /// At most this many torrents seed by this rule at once (`None`: no
    /// limit); the rest wait their turn, in the order they finished. One
    /// seeded by hand is the user's own choice and is not counted. Additive
    /// to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active: Option<u32>,
}

fn default_ratio() -> f64 {
    1.0
}

fn default_seed_minutes() -> u32 {
    60
}

impl Default for SeedPolicy {
    fn default() -> Self {
        Self { mode: SeedMode::Stop, ratio: default_ratio(), minutes: default_seed_minutes(), max_active: None }
    }
}

/// How long a download must go without committing a byte, while retrying,
/// before it is reported as retrying. Shorter retries are routine and showing
/// them would only make the state flicker.
pub const RETRY_NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

impl DownloadSummary {
    pub fn percent(&self) -> f64 {
        match self.total_bytes {
            Some(t) if t > 0 => (self.downloaded_bytes as f64 / t as f64) * 100.0,
            _ => 0.0,
        }
    }
}

/// Everything the details pane needs. Fetched per download, not per list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadDetails {
    pub summary: DownloadSummary,
    /// URL after redirects, once known.
    pub final_url: Option<String>,
    pub content_type: Option<String>,
    /// Whether the origin proved it serves byte ranges.
    pub range_capable: bool,
    /// Why segmentation is unavailable, when it is.
    pub segmentation_note: Option<String>,
    /// Entity validator in human-readable form, e.g. `strong etag "abc"`.
    pub validator: Option<String>,
    /// Bytes recovered from a previous attempt on resume.
    pub resumed_bytes: u64,
    pub sha256: Option<String>,
    /// What the finished file's consistency rests on (Hybrid Integrity
    /// Guard). Absent until it is finished, and for a download no check
    /// judged. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consistency: Option<FileConsistency>,
    /// Per-adapter contribution. Empty until a transfer starts.
    pub per_interface: Vec<InterfaceContribution>,
    /// True only while more than one adapter is actually moving bytes.
    pub multi_link_active: bool,
    /// Stated reason when multi-link is not active.
    pub multi_link_reason: Option<String>,
    /// Live Volt Boost state. `None` when nothing is running and nothing is
    /// known — never a stale "Active" left over from an earlier attempt.
    #[serde(default)]
    pub volt_boost: Option<VoltBoostTelemetry>,
    /// Time spent transferring, summed over every run of this download, in
    /// milliseconds, the run going on now included up to this reading.
    /// `None` until a run has begun. A run the app did not survive (a crash,
    /// a power cut) is not counted. A run's transfer ends at its last byte:
    /// its finishing work is `finishing_millis` (RC2 issue 11; a run from
    /// before that counted it here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_millis: Option<u64>,
    /// Time the finishing work took, summed over every run, in milliseconds,
    /// the run finishing now included up to this reading: from the last byte
    /// to the run's end (the final save to disk, the checks before
    /// publishing, the publish; a media file's combining, converting and
    /// checking). `None` when never measured (a torrent, a debrid run, a
    /// record from before it was kept): unknown, never 0. Additive to
    /// contract 3 (RC2 issue 11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finishing_millis: Option<u64>,
    /// When the run going on now began its finishing work, in Unix
    /// milliseconds: from then a window adds the time passing to
    /// `finishing_millis`, no longer to `transfer_millis`. `None` when no run
    /// is finishing. Live, never persisted. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finishing_since_unix_ms: Option<u64>,
    /// Bytes moved from the network over exactly the runs `transfer_millis`
    /// counts (never what a resume or a torrent's check found on disk), so
    /// `transfer_bytes / transfer_millis` is the download's honest average.
    /// `None` when a counted run could not measure them (a media or debrid
    /// run, a record from before this was kept). Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_bytes: Option<u64>,
    /// When the run going on now began, in Unix milliseconds: what a window
    /// adds to `transfer_millis` as time passes. `None` when nothing runs.
    /// Live, never persisted. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_started_unix_ms: Option<u64>,
    /// The fastest the download has gone: the highest of the Core's own
    /// speed (`DownloadSummary::speed_bps`, useful bytes over three seconds)
    /// over every run. `None` when never measured. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_bps: Option<u64>,
    /// When the download completed, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_unix: Option<u64>,
    /// Everything about a torrent that a row does not show. Absent for every
    /// other kind of transfer. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentDetails>,
    /// The debrid account's part in this download. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debrid: Option<DebridDetails>,
    /// Archives this download produced, and how extracting them went.
    /// Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveDetails>,
    /// What the malware scanner said. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanSummary>,
    /// Which adapters this download may use: its include list, exclusions
    /// and pin. Additive to contract 3.
    #[serde(default)]
    pub interface_policy: InterfacePolicy,
    /// The transfer's throughput over the last two minutes it ran, one point
    /// a second: what a Progress window opened now draws first. Live, never
    /// persisted. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throughput: Vec<ThroughputPoint>,
    /// The Vault (A+B Stage B), all additive to contract 3: when it first
    /// started, its last state changes and retries, the rules that set
    /// anything, its sources, its checksum, and what to do about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<StateChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retries: Vec<RetryRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules_applied: Vec<AppliedRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<crate::sources::Sources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<ChecksumRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice: Option<crate::advice::Advice>,
    /// How a finished media download's file was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_output: Option<MediaOutput>,
}

/// One change of state, as the Vault keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateChange {
    pub at_unix: u64,
    pub state: DownloadState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A failure that was retried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryRecord {
    pub at_unix: u64,
    pub code: ErrorCode,
    pub attempt: u32,
}

/// A rule that set a field of this download when it was created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedRule {
    pub field: crate::rules::Field,
    pub rule: u32,
    pub version: u32,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumAlgorithm {
    #[default]
    Sha256,
    Sha512,
    /// For old checksum lists only: MD5 detects accidents, not tampering.
    Md5,
}

impl ChecksumAlgorithm {
    /// Hex digits in a digest.
    pub fn hex_len(self) -> usize {
        match self {
            ChecksumAlgorithm::Sha256 => 64,
            ChecksumAlgorithm::Sha512 => 128,
            ChecksumAlgorithm::Md5 => 32,
        }
    }
}

/// Where an expected checksum came from, which is how much it proves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumTrust {
    /// The user typed or pasted it: it can vouch for a mirror.
    #[default]
    User,
    /// Published by the same site as the file. It catches a damaged
    /// transfer, not a compromised site, and never vouches for a mirror.
    SameSource,
}

/// A checksum to verify the finished file against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksumSpec {
    pub algorithm: ChecksumAlgorithm,
    /// Hex, any case.
    pub value: String,
    #[serde(default)]
    pub trust: ChecksumTrust,
}

impl ChecksumSpec {
    /// Refuse anything that is not a digest of the stated algorithm.
    pub fn validated(mut self) -> Result<Self, String> {
        self.value = self.value.trim().to_ascii_lowercase();
        if self.value.len() != self.algorithm.hex_len() || !self.value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("a {:?} checksum is {} hexadecimal digits", self.algorithm, self.algorithm.hex_len()));
        }
        Ok(self)
    }
}

/// The checksum a download is checked against, and how the check went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksumRecord {
    pub spec: ChecksumSpec,
    /// `None` until the file is finished and checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// What the finished file hashed to, when it was checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_unix: Option<u64>,
}

/// What a finished file's consistency rests on (the Hybrid Integrity Guard's
/// honest state; the engine's `session::Consistency`). Only a published file
/// has one: a file found to hold two versions under one identity is never
/// published, it fails with `ResourceChanged`. How it is shown is the
/// shell's (an owner decision).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FileConsistency {
    /// A digest the user gave or the server sent matched the whole file.
    DigestVerified,
    /// Every response was held to the server's strong ETag or Last-Modified.
    ValidatorConsistent,
    /// Nothing tells the server's versions apart, and every comparison made
    /// (bytes received twice, windows fetched again) agreed. A sample, not a
    /// proof.
    SampleConsistent,
    /// Nothing tells versions apart, and the file came in one response.
    OneResponse,
    /// Nothing tells versions apart, and the check before publishing could
    /// not be made (`reason`: "busy", "cancelled", "connection", ...).
    /// Published as not verified.
    Unverified { reason: String },
}

impl FileConsistency {
    /// The engine's verdict, or `None` when it judged nothing.
    pub fn of(c: &voltget_core::session::Consistency) -> Option<Self> {
        use voltget_core::session::Consistency as C;
        Some(match c {
            C::DigestVerified => Self::DigestVerified,
            C::ValidatorHeld => Self::ValidatorConsistent,
            C::Sampled => Self::SampleConsistent,
            C::OneResponse => Self::OneResponse,
            C::Unverified(why) => Self::Unverified { reason: (*why).to_string() },
            C::NotJudged => return None,
        })
    }
}

/// A torrent's files, trackers and totals: what Properties shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentDetails {
    pub info_hash: String,
    /// Empty until a magnet link's metadata arrives.
    pub files: Vec<TorrentFileEntry>,
    /// Its trackers as they may be shown, every part that may carry a secret
    /// hidden (`voltget_torrent::share::masked`): a passkey never leaves the
    /// Core. An edit may send a hidden line back unchanged; the Core puts
    /// the address it stands for in its place.
    pub trackers: Vec<String>,
    /// Every file in the torrent, whether selected or not.
    pub total_bytes: u64,
    pub piece_length: u64,
    /// Sent to other peers, over the life of this download.
    pub uploaded_bytes: u64,
    /// Torrents go through a SOCKS5 proxy, so UDP trackers and the DHT are
    /// not used. Additive to contract 3.
    #[serde(default)]
    pub proxied: bool,
    /// The order its pieces are asked for in. Additive to contract 3.
    #[serde(default)]
    pub piece_mode: PieceMode,
    /// `trackers` are the user's, not the torrent's own. Additive to
    /// contract 3.
    #[serde(default)]
    pub custom_trackers: bool,
    /// Super seeding while it seeds, as chosen (BEP 16). Additive to
    /// contract 3.
    #[serde(default)]
    pub super_seeding: bool,
    /// Its own peer connections and upload slots at most, as chosen
    /// (`None`: only the limits shared by every torrent). Additive.
    #[serde(default)]
    pub max_connections: Option<u32>,
    #[serde(default)]
    pub max_uploads: Option<u32>,
    /// For each of `trackers`, in order: whether a SOCKS5 proxy can carry it
    /// (the engine's own rule: http or https; a UDP tracker is never sent
    /// through the proxy, so with one set it is not used). Additive (TD-18).
    #[serde(default)]
    pub trackers_proxyable: Vec<bool>,
    /// The swarm's traffic while the torrent runs, for diagnostics (Phase
    /// G): peers and seeds connected now, payload received over the
    /// torrent's life, and of that what was thrown away as redundant (pieces
    /// already had) or failed (bad hash). Zero once it stops. Additive.
    #[serde(default)]
    pub peers_connected: u32,
    #[serde(default)]
    pub seeds_connected: u32,
    #[serde(default)]
    pub wire_downloaded_bytes: u64,
    #[serde(default)]
    pub redundant_bytes: u64,
    #[serde(default)]
    pub failed_bytes: u64,
    /// Finished with every piece verified, and this could not be confirmed
    /// of it, in the engine's words; means something only while the download
    /// is Completed. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed: Option<String>,
}

/// The order a torrent asks for its pieces in. Additive to contract 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PieceMode {
    /// Rarest first: best for the whole swarm.
    #[default]
    Rarest,
    /// From the start onwards, so a file can be played while it arrives.
    Sequential,
    /// Each wanted file's first and last stretch before the rest.
    FirstLast,
}

/// One peer a running torrent is connected to, as the engine counts it.
/// Additive to contract 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentPeer {
    /// `ip:port`.
    pub address: String,
    /// What the peer says it runs, if it said.
    pub client: Option<String>,
    /// `tcp`, `utp` or `socks` (through the proxy).
    pub connection: Option<String>,
    /// Received from this peer, this session.
    pub downloaded_bytes: u64,
    /// Sent to this peer, this session.
    pub uploaded_bytes: u64,
    /// How much of the torrent the peer has, in millionths. Additive to
    /// contract 3, as are the fields below.
    #[serde(default)]
    pub progress_ppm: u32,
    /// It has the whole torrent.
    #[serde(default)]
    pub seed: bool,
    /// The connection is encrypted.
    #[serde(default)]
    pub encrypted: bool,
    /// It connected to us (rather than we to it).
    #[serde(default)]
    pub incoming: bool,
    /// It has sent nothing for a while although asked.
    #[serde(default)]
    pub snubbed: bool,
    /// How it was found: `tracker`, `dht`, `pex`, `lsd`, or `resume` (an
    /// address it was given: saved from before, or named by its link).
    #[serde(default)]
    pub found_via: Vec<String>,
    /// The adapter the connection goes over, by its name (never its
    /// address), when VoltGet knows it.
    #[serde(default)]
    pub adapter: Option<String>,
    /// Payload received from this peer per second now, as the engine
    /// measures it. `None` from a Core that did not report it. Additive to
    /// contract 3, as is `upload_bps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_bps: Option<u64>,
    /// Payload sent to this peer per second now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_bps: Option<u64>,
}

/// What a router said to one way of asking it to forward the torrent port.
/// Additive to contract 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapAnswer {
    /// `upnp` or `natpmp` (NAT-PMP / PCP).
    pub protocol: String,
    /// The external port it forwards, when it did.
    pub mapped_port: Option<u16>,
    /// Why not, when it did not (the router's or libtorrent's words).
    pub error: Option<String>,
}

/// The torrent engine's listening port and the router's answers about
/// forwarding it, while the engine runs. Additive to contract 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentPortStatus {
    pub listen_port: Option<u16>,
    /// The port asked for in the settings, when one is (it can differ from
    /// `listen_port` when it was taken and a free one was used instead).
    pub configured_port: Option<u16>,
    pub forwarding_requested: bool,
    pub answers: Vec<PortMapAnswer>,
}

/// Where a tracker stands with a running torrent. Additive to contract 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentTrackerState {
    NotContacted,
    Contacting,
    Working,
    Failing,
}

/// One tracker of a running torrent, as the engine last heard from it. Read
/// on demand for Properties, never stored. Additive to contract 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentTracker {
    /// The address as it may be shown: every part that may carry a secret
    /// (a passkey, a login, a token) hidden, exactly as in
    /// [`TorrentDetails::trackers`]. The address itself never leaves the Core.
    pub url: String,
    /// The address carries something that may be a secret. Additive.
    #[serde(default)]
    pub secret: bool,
    pub tier: u8,
    pub state: TorrentTrackerState,
    /// What it last said (its failure reason, or a warning), addresses
    /// taken out. Text from the tracker, in its own language.
    pub message: Option<String>,
    /// Seconds until the next announce, when one is scheduled.
    pub next_announce_secs: Option<u64>,
    /// Seeds and other peers it reported, when it did.
    pub seeds: Option<u32>,
    pub peers: Option<u32>,
}

/// A run of a torrent's pieces in its piece map, counted by state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentPieceCell {
    pub verified: u32,
    pub downloading: u32,
    pub missing: u32,
    pub unavailable: u32,
    pub skipped: u32,
}

/// A torrent's pieces at a glance (at most 1 024 cells, in order) and why it
/// may be stuck. Additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentPieceMap {
    pub pieces: u32,
    pub cells: Vec<TorrentPieceCell>,
    pub totals: TorrentPieceCell,
    pub availability_min: Option<u32>,
    pub availability_mean_x100: Option<u32>,
    /// Why it cannot finish with the peers it has now, when it cannot.
    pub stuck: Option<String>,
}

/// What a torrent can count on to finish, and VoltGet's reading of it.
/// Additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentHealth {
    pub verdict: HealthVerdict,
    pub seeds_connected: u32,
    pub peers_connected: u32,
    /// Copies of the torrent among the connected peers, in thousandths.
    pub distributed_copies_milli: u32,
    pub missing_pieces: u32,
    /// Missing pieces no connected peer has.
    pub unavailable_pieces: u32,
    /// What its trackers report (not seen by VoltGet itself).
    pub reported_seeds: Option<u32>,
    pub reported_peers: Option<u32>,
}

/// The rule (docs/TORRENT.md, "Health"):
/// * `complete`: nothing missing;
/// * `available`: every missing piece is on a connected peer;
/// * `partial`: some are on no connected peer, but its trackers report seeds;
/// * `stalled`: some are on no connected peer, and no tracker reports a seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthVerdict {
    Complete,
    Available,
    Partial,
    Stalled,
}

impl HealthVerdict {
    pub fn of(missing: u32, unavailable: u32, reported_seeds: Option<u32>) -> Self {
        if missing == 0 {
            Self::Complete
        } else if unavailable == 0 {
            Self::Available
        } else if reported_seeds.unwrap_or(0) > 0 {
            Self::Partial
        } else {
            Self::Stalled
        }
    }
}

/// How much a torrent's file matters, against its other files. Skip is not
/// downloaded at all; the others are all downloaded, the higher first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilePriority {
    Skip,
    Low,
    #[default]
    Normal,
    High,
    Max,
}

impl FilePriority {
    /// libtorrent's level for it.
    pub fn level(self) -> u8 {
        match self {
            Self::Skip => 0,
            Self::Low => 1,
            Self::Normal => 4,
            Self::High => 6,
            Self::Max => 7,
        }
    }
}

/// One file inside a torrent, and whether the user wants it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFileEntry {
    /// The torrent's own index for it, which is how it is selected.
    pub index: usize,
    /// Relative path inside the torrent, with `/` between components.
    pub path: String,
    pub length: u64,
    pub selected: bool,
    /// Its priority (Skip exactly when not selected).
    #[serde(default)]
    pub priority: FilePriority,
    /// Verified bytes of this file so far.
    pub downloaded_bytes: u64,
    /// The torrent's own path for it, when the user renamed it (`path` is
    /// where it is now). Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_path: Option<String>,
}

/// One second of a download's throughput, as the engine measured it: the
/// total useful speed and each adapter's. See [`DownloadDetails::throughput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThroughputPoint {
    pub at_unix_ms: u64,
    pub speed_bps: u64,
    #[serde(default)]
    pub links: Vec<LinkRate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRate {
    pub interface_id: u32,
    pub speed_bps: u64,
}

/// One adapter's share of a specific download.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterfaceContribution {
    pub interface_id: u32,
    pub interface_name: String,
    /// Bytes this adapter committed to disk for this download.
    pub bytes: u64,
    pub speed_bps: u64,
    /// Bytes this adapter read from the network for this attempt, kept or
    /// not: what a data quota counts. 0 where the engine does not measure
    /// it (a torrent, a stream). Additive.
    #[serde(default)]
    pub received_bytes: u64,
}

/// Progress event payload. Emitted on a cadence, never per chunk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub id: DownloadId,
    pub state: DownloadState,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub eta_seconds: Option<u64>,
    pub multi_link_active: bool,
    pub per_interface: Vec<InterfaceContribution>,
    #[serde(default)]
    pub volt_boost: Option<VoltBoostTelemetry>,
    /// For a streamed download: segments done out of the total. A stream's
    /// size is unknown until its last segment arrives, so this is its honest
    /// progress; `total_bytes` is only an estimate from it.
    #[serde(default)]
    pub segments: Option<SegmentProgress>,
    /// See [`DownloadSummary::retrying`].
    #[serde(default)]
    pub retrying: bool,
    /// For a torrent: the same facts its row carries in the summary, so a
    /// shell that follows progress events never has to re-read the list.
    /// Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentSummary>,
    /// The same, for a debrid-assisted download. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debrid: Option<DebridSummary>,
    /// Extraction's own progress, so a shell following events sees it move
    /// without re-reading the list. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveSummary>,
    /// The malware scan's state, for the same reason. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanSummary>,
    /// Its exports to cloud destinations, each with its own state and
    /// progress; never part of the download's. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<crate::cloud::ExportSummary>,
    /// The source's presentation as it is now: a network refreshing or
    /// verifying its link shows here as it happens. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::source_view::SourcePresentation>,
    /// Where the file is on disk and being written, in slices
    /// (`voltget_core::telemetry::RangeMap`). Absent for a stream or a file
    /// of unknown length. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_map: Option<Vec<u8>>,
    /// Set for a live stream being captured, or captured: what it holds.
    /// While it is capturing `total_bytes` is `None`: a live stream has no
    /// size to reach. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentProgress {
    pub done: u64,
    pub total: u64,
}

/// How a download is accelerated.
///
/// `Automatic` is how VoltGet downloads — Volt Boost is the technology behind
/// it, not a mode the user switches on. It measures and chooses the number of
/// connections, the byte ranges and the adapters, anywhere from one
/// connection up to [`GlobalSettings::max_connections_per_download`].
///
/// `SingleConnection` is an advanced compatibility choice: one connection on
/// one adapter, fetching the file as a single range — what a browser does.
/// It keeps resume, validation and every durability guarantee; it gives up
/// segmentation, extra connections and other adapters. It exists for servers
/// that object to parallel requests and for troubleshooting.
///
/// Stores and requests written before contract 3 said `auto` / `off`; both
/// still read, as `automatic` / `single_connection`, so an earlier explicit
/// "off" keeps meaning one connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Acceleration {
    #[default]
    #[serde(alias = "auto")]
    Automatic,
    #[serde(alias = "off")]
    SingleConnection,
}

/// Whether metered adapters (a phone's tether, a cellular modem, Wi-Fi Windows
/// marks as metered) may carry part of a download alongside unmetered ones.
///
/// This is about *acceleration*: when a metered adapter is the only usable
/// one, the download goes through it whatever this says, exactly as any other
/// application's would. What this governs is whether VoltGet adds a metered
/// link to spend the user's data allowance on speed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeteredPolicy {
    /// Leave metered adapters out, and flag the download
    /// ([`DownloadSummary::metered_available`]) so the user can allow one for
    /// that download.
    #[default]
    Ask,
    /// Never add a metered adapter.
    Never,
    /// Treat metered adapters like any other.
    Always,
}

/// What Volt Boost is doing right now, stated from measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoltBoostState {
    /// The user asked for a single connection for this download.
    #[serde(alias = "off")]
    SingleConnection,
    /// The server cannot be downloaded in segments.
    Unavailable,
    /// Adaptive, and one connection on one adapter is what pays right now:
    /// a small file, or an origin that gets no faster with more.
    Standby,
    /// More than one connection or adapter is carrying the download now.
    Active,
}

/// One adapter's live contribution.
///
/// `useful_bps` is **current throughput**: bytes committed to disk per second
/// over the last interval. It is not the adapter's capacity or the router's
/// speed, and a UI must not label it as either.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoltBoostInterface {
    pub interface_id: u32,
    /// The operating system's name for the adapter, e.g. `Ethernet`, `Wi-Fi`.
    pub name: String,
    /// `ethernet`, `wifi`, `mobile`, ...
    pub kind: String,
    /// Source address this adapter's connections are bound to.
    pub local_ip: Option<String>,
    pub connections: usize,
    pub useful_bps: u64,
    /// `warming`, `healthy`, `degraded`, `offline`, `recovering`, `excluded`.
    #[serde(default)]
    pub state: String,
    /// Connections Volt Boost allows this link now.
    #[serde(default)]
    pub target_connections: usize,
    /// Bytes this link contributed to the file.
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub errors: u64,
    /// Times it went offline and its work moved to the other links.
    #[serde(default)]
    pub failovers: u64,
    /// Times it came back, or was let back in.
    #[serde(default)]
    pub rejoins: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Why the link is out, while it is: `refused` (the server turned this
    /// network away: 401, 403, or a redirect away from the file),
    /// `connection_failed`, `no_ranges`, or `unavailable`. What the progress
    /// window says beside a benched adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The HTTP status of that failure, when it was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    /// Which link it downloads from, when not the download's own: its own
    /// being fetched (`refreshing`), checked (`verifying`), in use (`own`),
    /// or not to be had (`failed`, why in `failure`). Never the link itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Truthful Volt Boost telemetry for the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoltBoostTelemetry {
    pub mode: Acceleration,
    pub state: VoltBoostState,
    /// Requests in flight now, across all adapters.
    pub active_connections: usize,
    /// Byte ranges currently assigned.
    pub active_segments: usize,
    /// Adapters that committed bytes in the last interval.
    pub active_interfaces: usize,
    /// The download's current speed: useful bytes over the last three
    /// seconds, the same number as `DownloadProgress::speed_bps`.
    pub useful_bps: u64,
    pub interfaces: Vec<VoltBoostInterface>,
    /// Short, factual explanation when not `Active`.
    pub reason: Option<String>,
    /// Connections the controller allows now, across adapters.
    #[serde(default)]
    pub target_connections: usize,
    /// Bytes read from the network over the same three seconds, kept or not.
    #[serde(default)]
    pub wire_bps: u64,
    /// What this attempt has cost on the wire (see `WireTraffic`).
    #[serde(default)]
    pub wire: WireTraffic,
    /// Volt Boost's most recent change to the connection level, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_change: Option<VoltBoostChange>,
    /// The sockets under the requests, which are not the same thing:
    /// `active_connections` counts requests in flight (over HTTP/2 several
    /// share one socket); this counts sockets. `None` before the engine's
    /// first reading, and for a transfer whose sockets the engine does not
    /// count (a single stream, FTP): shown as "—", never as 0. Additive to
    /// contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<VoltBoostTransport>,
    /// Each request in flight, one row per segment, in file order and at
    /// most 256 (RC2 issue 10). Only while a window asked for them
    /// (`VoltGetCore::set_request_rows`) and only on progress events: empty
    /// otherwise, and never kept in the download's details. Additive to
    /// contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<VoltBoostRequest>,
}

/// One request in flight: the segment one connection is fetching. Numbers
/// and the protocol's name only; no address, host, path or query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoltBoostRequest {
    /// The network carrying it, as `VoltBoostInterface::interface_id`.
    pub interface_id: u32,
    /// Its segment of the file: where it starts, and where it ends now.
    pub range_start: u64,
    pub range_end: u64,
    /// Bytes written from `range_start` on.
    pub received_bytes: u64,
    /// Its own useful rate, bytes/sec; `None` until measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_bps: Option<u64>,
    /// `http/1.1`, `h2` or `h3`; `None` until a response for it came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<String>,
    /// Since the segment was given out, and since it last delivered bytes.
    pub age_ms: u64,
    pub idle_ms: u64,
}

/// Connections as the transport sees them, for one download.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoltBoostTransport {
    /// Sockets open now, streaming or warm.
    pub open: u64,
    /// Of those, open and idle: kept so the level can rise again without a
    /// new handshake.
    pub warm: u64,
}

/// One change of a link's connection level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoltBoostChange {
    pub from: usize,
    pub to: usize,
    /// `probe` (trying a level), `no_gain` (a higher level bought nothing),
    /// `loss` (a level cost throughput), `throttled` (429/503/Retry-After),
    /// `errors`, `disk_pressure`, `little_remaining`, `budget`.
    pub reason: String,
    /// How long before this reading.
    pub ago_ms: u64,
}

/// A transfer's traffic beyond the useful bytes, for expert diagnostics.
///
/// Payload bytes only (no HTTP headers, TLS or TCP), except `network_bytes`.
/// `useful / received` is the transfer's efficiency.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireTraffic {
    /// Bytes this attempt committed to the file.
    pub useful_bytes: u64,
    /// Bytes it read from the network.
    pub received_bytes: u64,
    /// Read and not kept: another connection had already written them.
    pub redundant_bytes: u64,
    /// Bytes origins sent that were never read, because a response was cut
    /// short (a split lease, a connection stood down), in part estimated.
    pub abandoned_estimate_bytes: u64,
    /// Everything the attempt took from the network, at its sockets: what
    /// data quotas count.
    #[serde(default)]
    pub network_bytes: u64,
    /// Of `network_bytes`, estimated: on its way when a connection closed.
    /// The rest is measured.
    #[serde(default)]
    pub network_estimated_bytes: u64,
    /// Leases split so an idle connection could share one.
    pub lease_splits: u64,
    /// Work taken over from a stalled or silent connection.
    pub tail_steals: u64,
}

/// An adapter, as offered to the user for selection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterfaceStatus {
    pub id: u32,
    pub name: String,
    pub description: String,
    /// `ethernet`, `wifi`, `mobile`, `vpn`, `virtual`, `tunnel`, `loopback`, `other`.
    pub kind: String,
    pub is_up: bool,
    /// Whether the engine can actually send through it.
    pub usable: bool,
    /// Whether it belongs in a bonding set by default. VPN and virtual adapters
    /// are excluded because they usually ride on a physical adapter, so pairing
    /// them with it double-counts one pipe.
    pub eligible_by_default: bool,
    /// Whether Options › Networks offers it: a Wi-Fi, Ethernet or cellular
    /// link of its own, not a Bluetooth, virtual, VPN, tunnel or other
    /// pseudo-adapter (`NetInterface::multiwan_eligible`).
    #[serde(default = "yes")]
    pub multiwan_eligible: bool,
    pub ipv4: Vec<String>,
    pub ipv6: Vec<String>,
    /// Human-readable explanation when `usable` is false.
    pub unusable_reason: Option<String>,
    /// `unmetered`, `likely_metered`, or `unknown`.
    pub metered: String,
    pub link_speed_bps: Option<u64>,
}

/// Which adapters a download may use.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InterfacePolicy {
    /// Explicit selection. Empty means "the default-eligible set".
    pub allowed: Vec<u32>,
    /// Refuse adapters flagged as metered, whatever the selection says — even
    /// when one is the only adapter, in which case the download fails rather
    /// than touch it. Stricter than [`MeteredPolicy::Never`], which still lets
    /// a download through its only adapter. A stored `true` in the global
    /// default loads as `MeteredPolicy::Never` as well.
    pub exclude_metered: bool,
    /// Never use these adapters, whatever else says so. The global list and a
    /// download's own list both apply. A running download stops using an
    /// adapter the moment it is excluded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<u32>,
    /// Use this adapter and no other: no second link joins, and if it is not
    /// available the download waits or fails and says so, rather than use
    /// another. Per download only; a default cannot pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<u32>,
}

/// Limits and behaviour for one download.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DownloadPolicy {
    /// Per-download cap in bytes per second. `None` means unlimited.
    pub limit_bps: Option<u64>,
    /// A torrent's own upload cap in bytes per second; `None` follows the
    /// global upload limit. Only torrents upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_limit_bps: Option<u64>,
    pub interfaces: InterfacePolicy,
    /// Demand a strong validator before reusing progress across a restart.
    /// Defaults to on; turning it off risks splicing two file versions.
    pub strict_resume: Option<bool>,
    /// Acceleration for this download. `None` follows the global setting,
    /// which is `Automatic` unless the user chose otherwise.
    #[serde(default, alias = "volt_boost")]
    pub acceleration: Option<Acceleration>,
    /// The user's answer, for this download, to [`MeteredPolicy::Ask`]:
    /// `Some(true)` lets metered adapters join it. `None`: not asked, or not
    /// answered. Ignored under `Never` and `Always`.
    #[serde(default)]
    pub use_metered: Option<bool>,
    /// How this download reaches its source. `None` follows the global
    /// setting, which is `Auto` when a debrid account is connected and in
    /// use, and `Native` otherwise. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<DownloadRoute>,
}

/// How a download reaches what it is downloading.
///
/// This is a route, not a protocol: a debrid-assisted download is still an
/// HTTP download by VoltGet's own engine, with the same queue, destination,
/// speed limit and resume. What changes is who VoltGet asks for the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadRoute {
    /// VoltGet decides: the debrid account when it serves this source and is
    /// in use, the direct path otherwise. Never a surprise, because a debrid
    /// account is only ever used once the user has connected one and turned
    /// it on.
    #[default]
    Auto,
    /// Straight to the source, whatever is configured.
    Native,
    /// Through the connected debrid account. A source it does not serve
    /// fails and says so rather than quietly going direct: a user who chose
    /// this chose it for a reason.
    Debrid,
}

/// Where a download would be saved; see `VoltGetCore::preview_destination`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationPreview {
    pub folder: String,
    pub file_name: String,
    /// The requested name was taken, so this one is numbered.
    pub renamed: bool,
    pub category: String,
}

/// What a browser sent with a link, for the Add Download window's probe
/// (GUI-006): the probe asks as the download will, so a signed-in link's
/// name and size are the file's. Sealed and scoped to the link's origin as
/// a download's are; `Debug` never shows the cookie.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeContext {
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

impl std::fmt::Debug for ProbeContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeContext")
            .field("referrer", &self.referrer.as_ref().map(|_| "<omitted>"))
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

/// What one probe of a URL learned, for the Add Download window. Nothing is
/// created or written; see `VoltGetCore::probe_url`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeInfo {
    /// After redirects.
    pub final_url: String,
    /// Sanitised: what the file would be called if the user does not rename it.
    pub file_name: String,
    /// `None` when the origin does not say.
    pub size: Option<u64>,
    pub content_type: Option<String>,
    /// Whether the origin serves byte ranges, i.e. can be accelerated and resumed.
    pub range_capable: bool,
    /// The category the Core would file it under.
    pub category: String,
}

/// Everything needed to create a download.
///
/// `Debug` is written by hand so the cookie never reaches a log line.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateDownloadRequest {
    pub url: String,
    /// Directory to write into. The file name is taken from the request or the
    /// origin.
    pub destination_dir: String,
    /// The name to save as, overriding everything the origin says.
    ///
    /// Leave it unset to let the Core choose: `Content-Disposition` if the
    /// origin sends a usable one, otherwise the URL path. Set it and it wins —
    /// an origin must not be able to rename a file the user has already named.
    ///
    /// Sanitised either way; it can never contain a path.
    pub file_name: Option<String>,
    /// Expected SHA-256. Checked before the download is reported complete.
    pub expected_sha256: Option<String>,
    /// Cookie header value. Sent only to the origin it was scoped to.
    pub cookie: Option<String>,
    pub referer: Option<String>,
    pub policy: DownloadPolicy,
    /// Begin immediately rather than sitting in `Queued`.
    pub start_immediately: bool,
    /// Where the request came from. `None` means the user, in VoltGet.
    #[serde(default)]
    pub source: Option<DownloadSource>,
    /// The user started this one themselves in VoltGet's own window (Download
    /// in Add Download, Add Batch's start, a site they set for quick
    /// download), though a web page chose its address (`source`). Only for
    /// the rules at creation: their own Start is a choice no rule undoes.
    /// Never stored, and it widens nothing a `source` narrows.
    #[serde(skip)]
    pub started_by_user: bool,
    /// Makes creation idempotent: a second request with the same key returns
    /// the download the first one created instead of making another. Browser
    /// handoffs use the extension's handoff id, so a retry after any crash
    /// can never duplicate a download.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Keep the download from starting until the user decides. Only
    /// [`crate::VoltGetCore::release_hold`] clears it.
    #[serde(default)]
    pub hold: Option<DownloadHold>,
    /// Set for streamed media; `None` for a plain file.
    #[serde(default)]
    pub media: Option<MediaRequest>,
    /// Set for a torrent; `None` for everything else. The `url` of a torrent
    /// request is its magnet link, which is also what a `.torrent` file's
    /// download is given, so every row has a source that can be copied.
    #[serde(default)]
    pub torrent: Option<TorrentRequest>,
    /// The queue to add to. `None`: the main queue.
    #[serde(default)]
    pub queue: Option<crate::queues::QueueId>,
    /// A category the user chose. `None`: detected from the name and MIME type.
    #[serde(default)]
    pub category: Option<String>,
    /// The MIME type a browser reported, used only to pick a category.
    #[serde(default)]
    pub mime_hint: Option<String>,
    /// Normal when absent. Persisted with the job.
    #[serde(default)]
    pub priority: Priority,
    /// A user name and password for this download's site, answered to its
    /// Basic or Digest challenge. Sealed before the job is written down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<LoginRequest>,
    /// An `Authorization` value set for this download (a bearer token),
    /// sent only to its origin. Sealed before the job is written down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    /// The User-Agent to send instead of VoltGet's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// Tags to give it. Rules may add more. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// The size a browser reported, used only by rules. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_hint: Option<u64>,
    /// A checksum to verify the finished file against, in any of the
    /// supported algorithms (`expected_sha256` is the older, SHA-256-only
    /// way to say the same). Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<ChecksumSpec>,
    /// Other addresses holding the same file. Used only when their identity
    /// can be shown to match (`sources`). Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
    /// Custom headers, sent only to this download's origin. Headers VoltGet
    /// sets itself are refused. Sealed before the job is written down.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    /// Cloud exports to make once it completes (a rule's, or the caller's).
    /// Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<crate::cloud::ExportRequest>,
    /// A file in a connected Nextcloud or WebDAV account (the File
    /// Explorer): which account, and which file. Its password is never in
    /// the request: the download's `Authorization` is made from the
    /// account's sealed credentials each time it starts. Boxed: few
    /// downloads have one, and every record carries the field. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_file: Option<Box<crate::cloud_explorer::CloudFileSource>>,
    /// What the browser saw succeed, when the browser extension handed this
    /// download over. Memory only: never serialised (so never in the job
    /// store, a backup or an API response), not shown by `Debug`, and gone
    /// at the next restart. See [`BrowserEvidenceSlot`].
    #[serde(skip)]
    pub browser_evidence: BrowserEvidenceSlot,
    /// An AI agent added it (`automation`): agents may follow and steer it.
    /// Set by the Core only. Additive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
}

/// Browser evidence carried with a request, in memory only (see
/// `voltget_core::source::BrowserEvidence`). It is never part of what a
/// request *is*: two requests that differ only in it are the same request.
#[derive(Clone, Default)]
pub struct BrowserEvidenceSlot(pub Option<BrowserEvidence>);

/// The evidence types, for callers at this boundary (the browser bridge)
/// that do not depend on the engine themselves.
pub use voltget_core::source::{BrowserEvidence, EvidenceMethod, Relation as EvidenceRelation};

impl PartialEq for BrowserEvidenceSlot {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A user name and password. `Debug` never shows the password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest").field("username", &self.username).field("password", &"<redacted>").finish()
    }
}

/// A saved site login, as Settings shows it: never the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteLoginSummary {
    /// `scheme://host[:port]`.
    pub origin: String,
    pub username: String,
}

/// Quality for a streamed download: `best`, `p2160` … `p360`, `audio`, `mp3`.
pub use voltget_media::Quality as MediaQuality;

/// What kind of media a download is, when it is not a plain file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    /// An HLS playlist or DASH manifest, downloaded segment by segment.
    Stream,
    /// A video site's page, which needs a resolver to find the stream.
    Page,
    /// A Windows Media stream (`mms://`, `mmsh://`, `mmst://`), recorded by
    /// FFmpeg into an ASF file.
    Mms,
    /// A media file at a plain address (an `.mp4`, `.webm`, `.m4a`),
    /// downloaded by the file engine and then, when asked, turned into its
    /// original audio (copied) or an MP3 (encoded). Video Intelligence V1.
    File,
}

/// MP3 encoding presets: `high` (LAME VBR V0, ~245 kbit/s), `standard`
/// (VBR V2, ~190 kbit/s, the default), `compact` (CBR 128 kbit/s).
pub use voltget_media::choices::Mp3Preset;

/// Exactly which of a source's formats a download takes, chosen from a
/// [`MediaAnalysis`]. Site media: the extractor's format ids. A stream:
/// `v<n>` / `a<n>`, the probe's video and audio entries by position.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MediaSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_format: Option<String>,
}

/// Where chosen subtitles go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleMode {
    /// A `.vtt`/`.srt` file beside the video, named `<video>.<lang>.<ext>`.
    #[default]
    Sidecar,
    /// Inside the video file (MKV: WebVTT/SRT; MP4: timed text), and the
    /// sidecar too.
    Embed,
}

impl SubtitleMode {
    pub fn is_sidecar(&self) -> bool {
        *self == SubtitleMode::Sidecar
    }
}

/// The file a streamed download becomes. Every choice copies the streams as
/// they were delivered; none re-encodes (only MP3, a quality, does).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaContainer {
    /// MP4 (or M4A for audio) when the streams fit it and FFmpeg is set up —
    /// an HLS transport stream becomes an `.mp4` — otherwise as delivered.
    /// Never fails for want of a container.
    #[default]
    Auto,
    /// As delivered: one track is published untouched, two are combined into
    /// the container their codecs fit.
    Original,
    /// MP4, or M4A for audio only. Needs FFmpeg; refused if the streams do not
    /// fit MP4 without re-encoding.
    Mp4,
    /// Matroska, which holds any codec. Needs FFmpeg.
    Mkv,
}

impl MediaContainer {
    pub fn is_auto(&self) -> bool {
        *self == MediaContainer::Auto
    }

    /// Choosing it needs FFmpeg whatever the stream turns out to be.
    pub fn needs_ffmpeg(self) -> bool {
        matches!(self, MediaContainer::Mp4 | MediaContainer::Mkv)
    }
}

/// A streamed-media download: fetch what the manifest describes, at a quality.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRequest {
    pub kind: MediaKind,
    pub quality: MediaQuality,
    /// The file it becomes. Ignored for an MMS recording (an ASF file) and
    /// for MP3.
    #[serde(default, skip_serializing_if = "MediaContainer::is_auto")]
    pub container: MediaContainer,
    /// The audio language wanted, as a language tag (`de`, `pt-BR`), for a
    /// stream that offers several. A track tagged exactly so wins over one
    /// whose language merely matches (`pt` for `pt-BR`); when none matches,
    /// the stream's usual choice is kept. A stream (HLS or DASH) only.
    /// Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_language: Option<String>,
    /// Exactly which formats (Video Intelligence V1). Absent: the quality
    /// decides, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<MediaSelection>,
    /// For the MP3 quality: which preset (absent: standard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mp3_preset: Option<Mp3Preset>,
    /// Subtitle languages to take, as the source keys them (`en`, `ar`,
    /// `en-orig`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitles: Vec<String>,
    #[serde(default, skip_serializing_if = "SubtitleMode::is_sidecar")]
    pub subtitle_mode: SubtitleMode,
    /// The title the user saw (the site's metadata or the page title), for
    /// the file name when the user did not name the file. Sanitised by the
    /// Core; never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_hint: Option<String>,
    /// Disk space the planned download needs at its peak (F18), from its
    /// analysis. Checked against the destination's volume (where its parts
    /// are staged too) before anything is fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_needed: Option<u64>,
}

impl MediaRequest {
    /// The same, saved as its source has it (`MediaContainer::Original`):
    /// what a download gets when nobody was asked for a file type.
    pub fn as_delivered(kind: MediaKind, quality: MediaQuality) -> MediaRequest {
        MediaRequest { container: MediaContainer::Original, ..MediaRequest::new(kind, quality) }
    }

    pub fn new(kind: MediaKind, quality: MediaQuality) -> MediaRequest {
        MediaRequest {
            kind,
            quality,
            container: MediaContainer::Auto,
            audio_language: None,
            selection: None,
            mp3_preset: None,
            subtitles: Vec::new(),
            subtitle_mode: SubtitleMode::Sidecar,
            title_hint: None,
            space_needed: None,
        }
    }

    /// A language tag as BCP 47 writes one: a language of 2 to 8 letters,
    /// then subtags of 1 to 8 letters or digits, joined by `-`; 35
    /// characters at most.
    pub(crate) fn is_language_tag(tag: &str) -> bool {
        let mut parts = tag.split('-');
        let first_ok = parts.next().is_some_and(|l| (2..=8).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphabetic()));
        tag.len() <= 35 && first_ok && parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
    }
}

/// How a media download's file was made from what the server delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaOperation {
    /// Published as delivered.
    Kept,
    /// One track copied into another container (an HLS `.ts` into `.mp4`).
    Remuxed,
    /// Separate video and audio tracks copied into one file.
    Muxed,
    /// Re-encoded: only when asked for (MP3).
    Encoded,
}

/// What a stream is, read from its manifest before anything is downloaded
/// (`VoltGetCore::probe_stream`, MP3 Phase J request 1): what it is made
/// of, whether it is live, how it is protected, what can be chosen, and
/// whether VoltGet would download it. Additive to contract 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamProbe {
    pub format: StreamFormat,
    pub presentation: StreamPresentation,
    pub protection: StreamProtection,
    /// The DRM key systems the manifest names, sorted, when protected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_systems: Vec<StreamKeySystem>,
    /// The video heights offered, highest first, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heights: Vec<u32>,
    /// The audio tracks' languages as the manifest tags them, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_languages: Vec<String>,
    /// The subtitle tracks' languages, the same way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitle_languages: Vec<String>,
    /// How long it plays, when the manifest says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    /// A download of it would be planned now (for an HLS multivariant
    /// playlist: its tracks can be chosen; their playlists come next).
    pub downloadable: bool,
    /// Why not, when not: exactly the error a download would fail with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<DownloadError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamFormat {
    /// An HLS multivariant ("master") playlist.
    HlsMaster,
    /// An HLS media playlist.
    HlsMedia,
    Dash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamPresentation {
    /// Complete.
    Vod,
    /// Still growing; what has been published stays.
    Event,
    /// A sliding live window.
    Live,
    /// An HLS multivariant playlist does not say; its media playlists do.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamProtection {
    Clear,
    /// Whole-segment AES-128 with its key at an address: ordinary HLS,
    /// decrypted with the key the playlist points to.
    Aes128,
    /// Protected for a licensed player: refused, never bypassed.
    Drm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKeySystem {
    Widevine,
    PlayReady,
    FairPlay,
    ClearKey,
    SampleAes,
    CommonEncryption,
    Other,
}

/// What a finished media download is, for the details view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaOutput {
    /// The delivered track containers, by extension (`ts`, `mp4+m4a`).
    pub source: String,
    /// The published file's container, by extension.
    pub container: String,
    pub operation: MediaOperation,
    /// Subtitle files written beside it (file names), Video Intelligence V1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitles: Vec<String>,
    /// What the output was checked for and found (codecs, duration,
    /// language), Video Intelligence V1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<MediaVerification>,
}

impl MediaOutput {
    pub fn new(source: impl Into<String>, container: impl Into<String>, operation: MediaOperation) -> MediaOutput {
        MediaOutput { source: source.into(), container: container.into(), operation, subtitles: Vec::new(), verified: None }
    }
}

/// What VoltGet found when it checked a finished media file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaVerification {
    /// The container format ffprobe read (`mov,mp4,m4a,3gp,3g2,mj2`, `mp3`).
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Milliseconds the file plays.
    pub duration_ms: u64,
    /// Milliseconds the source said it plays, when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_ms: Option<u64>,
    /// The audio track's language tag in the file, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_language: Option<String>,
    /// MP3 only: MPEG audio frames counted by VoltGet's own reader.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mp3_frames: Option<u64>,
    /// Decoded from start to end without an error.
    pub decoded: bool,
}

// ── Video Intelligence: analysis (contract `media_v2`) ───────────────────

/// Longest page title (and title hint) the Core keeps, in characters.
pub const MAX_MEDIA_TITLE_CHARS: usize = 400;

/// One choice of an analysis, as a confirmation shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaChoiceSummary {
    pub label: String,
    pub size_bytes: Option<u64>,
    pub size_exact: bool,
    /// Peak disk space it needs while it downloads and finishes.
    pub disk_bytes: Option<u64>,
}

/// What the browser saw on a page, for [`MediaAnalysis`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MediaAnalyzeRequest {
    /// The page the user is on.
    pub page_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
    /// Media the browser saw the page load, newest first.
    #[serde(default)]
    pub candidates: Vec<MediaCandidate>,
    /// `Cookie` header value for the page's own origin (validated and
    /// scoped by the bridge), used only for this analysis and its download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// From a private window: nothing of it is written to disk.
    #[serde(default)]
    pub private: bool,
    /// The browser's display name, for the download's source record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    /// The tab's own address when `page_url` is an embedded player's frame:
    /// sent as the referer an embedded player expects (feature `media_embedder`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedder_url: Option<String>,
    /// Who asks: a paired browser profile, or an automation client. An
    /// analysis is shared with, and its choices taken from, the same owner
    /// only. Set by VoltGet's own front ends, never by what they relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Which player it is about (the browser's tab, frame and video), opaque:
    /// two players never share an analysis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Read it again, even if the same was read a moment ago.
    #[serde(default)]
    pub fresh: bool,
    /// How long the player says its video is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Other players may have loaded some of the candidates: one of another
    /// length than `duration_ms` is not this player's.
    #[serde(default)]
    pub several: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaCandidate {
    pub url: String,
    pub kind: MediaCandidateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Its own `Cookie` value (for a CDN origin other than the page's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaCandidateKind {
    Hls,
    Dash,
    Video,
    Audio,
}

/// What VoltGet found a page's media to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaAnalysisState {
    /// Choices are ready.
    Ready,
    /// A live stream: recording is offered.
    Live,
    /// Protected by DRM: nothing is offered.
    Protected,
    /// Nothing VoltGet can download (no supported source, site not supported).
    Unsupported,
    /// The source refused or is gone (sign-in, removed, expired, geo).
    Unavailable,
    /// Analysis failed for another reason (`reason`).
    Error,
}

/// One subtitle track a source offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSubtitleOption {
    /// The source's key, sent back to choose it (`en`, `ar`, `en-orig`).
    pub key: String,
    /// Its language tag (`en`), for display names.
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Machine-made captions.
    pub automatic: bool,
    /// File formats VoltGet can save it as (`vtt`, `srt`).
    pub formats: Vec<String>,
}

/// A download of the same media already in VoltGet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingMedia {
    pub download_id: u64,
    pub state: DownloadState,
    /// The finished file, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

/// The answer to an analysis: every real choice, and nothing else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaAnalysis {
    /// Refers to this analysis for 15 minutes; the addresses behind it never
    /// leave the Core.
    pub analysis_id: String,
    pub state: MediaAnalysisState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    /// `native` (VoltGet read the manifest or file itself) or `site` (the
    /// site-aware extractor did).
    pub engine: String,
    /// Video choices, best first; one is `recommended`.
    #[serde(default)]
    pub video: Vec<serde_json::Value>,
    /// Audio choices: original per language, then MP3 presets.
    #[serde(default)]
    pub audio: Vec<serde_json::Value>,
    /// Audio languages that exist, as tagged.
    #[serde(default)]
    pub audio_languages: Vec<String>,
    #[serde(default)]
    pub subtitles: Vec<MediaSubtitleOption>,
    /// Why `state` is not `ready`, in words a person can act on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The approved FFmpeg can run (merging, MP3).
    pub can_process: bool,
    /// Downloads of this same media already in VoltGet.
    #[serde(default)]
    pub existing: Vec<ExistingMedia>,
    /// Why `state` is not `ready`, as a stable word the browser can say in
    /// its own language: `protected`, `sign_in`, `region`, `refused`,
    /// `expired`, `gone`, `timed_out`, `network`, `server_busy`,
    /// `helper_missing`, `not_readable`, `unsupported`, `no_video`, `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// These choices can be taken now; more may follow under the same id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
}

/// What finishing a media download is doing (`CoreEvent::MediaPhase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaPhase {
    Merging,
    Converting,
    Verifying,
}

/// The person's choice from a [`MediaAnalysis`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MediaChoice {
    /// The `id` of one of the analysis's video or audio choices.
    pub option_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_language: Option<String>,
    #[serde(default)]
    pub subtitles: Vec<String>,
    #[serde(default)]
    pub subtitle_mode: SubtitleMode,
    /// The file it becomes: one of the choice's `outputs`. `Auto` is what a
    /// client that shows no outputs gets.
    #[serde(default, skip_serializing_if = "MediaContainer::is_auto")]
    pub container: MediaContainer,
    /// Where to save; absent: the default folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_dir: Option<String>,
    /// The name without extension; absent: from the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Start now (true) or add paused.
    #[serde(default = "yes")]
    pub start: bool,
}

/// A torrent download: a magnet link, or the bytes of a `.torrent` file.
///
/// A magnet arrives without a file list, and the swarm is asked for one when
/// the download starts. A `.torrent` file has it already, so the user can
/// choose files before anything is fetched — which is the only real
/// difference between the two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentRequest {
    /// The bytes of a `.torrent` file, when that is what the user gave us.
    /// The Core keeps them, so a restart never has to ask the swarm again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_file: Option<Vec<u8>>,
    /// File indices to download. `None` means every file, which is also what
    /// a magnet link means until its metadata arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<usize>>,
}

/// A debrid account, as the Settings page shows it.
///
/// Never the token: that is sealed with the OS secret store and does not
/// appear in settings, in a snapshot, in an event or in a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebridSettings {
    pub provider: DebridProvider,
    /// A token is stored for this provider.
    pub connected: bool,
    /// The user has turned the account on for downloads. Connecting is not
    /// enough: nothing spends a paid account until this is set.
    pub enabled: bool,
    /// What the last successful check found. `None` until one succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<DebridAccount>,
    /// What this provider can do. Read by the UI instead of its identity.
    pub capabilities: DebridCapabilities,
    /// Hosters the provider says it serves. Zero when the list has not been
    /// fetched yet, which is not the same as "none".
    #[serde(default)]
    pub host_count: u32,
    /// The provider refused the account while it was being used. Nothing is
    /// routed through it until the user reconnects or verifies it.
    /// Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<DebridAttention>,
}

/// What is wrong with an account the provider refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebridAttention {
    /// The token was rejected: revoked, expired, or changed.
    TokenRejected,
    /// The account is not allowed to do this: usually its subscription ended.
    NotPermitted,
}

/// Which service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebridProvider {
    RealDebrid,
}

/// What a provider offers. A UI that branched on the provider's name would
/// be wrong the day a second one arrives; it reads this instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DebridCapabilities {
    pub unrestrict_links: bool,
    pub torrents: bool,
    /// Can be asked whether a torrent is already held, before submitting it.
    pub cached_lookup: bool,
    pub file_selection: bool,
    pub host_list: bool,
}

/// The account behind a connected provider: enough to recognise it, and no
/// more of it than that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebridAccount {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub kind: DebridAccountKind,
    /// When the subscription runs out, in Unix seconds, when the service says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<i64>,
    /// When VoltGet last confirmed this with the provider.
    pub checked_at_unix: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebridAccountKind {
    Premium,
    Free,
    #[default]
    Unknown,
}

/// What a debrid-assisted row shows that an ordinary download has no
/// equivalent of. Rides on every progress event, so it stays small.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebridSummary {
    pub provider: DebridProvider,
    pub phase: DebridPhase,
    /// How far the provider has got with its own work, in tenths of a
    /// percent. Present only while it is doing any. **Never** mixed with the
    /// download's own bytes: the two measure different things.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_progress_permille: Option<u16>,
    /// The provider already had this torrent, so no remote fetch was needed.
    #[serde(default)]
    pub cached: bool,
}

/// Where a debrid-assisted download is.
///
/// The remote phases are the provider's work; `Downloading` onwards is
/// VoltGet's own, and from there the usual progress means what it always
/// means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebridPhase {
    /// Handing the source to the provider.
    #[default]
    Submitting,
    /// The provider is working out what is in it.
    FetchingMetadata,
    /// The provider is fetching it. This is the phase that can take a while,
    /// and the one that does not hold a local download slot.
    PreparingRemotely,
    /// Asking the provider for links to what it now holds.
    Resolving,
    /// VoltGet is downloading it, as it downloads anything.
    Downloading,
    Complete,
}

/// A debrid-assisted download's own details: what Properties shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebridDetails {
    pub provider: DebridProvider,
    pub phase: DebridPhase,
    /// The hoster the source belongs to, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The provider's own id for the remote task, for a support request.
    /// Not a secret; it is useless without the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
    pub cached: bool,
    /// The account really did the work. False on a download that merely
    /// considered it — see [`DebridDetails::note`] — which is an ordinary
    /// download in every other respect.
    #[serde(default)]
    pub used: bool,
    /// Files of a debrid torrent, in the same shape a native torrent
    /// reports, so one Files tab serves both.
    #[serde(default)]
    pub files: Vec<TorrentFileEntry>,
    /// Why this download is doing what it is doing, when that needs saying —
    /// most often that the provider could not help and VoltGet went direct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<DebridNote>,
}

/// A fixed reason, so the UI can say it in the user's language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebridNote {
    /// The provider does not serve this source, and Auto went direct.
    HostNotSupported,
    /// The provider could not be reached or refused, and Auto went direct.
    ResolutionFailed,
    /// The link the provider gave had expired and a fresh one was fetched.
    LinkRenewed,
    /// The account needs attention (see `DebridAttention`), and Auto went
    /// direct.
    AccountNeedsAttention,
}

/// Why a download is waiting for the user before it may start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadHold {
    /// A download from the browser over plain HTTP, from a site the user has
    /// not trusted. The browser would have warned; VoltGet asks instead.
    InsecureConnection,
}

/// Who asked for a download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSource {
    pub kind: DownloadSourceKind,
    /// Display name of the browser, e.g. `Brave`.
    pub browser: Option<String>,
    /// Started in a private/incognito window. Cookies for private downloads
    /// are held in memory only and never written to the job store.
    pub private: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadSourceKind {
    /// The browser's own download, handed over.
    BrowserHandoff,
    /// Sent from the extension: context menu, popup, grabber.
    BrowserAdd,
    /// From a file: an export or another account's backup. Trusted no more
    /// than an address from a web page.
    Imported,
    /// Named by a document VoltGet read for the user (a Metalink file or
    /// address): the document chose the address, not the user. Trusted no
    /// more than an address from a web page.
    Document,
    /// Read from the clipboard (Add's pre-fill, the clipboard monitor, its
    /// toast) or from a file dropped on VoltGet (a link list, an Internet
    /// shortcut), and not edited since: whoever wrote that text chose the
    /// address, a web page that set the clipboard included. Trusted no more
    /// than an address from a web page (SEC-03; audit run 3, F7).
    Clipboard,
}

impl std::fmt::Debug for CreateDownloadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateDownloadRequest")
            .field("url", &"<omitted>")
            .field("destination_dir", &self.destination_dir)
            .field("file_name", &self.file_name)
            .field("expected_sha256", &self.expected_sha256)
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("referer", &self.referer.as_ref().map(|_| "<omitted>"))
            .field("policy", &self.policy)
            .field("start_immediately", &self.start_immediately)
            .field("source", &self.source)
            .field("idempotency_key", &self.idempotency_key)
            .field("hold", &self.hold)
            .field("media", &self.media)
            .field("queue", &self.queue)
            .field("category", &self.category)
            .field("login", &self.login.as_ref().map(|_| "<redacted>"))
            .field("authorization", &self.authorization.as_ref().map(|_| "<redacted>"))
            .field("user_agent", &self.user_agent)
            .field("headers", &self.headers.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .finish()
    }
}

impl CreateDownloadRequest {
    pub fn new(url: impl Into<String>, destination_dir: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            destination_dir: destination_dir.into(),
            file_name: None,
            expected_sha256: None,
            cookie: None,
            referer: None,
            policy: DownloadPolicy::default(),
            start_immediately: true,
            source: None,
            started_by_user: false,
            idempotency_key: None,
            hold: None,
            media: None,
            torrent: None,
            queue: None,
            category: None,
            mime_hint: None,
            priority: Priority::Normal,
            login: None,
            authorization: None,
            user_agent: None,
            tags: Vec::new(),
            size_hint: None,
            checksum: None,
            mirrors: Vec::new(),
            headers: Vec::new(),
            exports: Vec::new(),
            cloud_file: None,
            browser_evidence: BrowserEvidenceSlot::default(),
            agent: false,
        }
    }
}

/// A failure, in terms the UI can act on.
///
/// The engine's internal error taxonomy is richer than this; it is collapsed
/// here into categories that imply different *user-facing* affordances. There
/// is no point showing a user the difference between a TLS alert and a reset
/// socket — both mean "retry might work".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadError {
    pub kind: DownloadErrorKind,
    /// What went wrong, exactly: the stable code the UI reads to say it in
    /// the user's language. `kind` is the broad category (and decides the
    /// fallback sentence); `code` is the specific failure. Additive to
    /// contract 3: older records read as `unspecified`.
    #[serde(default)]
    pub code: ErrorCode,
    /// Technical detail, in English, for a tooltip or a support request.
    /// Never the sentence the user reads, and never contains cookies,
    /// tokens, credentials or signed URLs (every URL is cut to its host).
    pub message: String,
    /// Whether offering the user a Retry button makes sense.
    pub retryable: bool,
    /// How long the origin asked VoltGet to wait before trying again
    /// (`Retry-After`), when it did. A retry is never made sooner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    /// Set when the failure is VoltGet protecting the user: a redirect from
    /// HTTPS to HTTP, a link pointing into this computer, content that is
    /// not what it claims, malware. Absent for an ordinary failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<SecurityLevel>,
}

/// How much a failure matters for the user's safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityLevel {
    /// VoltGet refused something unsafe; nothing harmful arrived.
    Warning,
    /// Something harmful was identified.
    Critical,
}

/// Every specific failure a download can end in, as a stable code.
///
/// Codes are part of the contract with the UI and with stored job records:
/// a code is never renamed or reused for something else. A new failure gets
/// a new code; one no longer produced stays, so an old record still reads.
/// The frontend maps each to a sentence (`app/errors.ts`), and a test fails
/// the build when a code here has no sentence there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Not classified further than its kind.
    #[default]
    Unspecified,
    Cancelled,
    Internal,
    // ── the request ──
    InvalidUrl,
    UnsupportedScheme,
    // ── HTTP ──
    HttpUnauthorized,
    HttpForbidden,
    HttpNotFound,
    HttpGone,
    HttpRejected,
    HttpRangeNotSatisfiable,
    HttpServerError,
    HttpThrottled,
    HttpProtocol,
    // ── FTP ──
    FtpNotLoggedIn,
    // ── the network ──
    DnsFailed,
    Timeout,
    Stalled,
    TlsFailed,
    ConnectionFailed,
    NoAdapter,
    // ── the proxy ──
    ProxyAuthRejected,
    ProxyFailed,
    // ── safety ──
    InsecureRedirect,
    BlockedDestination,
    // ── the file ──
    ResourceChanged,
    IntegrityMismatch,
    StorageFailed,
    ResumeUnusable,
    // ── torrents ──
    TorrentInvalid,
    TorrentUnsafePath,
    TorrentNoPeers,
    /// Through the SOCKS5 proxy the torrent has no way to find peers (its
    /// trackers use UDP). A setting, not the network.
    TorrentProxyNoDiscovery,
    /// With Multi-WAN the torrent has no way to find peers (no tracker; that
    /// session uses no DHT). A setting, not the network.
    TorrentMultiWanNoDiscovery,
    TorrentEngineFailed,
    TorrentAlreadyAdded,
    /// A tracker or web seed address of this torrent carried a secret (a
    /// passkey, a login, a signed link) that could not be kept sealed: it
    /// does not run without it; its link or `.torrent` is needed again.
    TorrentSecretUnavailable,
    // ── debrid ──
    DebridNotConnected,
    DebridTokenRejected,
    DebridNotPermitted,
    DebridUnsupportedHost,
    DebridHostUnavailable,
    DebridRateLimited,
    DebridActiveLimit,
    DebridRefused,
    DebridUnreachable,
    DebridMalformed,
    DebridUnsupported,
    DebridSourceInvalid,
    DebridNoSources,
    DebridMalware,
    DebridContentRefused,
    DebridRemoteError,
    DebridTaskGone,
    DebridStalled,
    DebridFileMismatch,
    DebridLinkExpired,
    // ── streams and helpers (HLS, DASH, MMS, pages) ──
    MediaUnsupported,
    /// The exact quality or format chosen is not offered any more. Another
    /// one is never taken in its place: it is chosen again.
    MediaChoiceGone,
    /// The stream is protected for a licensed player (DRM): VoltGet does
    /// not get around that, and trying again changes nothing.
    MediaDrmProtected,
    MediaNoAudioTrack,
    MediaUnsafeUrl,
    MediaManifestInvalid,
    MediaHelperMissing,
    MediaHelperRejected,
    MediaHelperFailed,
    MediaExtractionFailed,
    MediaNotPlayable,
    MediaMixedContent,
    /// A live stream ended, stalled or failed before VoltGet had kept any of
    /// it: there is no file.
    MediaLiveNothingCaptured,
    MediaNotAStream,
    /// An installed provider could not resolve the address (B4).
    ProviderFailed,
    /// The address led to a page, and no link on it could be taken safely
    /// as the file: none served one, or several did and nothing told them
    /// apart. VoltGet refused to guess.
    SourceUnresolved,
    /// The address, or the page it led to, asks for a sign-in. VoltGet uses
    /// only what the browser handed over, and bypasses nothing.
    SourceSignInRequired,
    /// The address led to something only a browser gets through: a page
    /// that needs its own script, a human check, a form, or a link that has
    /// expired. VoltGet does none of those; started from the browser, the
    /// download comes with what the browser saw (MP3 Phase H, R4).
    SourceNeedsBrowser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadErrorKind {
    /// DNS, connect, TLS, reset — transient network trouble.
    Network,
    /// The origin refused: 4xx other than auth.
    Rejected,
    /// 401/403, or a missing or expired cookie.
    AuthRequired,
    /// The file changed on the origin while downloading.
    ResourceChanged,
    /// Disk full, permission denied, path invalid.
    Storage,
    /// Hash mismatch, or bytes missing at the end.
    Integrity,
    /// No adapter could be used.
    NoInterface,
    /// The URL is malformed or the scheme is unsupported.
    InvalidRequest,
    /// Valid, but VoltGet does not download this kind of media: live streams,
    /// DRM, and formats that would not play.
    Unsupported,
    /// Possible, but needs a helper that is not installed (FFmpeg, yt-dlp).
    NeedsHelper,
    Cancelled,
    /// Anything not otherwise classified.
    Internal,
}

impl DownloadError {
    pub fn new(kind: DownloadErrorKind, message: impl Into<String>) -> Self {
        // Storage is not retryable: a full disk or a refused folder needs the
        // user, and retrying it on a timer only fails again.
        let retryable = matches!(kind, DownloadErrorKind::Network | DownloadErrorKind::Internal);
        Self {
            kind,
            code: ErrorCode::Unspecified,
            message: message.into(),
            retryable,
            retry_after_secs: None,
            security: None,
        }
    }

    /// The same error with its specific code.
    pub fn code(mut self, code: ErrorCode) -> Self {
        self.code = code;
        self
    }

    /// The same error, marked as VoltGet protecting the user.
    pub fn security(mut self, level: SecurityLevel) -> Self {
        self.security = Some(level);
        self
    }

    /// The same error with retryability decided by its caller, who knows
    /// more than the kind does (an HTTP 503 is `Rejected` and retryable).
    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

/// What VoltGet is doing that installing an update would interrupt. Each
/// is paused or recorded as interrupted, and resumed, by a clean shutdown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWork {
    /// Ordinary downloads transferring.
    pub downloads: u32,
    /// Torrents VoltGet itself is transferring.
    pub torrents: u32,
    /// Downloads a debrid service is involved in.
    pub debrid: u32,
    pub extractions: u32,
    /// Malware scans waiting or running.
    pub scans: u32,
}

impl ActiveWork {
    pub fn is_idle(&self) -> bool {
        *self == Self::default()
    }
}

/// Downloads transferring at once across every queue, by default.
pub const DEFAULT_MAX_ACTIVE_DOWNLOADS: u32 = 8;
/// The most the global cap may be set to.
pub const MAX_ACTIVE_DOWNLOADS: u32 = 64;

/// The application-wide limit on downloads transferring at once, above each
/// queue's own. `None`: only the queues' limits apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActiveLimit(pub Option<u32>);

impl Default for ActiveLimit {
    fn default() -> Self {
        Self(Some(DEFAULT_MAX_ACTIVE_DOWNLOADS))
    }
}

/// What VoltGet does once every download has finished. Armed for one run:
/// after it happens it goes back to `None`, and it is never kept across a
/// restart, so an old "shut down" cannot surprise anyone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompletionAction {
    #[default]
    None,
    /// Close VoltGet.
    Exit,
    Sleep,
    Hibernate,
    Shutdown,
    /// Start a program: an `.exe` by its full path, with these arguments as
    /// they are — never through a shell.
    LaunchProgram { path: String, args: Vec<String> },
}

/// A site's own connection cap (IDM-REA feature 5; IDM's "max. connections
/// number for a server"): at most `max_connections` connections at once to
/// each of `site`'s servers, counted across every download that uses it. A
/// site is a host name — it and every host under it — or one address
/// (`hosts::HostPattern`); the most specific one that matches applies. It
/// only ever lowers what a download would open, and selects nothing else:
/// no route, proxy, credential or destination rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerLimit {
    pub site: String,
    pub max_connections: u32,
}

/// The most sites with a connection cap of their own.
pub const MAX_SERVER_LIMITS: usize = 64;

/// Global engine settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GlobalSettings {
    /// Cap on everything VoltGet downloads, bytes per second. `None` means
    /// unlimited. The download direction of the traffic policy; the name is
    /// kept so stores and shells from before directions keep working.
    pub global_limit_bps: Option<u64>,
    /// Cap on everything VoltGet uploads — torrents, downloading or
    /// seeding. `None` means unlimited.
    #[serde(default)]
    pub global_upload_limit_bps: Option<u64>,
    /// Default adapter policy for new downloads.
    pub default_interfaces: InterfacePolicy,
    /// The name of the adapter each interface number was last seen on.
    /// Windows' numbers are not stable (a re-plugged or re-enabled adapter
    /// may come back under another), so the adapter rules, kept by number,
    /// follow an adapter to its new number by this name (O-NET-D3a).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub adapter_names: std::collections::BTreeMap<u32, String>,
    /// Acceleration for downloads that do not choose. `Automatic` unless the
    /// user deliberately picked a single connection. Read from
    /// `volt_boost_default` in stores written before contract 3; settings
    /// older than Volt Boost load as `Automatic`.
    #[serde(default, alias = "volt_boost_default")]
    pub acceleration: Acceleration,
    /// Whether metered adapters may join downloads for speed. Defaults to
    /// asking.
    #[serde(default)]
    pub metered_networks: MeteredPolicy,
    /// Folder for downloads that do not name one. `None`: the system
    /// Downloads folder the shell passed in.
    #[serde(default)]
    pub download_dir: Option<String>,
    /// Put downloads without an explicit folder into their category's folder.
    #[serde(default)]
    pub category_folders: bool,
    /// A ceiling, never a target: the most connections one download may
    /// open, across all its adapters. Automatic acceleration measures and
    /// uses anywhere from 1 up to this; setting 32 does not open 32. `None`:
    /// the engine's own ceiling (64). Valid values are 1..=64.
    #[serde(default)]
    pub max_connections_per_download: Option<u32>,
    /// Sites with a connection cap of their own ([`ServerLimit`]), at most
    /// [`MAX_SERVER_LIMITS`]. Empty: every server is under the ceiling above
    /// alone, as before. Applies to downloads started afterwards. Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_limits: Vec<ServerLimit>,
    /// Use HTTP/3 where an HTTPS server offers it (`Alt-Svc`), falling back
    /// to TCP when QUIC does not get through; never through a proxy. Off
    /// unless turned on: measured, it is not faster than HTTP/2 here (see
    /// the development records, Phase D). Additive to contract 3.
    #[serde(default)]
    pub http3: bool,
    /// Start downloading while Add Download is open (RC2 issue 12): the
    /// file downloads at full speed into VoltGet's staging folder before
    /// Download Now, which then goes on from there; Cancel and Download Later
    /// delete what was staged. Off also means no part of a file is fetched
    /// ahead at all, not even the first few MiB.
    ///
    /// Round 93 (owner requirement 4): on for a new install, by the shell's
    /// first launch ([`VoltGetCore::predownload_first_run_default`]); the
    /// engine's own default stays off, and a stored value is always kept,
    /// so an update never turns it on for someone who has it off.
    #[serde(default)]
    pub predownload: bool,
    /// The user set [`Self::predownload`] themselves (Settings, or Turn off
    /// in Add Download): no default ever changes it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub predownload_chosen: bool,
    /// Proxy for downloads. `None`: direct. The password is never included
    /// here; see [`ProxySettings::has_password`].
    #[serde(default)]
    pub proxy: Option<ProxySettings>,
    /// The "Connect directly to" list while no proxy is set (GUI-078):
    /// turning the proxy off keeps the user's list here rather than deleting
    /// it, and the next proxy set takes it back. Never used to route anything
    /// (with no proxy every connection is direct already); empty while a
    /// proxy is set, whose own `bypass` is then the list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxy_bypass_kept: Vec<String>,
    /// The debrid account, when one has been configured. `None`: VoltGet
    /// downloads everything itself, which is also what happens when this is
    /// set and not enabled. The token is never here.
    #[serde(default)]
    pub debrid: Option<DebridSettings>,
    /// Archive handling. Present from the archive phase onwards; a settings
    /// blob written before it loads with the conservative defaults.
    #[serde(default)]
    pub archive: ArchiveSettings,
    /// Scanning finished downloads for malware. On unless turned off; a
    /// settings blob written before it loads with it on.
    #[serde(default)]
    pub scan: ScanSettings,
    /// Cloud Export: destinations (never their credentials), slots and
    /// upload speed. Additive to contract 3.
    #[serde(default)]
    pub cloud: crate::cloud::CloudSettings,
    /// Retrying downloads that failed for a reason that may pass. Settings
    /// from before retries load with the defaults: on, ten attempts.
    #[serde(default)]
    pub retry: RetryPolicy,
    /// Downloads transferring at once across every queue. Settings from
    /// before it load with the default.
    #[serde(default)]
    pub max_active_downloads: ActiveLimit,
    /// A folder the user chose that holds FFmpeg and yt-dlp. What runs from
    /// it must still be an approved build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helpers_dir: Option<String>,
    /// What a torrent does when it finishes. Settings from before load with
    /// "stop".
    #[serde(default)]
    pub seeding: SeedPolicy,
    /// How much of the event journal to keep. Additive to contract 3.
    #[serde(default)]
    pub journal: crate::journal::Retention,
    /// The local automation API (the named pipe the command line uses) is
    /// off. On by default: only this Windows user can reach it, and every
    /// request needs the token in VoltGet's own folder. Additive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_api_disabled: bool,
    /// AI agents and what they may do, and whether scripts may delete files
    /// (`automation`). Agents are off by default. Additive.
    #[serde(default, skip_serializing_if = "crate::automation::is_default_settings")]
    pub automation: crate::automation::AutomationSettings,
    /// Installed providers the user turned on, by id (B4). Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers_enabled: Vec<String>,
    /// Windows sign-in (`Negotiate`, `NTLM`) for sites that ask for it.
    /// Additive: settings from before it load with the default.
    #[serde(default)]
    pub windows_sign_in: WindowsSignIn,
    /// Ask the router, over UPnP, to forward the torrent listening port.
    /// Off by default: it changes the router's settings. Additive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub torrent_port_forwarding: bool,
    /// The port torrents listen on. `None`: a new free port each time the
    /// engine starts (the default: nothing ties one session to the next);
    /// set one to forward it on the router by hand. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_listen_port: Option<u16>,
    /// Torrent Multi-WAN: a torrent whose adapter policy allows two or more
    /// adapters runs over all of them at once, each connection pinned to one
    /// (builds with libtorrent only; docs/TORRENT-MULTIWAN.md). Off by
    /// default. Additive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub torrent_multi_wan: bool,
    /// Torrent peer connection encryption: allow (the default), prefer, or
    /// require. Additive.
    #[serde(default, skip_serializing_if = "is_allow")]
    pub torrent_encryption: TorrentEncryption,
    /// The torrent IP filter, when one is set: what it holds. The ranges
    /// themselves are kept beside the settings (`torrent-ipfilter.bin`).
    /// Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_ip_filter: Option<IpFilterInfo>,
    /// Torrent peer connections open at once over every torrent, and peers
    /// uploaded to at once (`None`: libtorrent's own, 200 and 8). Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_connections_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_upload_slots: Option<u32>,
    /// The alternative torrent speed: its limits, and when it applies (by
    /// hand or on a schedule). Torrents only. Additive.
    #[serde(default)]
    pub torrent_alt_speed: crate::speed_schedule::AltSpeed,
    /// A download speed limit by time of day (ENG-027), on the same
    /// schedule rules as the alternative torrent speed: while it applies,
    /// its `download_bps` (`None`: no limit) replaces `global_limit_bps`
    /// for HTTP downloads, and for torrents unless their own alternative
    /// speed applies. `upload_bps` is not used. Additive.
    #[serde(default)]
    pub limit_schedule: crate::speed_schedule::AltSpeed,
}

/// The alternative torrent speed as it stands: what was chosen, whether it
/// applies now, and when that next changes on its own (Unix seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentAltSpeedState {
    pub settings: crate::speed_schedule::AltSpeed,
    pub active: bool,
    pub next_change_unix: Option<i64>,
}

/// What a torrent IP filter holds. Additive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpFilterInfo {
    /// Blocked ranges after merging.
    pub ranges: u64,
    /// Lines of the list that gave a rule.
    pub rules: u64,
    /// Lines that could not be read.
    pub rejected: u64,
    pub updated_unix: u64,
}

fn is_allow(e: &TorrentEncryption) -> bool {
    *e == TorrentEncryption::Allow
}

/// Torrent peer connection encryption (BitTorrent's message stream
/// encryption). It hides what is exchanged from a casual observer of the
/// line; it is not anonymity. Additive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentEncryption {
    /// Encrypted or plain, whichever the peer prefers (every peer reachable).
    #[default]
    Allow,
    /// The encrypted stream whenever the peer can.
    Prefer,
    /// Encrypted only, in and out: a peer that cannot encrypt is never connected.
    Require,
}

impl From<TorrentEncryption> for voltget_torrent::engine::Encryption {
    fn from(e: TorrentEncryption) -> Self {
        match e {
            TorrentEncryption::Allow => Self::Allow,
            TorrentEncryption::Prefer => Self::Prefer,
            TorrentEncryption::Require => Self::Require,
        }
    }
}

impl From<voltget_torrent::engine::Encryption> for TorrentEncryption {
    fn from(e: voltget_torrent::engine::Encryption) -> Self {
        use voltget_torrent::engine::Encryption as E;
        match e {
            E::Allow => Self::Allow,
            E::Prefer => Self::Prefer,
            E::Require => Self::Require,
        }
    }
}

/// When VoltGet answers a site's Windows sign-in (`Negotiate`, `NTLM`)
/// with the Windows logon of the user running it, without asking.
///
/// A login the user gave for a download or saved for its site is always
/// answered this way when the site asks for Windows sign-in: the user chose
/// to give that site those credentials. The logon of the user running
/// VoltGet is offered only to intranet sites (as Windows' own Intranet zone
/// does) and to sites listed here: sending it to any server that asks would
/// hand every web page a way to collect sign-in attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsSignIn {
    /// Intranet sites: a name without dots (`fileserver`), `localhost`, or a
    /// loopback address, for an address the user gave (not one a web page
    /// chose). A LAN address or `.local` name goes under `sites` (SEC-03).
    #[serde(default = "yes")]
    pub intranet: bool,
    /// Also these sites, by host name; `*.corp.example` is that domain and
    /// every name under it. Lower case, at most 64.
    #[serde(default)]
    pub sites: Vec<String>,
}

impl Default for WindowsSignIn {
    fn default() -> Self {
        Self { intranet: true, sites: Vec::new() }
    }
}

/// Whether a media helper can run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperStatus {
    /// Found, an approved build, and it answered.
    Ready,
    /// Not found where VoltGet looks.
    #[default]
    Missing,
    /// Found, but not an approved build (another version, or changed).
    NotApproved,
    /// Found, but could not be checked.
    Unusable,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperState {
    pub status: HelperStatus,
    #[serde(default)]
    pub version: Option<String>,
    /// Why it cannot run, when it cannot.
    #[serde(default)]
    pub detail: Option<String>,
}

/// The media helpers and what VoltGet can do with them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaHelpers {
    /// The folder the user chose, if any.
    pub folder: Option<String>,
    /// FFmpeg with ffprobe: combining tracks, MP3, MMS, checking media.
    pub ffmpeg: HelperState,
    /// yt-dlp: video-site pages.
    pub yt_dlp: HelperState,
    /// The builds VoltGet accepts, as `name version`, to say what to install.
    #[serde(default)]
    pub accepted: Vec<String>,
}

/// How VoltGet retries a download that failed for a reason that may pass: the
/// network, a timeout, a server error, a rate limit. Never one the user has to
/// fix — a missing file, a refused login, a full disk, a security refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub enabled: bool,
    /// Attempts after the first failure before VoltGet gives up and says so.
    /// An attempt that made progress starts the count again.
    pub max_attempts: u32,
    /// Keep retrying without a limit (a queue left to run overnight).
    #[serde(default)]
    pub indefinite: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy { enabled: true, max_attempts: 10, indefinite: false }
    }
}

/// A download waiting to try again, as a row shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrySummary {
    /// Which retry comes next: 1 for the first.
    pub attempt: u32,
    /// When it will be tried, in milliseconds since 1970. `None` while it
    /// waits for the network rather than for a time.
    pub next_at_unix_ms: Option<u64>,
}

// ─── Malware scan ────────────────────────────────────────────────────────
//
// A post-download facet like extraction, and kept apart from it and from
// the download: a row that is `Completed` with a scan `Scanning` is finished
// downloading and still being checked, and nothing is ever "101%". VoltGet
// asks a scanner already on the machine; it has no signatures of its own,
// and `Clean` means only that the scanner reported no threat.

/// How far a download's malware scan has got, and what it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanState {
    /// Waiting for the scanner (one scan runs at a time).
    #[default]
    Queued,
    Scanning,
    /// The scanner reported no threat in this scan. Not "safe".
    Clean,
    /// The scanner reported a threat.
    Threat,
    /// The scan did not produce a verdict; `fault` says why. Never clean.
    Failed,
    /// Scanning is on, but there is no scanner to ask.
    Unavailable,
    /// Stopped: scanning was turned off, or the user stopped it.
    Cancelled,
    /// VoltGet closed while it was waiting or running.
    Interrupted,
    /// The file changed after it was scanned; the old result no longer
    /// applies to it.
    Changed,
}

impl ScanState {
    /// Waiting or running.
    pub fn is_active(self) -> bool {
        matches!(self, ScanState::Queued | ScanState::Scanning)
    }
}

/// Why a scan did not produce a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanFaultCode {
    AccessDenied,
    /// The file was not there to scan, and no scanner reported removing it.
    Missing,
    ProcessFailed,
    Timeout,
    Unknown,
}

/// A download's malware scan, as the shell shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScanSummary {
    pub state: ScanState,
    /// The scanner that gave the result ("Microsoft Defender").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanner: Option<String>,
    /// The threat's family name, when the scanner gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threat: Option<String>,
    /// The scanner (or the system's real-time protection) already removed
    /// or quarantined the file.
    #[serde(default)]
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<ScanFaultCode>,
    /// The scan of the files an archive was extracted to, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extracted: Option<ScanState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_at_unix: Option<u64>,
}

fn yes() -> bool {
    true
}

/// Scanning settings, and which scanner VoltGet found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanSettings {
    /// Also scan every download with Microsoft Defender (or the user's own
    /// scanner) when it completes. **Off by default** (owner decision,
    /// perf/v2-speed-recovery): an on-demand scan of an archive held the
    /// finished file for 72-322 s on this machine, while Windows' own
    /// real-time protection, which this never touches, already checks
    /// every file as it is written. On only when the user turns it on.
    #[serde(default)]
    pub enabled: bool,
    /// The user turned `enabled` on or off themselves. Stores written before
    /// scanning became opt-in always carried `enabled: true` (the old
    /// default), so a stored `true` without this mark is not a choice and
    /// loads as off. Never sent by the renderer; set by `set_scan_settings`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled_chosen: bool,
    /// Also scan what an archive is extracted to.
    #[serde(default = "yes")]
    pub scan_extracted: bool,
    /// The scanner found, and whether it can be used now. Read-only: filled
    /// in when settings are read, never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanner_name: Option<String>,
    #[serde(default)]
    pub scanner_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanner_problem: Option<String>,
    /// The user's own command-line scanner, used instead of the one found
    /// (ENG-077). Set only through `set_scan_engine`, which checks it;
    /// `set_scan_settings` keeps the one already chosen. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_scanner: Option<voltget_scan::custom::CustomScannerConfig>,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self { enabled: false, enabled_chosen: false, scan_extracted: true, scanner_name: None, scanner_available: false, scanner_problem: None, custom_scanner: None }
    }
}

/// Whether VoltGet's own Open may open a finished download now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenGate {
    /// Nothing stands in the way: no threat reported, or scanning not in use.
    Allowed,
    /// A scan is waiting or running: opening now would race it.
    Scanning,
    /// The scanner reported a threat. VoltGet does not open it.
    Threat,
    /// No verdict (the scan failed, was interrupted, or the file changed
    /// since): the user decides.
    Decide,
}

// ─── Archives ────────────────────────────────────────────────────────────
//
// Extraction is a post-download operation, and the contract says so: it is a
// second facet beside `torrent` and `debrid`, never a download state. A row
// whose download is `Completed` and whose archive is `Extracting` is exactly
// what it looks like — finished downloading, still working — and no number
// from one side is ever added to the other.

/// When VoltGet extracts an archive it has just finished downloading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchivePolicy {
    /// Never. Archives are still recognised, so a download can be extracted
    /// by hand, but nothing happens on its own.
    Off,
    /// Recognise it and wait. The default: finishing a download must never
    /// write files the user did not ask for.
    #[default]
    Ask,
    /// Extract every archive as soon as its download completes.
    Auto,
}

/// What to do about a file that is already where an entry would go.
///
/// The folder-level answer comes first and does most of the work: VoltGet
/// extracts into a folder it has just made, numbered past anything already
/// there the way a second download of the same name is numbered. These
/// decide the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveConflict {
    /// Keep both, numbering the new one.
    #[default]
    Rename,
    /// Keep what is there.
    Skip,
    /// Replace it.
    Overwrite,
}

/// How far extraction has got. Mirrors `voltget_archive::ExtractionState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveState {
    /// Recognised. Nothing has been read or written.
    #[default]
    Pending,
    Inspecting,
    /// Needs a password VoltGet does not have.
    WaitingForPassword,
    Extracting,
    Cancelling,
    Complete,
    Failed,
    Cancelled,
    /// VoltGet closed while this was extracting. Nothing reached the user's
    /// folder, and it can be started again.
    Interrupted,
}

impl ArchiveState {
    pub fn is_active(self) -> bool {
        matches!(self, ArchiveState::Inspecting | ArchiveState::Extracting | ArchiveState::Cancelling)
    }

    /// Whether starting it is the thing to offer.
    pub fn can_start(self) -> bool {
        matches!(
            self,
            ArchiveState::Pending | ArchiveState::Failed | ArchiveState::Cancelled | ArchiveState::Interrupted | ArchiveState::WaitingForPassword
        )
    }
}

/// Why extraction stopped, as a code the UI turns into a sentence.
///
/// A code rather than a message: the sentence the user reads is theirs, in
/// their language, and an English string from a console tool is not one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFaultCode {
    /// No 7-Zip, or the one found may not be used.
    Unavailable,
    NotAnArchive,
    Corrupt,
    PasswordRequired,
    WrongPassword,
    MissingVolume,
    /// An entry that would have been written somewhere it may not go.
    UnsafeEntry,
    TooLarge,
    TooManyEntries,
    /// It expands far enough past its own size to be a bomb rather than an
    /// archive.
    Suspicious,
    NotEnoughSpace,
    AccessDenied,
    OutputConflict,
    /// VoltGet closed while it was running.
    Interrupted,
    Unknown,
}

/// A failure, with the numbers its sentence needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveFault {
    pub code: ArchiveFaultCode,
    /// `expands_to`, `needed`, `found` or the ratio, depending on the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<u64>,
    /// The bound `value` went past, where there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// A missing volume's name, or an entry's refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ArchiveFault {
    pub fn new(code: ArchiveFaultCode) -> Self {
        Self { code, value: None, limit: None, detail: None }
    }
}

/// One logical archive found in a download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveTaskInfo {
    /// The first volume's file name. Never a full path.
    pub name: String,
    /// `ZIP`, `7z`, `RAR` … the format's own name, untranslated.
    pub format: String,
    /// How many files on disk this one archive is made of.
    pub volumes: usize,
    /// What it will write, once it has been read. `None` before that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// It needs a password.
    #[serde(default)]
    pub encrypted: bool,
    /// Where its contents went. Set once it succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default)]
    pub done: bool,
}

/// What a row shows about extraction. Additive to contract 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveSummary {
    pub state: ArchiveState,
    /// How far the whole extraction has got, in thousandths. Never mixed
    /// with the download's own bytes — it is a second number about a second
    /// operation, and the UI draws it as one.
    #[serde(default)]
    pub permille: u16,
    /// How many archives were found, so a row can say "1 of 3".
    pub tasks: u32,
    /// Which one is being worked on, from 1.
    pub current: u32,
}

/// What Properties shows about extraction. Additive to contract 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveDetails {
    pub state: ArchiveState,
    #[serde(default)]
    pub permille: u16,
    pub tasks: Vec<ArchiveTaskInfo>,
    /// Index into `tasks`.
    pub current: usize,
    /// Where the last successful task put its contents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<ArchiveFault>,
    /// 7-Zip's own last words, for the diagnostic line only. Never the
    /// sentence the user is shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_detail: Option<String>,
}

/// The archive-handling settings, and what VoltGet found to run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ArchiveSettings {
    pub policy: ArchivePolicy,
    pub conflict: ArchiveConflict,
    /// Delete an archive's files after it has been extracted successfully.
    /// Off, and only ever on because the user turned it on.
    #[serde(default)]
    pub delete_after: bool,
    /// How many extractions may run at once. 1 by default: extraction is
    /// disk-bound, and two at a time on one disk is slower than one after
    /// the other, not faster.
    #[serde(default)]
    pub concurrency: u8,
    /// The 7-Zip the user pointed VoltGet at (`7z.exe`), used instead of
    /// searching. `None`: VoltGet looks in the usual places. Set only through
    /// `set_archive_engine_path`, which checks it first. Additive to
    /// contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_engine: Option<String>,
    /// Where the extraction engine is and what version it is, or why there
    /// is none. Read-only: VoltGet finds it (or checks the one the user
    /// chose); nothing sets these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_problem: Option<String>,
}

/// Proxy kinds VoltGet speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyKind {
    /// An HTTP proxy; HTTPS and HTTP downloads both tunnel with CONNECT.
    Http,
    /// An HTTP proxy reached over TLS (`https://` proxy, ENG-053): its
    /// certificate is checked, and CONNECT and the sign-in are encrypted.
    Https,
    /// SOCKS5, with host names resolved by the proxy.
    Socks5,
    /// SOCKS4a (SOCKS4 for an IPv4 address): names resolved by the proxy,
    /// IPv4 only, a user id but no password.
    Socks4,
    /// Whatever Windows is set to — a proxy, a PAC script, or proxy
    /// auto-discovery — asked of WinHTTP for each download. Host and port are
    /// not used.
    System,
}

/// What Windows' own proxy settings say, for importing them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsProxyImport {
    /// "Automatically detect settings" is on.
    pub auto_detect: bool,
    /// A proxy auto-config script is set.
    pub auto_config_url: Option<String>,
    /// The fixed proxy for HTTPS, when one is set.
    pub kind: Option<ProxyKind>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub bypass: Vec<String>,
    /// Why the system's setting could not be imported (Linux: a PAC or
    /// WPAD setting, a SOCKS5 or https:// proxy, KDE's reversed list, or
    /// settings that could not be read). `None` on Windows.
    #[serde(default)]
    pub unsupported: Option<String>,
}

/// What Volt Boost has learned, in numbers only: never which sites.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoltBoostMemory {
    /// Origins-and-link-kinds with a remembered starting level.
    pub remembered: usize,
}

/// What testing the proxy found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyTest {
    pub ok: bool,
    /// The proxy used, `host:port`, or `None` when the connection was direct.
    pub via: Option<String>,
    pub millis: u64,
    /// Why it failed; never contains the proxy password.
    pub message: Option<String>,
}

/// A configured proxy, as shown and persisted. The password is kept sealed
/// in the job store, never in this struct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxySettings {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub has_password: bool,
    /// Hosts reached directly, not through the proxy: names, `.suffix`,
    /// `*.wildcard`, IP addresses and ranges, `<local>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bypass: Vec<String>,
    /// The user allowed this proxy to be answered with their Windows sign-in
    /// (NTLM, Negotiate) when it asks and no account is set (ENG-052). Only
    /// for an HTTP proxy the user entered; never for "follow Windows".
    #[serde(default)]
    pub windows_sign_in: bool,
    /// The user allowed plain-HTTP requests to go to this proxy as they are
    /// (absolute-form GET) when it refuses to tunnel to port 80 (ENG-053).
    /// The proxy then sees the address, path and headers of plain-HTTP
    /// requests; HTTPS is never sent this way. HTTP and HTTPS proxies only.
    #[serde(default)]
    pub plain_http_via_get: bool,
}

/// A proxy as the user submits it. `password: None` keeps the stored one
/// when the host, port and user name are unchanged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyInput {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// See [`ProxySettings::windows_sign_in`].
    #[serde(default)]
    pub windows_sign_in: bool,
    /// See [`ProxySettings::plain_http_via_get`].
    #[serde(default)]
    pub plain_http_via_get: bool,
}

impl std::fmt::Debug for ProxyInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyInput")
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username.as_ref().map(|_| "<set>"))
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("windows_sign_in", &self.windows_sign_in)
            .field("plain_http_via_get", &self.plain_http_via_get)
            .finish()
    }
}

/// Files that stayed when their download was removed with its files
/// ([`crate::CoreEvent::FilesKept`]). Additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesKept {
    pub id: DownloadId,
    /// The download's name.
    pub name: String,
    /// The folder they are in.
    pub folder: String,
    /// How many of its files were deleted.
    pub deleted: u32,
    /// The first of those that stayed; `kept_total` counts them all.
    pub kept: Vec<KeptFile>,
    pub kept_total: u32,
    /// Files of the download's own could not be deleted, so it stays in the
    /// list: removing it again tries again.
    pub still_listed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptFile {
    pub path: String,
    pub reason: KeptReason,
}

/// Why a file stayed when its download was removed with its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptReason {
    /// The user's own files, shared from where they are.
    YourOwn,
    /// Not this record's any more: a newer version of its watch took its
    /// place, or the record came with another computer's backup.
    NotThisDownloads,
    /// Downloaded before VoltGet recorded which files are its own, or it
    /// could not be recorded: nothing shows that it is still the same file.
    NotRecorded,
    /// Another file is at its name now.
    Replaced,
    /// The name, or a folder on the way to it, leads to somewhere else.
    Link,
    /// Another program has it open.
    InUse,
    /// It could not be deleted.
    Failed,
    /// The download's folder, which holds other files than the download's.
    OtherFiles,
}

impl KeptReason {
    /// Whether deleting it again later may work.
    pub fn may_pass(self) -> bool {
        matches!(self, KeptReason::InUse | KeptReason::Failed)
    }

    /// A stable word for the journal, the same as on the wire.
    pub fn code(self) -> &'static str {
        match self {
            KeptReason::YourOwn => "your_own",
            KeptReason::NotThisDownloads => "not_this_downloads",
            KeptReason::NotRecorded => "not_recorded",
            KeptReason::Replaced => "replaced",
            KeptReason::Link => "link",
            KeptReason::InUse => "in_use",
            KeptReason::Failed => "failed",
            KeptReason::OtherFiles => "other_files",
        }
    }
}

/// A complete picture of engine state.
///
/// The UI requests this at startup and whenever it suspects it has missed
/// events. React state is a cache; this is the authority.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreSnapshot {
    pub contract_version: u32,
    pub downloads: Vec<DownloadSummary>,
    pub interfaces: Vec<InterfaceStatus>,
    pub settings: GlobalSettings,
    pub aggregate_speed_bps: u64,
    #[serde(default)]
    pub queues: Vec<crate::queues::Queue>,
    #[serde(default)]
    pub schedule: Vec<ScheduleRuleView>,
    #[serde(default)]
    pub categories: Vec<crate::categories::Category>,
    /// The folder downloads go to when they do not name one.
    #[serde(default)]
    pub default_download_dir: String,
    /// What is armed for when every download has finished.
    #[serde(default)]
    pub completion_action: CompletionAction,
    /// The media helpers, once checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_helpers: Option<MediaHelpers>,
    /// The list of downloads cannot be written to disk now, and why
    /// ([`crate::CoreEvent::StoreFailing`]). Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_failing: Option<String>,
    /// Where torrents got to cannot be written to disk now, and why
    /// ([`crate::CoreEvent::TorrentResumeFailing`]). Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_resume_failing: Option<String>,
}

/// A scheduled action and when it next happens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRuleView {
    #[serde(flatten)]
    pub rule: crate::schedule::ScheduleRule,
    /// Unix seconds, in the PC's current time zone. `None` when disabled.
    pub next_run_unix: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_code_is_stable_text_and_an_old_record_still_reads() {
        let e = DownloadError::new(DownloadErrorKind::Rejected, "HTTP 404").code(ErrorCode::HttpNotFound);
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains(r#""code":"http_not_found""#), "{json}");
        assert!(!json.contains("security"), "absent unless set: {json}");
        // A record written before codes existed.
        let old: DownloadError = serde_json::from_str(r#"{"kind":"network","message":"reset","retryable":true}"#).unwrap();
        assert_eq!(old.code, ErrorCode::Unspecified);
        assert_eq!(old.security, None);
        let marked = DownloadError::new(DownloadErrorKind::Rejected, "x").security(SecurityLevel::Warning);
        assert!(serde_json::to_string(&marked).unwrap().contains(r#""security":"warning""#));
    }

    #[test]
    fn states_classify_correctly() {
        assert!(DownloadState::Downloading.is_active());
        assert!(DownloadState::Verifying.is_active(), "verifying is not finished");
        assert!(!DownloadState::Completed.is_active());
        assert!(!DownloadState::Paused.is_active());

        assert!(DownloadState::Completed.is_terminal());
        assert!(DownloadState::Failed.is_terminal());
        assert!(DownloadState::Cancelled.is_terminal());
        assert!(!DownloadState::Paused.is_terminal(), "paused can still resume");
        assert!(!DownloadState::Queued.is_terminal());
    }

    #[test]
    fn percent_needs_a_known_total() {
        let mut s = DownloadSummary {
            id: DownloadId(1),
            url: "https://example.com/f".into(),
            file_name: "f".into(),
            destination: "C:/dl/f".into(),
            state: DownloadState::Downloading,
            total_bytes: None,
            downloaded_bytes: 500,
            speed_bps: 0,
            eta_seconds: None,
            created_at_unix: 0,
            error: None,
            hold: None,
            retrying: false,
            queue_id: crate::queues::QueueId::MAIN,
            waiting: None,
            waiting_until_unix_ms: None,
            previewable: false,
            category: "other".into(),
            metered_available: false,
            priority: Priority::Normal,
            media: None,
            limit_bps: None,
            upload_limit_bps: None,
            torrent: None,
            debrid: None,
            archive: None,
            scan: None,
            exports: Vec::new(),
            cloud_file: None,
            retry: None,
            tags: Vec::new(),
            restarts_on_resume: false,
            source: Default::default(),
            range_map: None,
            capture: None,
        };
        // An unknown total must not produce a fabricated percentage.
        assert_eq!(s.percent(), 0.0);
        s.total_bytes = Some(1000);
        assert!((s.percent() - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn retryability_matches_the_kind() {
        assert!(DownloadError::new(DownloadErrorKind::Network, "reset").retryable);
        // Offering Retry for these would waste the user's time.
        assert!(!DownloadError::new(DownloadErrorKind::ResourceChanged, "etag").retryable);
        assert!(!DownloadError::new(DownloadErrorKind::Integrity, "hash").retryable);
        assert!(!DownloadError::new(DownloadErrorKind::AuthRequired, "401").retryable);
        assert!(!DownloadError::new(DownloadErrorKind::Cancelled, "user").retryable);
    }

    /// The shell reads the state by name, and an unverified file says why.
    #[test]
    fn a_file_consistency_is_a_tagged_state() {
        use voltget_core::session::Consistency as C;
        let busy = FileConsistency::of(&C::Unverified("busy")).unwrap();
        assert_eq!(serde_json::to_value(&busy).unwrap(), serde_json::json!({"state": "unverified", "reason": "busy"}));
        assert_eq!(serde_json::to_value(FileConsistency::of(&C::Sampled).unwrap()).unwrap(), serde_json::json!({"state": "sample_consistent"}));
        assert_eq!(FileConsistency::of(&C::ValidatorHeld), Some(FileConsistency::ValidatorConsistent));
        assert_eq!(FileConsistency::of(&C::DigestVerified), Some(FileConsistency::DigestVerified));
        assert_eq!(FileConsistency::of(&C::OneResponse), Some(FileConsistency::OneResponse));
        assert_eq!(FileConsistency::of(&C::NotJudged), None, "nothing judged is not shown as anything");
    }

    #[test]
    fn dtos_round_trip_through_json() {
        // The shell speaks JSON; a field that cannot survive the trip is a bug
        // the UI would only discover at runtime.
        let d = DownloadDetails {
            summary: DownloadSummary {
                id: DownloadId(42),
                url: "https://example.com/f.bin".into(),
                file_name: "f.bin".into(),
                destination: "C:/dl/f.bin".into(),
                state: DownloadState::Paused,
                total_bytes: Some(1024),
                downloaded_bytes: 512,
                speed_bps: 0,
                eta_seconds: None,
                created_at_unix: 1_700_000_000,
                error: Some(DownloadError::new(DownloadErrorKind::Network, "reset")),
                hold: None,
                retrying: false,
                queue_id: crate::queues::QueueId::MAIN,
                waiting: None,
                waiting_until_unix_ms: None,
                previewable: false,
                category: "other".into(),
                metered_available: false,
                priority: Priority::Normal,
                media: None,
                limit_bps: None,
                upload_limit_bps: None,
                torrent: None,
                debrid: None,
                archive: None,
                scan: None,
                exports: Vec::new(),
                cloud_file: None,
                retry: None,
                tags: vec!["work".into()],
                restarts_on_resume: false,
                source: Default::default(),
                range_map: None,
                capture: None,
            },
            final_url: Some("https://cdn.example.com/f.bin".into()),
            content_type: Some("application/octet-stream".into()),
            range_capable: true,
            segmentation_note: None,
            validator: Some("strong etag \"v1\"".into()),
            resumed_bytes: 512,
            sha256: None,
            consistency: Some(FileConsistency::Unverified { reason: "busy".into() }),
            per_interface: vec![InterfaceContribution {
                interface_id: 3,
                interface_name: "Ethernet".into(),
                bytes: 512,
                speed_bps: 1000,
            received_bytes: 0, }],
            multi_link_active: false,
            multi_link_reason: Some("Only one network adapter is available".into()),
            volt_boost: None,
            transfer_millis: Some(2_500),
            finishing_millis: Some(900),
            finishing_since_unix_ms: None,
            transfer_bytes: Some(400),
            run_started_unix_ms: None,
            peak_bps: Some(1_000),
            completed_at_unix: None,
            interface_policy: InterfacePolicy { allowed: vec![], exclude_metered: false, excluded: vec![7], pinned: Some(3) },
            throughput: vec![ThroughputPoint { at_unix_ms: 1, speed_bps: 2, links: vec![LinkRate { interface_id: 3, speed_bps: 2 }] }],
            started_at_unix: Some(1),
            history: vec![StateChange { at_unix: 1, state: DownloadState::Paused, reason: None }],
            retries: vec![RetryRecord { at_unix: 2, code: ErrorCode::HttpServerError, attempt: 1 }],
            rules_applied: Vec::new(),
            sources: None,
            checksum: Some(ChecksumRecord { spec: ChecksumSpec { algorithm: ChecksumAlgorithm::Sha512, value: "ab".repeat(64), trust: ChecksumTrust::User }, verified: Some(true), actual: None, checked_unix: None }),
            advice: None,
            media_output: None,
            torrent: Some(TorrentDetails {
                info_hash: "4d479660992273955aa9d4dd047eb04f80164d9a".into(),
                files: vec![TorrentFileEntry {
                    index: 0,
                    path: "season 1/ep01.mkv".into(),
                    length: 1024,
                    selected: true,
                    priority: FilePriority::Normal,
                    downloaded_bytes: 512,
                    original_path: None,
                }],
                trackers: vec!["udp://tracker.example:80".into()],
                total_bytes: 1024,
                piece_length: 16384,
                uploaded_bytes: 256,
                piece_mode: PieceMode::Rarest,
                custom_trackers: false,
                trackers_proxyable: vec![true],
                proxied: false,
                super_seeding: false,
                max_connections: None,
                max_uploads: None,
                peers_connected: 0,
                seeds_connected: 0,
                wire_downloaded_bytes: 0,
                redundant_bytes: 0,
                failed_bytes: 0,
                unconfirmed: Some("the disk did not answer".into()),
            }),
            debrid: Some(DebridDetails {
                provider: DebridProvider::RealDebrid,
                phase: DebridPhase::PreparingRemotely,
                host: Some("hoster.example".into()),
                remote_id: Some("T7".into()),
                cached: false,
                used: true,
                files: Vec::new(),
                note: Some(DebridNote::HostNotSupported),
            }),
            archive: Some(ArchiveDetails {
                state: ArchiveState::Extracting,
                permille: 420,
                tasks: vec![ArchiveTaskInfo {
                    name: "Game.part1.rar".into(),
                    format: "RAR".into(),
                    volumes: 3,
                    total_bytes: Some(4096),
                    encrypted: false,
                    output: None,
                    done: false,
                }],
                current: 0,
                output_dir: None,
                fault: None,
                engine_detail: None,
            }),
            scan: None,
        };
        let json = serde_json::to_string(&d).unwrap();
        let back: DownloadDetails = serde_json::from_str(&json).unwrap();
        assert_eq!(d, back);
    }

    #[test]
    fn priority_and_the_upload_limit_are_additive_to_the_frozen_contract() {
        // A summary, a request and settings from before priorities load as
        // Normal, with no upload limit, and the download limit kept.
        let old_summary = r#"{"id":1,"url":"u","file_name":"f","destination":"d","state":"queued","total_bytes":null,"downloaded_bytes":0,"speed_bps":0,"eta_seconds":null,"created_at_unix":0,"error":null}"#;
        assert_eq!(serde_json::from_str::<DownloadSummary>(old_summary).unwrap().priority, Priority::Normal);
        let old_request = r#"{"url":"https://example.com/a","destination_dir":"","file_name":null,"expected_sha256":null,"cookie":null,"referer":null,"policy":{"limit_bps":null,"interfaces":{"allowed":[],"exclude_metered":false},"strict_resume":null},"start_immediately":true}"#;
        assert_eq!(serde_json::from_str::<CreateDownloadRequest>(old_request).unwrap().priority, Priority::Normal);
        let old_settings = r#"{"global_limit_bps":1048576,"default_interfaces":{"allowed":[],"exclude_metered":false}}"#;
        let s: GlobalSettings = serde_json::from_str(old_settings).unwrap();
        assert_eq!((s.global_limit_bps, s.global_upload_limit_bps), (Some(1_048_576), None));
        // Names on the wire are stable snake_case.
        assert_eq!(serde_json::to_string(&Priority::High).unwrap(), "\"high\"");
        assert_eq!(serde_json::to_string(&Priority::Low).unwrap(), "\"low\"");
        assert!(serde_json::from_str::<Priority>("\"urgent\"").is_err());
        assert_eq!(CONTRACT_VERSION, 3, "additive fields do not bump the contract");
    }

    #[test]
    fn debrid_is_additive_to_the_frozen_contract() {
        // Everything written before debrid loads unchanged: no account, no
        // route, and a download that is nobody's business but its own.
        let old_summary = r#"{"id":1,"url":"u","file_name":"f","destination":"d","state":"queued","total_bytes":null,"downloaded_bytes":0,"speed_bps":0,"eta_seconds":null,"created_at_unix":0,"error":null}"#;
        assert_eq!(serde_json::from_str::<DownloadSummary>(old_summary).unwrap().debrid, None);
        let old_settings = r#"{"global_limit_bps":null,"default_interfaces":{"allowed":[],"exclude_metered":false}}"#;
        assert_eq!(serde_json::from_str::<GlobalSettings>(old_settings).unwrap().debrid, None);
        let old_policy = r#"{"limit_bps":null,"interfaces":{"allowed":[],"exclude_metered":false},"strict_resume":null}"#;
        let p: DownloadPolicy = serde_json::from_str(old_policy).unwrap();
        assert_eq!(p.route, None, "no route means the global default, which is what it always was");
        assert_eq!(p.route.unwrap_or_default(), DownloadRoute::Auto);

        // Names on the wire are stable snake_case.
        assert_eq!(serde_json::to_string(&DownloadRoute::Debrid).unwrap(), "\"debrid\"");
        assert_eq!(serde_json::to_string(&DebridProvider::RealDebrid).unwrap(), "\"real_debrid\"");
        assert_eq!(serde_json::to_string(&DebridPhase::PreparingRemotely).unwrap(), "\"preparing_remotely\"");
        assert!(serde_json::from_str::<DownloadRoute>("\"premium\"").is_err());
        assert_eq!(CONTRACT_VERSION, 3, "additive fields do not bump the contract");
    }

    #[test]
    fn archives_are_additive_to_the_frozen_contract() {
        // A summary, a settings blob and a progress frame written before
        // archives existed all load unchanged.
        let old_summary = r#"{"id":1,"url":"u","file_name":"f","destination":"d","state":"completed","total_bytes":null,"downloaded_bytes":0,"speed_bps":0,"eta_seconds":null,"created_at_unix":0,"error":null}"#;
        assert_eq!(serde_json::from_str::<DownloadSummary>(old_summary).unwrap().archive, None);
        let old_settings = r#"{"global_limit_bps":null,"default_interfaces":{"allowed":[],"exclude_metered":false}}"#;
        let settings: GlobalSettings = serde_json::from_str(old_settings).unwrap();
        assert_eq!(settings.archive.policy, ArchivePolicy::Ask, "and with the conservative defaults");
        assert_eq!(settings.archive.conflict, ArchiveConflict::Rename);
        assert!(!settings.archive.delete_after);

        // Names on the wire are stable snake_case.
        assert_eq!(serde_json::to_string(&ArchivePolicy::Auto).unwrap(), "\"auto\"");
        assert_eq!(serde_json::to_string(&ArchiveState::WaitingForPassword).unwrap(), "\"waiting_for_password\"");
        assert_eq!(serde_json::to_string(&ArchiveFaultCode::MissingVolume).unwrap(), "\"missing_volume\"");
        assert_eq!(serde_json::to_string(&ArchiveConflict::Overwrite).unwrap(), "\"overwrite\"");
        assert!(serde_json::from_str::<ArchivePolicy>("\"always\"").is_err());

        // An archive's state is never a download's state.
        assert!(serde_json::from_str::<DownloadState>("\"extracting\"").is_err());
        assert_eq!(CONTRACT_VERSION, 3, "additive fields do not bump the contract");
    }

    #[test]
    fn a_settings_blob_never_carries_an_archive_password() {
        // There is nowhere for one to go: it is not a field, here or in a
        // download's details.
        let settings = GlobalSettings {
            archive: ArchiveSettings { policy: ArchivePolicy::Auto, delete_after: true, concurrency: 2, ..Default::default() },
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"policy\":\"auto\""));
        assert!(!json.contains("password"));

        let details = ArchiveDetails {
            state: ArchiveState::WaitingForPassword,
            permille: 0,
            tasks: vec![ArchiveTaskInfo {
                name: "Locked.7z".into(),
                format: "7z".into(),
                volumes: 1,
                total_bytes: Some(10),
                encrypted: true,
                output: None,
                done: false,
            }],
            current: 0,
            output_dir: None,
            fault: Some(ArchiveFault::new(ArchiveFaultCode::PasswordRequired)),
            engine_detail: None,
        };
        let json = serde_json::to_string(&details).unwrap();
        assert!(json.contains("waiting_for_password"));
        assert!(!json.contains("password\":"), "no field carries one: {json}");
    }

    #[test]
    fn the_global_cap_and_completion_action_read_and_write() {
        // Settings from before the global cap load with the default of 8.
        let mut json = serde_json::to_value(GlobalSettings::default()).unwrap();
        json.as_object_mut().unwrap().remove("max_active_downloads");
        let old: GlobalSettings = serde_json::from_value(json).unwrap();
        assert_eq!(old.max_active_downloads, ActiveLimit(Some(8)));
        let off = GlobalSettings { max_active_downloads: ActiveLimit(None), ..Default::default() };
        let json = serde_json::to_string(&off).unwrap();
        assert!(json.contains(r#""max_active_downloads":null"#), "{json}");
        assert_eq!(serde_json::from_str::<GlobalSettings>(&json).unwrap(), off);

        let launch = CompletionAction::LaunchProgram { path: r"C:\Tools\done.exe".into(), args: vec!["--quiet".into(), "a b".into()] };
        let json = serde_json::to_string(&launch).unwrap();
        assert_eq!(json, r#"{"kind":"launch_program","path":"C:\\Tools\\done.exe","args":["--quiet","a b"]}"#);
        assert_eq!(serde_json::from_str::<CompletionAction>(r#"{"kind":"shutdown"}"#).unwrap(), CompletionAction::Shutdown);
        assert!(serde_json::from_str::<CompletionAction>(r#"{"kind":"format_disk"}"#).is_err());
    }

    #[test]
    fn a_settings_blob_never_carries_a_token() {
        // There is nowhere for one to go: the token is not a field here.
        let settings = GlobalSettings {
            debrid: Some(DebridSettings {
                provider: DebridProvider::RealDebrid,
                connected: true,
                enabled: true,
                account: Some(DebridAccount {
                    username: Some("tester".into()),
                    kind: DebridAccountKind::Premium,
                    expires_unix: Some(1_800_000_000),
                    checked_at_unix: 1_700_000_000,
                }),
                capabilities: DebridCapabilities { unrestrict_links: true, torrents: true, ..Default::default() },
                host_count: 12,
                attention: None,
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("tester"));
        for word in ["token", "secret", "bearer", "apikey", "api_key"] {
            assert!(!json.to_ascii_lowercase().contains(word), "{word} in {json}");
        }
        assert_eq!(serde_json::from_str::<GlobalSettings>(&json).unwrap(), settings);
    }

    #[test]
    fn media_kind_is_additive_to_the_frozen_contract() {
        let old = r#"{"id":1,"url":"u","file_name":"f","destination":"d","state":"queued","total_bytes":null,"downloaded_bytes":0,"speed_bps":0,"eta_seconds":null,"created_at_unix":0,"error":null}"#;
        let s: DownloadSummary = serde_json::from_str(old).unwrap();
        assert_eq!(s.media, None);
        // A plain file leaves it out; a stream says so.
        assert!(!serde_json::to_string(&s).unwrap().contains("media"));
        let stream = DownloadSummary { media: Some(MediaKind::Stream), ..s };
        assert!(serde_json::to_string(&stream).unwrap().contains(r#""media":"stream""#));
    }

    #[test]
    fn a_download_limit_is_additive_to_the_frozen_contract() {
        let old = r#"{"id":1,"url":"u","file_name":"f","destination":"d","state":"queued","total_bytes":null,"downloaded_bytes":0,"speed_bps":0,"eta_seconds":null,"created_at_unix":0,"error":null}"#;
        let s: DownloadSummary = serde_json::from_str(old).unwrap();
        assert_eq!(s.limit_bps, None);
        // Unlimited is left out; a cap is reported.
        assert!(!serde_json::to_string(&s).unwrap().contains("limit_bps"));
        let capped = DownloadSummary { limit_bps: Some(1_048_576), ..s };
        assert!(serde_json::to_string(&capped).unwrap().contains(r#""limit_bps":1048576"#));
    }

    #[test]
    fn transfer_time_is_additive_to_the_frozen_contract() {
        // A shell built before these fields existed still reads the details,
        // and details from before them still parse: no version bump needed.
        let old = r#"{"summary":{"id":1,"url":"u","file_name":"f","destination":"d","state":"completed","total_bytes":1,"downloaded_bytes":1,"speed_bps":0,"eta_seconds":null,"created_at_unix":0,"error":null},"final_url":null,"content_type":null,"range_capable":false,"segmentation_note":null,"validator":null,"resumed_bytes":0,"sha256":null,"per_interface":[],"multi_link_active":false,"multi_link_reason":null}"#;
        let d: DownloadDetails = serde_json::from_str(old).unwrap();
        assert_eq!((d.transfer_millis, d.completed_at_unix), (None, None));
        // Unknown values are left out rather than sent as null.
        let json = serde_json::to_string(&d).unwrap();
        assert!(!json.contains("transfer_millis") && !json.contains("completed_at_unix"));
        // RC2 issue 04: the transfer's bytes, live run and peak too.
        assert_eq!((d.transfer_bytes, d.run_started_unix_ms, d.peak_bps), (None, None, None));
        assert!(!json.contains("transfer_bytes") && !json.contains("run_started_unix_ms") && !json.contains("peak_bps"));
        // RC2 issue 11: the finishing time and its live start, unknown, never 0.
        assert_eq!((d.finishing_millis, d.finishing_since_unix_ms), (None, None));
        assert!(!json.contains("finishing_"));
    }

    #[test]
    fn peer_rates_and_sockets_are_additive_to_the_frozen_contract() {
        // RC2 issue 10: a peer and Volt Boost telemetry from before the rates
        // and the transport still read, as "not reported", never as 0.
        let peer = r#"{"address":"10.0.0.1:6881","client":null,"connection":"tcp","downloaded_bytes":5,"uploaded_bytes":0}"#;
        let p: TorrentPeer = serde_json::from_str(peer).unwrap();
        assert_eq!((p.download_bps, p.upload_bps), (None, None));
        assert!(!serde_json::to_string(&p).unwrap().contains("_bps"));
        let measured = TorrentPeer { download_bps: Some(0), upload_bps: Some(2048), ..p };
        let json = serde_json::to_string(&measured).unwrap();
        assert!(json.contains(r#""download_bps":0"#) && json.contains(r#""upload_bps":2048"#), "a measured 0 is sent: {json}");
        let boost = r#"{"mode":"automatic","state":"active","active_connections":4,"active_segments":4,"active_interfaces":1,"useful_bps":1,"interfaces":[],"reason":null}"#;
        let b: VoltBoostTelemetry = serde_json::from_str(boost).unwrap();
        assert_eq!(b.transport, None);
        assert!(!serde_json::to_string(&b).unwrap().contains("transport"));
        let b = VoltBoostTelemetry { transport: Some(VoltBoostTransport { open: 3, warm: 1 }), ..b };
        assert!(serde_json::to_string(&b).unwrap().contains(r#""transport":{"open":3,"warm":1}"#));
    }

    #[test]
    fn request_rows_are_additive_to_the_frozen_contract() {
        // RC2 issue 10: telemetry from before the rows reads as none; none
        // is not sent; a row says only numbers and the protocol.
        let boost = r#"{"mode":"automatic","state":"active","active_connections":4,"active_segments":4,"active_interfaces":1,"useful_bps":1,"interfaces":[],"reason":null}"#;
        let b: VoltBoostTelemetry = serde_json::from_str(boost).unwrap();
        assert!(b.requests.is_empty());
        assert!(!serde_json::to_string(&b).unwrap().contains("requests"));
        let row = VoltBoostRequest { interface_id: 7, range_start: 0, range_end: 1024, received_bytes: 512, speed_bps: None, http: None, age_ms: 900, idle_ms: 100 };
        let json = serde_json::to_string(&VoltBoostTelemetry { requests: vec![row.clone()], ..b }).unwrap();
        assert!(json.contains(r#""requests":[{"interface_id":7,"range_start":0,"range_end":1024,"received_bytes":512,"age_ms":900,"idle_ms":100}]"#), "{json}");
        let back: VoltBoostTelemetry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.requests, vec![row]);
    }

    #[test]
    fn state_names_are_stable_snake_case() {
        // The frontend switches on these strings; renaming a variant without
        // bumping CONTRACT_VERSION would silently break it.
        assert_eq!(
            serde_json::to_string(&DownloadState::Downloading).unwrap(),
            "\"downloading\""
        );
        assert_eq!(
            serde_json::to_string(&DownloadState::Verifying).unwrap(),
            "\"verifying\""
        );
        assert_eq!(
            serde_json::to_string(&DownloadErrorKind::AuthRequired).unwrap(),
            "\"auth_required\""
        );
    }

    #[test]
    fn download_id_serialises_as_a_bare_number() {
        // Transparent, so the JS side sees `3` rather than `{"0":3}`.
        assert_eq!(serde_json::to_string(&DownloadId(3)).unwrap(), "3");
        let back: DownloadId = serde_json::from_str("3").unwrap();
        assert_eq!(back, DownloadId(3));
    }

    #[test]
    fn volt_boost_is_additive_to_the_frozen_contract() {
        // Settings and policies persisted before Volt Boost must still load,
        // and load as Automatic.
        let old_settings = r#"{"global_limit_bps":null,"default_interfaces":{"allowed":[],"exclude_metered":false},"max_concurrent_downloads":null}"#;
        let s: GlobalSettings = serde_json::from_str(old_settings).unwrap();
        assert_eq!(s.acceleration, Acceleration::Automatic);
        assert_eq!(s.metered_networks, MeteredPolicy::Ask, "metered links are asked about by default");

        let old_policy = r#"{"limit_bps":null,"interfaces":{"allowed":[],"exclude_metered":false},"strict_resume":null}"#;
        let p: DownloadPolicy = serde_json::from_str(old_policy).unwrap();
        assert_eq!(p.acceleration, None, "no override means follow the global setting");
        assert_eq!(p.use_metered, None);

        assert_eq!(serde_json::to_string(&Acceleration::SingleConnection).unwrap(), "\"single_connection\"");
        assert_eq!(serde_json::to_string(&Acceleration::Automatic).unwrap(), "\"automatic\"");
        assert_eq!(serde_json::to_string(&MeteredPolicy::Ask).unwrap(), "\"ask\"");
        assert_eq!(serde_json::to_string(&VoltBoostState::Standby).unwrap(), "\"standby\"");
    }

    #[test]
    fn a_contract_2_volt_boost_choice_keeps_its_meaning() {
        // Contract 2 stored `volt_boost_default` and `volt_boost` as auto/off.
        // An explicit "off" was a user asking for one connection; it must
        // not come back as automatic.
        let off = r#"{"global_limit_bps":null,"default_interfaces":{"allowed":[],"exclude_metered":false},"volt_boost_default":"off"}"#;
        let s: GlobalSettings = serde_json::from_str(off).unwrap();
        assert_eq!(s.acceleration, Acceleration::SingleConnection);
        let auto = off.replace("\"off\"", "\"auto\"");
        let s: GlobalSettings = serde_json::from_str(&auto).unwrap();
        assert_eq!(s.acceleration, Acceleration::Automatic);

        let p = r#"{"limit_bps":null,"interfaces":{"allowed":[],"exclude_metered":false},"strict_resume":null,"volt_boost":"off"}"#;
        let p: DownloadPolicy = serde_json::from_str(p).unwrap();
        assert_eq!(p.acceleration, Some(Acceleration::SingleConnection));

        // And the new names round-trip under the new field names.
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["acceleration"], "automatic");
        assert!(json.get("volt_boost_default").is_none(), "only the new name is written");
    }
}
/// What loading the job store had to recover from. `None` from the Core
/// when the store read cleanly, which is every normal start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRecovery {
    /// The store could not be read at all: VoltGet started empty.
    pub unreadable_store: bool,
    /// Written by a newer VoltGet: its contract version.
    pub newer_contract: Option<u32>,
    /// Downloads that could not be read and were set aside.
    pub unreadable_downloads: usize,
    /// Where the store as it was is kept.
    pub backup: Option<String>,
    /// What could not be read was taken from the store's previous save
    /// (`voltget-jobs.json.bak`, kept by every save): the whole store, or
    /// the downloads that would otherwise have been set aside (ENG-066).
    #[serde(default)]
    pub restored_from_previous_save: bool,
    /// What was repaired, left out or set aside, one line each. Diagnostic
    /// English, for Properties and logs, not the sentence a toast shows.
    pub notes: Vec<String>,
}
