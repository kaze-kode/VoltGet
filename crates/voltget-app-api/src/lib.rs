// SPDX-License-Identifier: AGPL-3.0-only
//! The application-facing API over the VoltGet download engine.
//!
//! This crate is the boundary. A desktop shell — Tauri, Electron, a CLI, a
//! headless service — talks to [`VoltGetCore`] and nothing else. It never
//! reaches into the scheduler, the ledger, the connection pools or the resume
//! store.
//!
//! ```text
//!   shell  ─►  VoltGetCore (this crate)  ─►  voltget-core engine
//! ```
//!
//! Three rules hold the boundary in place:
//!
//! 1. **No desktop dependencies here.** This crate must compile and test with
//!    no windowing, tray, or IPC library present. If it ever needs one, the
//!    boundary has moved to the wrong place.
//! 2. **The Core owns authoritative state.** Job records, their lifecycle and
//!    their persistence live here. A shell that keeps its own copy is keeping a
//!    cache, and must be able to resynchronise with [`VoltGetCore::snapshot`].
//! 3. **Cancellation is not reinvented.** Pause and cancel both map onto the
//!    engine's existing attempt/generation machinery, so a worker from a
//!    superseded attempt still cannot commit. There is exactly one cancellation
//!    mechanism in the system.

pub mod advice;
mod predownload;
pub use predownload::{PreDownloadCleanup, PreDownloadStatus, MAX_PREDOWNLOADS};
pub mod analytics;
pub mod automation;
pub mod batch;
pub mod categories;
pub mod diagnostics;
pub mod dto;
pub mod ef2;
pub mod hosts;
pub mod journal;
pub mod logfile;
pub mod organize;
pub mod portable;
pub mod queues;
pub mod preview;
pub mod quota;
pub mod rules;
pub mod schedule;
pub mod speed_schedule;
pub mod track_tool;
pub mod sources;
pub mod watch;
mod archive_job;
mod credentials;
mod debrid;
pub mod cloud;
pub mod cloud_explorer;

/// QA builds only (`qa-trust-roots`): trust `der`, a DER certificate, for the
/// rest of the process, as the tests' own anchors are. It adds an anchor:
/// a certificate nothing trusted signed is still refused, and the name is
/// still checked.
#[cfg(feature = "qa-trust-roots")]
pub fn qa_trust_der(der: Vec<u8>) {
    voltget_core::net::tls::test_roots::add_der(der);
}
pub mod cloud_status;
mod debrid_job;
mod far_disk;
mod media_analysis;
mod media_flight;
pub mod media_components;
mod media_helpers;
mod media_job;
mod metalink;
mod owned;
mod media_pace;
mod perf_history;
mod power;
mod preflight;
mod receipts;
mod recovery;
mod retry;
mod scan_job;
mod secret;
/// The key that seals saved secrets, unwrapped by the app with the Android
/// Keystore. Called before the Core starts; without it no secret is kept.
#[cfg(target_os = "android")]
pub use secret::set_key as set_secrets_key;
pub mod staging;
pub mod torrent_create;
pub mod torrent_share;
mod torrent_job;
pub mod torrent_move;
pub mod torrent_rename;
mod torrent_seed;
mod torrent_secrets;
mod local_api;
mod throughput;
pub mod providers;
pub mod resolvers;
pub mod rss;
pub mod security;
pub mod source_view;
mod update_job;
mod vault;
mod jobs;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, Mutex, Semaphore};

use voltget_archive::{ArchiveEngine, ExtractionState};
use voltget_core::interfaces::{InterfaceManager, NetInterface};
use voltget_core::limiter::{Flow, RateLimiter, SharedBudget, TrafficPolicy};
use voltget_core::naming::{file_name_from_url, sanitise_file_name};
use voltget_core::net::context::{InsecureRedirects, LocalDestinations, RequestContext};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{
    ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig, SessionHandle,
};
use voltget_core::telemetry::{BoostState, ProgressSnapshot};
use voltget_core::Error as EngineError;
use voltget_torrent::engine::{TorrentEngine, TorrentEngineConfig};
use voltget_torrent::TorrentInfo;

pub use dto::*;
/// A playlist listing and the videos chosen from it (ENG-083).
pub use media_analysis::{PlaylistDownloadResult, PlaylistDownloads, MAX_PLAYLIST_DOWNLOADS};
/// Where the command line and agents look for VoltGet's data when not told.
pub use voltget_local_api::default_data_dir;
pub use voltget_helpers::ytdlp::{Playlist as MediaPlaylist, PlaylistEntry as MediaPlaylistEntry};
pub use voltget_torrent::{InfoHash, MagnetLink, TorrentFile, TorrentInfo as TorrentMetadata, is_magnet};
pub use queues::{Queue, QueueId, WaitReason};
pub use preview::PreviewFile;
pub use torrent_create::{CreateTorrentRequest, CreationState, TorrentCreation, TorrentFormat};
pub use torrent_share::{ExportedTorrent, TorrentIdentities, TorrentLinkCopy};
pub use quota::{Quota, QuotaAction, QuotaInput, QuotaPeriod, QuotaScope, QuotaStatus, QuotaWarning};
pub use watch::{VersionPolicy, Watch, WatchInput, WatchResult, WatchVersion};
/// The scanner interface, for a shell that supplies its own (a test, or a
/// development stand-in). The Core itself uses Defender by default.
pub use voltget_scan as scan;
pub use voltget_update as update;
pub use update_job::UpdaterConfig;
pub use retry::RetryTiming;
pub use vault::{ImportReport, SearchResult};

/// Events emitted by the Core.
///
/// Deliberately coarse. The engine aggregates telemetry internally and emits on
/// a cadence; a shell must never receive an event per chunk, and the previous
/// desktop app's habit of pushing a full state snapshot on every change is what
/// made its speed graph jitter when unrelated UI opened.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CoreEvent {
    DownloadCreated(DownloadSummary),
    DownloadStateChanged {
        id: DownloadId,
        state: DownloadState,
        /// Why, when the transition needs explaining.
        reason: Option<String>,
    },
    DownloadProgress(DownloadProgress),
    DownloadCompleted {
        id: DownloadId,
        path: String,
        sha256: Option<String>,
    },
    DownloadFailed {
        id: DownloadId,
        error: DownloadError,
    },
    /// The download no longer exists. A shell that keeps its own list must
    /// drop it; nothing else will tell it.
    DownloadRemoved {
        id: DownloadId,
    },
    /// Queues, the schedule, categories or settings changed. Shells re-read
    /// the snapshot.
    ConfigurationChanged,
    /// Every download has finished and an action was armed for that moment.
    /// The shell carries it out (with a countdown for power actions); the
    /// Core has already disarmed it.
    AllFinished { action: CompletionAction },
    /// A data quota passed its warning share, or reached its limit when it
    /// only warns. Given once per quota and period; the Quotas page shows
    /// the same state.
    QuotaWarning(quota::QuotaWarning),
    /// A media download is being finished: merged, converted or checked,
    /// with how far when that can be measured (an MP3 encode). Video
    /// Intelligence V1; additive.
    MediaPhase {
        id: DownloadId,
        phase: MediaPhase,
        fraction: Option<f32>,
    },
    /// A Cloud export stopped running for good or for the user: it was
    /// verified, failed, or waits for a sign-in or for room. Given once per
    /// export and outcome, for a notification (GUI-099); the download's
    /// summary carries the same export. Additive.
    ExportEnded(cloud::ExportEnded),
    /// A Cloud destination's connection status changed: a test began or
    /// ended, an export showed it, it was edited, reconnected or is being
    /// removed. The Cloud page and the export menu show it as it is.
    /// Additive.
    CloudConnection(cloud_status::CloudConnection),
    /// An upload of the Cloud File Explorer changed: queued, went on (at
    /// most four times a second while it runs), or came to rest. Additive.
    CloudTransfer(cloud_explorer::TransferSummary),
    /// A completion action armed for one queue or one download is due: that
    /// queue has drained, or that download has finished (ENG-069). The shell
    /// carries it out as it does `AllFinished`; the Core has disarmed it.
    /// Additive.
    CompletionDue { scope: CompletionScope, action: CompletionAction },
    /// A download the browser handed over finished as a `.torrent` file
    /// (ENG-087): the shell opens it in the torrent flow, as if the user had
    /// opened the file. Checked as a torrent first; the download itself
    /// stays as it is. Additive.
    TorrentCaptured { id: DownloadId, path: String },
    /// A download was removed with its files, and some of them stayed: they
    /// could not be shown to be the ones it made, or could not be deleted.
    /// The shell says which and why. Additive.
    FilesKept(dto::FilesKept),
    /// The list of downloads cannot be saved (`Some`: why, in the system's
    /// words), or is saved again (`None`). Given once per change; the
    /// snapshot has it too. Additive.
    StoreFailing {
        why: Option<String>,
    },
    /// Where a torrent got to (its resume data) cannot be saved (`Some`: why,
    /// in the system's words), or that is so of no torrent any more (`None`:
    /// it was saved, or the torrent left the engine).
    /// What it has stays; its files may be checked again at the next start.
    /// Given once per change; the snapshot has it too. Additive.
    TorrentResumeFailing {
        why: Option<String>,
    },
}

/// What a completion action was armed for (`CoreEvent::CompletionDue`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompletionScope {
    Queue { queue: QueueId },
    Download { id: DownloadId },
}

/// What is armed for when everything has finished, and since when.
#[derive(Default)]
struct Completion {
    action: CompletionAction,
    armed_at: u64,
    /// Armed for when one queue has finished (ENG-069), and since when. Like
    /// the global action, never kept across a restart.
    queues: BTreeMap<QueueId, (CompletionAction, u64)>,
    /// Armed for when one download has finished (ENG-069).
    downloads: BTreeMap<DownloadId, CompletionAction>,
}

/// Errors from Core API calls, as opposed to failures of a download itself.
#[derive(Debug, thiserror::Error)]
pub enum CoreApiError {
    #[error("no download with id {0}")]
    UnknownDownload(DownloadId),
    #[error("cannot {action} a download that is {state:?}")]
    InvalidTransition {
        action: &'static str,
        state: DownloadState,
    },
    // Every message that could have picked up a URL is shown with each URL
    // cut to its host: this is what reaches the UI and the log.
    #[error("invalid request: {}", voltget_core::redact::urls(.0))]
    InvalidRequest(String),
    #[error("state store: {}", voltget_core::redact::urls(.0))]
    Store(String),
    #[error("engine: {}", voltget_core::redact::urls(.0))]
    Engine(String),
    #[error("download {0} is waiting for the user to confirm it")]
    AwaitingConfirmation(DownloadId),
    /// Removed with its files, and that many of its own could not be deleted.
    #[error("{0} of the download's files could not be deleted: another program may be using them. It stays in the list; remove it again to try again")]
    FilesInUse(usize),
}

pub type ApiResult<T> = std::result::Result<T, CoreApiError>;

/// Where the Core keeps its state and how it behaves.
#[derive(Clone)]
pub struct CoreConfig {
    /// Directory for the job store. Created if absent.
    pub state_dir: PathBuf,
    /// Default destination when a request does not name one.
    pub default_download_dir: PathBuf,
    /// How often progress events are emitted.
    pub progress_interval: Duration,
    /// Where the adapter list comes from.
    pub interfaces: InterfaceSource,
    /// Engine tunables, passed through untouched.
    pub session: SessionConfig,
    /// Optional media helpers (FFmpeg, yt-dlp). `None`: output that needs one
    /// fails with a clear "needs FFmpeg / yt-dlp" error.
    pub helpers: Option<Arc<voltget_helpers::Helpers>>,
    /// What combines finished tracks where no FFmpeg can run: Android's own
    /// muxer. Used only while `helpers` is `None`.
    pub track_tool: Option<Arc<dyn track_tool::TrackTool>>,
    /// Evaluate the schedule on its own every few seconds. Tests that drive
    /// it with a fixed clock turn this off.
    pub schedule_ticks: bool,
    /// How retries after a failure are timed. See `retry`.
    pub retry_timing: retry::RetryTiming,
    /// Whether there is a network to retry over. `None`: ask Windows. Tests
    /// put a switch here.
    pub network_probe: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// What "follow Windows" asks for an address: the proxy and its bypass
    /// list. `None`: Windows itself
    /// ([`voltget_core::net::system_proxy::windows_proxy_for`]). Tests put a
    /// fixed answer here and never change Windows' settings.
    pub system_proxy_lookup: Option<power::SystemProxyLookup>,
    /// How much of a file the Add dialog fetches while it is open, before
    /// Download is pressed (ENG-017): memory only, never on a metered link,
    /// never counted as progress, discarded when the dialog is closed. 0:
    /// none (the reuse-only preflight).
    pub preflight_prefetch: u64,
    /// Which adapters Windows routes Internet traffic through. `None`: ask
    /// Windows ([`voltget_core::interfaces::default_routes`]). Tests put a
    /// fixed answer here.
    pub route_probe: Option<Arc<dyn Fn() -> voltget_core::interfaces::DefaultRoutes + Send + Sync>>,
    /// The OAuth app registrations Cloud Export signs in with (the shell
    /// supplies them from its build configuration). A provider without one
    /// cannot be connected and says so.
    pub cloud_apps: cloud::CloudApps,
    /// Tests only: where exports go instead of the Core's client, the
    /// providers' addresses, and a smaller chunk.
    pub cloud_transport: Option<Arc<dyn voltget_cloud::CloudTransport>>,
    pub cloud_endpoints: Option<voltget_cloud::Endpoints>,
    pub cloud_chunk_override: Option<u64>,
    /// How the torrent engine is set up. The engine is only started when a
    /// torrent needs it, so this costs nothing until then.
    pub torrent: TorrentEngineConfig,
    /// Where the debrid provider's API lives. `None` is the provider's own
    /// address, which is what the product uses; a test points it at a local
    /// stand-in so the suite needs neither an account nor the Internet.
    #[doc(hidden)]
    pub debrid_api_base: Option<String>,
    /// How long a debrid provider's remote task may go without any progress
    /// before VoltGet stops waiting for it. A dead torrent never finishes,
    /// and without a limit it would wait for ever.
    pub debrid_stall: Duration,
    /// What extracts archives. `None`: look for 7-Zip in the places it is
    /// installed. A test puts a scripted engine here instead, so the whole
    /// lifecycle can be driven with no process anywhere.
    pub archive_engine: Option<Arc<dyn ArchiveEngine>>,
    /// What VoltGet will not extract unattended. See `voltget_archive::limits`.
    pub archive_limits: voltget_archive::limits::Limits,
    /// What scans finished downloads for malware. `None`: Microsoft Defender,
    /// if this machine has it. A test puts a scripted scanner here.
    pub scanner: Option<Arc<dyn voltget_scan::MalwareScanner>>,
    /// The application updater. `None`: this Core has none (tests, the
    /// CLI); the desktop app always passes one.
    pub updater: Option<UpdaterConfig>,
    /// Serve the local API (B10) on this user's pipe. The desktop app does;
    /// tests and other embedders do not unless they mean to.
    pub local_api: bool,
    /// A download that was running when the process ended goes on by itself
    /// at the next start, instead of coming back paused. Off: on a desktop an
    /// end nobody asked for is a crash or a power cut, and the user decides.
    /// Android ends an app's process whenever it needs the memory, so there
    /// the app turns this on (and off again after a crash, so that a download
    /// cannot end VoltGet in a loop).
    pub resume_interrupted: bool,
}

impl std::fmt::Debug for CoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreConfig")
            .field("state_dir", &self.state_dir)
            .field("default_download_dir", &self.default_download_dir)
            .field("progress_interval", &self.progress_interval)
            .field("archive_engine", &self.archive_engine.as_ref().map(|e| e.id()))
            .finish_non_exhaustive()
    }
}

impl CoreConfig {
    pub fn new(state_dir: impl Into<PathBuf>, download_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            default_download_dir: download_dir.into(),
            // ~4 Hz: responsive to a human, nowhere near a flood.
            progress_interval: Duration::from_millis(250),
            // Short enough that a reconnect, a new DHCP lease or a new adapter
            // reaches a running download within seconds; enumeration is cheap.
            interfaces: InterfaceSource::System {
                refresh: Duration::from_secs(5),
            },
            session: SessionConfig::default(),
            helpers: None,
            track_tool: None,
            schedule_ticks: true,
            retry_timing: retry::RetryTiming::default(),
            network_probe: None,
            route_probe: None,
            cloud_apps: cloud::CloudApps::default(),
            cloud_transport: None,
            cloud_endpoints: None,
            cloud_chunk_override: None,
            torrent: TorrentEngineConfig::default(),
            debrid_api_base: None,
            debrid_stall: Duration::from_secs(3 * 60 * 60),
            archive_engine: None,
            archive_limits: voltget_archive::limits::Limits::default(),
            scanner: None,
            updater: None,
            local_api: false,
            resume_interrupted: false,
            system_proxy_lookup: None,
            preflight_prefetch: 4 * 1024 * 1024,
        }
    }
}

/// Where the Core gets its list of usable adapters.
///
/// Separating this from the Core is what makes the Core testable without
/// depending on the machine's network, and it is also how a headless
/// deployment pins the adapters it is allowed to use rather than accepting
/// whatever the OS reports.
#[derive(Debug, Clone)]
pub enum InterfaceSource {
    /// Enumerate the machine's adapters, re-reading after `refresh`.
    System { refresh: Duration },
    /// A fixed list, taken at face value.
    Fixed(Vec<NetInterface>),
    /// A list the embedder changes at will: tests use it to take adapters
    /// away, bring them back or give them new addresses under a running Core.
    Dynamic(Arc<std::sync::RwLock<Vec<NetInterface>>>),
}

/// Internal resolved form of [`InterfaceSource`].
enum Adapters {
    System(InterfaceManager),
    Fixed(Vec<NetInterface>),
    Dynamic(Arc<std::sync::RwLock<Vec<NetInterface>>>),
}

impl Adapters {
    fn list(&self) -> Vec<NetInterface> {
        match self {
            // `snapshot` refreshes on its own TTL and keeps the previous list
            // if enumeration fails, so a transient OS error does not make every
            // adapter vanish mid-download.
            Adapters::System(m) => m.snapshot().interfaces,
            Adapters::Fixed(v) => v.clone(),
            Adapters::Dynamic(v) => v.read().unwrap().clone(),
        }
    }

    /// The list as it is this moment, not as it was some seconds ago.
    fn list_now(&self) -> Vec<NetInterface> {
        match self {
            Adapters::System(m) => m.refresh().interfaces,
            Adapters::Fixed(_) | Adapters::Dynamic(_) => self.list(),
        }
    }
}

/// The adapters one attempt may use.
struct Selection {
    /// Unmetered adapters first.
    adapters: Vec<Arc<NetInterface>>,
    /// A metered adapter was left out pending the user's answer.
    metered_held: bool,
}

/// One download's authoritative record.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct JobRecord {
    id: DownloadId,
    request: CreateDownloadRequest,
    destination: PathBuf,
    state: DownloadState,
    total_bytes: Option<u64>,
    downloaded_bytes: u64,
    speed_bps: u64,
    created_at_unix: u64,
    final_url: Option<String>,
    content_type: Option<String>,
    range_capable: bool,
    validator: Option<String>,
    segmentation_note: Option<String>,
    resumed_bytes: u64,
    sha256: Option<String>,
    /// What the finished file's consistency rests on, when the engine judged
    /// it (Hybrid Integrity Guard). Additive: a record without it reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    consistency: Option<dto::FileConsistency>,
    error: Option<DownloadError>,
    multi_link_active: bool,
    multi_link_reason: Option<String>,
    per_interface: Vec<InterfaceContribution>,
    /// The request's cookie, sealed with the OS secret store for writing to
    /// disk. Set on the copy being saved; in memory the cookie lives in
    /// `request.cookie`. See the `secret` module. In memory too while it
    /// cannot be opened because no key is available (L4, `apply_job_secrets`):
    /// then it is written back unchanged and opened again at the next start.
    /// The same holds for the two fields below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed_cookie: Option<String>,
    /// The request's login, Authorization value and custom headers, sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed_secrets: Option<String>,
    /// A torrent's addresses that may carry a secret (tracker passkeys,
    /// signed web seeds), sealed; the plain fields are written without them
    /// (`torrent_secrets`). Only ever set on the copy being saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed_torrent: Option<String>,
    /// Such addresses could not be sealed and were not written: on reading,
    /// the job asks for its link or `.torrent` again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    torrent_secrets_not_kept: bool,
    /// Why the download may not start yet. Persisted, so a restart does not
    /// quietly start something the user has not confirmed.
    #[serde(default)]
    hold: Option<DownloadHold>,
    /// Live, never persisted: an Add dialog's download before Download Now
    /// (RC2 issue 12, `predownload`). Hidden from the shells and never saved
    /// while set.
    #[serde(skip)]
    predownload: Option<Box<predownload::PreDownload>>,
    /// Live, never persisted: a restored record has no running transfer, so
    /// anything stored here would be a claim about the past. Boxed: only a
    /// running HTTP download has it.
    #[serde(skip)]
    volt_boost: Option<Box<VoltBoostTelemetry>>,
    /// Live, never persisted. See [`DownloadSummary::retrying`].
    #[serde(skip)]
    retrying: bool,
    /// Live, never persisted. See [`DownloadSummary::range_map`].
    #[serde(skip)]
    range_map: Option<Vec<u8>>,
    /// A live stream's capture: what it has kept and, once it ended, why.
    /// Counts and media time only. Persisted, so a capture paused or
    /// interrupted is still shown as one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capture: Option<dto::CaptureSummary>,
    /// Live, never persisted. See [`DownloadDetails::throughput`].
    #[serde(skip)]
    throughput: throughput::Throughput,
    /// The queue. The queue book is authoritative; this mirrors it.
    #[serde(default)]
    queue: QueueId,
    /// The user wants this download to run: the dispatcher starts it when
    /// its queue allows. Cleared by a pause and when the download ends.
    #[serde(default)]
    wanted: bool,
    #[serde(default)]
    category: String,
    /// Live: why a wanted download has not started.
    #[serde(skip)]
    waiting: Option<WaitReason>,
    /// Live: until when, when the dispatcher knows (a schedule, a quota).
    #[serde(skip)]
    waiting_until: Option<u64>,
    /// Waiting to try again after a failure that may pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry: Option<retry::RetryState>,
    /// Live: this attempt left out a metered adapter under `Ask`.
    #[serde(skip)]
    metered_held: bool,
    /// Time spent transferring in runs that ended, in milliseconds: from a
    /// run's start to its last byte, its finishing work left out (RC2 issue
    /// 11; a record from before that has it in).
    #[serde(default)]
    active_millis: u64,
    /// Time the finishing work of runs that ended took, in milliseconds:
    /// from the last byte to the end of the run (the final save to disk, the
    /// checks before publishing, the publish; a media file's combining,
    /// converting and checking). `None` until one was measured, and on every
    /// record from before it was kept (RC2 issue 11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finishing_millis: Option<u64>,
    /// Bytes moved from the network in exactly the runs `active_millis`
    /// counts (RC2 issue 04). `None` once one of them could not tell, and on
    /// every record from before it was kept. See
    /// [`DownloadDetails::transfer_bytes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_bytes: Option<u64>,
    /// The highest speed the Core reported for it (`speed_bps`, useful bytes
    /// over three seconds), over every run. 0: never measured.
    #[serde(default)]
    peak_bps: u64,
    /// Live, never persisted: the run going on now. A restored record has
    /// none.
    #[serde(skip)]
    live_run: Option<throughput::LiveRun>,
    #[serde(default)]
    completed_at_unix: Option<u64>,
    /// Set for a torrent: its identity, its metadata once known, and which
    /// files the user wants. Everything else about it is the same as any
    /// other job, and is the fields above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    torrent: Option<Box<torrent_job::TorrentJob>>,
    /// Set when a debrid account is doing part of the work: which provider,
    /// the remote task it made, and how far that has got. Never the token
    /// and never a generated link — see [`debrid_job::DebridJob`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    debrid: Option<debrid_job::DebridJob>,
    /// Set once a completed download is found to hold an archive. A second
    /// operation on files that are already here, with its own state and its
    /// own progress — see [`archive_job`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive: Option<archive_job::ArchiveJob>,
    /// Set once a completed download is handed to the malware scanner — see
    /// [`scan_job`]. Only the normalized result is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scan: Option<scan_job::ScanJob>,
    /// The watch this download fetched a new version for. See `watch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    watch: Option<u32>,
    /// A newer version of its watch has since replaced the file this record
    /// names: the file is not this record's any more, and removing the
    /// record never deletes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    superseded: bool,
    /// Its tags (`organize`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    /// The address it was created with and its mirrors (`sources`). Absent
    /// on a download with no mirrors, and on every record from before Stage
    /// B: the request's address is then its only source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sources: Option<sources::Sources>,
    /// This attempt's network traffic, where the engine measures it. Live
    /// only, and for showing: data quotas count by `CoreInner::traffic`, and
    /// a torrent by `torrent_network`.
    #[serde(skip)]
    network_bytes: Option<u64>,
    /// What a torrent's engine fetched from the network since this process
    /// started, over all its runs. Live only: what data quotas count.
    #[serde(skip)]
    torrent_network: u64,
    /// How a finished media download's file was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_output: Option<Box<MediaOutput>>,
    /// Completed, and what follows a completion (the scan, archive
    /// detection, planned exports; `after_completion`) has not run to its
    /// end. Set in the same update that records Completed, cleared when the
    /// pipeline has run, so a crash in between is found at the next start
    /// and the pipeline runs then (MP3 Phase L, IR-3). Absent on every
    /// record from before it existed: those are not run again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    post_pending: bool,
    /// Which files on disk are its own, by what they are: what Remove and
    /// Delete deletes, and nothing else (`owned`). Written when it finishes
    /// and, for a torrent, while it runs and when it stops.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owned: Vec<owned::OwnedFile>,
    /// The destination its engine's receipt for the published file is kept
    /// under: this record says Completed, and may not be on disk yet. Cleared
    /// with the receipt once it is (`receipts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt: Option<PathBuf>,
    /// Where its unfinished payload is staged, chosen when it first starts
    /// (see `staging`); its resume state is in `downloads\<id>` in the data
    /// folder. Absent: kept beside the destination, as earlier builds did,
    /// until a start moves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staging: Option<PathBuf>,
    /// Each mirror's own login, by source id. In memory only; written to
    /// disk sealed, inside `sealed_secrets`.
    #[serde(skip)]
    mirror_logins: std::collections::BTreeMap<u32, LoginRequest>,
    /// When it first began transferring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at_unix: Option<u64>,
    /// The address its partial file is known by, when that is no longer its
    /// own: its link was refreshed and the bytes on disk were kept (ENG-045).
    /// The engine resumes the partial file by this address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume_as: Option<String>,
    /// Its last state changes, oldest first (`vault::HISTORY`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<StateChange>,
    /// Failures that were retried (`vault::RETRIES`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retries: Vec<RetryRecord>,
    /// Which rule set which field when it was created.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rules_applied: Vec<AppliedRule>,
    /// The checksum it is verified against, and the verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checksum: Option<ChecksumRecord>,
    /// Its exports to cloud destinations (`cloud`): a post-download stage
    /// with its own states; never part of the download's progress.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exports: Vec<cloud::ExportJob>,
    /// What a newer VoltGet wrote in this record and this build does not
    /// read. Written back as it was; see `recovery::unknown_fields`.
    #[serde(skip)]
    unknown: serde_json::Map<String, serde_json::Value>,
}

enum Registered {
    New(DownloadId, Box<DownloadSummary>),
    Existing(DownloadId),
}

/// What a torrent request turned out to be.
enum PlannedTorrent {
    /// VoltGet already has this info hash; nothing new is created.
    Existing(DownloadId),
    New(Box<torrent_job::TorrentJob>),
}

impl JobRecord {
    /// The address that leaves the Core: a torrent's magnet link rebuilt
    /// without any tracker or web seed address that may carry a secret (a
    /// passkey, a signed or logged-in web seed; every tracker of a private
    /// torrent), as "Copy magnet link" gives it; anything else as given. The
    /// job keeps the originals in memory for the engine (O-LEAK-D1, O-TOR-D8).
    pub(crate) fn shown_url(&self) -> String {
        if let Some(t) = &self.torrent {
            if let Ok(m) = MagnetLink::parse(&self.request.url) {
                let private = t.info.as_ref().is_some_and(|i| i.private);
                let name = m.display_name.clone().unwrap_or_default();
                return voltget_torrent::share::magnet_link(&m.hashes, &name, &m.trackers, &m.web_seeds, private, false).0;
            }
        }
        self.request.url.clone()
    }

    fn summary(&self) -> DownloadSummary {
        let eta = match (self.total_bytes, self.speed_bps) {
            (Some(total), bps) if bps > 0 && total > self.downloaded_bytes => {
                Some((total - self.downloaded_bytes) / bps)
            }
            _ => None,
        };
        DownloadSummary {
            id: self.id,
            url: self.shown_url(),
            file_name: self
                .destination
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            destination: self.destination.to_string_lossy().into_owned(),
            state: self.state,
            total_bytes: self.total_bytes,
            downloaded_bytes: self.downloaded_bytes,
            speed_bps: self.speed_bps,
            eta_seconds: eta,
            created_at_unix: self.created_at_unix,
            error: self.error.clone(),
            hold: self.hold,
            retrying: self.retrying && self.state == DownloadState::Downloading,
            queue_id: self.queue,
            waiting: match self.state {
                // A decision only the user can make comes first.
                DownloadState::Queued if self.hold.is_some() => Some(WaitReason::User),
                DownloadState::Queued => self.waiting,
                _ => None,
            },
            previewable: self.state != DownloadState::Completed
                && self.request.media.is_none()
                && match &self.torrent {
                    // Read through the engine, which serves only a torrent
                    // it is running: a paused one has nothing to offer yet.
                    Some(t) => self.state == DownloadState::Downloading && preview::torrent_media_file(t).is_some(),
                    None => self.destination.file_name().is_some_and(|n| preview::is_media_name(&n.to_string_lossy())),
                },
            waiting_until_unix_ms: match (self.state, self.waiting) {
                (DownloadState::Queued, Some(WaitReason::Retrying)) => self.retry.and_then(|r| r.next_at_unix_ms),
                (DownloadState::Queued, Some(WaitReason::Scheduled | WaitReason::Quota)) => self.waiting_until,
                _ => None,
            },
            retry: self.retry.filter(|_| self.state == DownloadState::Queued).map(|r| r.summary()),
            category: self.category.clone(),
            metered_available: self.metered_held && self.state.is_active(),
            priority: self.request.priority,
            media: self.request.media.as_ref().map(|m| m.kind),
            limit_bps: self.request.policy.limit_bps,
            upload_limit_bps: self.request.policy.upload_limit_bps,
            torrent: self.torrent.as_deref().map(torrent_job::TorrentJob::summary),
            debrid: self.debrid.as_ref().map(debrid_job::DebridJob::summary),
            archive: self.archive.as_ref().map(archive_job::ArchiveJob::summary),
            scan: self.scan.as_ref().map(scan_job::ScanJob::summary),
            exports: self.exports.iter().map(cloud::ExportJob::summary).collect(),
            cloud_file: self.request.cloud_file.as_deref().cloned(),
            tags: self.tags.clone(),
            restarts_on_resume: self.restarts_on_resume(),
            source: self.source_presentation(),
            // Where a stopped transfer's connections were writing is history:
            // only a running one has slices being written now.
            range_map: self.range_map.as_ref().map(|m| if self.state.is_active() { m.clone() } else { m.iter().map(|v| v & 0x7f).collect() }),
            capture: self.capture,
        }
    }

    /// See `source_view`: who serves this download and how that source is.
    fn source_presentation(&self) -> source_view::SourcePresentation {
        let (label, origin) = source_view::label_for(&self.request.url);
        let origin = if self.request.torrent.is_some() { source_view::SourceOrigin::Torrent } else { origin };
        let health = source_view::health(&source_view::HealthFacts {
            state: self.state,
            waiting: (self.state == DownloadState::Queued).then_some(self.waiting).flatten(),
            error: self.error.as_ref(),
            probed: self.validator.is_some(),
            boost: self.volt_boost.as_deref(),
        });
        source_view::SourcePresentation { label: if origin == source_view::SourceOrigin::Torrent { None } else { label }, origin, health }
    }

    /// See `DownloadSummary::restarts_on_resume`.
    fn restarts_on_resume(&self) -> bool {
        let plain = self.request.torrent.is_none() && self.request.media.is_none();
        let probed = self.validator.is_some();
        plain
            && probed
            && self.downloaded_bytes > 0
            && !self.state.is_terminal()
            // No validator is not announced: with ranges and a length the
            // bytes on disk are sampled against the server's before a resume
            // reuses them (`weak_resume_proof`), as for a `Last-Modified`.
            && (!self.range_capable || self.total_bytes.is_none())
    }

    /// A run begins (RC2 issue 04): from now its time counts, live, and so
    /// do the bytes it moves when `measured` (it can tell them from what was
    /// already on disk).
    fn begin_run(&mut self, measured: bool) {
        self.live_run = Some(throughput::LiveRun::new(unix_now_ms(), measured.then_some(0)));
    }

    /// The run's last byte arrived at `at_unix_ms` and its finishing work
    /// began (RC2 issue 11): from then its time is finishing, the job is
    /// Verifying ("bytes are all present; hashing or post-checks are
    /// running"), and nothing transfers, so it has no speed and no live
    /// transfer telemetry. The first time counts; a job not running a
    /// transfer (ended, paused, completed) is left as it is.
    fn begin_finishing(&mut self, at_unix_ms: u64) {
        if !matches!(self.state, DownloadState::Downloading | DownloadState::Verifying) {
            return;
        }
        self.finishing_since(at_unix_ms);
        self.state = DownloadState::Verifying;
        self.speed_bps = 0;
        self.volt_boost = None;
        self.retrying = false;
        self.multi_link_active = false;
        for c in &mut self.per_interface {
            c.speed_bps = 0;
        }
    }

    /// The run's last report, every byte in, taken in late: it came while
    /// the Core was busy, so the record has not had it (review D4). Its bytes,
    /// what came from the network and what each network carried are the
    /// record's now, as they are for any report, and the finishing begins.
    /// A job no longer running this transfer (ended meanwhile) is left as
    /// it is.
    fn last_byte_in(&mut self, committed: u64, network: u64, per_interface: Vec<InterfaceContribution>, moved: u64, at_unix_ms: u64) {
        if self.state == DownloadState::Probing {
            // its first report: it transfers (as every report says)
            self.state = DownloadState::Downloading;
        }
        if !matches!(self.state, DownloadState::Downloading | DownloadState::Verifying) {
            return;
        }
        self.downloaded_bytes = committed;
        self.network_bytes = Some(network);
        self.per_interface = per_interface;
        self.run_moved(moved);
        self.begin_finishing(at_unix_ms);
    }

    /// The run transfers again after its finishing work began (a damaged
    /// block fetched again before publishing): its time is transfer again.
    fn transfer_resumed(&mut self) {
        if let Some(run) = self.live_run.as_mut() {
            run.finishing_since_unix_ms = None;
        }
    }

    /// The run's finishing began at `at_unix_ms`, unless an earlier start
    /// was already seen; nothing else changes. Also from the Core's own
    /// measure once the run is over (`DownloadSummary::finishing_ms`), for a
    /// run whose last byte was not seen live.
    fn finishing_since(&mut self, at_unix_ms: u64) {
        if let Some(run) = self.live_run.as_mut() {
            run.finishing_since_unix_ms.get_or_insert(at_unix_ms.max(run.started_unix_ms));
        }
    }

    /// The run has moved `bytes` from the network so far, in all.
    fn run_moved(&mut self, bytes: u64) {
        if let Some(m) = self.live_run.as_mut().and_then(|r| r.moved.as_mut()) {
            *m = (*m).max(bytes);
        }
    }

    /// The run moved `bytes` more from the network.
    fn run_moved_more(&mut self, bytes: u64) {
        if let Some(m) = self.live_run.as_mut().and_then(|r| r.moved.as_mut()) {
            *m = m.saturating_add(bytes);
        }
    }

    /// The run ended after `elapsed`: its time and its bytes join those of
    /// the runs before it. A run the app does not survive never gets here,
    /// so it adds to neither. The time from its last byte on, when that was
    /// seen ([`Self::begin_finishing`]), is its finishing, not its transfer.
    fn end_run(&mut self, elapsed: std::time::Duration) {
        self.end_run_at(elapsed, unix_now_ms());
    }

    /// [`Self::end_run`] at `now_unix_ms`.
    fn end_run_at(&mut self, elapsed: std::time::Duration, now_unix_ms: u64) {
        let run = self.live_run.take();
        let elapsed_ms = elapsed.as_millis() as u64;
        // The transfer up to the last byte, as the live readings had it; the
        // rest of the run's own clock (`elapsed`) is its finishing.
        // A wait held at a publish gate is neither (review D3).
        let held = run.map_or(0, |r| r.held_ms).min(elapsed_ms);
        let elapsed_ms = elapsed_ms - held;
        let (transfer, finishing) = match run.map(|r| r.split(now_unix_ms)) {
            Some((t, Some(_))) => {
                let t = t.min(elapsed_ms);
                (t, Some(elapsed_ms - t))
            }
            _ => (elapsed_ms, None),
        };
        let moved = run.and_then(|r| r.moved);
        self.active_bytes = throughput::bytes_after_run(self.active_bytes, self.active_millis, moved);
        self.active_millis = self.active_millis.saturating_add(transfer);
        if let Some(f) = finishing {
            self.finishing_millis = Some(self.finishing_millis.unwrap_or(0).saturating_add(f));
        }
    }

    /// The Core measured the transfer's speed (useful bytes over three
    /// seconds): it is the job's speed now, may be its peak, and is a point
    /// of its throughput, with each adapter's part as `per_interface` says.
    fn note_speed(&mut self, bps: u64) {
        self.speed_bps = bps;
        self.peak_bps = self.peak_bps.max(bps);
        self.throughput.record(unix_now_ms(), bps, &self.per_interface);
    }

    fn details(&self) -> DownloadDetails {
        let now = unix_now_ms();
        let (transfer_millis, transfer_bytes) = throughput::transferred(self.active_millis, self.active_bytes, self.live_run, now);
        DownloadDetails {
            summary: self.summary(),
            final_url: self.final_url.clone(),
            content_type: self.content_type.clone(),
            range_capable: self.range_capable,
            segmentation_note: self.segmentation_note.clone(),
            validator: self.validator.clone(),
            resumed_bytes: self.resumed_bytes,
            sha256: self.sha256.clone(),
            consistency: self.consistency.clone(),
            per_interface: self.per_interface.clone(),
            multi_link_active: self.multi_link_active,
            multi_link_reason: self.multi_link_reason.clone(),
            volt_boost: self.volt_boost.as_deref().cloned(),
            transfer_millis,
            transfer_bytes,
            run_started_unix_ms: self.live_run.map(|r| r.started_unix_ms),
            finishing_millis: throughput::finishing(self.finishing_millis, self.live_run, now),
            finishing_since_unix_ms: self.live_run.and_then(|r| r.finishing_since_unix_ms),
            peak_bps: (self.peak_bps > 0).then_some(self.peak_bps),
            completed_at_unix: self.completed_at_unix,
            torrent: self.torrent.as_deref().map(torrent_job::TorrentJob::details),
            debrid: self.debrid.as_ref().map(|d| {
                let mut d = d.details();
                owned::named_as_saved(&self.owned, &mut d.files);
                d
            }),
            archive: self.archive.as_ref().map(archive_job::ArchiveJob::details),
            scan: self.scan.as_ref().map(scan_job::ScanJob::summary),
            interface_policy: self.request.policy.interfaces.clone(),
            throughput: self.throughput.points(),
            started_at_unix: self.started_at_unix,
            history: self.history.clone(),
            retries: self.retries.clone(),
            rules_applied: self.rules_applied.clone(),
            sources: self.sources.clone(),
            checksum: self.checksum.clone(),
            advice: None,
            media_output: self.media_output.as_deref().cloned(),
        }
    }
}

/// Decides when a file download counts as retrying: no committed bytes for
/// [`RETRY_NOTICE_AFTER`] while its links have been failing. Any committed
/// byte clears it at once.
#[derive(Default)]
struct RetryWatch {
    committed: u64,
    errors: u64,
    since: Option<std::time::Instant>,
}

impl RetryWatch {
    fn observe(&mut self, committed: u64, errors: u64, now: std::time::Instant) -> bool {
        if committed != self.committed || self.since.is_none() {
            self.committed = committed;
            self.errors = errors;
            self.since = Some(now);
            return false;
        }
        let quiet = self.since.is_some_and(|t| now.duration_since(t) >= dto::RETRY_NOTICE_AFTER);
        quiet && errors > self.errors
    }
}

/// How a running job is told to stop.
enum StopHandle {
    /// A file download: the engine's own attempt/generation cancellation.
    Session(SessionHandle),
    /// A streamed download. Its segment workers share no ledger with anything
    /// else, so a flag they check is the whole mechanism; the job awaits every
    /// worker before it reports that it stopped. `finish` is a live capture's
    /// "stop and keep what was captured", which is not a stop of the job:
    /// the job goes on to finalise.
    Media { cancel: Arc<AtomicBool>, finish: Arc<AtomicBool> },
    /// A torrent. The same flag, checked by the loop that reads the engine;
    /// the torrent is taken out of the engine before the job reports back.
    Torrent(Arc<AtomicBool>),
    /// A debrid-assisted torrent: the same flag, checked between polls of
    /// the provider and by the engine session downloading each file. The
    /// remote task is never touched by stopping.
    Debrid(Arc<AtomicBool>),
}

impl StopHandle {
    /// Stop the job, keeping what it has: a pause, a queue stopped, a
    /// restart, a shutdown.
    fn cancel(&self) {
        match self {
            StopHandle::Session(h) => h.cancel(),
            StopHandle::Media { cancel: flag, .. } | StopHandle::Torrent(flag) | StopHandle::Debrid(flag) => {
                flag.store(true, Ordering::Relaxed)
            }
        }
    }

    /// Stop the job for a user's cancel ([`StopIntent::Cancel`]), whose
    /// partial files are deleted once it stops (`discard_staged`): a file
    /// download then makes nothing more durable, no final checkpoint and no
    /// sync of a part file about to go (`SessionHandle::cancel_discard`, RC2
    /// issue 11 stop latency). Everything else stops as on [`Self::cancel`].
    fn cancel_discarding(&self) {
        match self {
            StopHandle::Session(h) => h.cancel_discard(),
            other => other.cancel(),
        }
    }
}

/// Live, non-persisted state for a running job.
struct RunningJob {
    handle: StopHandle,
    task: tokio::task::JoinHandle<()>,
    /// Distinguishes a user-requested pause from a cancellation, since both
    /// stop the session the same way.
    intent: StopIntent,
    /// This download's own limiter, so a changed limit applies at once.
    rate: Arc<RateLimiter>,
    /// For a segmented download whose adapters can change while it runs: the
    /// adapter set (index and addresses) it was last given. `None` for routes
    /// that stay on the adapter they started on.
    adapters: Option<Vec<(u32, Vec<std::net::IpAddr>)>>,
    /// For a route that stays on the adapters it started on, and may have to
    /// leave them for a VPN that connects.
    fixed: Option<Fixed>,
    /// For a torrent: the files it may write.
    may_write: torrent_job::MayWrite,
}

/// The adapters a job was started on, for as long as it runs (A-01).
struct Fixed {
    /// Their numbers.
    on: Vec<u32>,
    /// Stopped now, the job goes on later with everything it has. The job
    /// says so itself, as it goes.
    movable: Arc<AtomicBool>,
    /// Its server is in the user's own network ([`in_own_network`]).
    near: bool,
    /// The log says that it finishes outside a VPN.
    said: AtomicBool,
}

impl Fixed {
    fn new(on: &[Arc<NetInterface>], movable: Arc<AtomicBool>, near: bool) -> Self {
        Self { on: on.iter().map(|i| i.id.if_index).collect(), movable, near, said: AtomicBool::new(false) }
    }

    /// Whether the job is stopped now to go on over `tunnel`, a VPN that has
    /// taken the way out.
    fn leaves_for(&self, tunnel: &NetInterface) -> bool {
        self.movable.load(Ordering::Relaxed) && !self.near && !self.on.contains(&tunnel.id.if_index)
    }
}

/// Whether a file download stopped now goes on later with the bytes it has:
/// from a server that sends ranges and names the file's version strongly, or
/// an FTP server that takes `REST`. From any other it starts over.
pub(crate) fn resumes_with_its_bytes(ranges: voltget_core::probe::RangeSupport, file: &voltget_core::probe::ResourceIdentity) -> bool {
    use voltget_core::probe::RangeSupport;
    match ranges {
        RangeSupport::Supported => file.validator.is_strong(),
        RangeSupport::OneConnection => file.range_capable,
        RangeSupport::IgnoresRange | RangeSupport::UnknownLength => false,
    }
}

/// The session of `id` has ended as `state` says. Asked for again since its
/// end was decided (a Resume right after a Pause, a queue started again): it
/// goes back to its queue, not to a pause nobody wants any more.
fn session_ended(inner: &mut Inner, id: DownloadId, state: &mut DownloadState, reason: &mut Option<String>) {
    let requeued = inner.running.remove(&id).is_some_and(|r| r.intent == StopIntent::Requeue);
    if requeued && *state == DownloadState::Paused {
        *state = DownloadState::Queued;
        *reason = None;
    }
}

/// A run is started from a copy of the download's request, and some moments
/// pass before it is listed as running. A limit set in them changed the
/// request alone: it is read again as the run is listed, under the same lock.
fn limit_as_set_now(inner: &Inner, id: DownloadId, rate: &RateLimiter) {
    if let Some(job) = inner.jobs.get(&id) {
        rate.set_rate(job.request.policy.limit_bps);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopIntent {
    RunToCompletion,
    Pause,
    Cancel,
    /// Stopped because its queue was stopped: back to waiting, still wanted.
    Requeue,
    /// Stopped to start again at once with a different set of adapters.
    Restart,
}

struct Inner {
    jobs: jobs::Jobs,
    running: BTreeMap<DownloadId, RunningJob>,
    /// Round 97 (E2): downloads `launch` is starting, from its checks until
    /// the session is registered (or failed). A Pause and a Resume in that
    /// window must not start a second session for the same id. Turned true
    /// by a Pause, Cancel, Remove or a stopped queue: a start still waiting for its server's
    /// first answer is given up (RC4, `CoreState::give_up_start`).
    launching: BTreeMap<DownloadId, tokio::sync::watch::Sender<bool>>,
    settings: GlobalSettings,
    queues: queues::QueueBook,
    schedule: schedule::Schedule,
    categories: categories::CategoryBook,
    /// The proxy password, sealed for the store. Never in `settings`.
    proxy_secret: Option<String>,
    /// The debrid token, sealed for the store, and the hoster list.
    debrid: debrid::DebridState,
    /// Saved site logins, passwords sealed.
    site_logins: Vec<credentials::SiteLogin>,
    /// What a newer VoltGet wrote to the store and this build does not read.
    store_extras: StoreExtras,
    /// Data quotas and what each has used. See `quota`.
    quotas: quota::QuotaBook,
    /// Live: what each download had saved when quotas last counted it.
    quota_seen: BTreeMap<DownloadId, quota::Seen>,
    /// What each download takes from the network, at the socket (104).
    traffic: BTreeMap<DownloadId, quota::Tally>,
    /// Live: quota usage changed since it was last written to the store.
    quota_unsaved: bool,
    /// Watched addresses. See `watch`.
    watches: watch::WatchBook,
    /// Live: watches being looked at now.
    watch_checking: std::collections::BTreeSet<u32>,
    /// RSS feeds (`rss`); the items of each one's last reading (never kept);
    /// the feeds being read now.
    rss: rss::RssBook,
    rss_items: rss::ItemsByFeed,
    rss_checking: std::collections::BTreeSet<u32>,
    /// Extractions running now. Separate from `running` on purpose: an
    /// extraction is not a download and must not occupy a download's slot.
    extracting: BTreeMap<DownloadId, Extraction>,
    /// Scans running now. Their own slot, like extractions: never a
    /// download's.
    scanning: BTreeMap<DownloadId, scan_job::Scanning>,
    /// Completed torrents sharing with peers; see `torrent_seed`.
    seeding: BTreeMap<DownloadId, torrent_seed::SeedTask>,
    /// The alternative torrent speed applies now (`speed_schedule`): decided
    /// on every scheduler tick and after every change.
    alt_active: bool,
    /// The scheduled download limit applies now (`limit_schedule`, ENG-027),
    /// decided the same way.
    limit_alt_active: bool,
    /// The rules applied when a download is created (`rules`).
    rules: rules::RuleBook,
    /// The tag list and saved filters (`organize`).
    organization: organize::Organization,
    /// Cloud destinations' credentials, sealed, by destination id; kept in
    /// their own file (`cloud`).
    cloud_secrets: BTreeMap<u32, String>,
    /// Exports running now, by (download, export, destination): their
    /// cancel flags. Their own slots, never a download's.
    exporting: BTreeMap<(DownloadId, u32, u32), Arc<AtomicBool>>,
    /// Torrents running now as Torrent Multi-WAN: over adapters they are
    /// pinned to, so Windows' own route does not concern them.
    multi_wan_torrents: std::collections::BTreeSet<DownloadId>,
    /// Torrents that would seed but wait: Windows routes them over an
    /// adapter the user ruled out (TD-03). They seed when that changes.
    seeding_route_held: std::collections::BTreeSet<DownloadId>,
    /// Torrents waiting for the quota of the adapter Windows routes them
    /// over (O-TOR-D2): the route tick lets them go when the route moves.
    torrent_quota_route_held: std::collections::BTreeSet<DownloadId>,
    /// Finished torrents due to seed by the rule, waiting for a slot
    /// (`SeedPolicy::max_active`), in the order they finished.
    seeding_waiting: Vec<DownloadId>,
    /// Live, never persisted: downloads whose per-request rows a window
    /// shows now ([`VoltGetCore::set_request_rows`]). A run that starts
    /// while its id is here collects them from its first tick.
    request_rows: std::collections::BTreeSet<DownloadId>,
}

/// One extraction in flight.
struct Extraction {
    cancel: Arc<AtomicBool>,
    /// Kept so shutdown can end it. Deliberately *not* aborted on drop: an
    /// extraction takes itself out of this map when it finishes, and a drop
    /// that aborted would abort the very task doing the taking out.
    task: tokio::task::JoinHandle<()>,
}

/// The application-facing handle to the engine.
///
/// Methods are reached through `Deref` to [`CoreState`]. The handle owns the
/// state; background work (the dispatcher, the scheduler) holds only a weak
/// reference, so dropping the handle stops it.
pub struct VoltGetCore {
    state: Arc<CoreState>,
}

impl std::ops::Deref for VoltGetCore {
    type Target = CoreState;
    fn deref(&self) -> &CoreState {
        &self.state
    }
}

/// How long a download removed from the list can be brought back by Undo
/// (GUI-048): longer than the notice that offers Undo stays, so a click at its
/// last moment still lands.
pub const UNDO_REMOVE_FOR: Duration = Duration::from_secs(15);

/// A download removed from the list that Undo may still bring back.
struct RemovedJob {
    record: JobRecord,
    /// Its queue and its place in it.
    queue: Option<QueueId>,
    position: usize,
    /// It was transferring, or waiting in its queue to: Undo carries on.
    was_wanted: bool,
    /// Which removal this is (a download restored and removed again is a
    /// new one, whose clean-up an older timer must not run).
    generation: u64,
}

static UNDO_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Everything behind a [`VoltGetCore`]. Not constructed directly.
#[doc(hidden)]
pub struct CoreState {
    me: std::sync::Weak<CoreState>,
    /// The product's bandwidth budgets, one per direction, shared by every
    /// job by priority.
    traffic: TrafficPolicy,
    /// One budget per queue, shared by the queue's downloads by priority.
    queue_rates: std::sync::Mutex<BTreeMap<QueueId, Arc<SharedBudget>>>,
    /// Each download's identity in the budgets, carrying its current
    /// priority. A priority change reaches a running download through this.
    flows: std::sync::Mutex<BTreeMap<DownloadId, Flow>>,
    /// Serialises dispatching, so two triggers cannot both fill one slot.
    dispatch_lock: Mutex<()>,
    shutting_down: AtomicBool,
    /// Turns true with `shutting_down`, for what waits on a server: a start
    /// under way is given up rather than asked for after the Core has said it
    /// stopped.
    stopping: tokio::sync::watch::Sender<bool>,
    /// Test support: an extraction that has moved what it wrote into place
    /// stops there, as if the process had ended before recording it.
    crash_after_placing: AtomicBool,
    /// Test support: the next seeding start says it has read the torrent's
    /// choices (first) and waits (second) before giving it to the engine.
    seed_start_gate: std::sync::Mutex<Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>>,
    /// Test support: the same, for the next torrent that comes to a place
    /// ([`Self::hold_torrent_for_test`]).
    torrent_gates: std::sync::Mutex<BTreeMap<&'static str, torrent_job::Gate>>,
    /// Held while a torrent's run is told which files are chosen: one choice
    /// after the other (`tell_file_choice`).
    file_choices: Mutex<()>,
    /// Cloud sign-ins in flight; their secrets stay here, in memory.
    cloud_sign_ins: Mutex<BTreeMap<u32, cloud::PendingSignIn>>,
    /// Torrent data moves running now, each with the flag that stops it
    /// (GUI-059).
    torrent_move_stops: std::sync::Mutex<BTreeMap<DownloadId, Arc<AtomicBool>>>,
    /// Every destination's connection status (`cloud_status`).
    cloud_conn: std::sync::Mutex<cloud_status::Table>,
    /// Credentials a test of an unsaved form verified, for its Save.
    cloud_tested: Mutex<BTreeMap<u32, cloud_status::Tested>>,
    /// MediaFire destinations' one-call-at-a-time locks.
    cloud_serial: std::sync::Mutex<BTreeMap<u32, Arc<Mutex<()>>>>,
    /// Connection tests at once, in all.
    cloud_test_slots: Arc<tokio::sync::Semaphore>,
    /// Downloads removed from the list that Undo can still bring back
    /// (GUI-048), with their data kept until [`UNDO_REMOVE_FOR`] has passed.
    /// In memory only: after a restart there is nothing to undo, and their
    /// staged data is swept as no download's.
    undo_removed: std::sync::Mutex<BTreeMap<DownloadId, RemovedJob>>,
    /// Finished downloads whose part name could not be removed yet
    /// ([`CoreState::drop_leftovers`]). In memory only.
    leftovers: std::sync::Mutex<std::collections::HashSet<DownloadId>>,
    /// New links Refresh Download Address checked and has not used yet
    /// (ENG-045), by download. In memory only.
    refresh_pending: std::sync::Mutex<BTreeMap<DownloadId, vault::PendingRefresh>>,
    /// The exports' upload limit, shared by every running export (and the
    /// File Explorer's uploads).
    cloud_pacer: Arc<voltget_cloud::Pacer>,
    /// The Cloud File Explorer: its upload queue and operations in flight.
    explorer: cloud_explorer::Explorer,
    next_sign_in: std::sync::atomic::AtomicU32,
    config: CoreConfig,
    /// Connection permits shared by every download: one global pool, and one
    /// pool per origin. This is what makes "64 connections" an application
    /// limit rather than a per-download one.
    global_permits: Arc<Semaphore>,
    origin_permits: std::sync::Mutex<BTreeMap<String, Arc<Semaphore>>>,
    /// The sites' own connection caps (`GlobalSettings::server_limits`),
    /// parsed, readable where the permits are handed out without the
    /// settings' lock; refreshed with every settings change.
    server_caps: std::sync::RwLock<Vec<(hosts::HostPattern, u32)>>,
    /// What each origin has said about how many connections it takes in
    /// all, shared like the permits by every download from it over one
    /// network (`voltget_core::scheduler::coordinator`).
    coordinator: Arc<voltget_core::scheduler::coordinator::OriginCoordinator>,
    /// Where Volt Boost starts per origin and kind of link: what earlier
    /// downloads found useful. Hints only; see `perf_history`.
    perf: Arc<std::sync::Mutex<perf_history::PerfHistory>>,
    /// Transfers running, of every kind: a download learns for `perf` only
    /// from what no other transfer shared with it (its origin, or a link).
    running: perf_history::Running,
    /// The Add dialog's probes: running, or done and holding their
    /// connections open for the download they may become.
    probes: Arc<std::sync::Mutex<preflight::ProbeSlots>>,
    /// The action armed for when every download has finished. In memory
    /// only: never carried across a restart.
    completion: std::sync::Mutex<Completion>,
    /// The media helpers in use; see `media_helpers`.
    helpers: std::sync::RwLock<Option<Arc<voltget_helpers::Helpers>>>,
    /// Their last check.
    helper_status: std::sync::Mutex<Option<MediaHelpers>>,
    /// Held while the helpers are first checked: whoever asks meanwhile waits
    /// for that check instead of hashing them again.
    helper_check: tokio::sync::Mutex<()>,
    /// The newer site reader the last look found, until it is installed.
    site_reader_found: std::sync::Mutex<Option<String>>,
    /// Held while a site reader update is installed.
    site_reader_update: tokio::sync::Mutex<()>,
    /// Media analyses under way and just finished ([`media_flight`]).
    flights: media_flight::Flights,
    /// The SOCKS5 proxy the running torrent engine was started with.
    torrent_proxy: std::sync::Mutex<Option<String>>,
    /// Whether the running torrent engine was started forwarding its port.
    torrent_port_forwarding: std::sync::atomic::AtomicBool,
    /// Why a torrent's resume data cannot be saved, as last said
    /// (`CoreEvent::TorrentResumeFailing`).
    torrent_resume_failing: std::sync::Mutex<Option<String>>,
    inner: Arc<Mutex<Inner>>,
    events: broadcast::Sender<CoreEvent>,
    /// Jobs whose events reach no shell: Add dialogs' pre-downloads.
    hidden: predownload::Hidden,
    adapters: Adapters,
    store: Arc<StateStore>,
    next_id: AtomicU64,
    /// What loading the job store had to recover from, if anything.
    store_recovery: Option<StoreRecovery>,
    /// Serialises the check-insert-persist sequence of creation, so two
    /// requests with the same idempotency key can never both create a job,
    /// and a duplicate is only ever reported for a job that is on disk.
    create_lock: Mutex<()>,
    /// Torrents being made (Torrent Creator), by id; kept until VoltGet closes.
    creations: torrent_create::Creations,
    next_creation: std::sync::atomic::AtomicU64,
    /// The torrent engine, started the first time a torrent needs it. A
    /// VoltGet that never downloads a torrent never opens a peer port.
    torrent: Mutex<Option<Arc<TorrentEngine>>>,
    /// Held while a seeding run is started, so two never both take the
    /// last free seeding slot.
    seed_start: Mutex<()>,
    /// Rung when a seeding run ends: the seeding line starts the next
    /// torrent waiting for a slot (a task of its own, so a seeding run never
    /// starts another from inside itself).
    seed_line: Arc<tokio::sync::Notify>,
    /// Rung when a schedule (rules, the scheduled limit, the alternative
    /// torrent speed) is saved or switched: the tick looks again at once, so a
    /// boundary that is nearer now than its sleep is not passed by.
    schedule_changed: Arc<tokio::sync::Notify>,
    /// How a debrid provider reaches the network: this client, this proxy,
    /// this adapter. Built once; it opens nothing until a provider calls it.
    debrid_transport: Arc<debrid::CoreTransport>,
    /// What extracts archives. Resolved at start-up, and again when the user
    /// chooses a different 7-Zip; a build with no 7-Zip has one that says so
    /// rather than a `None` every caller checks. An extraction holds its own
    /// handle, so a change never pulls one out from under it.
    archive: std::sync::RwLock<Arc<dyn ArchiveEngine>>,
    /// Where the archive engine is and what it is, read when it was found.
    archive_engine: std::sync::RwLock<voltget_archive::Availability>,
    /// Serialises starting extractions, so two triggers cannot both fill
    /// one archive slot. The mirror of `dispatch_lock`.
    extract_lock: Mutex<()>,
    /// Passwords for the extraction being attempted now, by download.
    ///
    /// Live only: never serialised, never in a job record, never in a
    /// settings blob, and removed the moment an attempt ends. An archive
    /// password is the user's, and VoltGet keeps it exactly as long as it
    /// is using it.
    passwords: Mutex<BTreeMap<DownloadId, Option<String>>>,
    /// What scans finished downloads. Resolved at start-up, and again when
    /// the user chooses their own scanner (`set_scan_engine`); a machine with
    /// none has one that says so rather than a `None` every caller checks,
    /// and whose every scan says so too. A scan already running goes on with
    /// the scanner it started with.
    scanner: std::sync::RwLock<Arc<dyn voltget_scan::MalwareScanner>>,
    /// Serialises starting scans, as `extract_lock` does extractions.
    scan_lock: Mutex<()>,
    /// The application updater, when this Core was given one.
    updater: Option<Arc<voltget_update::UpdateService>>,
    /// The event journal (`journal`), written by its own task.
    journal: Arc<journal::Journal>,
    /// The analytics roll-up and whether it has changes not yet written.
    rollup: std::sync::Mutex<analytics::Rollup>,
    rollup_dirty: AtomicBool,
    /// What this start did with a staged restore.
    restore_applied: Option<portable::RestoreApplied>,
    /// The external providers' last failures (`providers`).
    provider_state: std::sync::Mutex<providers::ProviderState>,
    /// The local API's listener while it serves, and who it answers
    /// (`local_api`).
    local_api: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    doors: local_api::Doors,
    /// What AI agents have used, and the videos being read for them
    /// (`automation`).
    budget: automation::Budget,
    analyses: Arc<Semaphore>,
}

impl VoltGetCore {
    /// Start the Core, restoring any jobs recorded by a previous run.
    ///
    /// Reconstruction is the Core's job, not the shell's. A frontend rebuilding
    /// download state from its own storage is a second source of truth, and the
    /// two will disagree.
    pub async fn start(config: CoreConfig) -> ApiResult<Self> {
        tokio::fs::create_dir_all(&config.state_dir)
            .await
            .map_err(|e| CoreApiError::Store(e.to_string()))?;
        // Previews are of downloads as they were; none outlives a start.
        preview::clear(&config.state_dir, None);
        // A restore staged by the last run replaces the store now, before it
        // is read, after the current one is copied aside (`portable`).
        let restore_applied = portable::apply_pending(&config.state_dir, STATE_FILE, vault::ANALYTICS_FILE, unix_now());

        let loaded = CoreState::load_state(&config.state_dir, config.resume_interrupted).await?;
        let jobs = loaded.jobs;
        let settings = loaded.settings;
        // Past every id the store mentions, readable or not: a record kept
        // aside must never find its number taken when it is put back.
        let next = jobs.keys().map(|k| k.0).max().unwrap_or(0).max(loaded.highest_id) + 1;
        let store_recovery = loaded.recovery;
        let migrating_from = loaded.migrating_from;

        let adapters = match &config.interfaces {
            InterfaceSource::System { refresh } => Adapters::System(
                InterfaceManager::new(*refresh)
                    .map_err(|e| CoreApiError::Engine(e.to_string()))?,
            ),
            InterfaceSource::Fixed(list) => Adapters::Fixed(list.clone()),
            InterfaceSource::Dynamic(list) => Adapters::Dynamic(list.clone()),
        };

        // A generous buffer: a slow consumer should lag, not wedge the engine.
        let (events, _) = broadcast::channel(1024);

        let limits = config.session.limits.sanitised();
        let traffic = TrafficPolicy::new(settings.global_limit_bps, settings.global_upload_limit_bps);
        // Looking for 7-Zip runs it once to read its banner, which is a
        // process start; doing it here rather than on the first archive
        // keeps that off the path of a download finishing.
        let archive: Arc<dyn ArchiveEngine> = match (&config.archive_engine, &settings.archive.custom_engine) {
            (Some(engine), _) => engine.clone(),
            // The one the user chose, as it is now. If it has gone, that is
            // said in Options, not papered over by searching for another.
            (None, Some(path)) => {
                Arc::new(voltget_archive::sevenzip::SevenZip::at(path, config.state_dir.join("archive")).await)
            }
            (None, None) => Arc::new(voltget_archive::sevenzip::SevenZip::discover(config.state_dir.join("archive")).await),
        };
        let archive_engine = archive.availability().await.unwrap_or_default();
        let scanner: Arc<dyn voltget_scan::MalwareScanner> = match (&config.scanner, &settings.scan.custom_scanner) {
            (Some(scanner), _) => scanner.clone(),
            // The scanner the user chose. If it no longer checks out (it was
            // uninstalled), it says so and fails each scan: never a pass, and
            // never quietly another scanner.
            (None, Some(custom)) => match voltget_scan::custom::CustomScanner::new(custom.clone(), config.state_dir.join("scan")) {
                Ok(s) => Arc::new(s),
                Err(problem) => Arc::new(voltget_scan::NoScanner { reason: format!("the scanner chosen in Options cannot be used: {problem}") }),
            },
            (None, None) => Arc::new(voltget_scan::defender::Defender::discover(config.state_dir.join("scan"))),
        };
        let (updater_config, updater_dir) = (config.updater.clone(), config.state_dir.clone());
        let journal = journal::Journal::open(config.state_dir.join("journal"), settings.journal);
        let rollup = vault::load_rollup(&config.state_dir);
        let cloud_secrets = cloud::load_secrets(&config.state_dir);
        let state = Arc::new_cyclic(|me| CoreState {
            me: me.clone(),
            traffic,
            queue_rates: std::sync::Mutex::new(BTreeMap::new()),
            flows: std::sync::Mutex::new(BTreeMap::new()),
            dispatch_lock: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            stopping: tokio::sync::watch::channel(false).0,
            crash_after_placing: AtomicBool::new(false),
            seed_start_gate: std::sync::Mutex::new(None),
            torrent_gates: Default::default(),
            file_choices: Mutex::new(()),
            cloud_sign_ins: Mutex::new(BTreeMap::new()),
            torrent_move_stops: std::sync::Mutex::new(BTreeMap::new()),
            cloud_conn: std::sync::Mutex::new(cloud_status::Table::default()),
            cloud_tested: Mutex::new(BTreeMap::new()),
            cloud_serial: std::sync::Mutex::new(BTreeMap::new()),
            cloud_test_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            undo_removed: std::sync::Mutex::new(BTreeMap::new()),
            leftovers: Default::default(),
            refresh_pending: std::sync::Mutex::new(BTreeMap::new()),
            cloud_pacer: Arc::default(),
            explorer: Default::default(),
            next_sign_in: std::sync::atomic::AtomicU32::new(1),
            store: Arc::new(StateStore::new(config.state_dir.clone(), events.clone())),
            global_permits: Arc::new(Semaphore::new(limits.global)),
            origin_permits: std::sync::Mutex::new(BTreeMap::new()),
            server_caps: std::sync::RwLock::new(hosts::caps_of(&settings.server_limits)),
            coordinator: voltget_core::scheduler::coordinator::OriginCoordinator::new(Default::default()),
            perf: Arc::new(std::sync::Mutex::new(perf_history::PerfHistory::load(&config.state_dir, unix_now() as i64))),
            running: perf_history::Running::default(),
            probes: Arc::default(),
            completion: std::sync::Mutex::new(Completion::default()),
            helpers: std::sync::RwLock::new(media_helpers::helpers_for(
                config.helpers.clone(),
                settings.helpers_dir.as_deref(),
                &config.state_dir,
                media_helpers::update_key(&config).as_ref(),
            )),
            helper_status: std::sync::Mutex::new(None),
            helper_check: Default::default(),
            site_reader_found: Default::default(),
            site_reader_update: Default::default(),
            flights: Default::default(),
            torrent_proxy: std::sync::Mutex::new(None),
            torrent_port_forwarding: std::sync::atomic::AtomicBool::new(false),
            torrent_resume_failing: std::sync::Mutex::new(None),
            config,
            inner: Arc::new(Mutex::new(Inner {
                jobs: jobs::Jobs::new(jobs),
                running: BTreeMap::new(),
                launching: BTreeMap::new(),
                settings,
                queues: loaded.queues,
                schedule: loaded.schedule,
                categories: loaded.categories,
                proxy_secret: loaded.proxy_secret,
                debrid: debrid::DebridState { secret: loaded.debrid_secret, ..Default::default() },
                site_logins: loaded.site_logins,
                store_extras: loaded.extras,
                quotas: loaded.quotas,
                quota_seen: BTreeMap::new(),
                traffic: BTreeMap::new(),
                quota_unsaved: false,
                watches: loaded.watches,
                watch_checking: Default::default(),
                rss: loaded.rss,
                rss_items: Default::default(),
                rss_checking: Default::default(),
                extracting: BTreeMap::new(),
                scanning: BTreeMap::new(),
                seeding: BTreeMap::new(),
                alt_active: false,
                limit_alt_active: false,
                rules: loaded.rules,
                organization: loaded.organization,
                cloud_secrets,
                exporting: BTreeMap::new(),
                multi_wan_torrents: Default::default(),
                seeding_route_held: Default::default(),
                torrent_quota_route_held: Default::default(),
                seeding_waiting: Vec::new(),
                request_rows: Default::default(),
            })),
            events,
            hidden: Default::default(),
            adapters,
            next_id: AtomicU64::new(next),
            store_recovery,
            create_lock: Mutex::new(()),
            creations: Default::default(),
            next_creation: std::sync::atomic::AtomicU64::new(1),
            torrent: Mutex::new(None),
            seed_start: Mutex::new(()),
            seed_line: Arc::new(tokio::sync::Notify::new()),
            schedule_changed: Arc::new(tokio::sync::Notify::new()),
            debrid_transport: debrid::CoreTransport::new(me.clone()),
            archive: std::sync::RwLock::new(archive),
            archive_engine: std::sync::RwLock::new(archive_engine),
            extract_lock: Mutex::new(()),
            passwords: Mutex::new(BTreeMap::new()),
            scanner: std::sync::RwLock::new(scanner),
            scan_lock: Mutex::new(()),
            updater: updater_config.as_ref().and_then(|u| update_job::service(u, &updater_dir, me.clone())),
            journal,
            rollup: std::sync::Mutex::new(rollup),
            rollup_dirty: AtomicBool::new(false),
            restore_applied,
            provider_state: std::sync::Mutex::new(providers::ProviderState::default()),
            local_api: std::sync::Mutex::new(None),
            doors: local_api::Doors::default(),
            budget: automation::Budget::default(),
            analyses: automation::analyses(),
        });
        // A recovered store is written back once, in this build's form, so
        // the next start reads it cleanly; the file as it was is already
        // kept beside it. So is one an older build wrote (an older contract,
        // or secrets sealed before each purpose had its own protection,
        // LEAK-D5): it is copied aside first, as that build left it, so
        // going back to it loses nothing (MIGRATION.md).
        let resealed = state.reseal_legacy_secrets().await;
        let migrating = migrating_from.is_some() || resealed;
        if migrating && state.store_recovery.as_ref().is_none_or(|r| r.backup.is_none()) {
            let what = migrating_from.map_or_else(|| "sealed-before-1.0".to_string(), |v| format!("contract-{v}"));
            keep_pre_migration_copy(&state.config.state_dir.join(STATE_FILE), &what);
        }
        if state.store_recovery.is_some() || migrating {
            if let Err(e) = state.persist().await {
                tracing::error!(error = %e, "could not save the recovered job store");
            }
        }
        // Network folders whose server is off are left out of what follows:
        // the window opens once this returns.
        let silent = {
            let unfinished: Vec<PathBuf> = {
                let inner = state.inner.lock().await;
                let destinations = inner.jobs.values().filter(|j| j.state != DownloadState::Cancelled && (j.state != DownloadState::Completed || j.post_pending));
                let archives = inner.jobs.values().flat_map(|j| archive_job::staging_homes(j.archive.as_ref())).map(|(home, _)| home);
                destinations.map(|j| j.destination.clone()).chain(archives).collect()
            };
            far_disk::silent_roots(unfinished.into_iter()).await
        };
        state.restore_paused_progress(&silent).await;
        CoreState::start_observer(&state);
        if state.config.local_api {
            CoreState::start_local_api(&state).await;
        }
        power::start_background(&state);
        CoreState::start_retry_ticker(&state);
        // The seeding line: a slot freed, the next waiting torrent seeds.
        {
            let me = Arc::downgrade(&state);
            let line = state.seed_line.clone();
            tokio::spawn(async move {
                loop {
                    line.notified().await;
                    let Some(core) = me.upgrade() else { return };
                    core.seed_waiting_next().await;
                }
            });
        }
        // Torrents a shutdown stopped seeding seed again.
        {
            let me = Arc::downgrade(&state);
            tokio::spawn(async move {
                if let Some(core) = me.upgrade() {
                    core.restore_seeding().await;
                }
            });
        }
        // Which media helpers can run: checked once in the background (a
        // helper is hashed whole), then the UI re-reads the snapshot.
        {
            let me = Arc::downgrade(&state);
            tokio::spawn(async move {
                if let Some(core) = me.upgrade() {
                    // Announced only when there are helpers to report on;
                    // with none, the snapshot already says so.
                    let configured = core.current_helpers().is_some();
                    core.media_helpers().await;
                    if configured {
                        core.emit(CoreEvent::ConfigurationChanged);
                    }
                }
            });
        }
        CoreState::start_extraction_ticker(&state);
        // The hoster list, if an account was connected in an earlier run.
        // Nothing waits for it and nothing fails without it.
        {
            let for_hosts = state.clone();
            tokio::spawn(async move { for_hosts.refresh_debrid_hosts().await });
        }
        // Downloads that finished before the last run could write it down.
        state.adopt_published(&silent).await;
        // Unfinished data an earlier build kept beside its files moves to
        // staging before anything starts, and what nothing owns is removed.
        state.tidy_staging(&silent).await;
        // What extractions ended mid-way left beside their archives, before
        // anything extracts again.
        state.reclaim_extraction_staging(&silent).await;
        // Downloads still waiting from the last run start as their queues allow.
        state.dispatch().await;
        let rest = {
            let state = state.clone();
            async move {
                // Scans that were waiting or running when VoltGet last closed.
                state.resume_scans().await;
                // Completions whose pipeline a crash cut off: run it now, once.
                state.resume_completion_pipelines().await;
                // What a pipeline that has since settled was still to remove.
                state.settle_local_copies().await;
            }
        };
        // These read finished files: beside the start when some are on a
        // network folder that did not answer.
        if silent.is_empty() {
            rest.await;
        } else {
            tokio::spawn(rest);
        }
        // The File Explorer's uploads the last run left go on.
        state.explorer_boot();
        Ok(Self { state })
    }
}

/// Mark what a finished download produced as from the Internet, as a browser
/// marks its downloads. Called by every route *before* the record says
/// Completed: the moment it does, a shell may offer Open, and a file opened
/// before its mark is written runs without the Internet zone's checks.
/// `produced` is where the route finished the file, when that differs from
/// the planned destination. Best effort: a drive that cannot hold the mark
/// still gets its download.
/// A torrent's file loses the execute bits its metadata may have had the
/// engine give it (L2, `security::clear_exec`). Best effort: logged, never a
/// failure of the download.
fn clear_torrent_exec(file: &Path) {
    match security::clear_exec(file) {
        Ok(true) => tracing::info!("a torrent's file was flagged executable; it is not left so"),
        Ok(false) => {}
        Err(e) => tracing::debug!(error = %e, "a torrent's file could not be checked for execute bits"),
    }
}

async fn mark_finished(inner: &Arc<Mutex<Inner>>, id: DownloadId, produced: Option<PathBuf>) {
    let marking = {
        let inner = inner.lock().await;
        inner
            .jobs
            .get(&id)
            // The user's own files, shared from where they are: not from the Internet.
            .filter(|j| !j.torrent.as_ref().is_some_and(|t| t.made_here))
            .map(|j| {
                let several = j.torrent.is_some() || j.debrid.is_some();
                (produced.unwrap_or_else(|| j.destination.clone()), j.request.url.clone(), j.request.referer.clone(), j.torrent.is_some(), several.then(|| j.clone()))
            })
    };
    if let Some((destination, url, referer, torrent, job)) = marking {
        let _ = tokio::task::spawn_blocking(move || {
            // Of a torrent only its own files: its folder can hold others.
            let own = job.as_ref().and_then(owned::of_the_torrent).map(|files| (files, false));
            let (files, short) = own.unwrap_or_else(|| archive_job::files_to_mark(&destination));
            if short {
                tracing::warn!(%id, "a download holds more files or deeper folders than can be marked as from the Internet; the rest are not marked");
            }
            for file in files {
                // A torrent's files are never left executable (L2).
                if torrent {
                    clear_torrent_exec(&file);
                }
                if let Err(e) = voltget_core::motw::mark(&file, Some(&url), referer.as_deref()) {
                    tracing::debug!(error = %e, "a downloaded file could not be marked as from the Internet");
                }
            }
        })
        .await;
    }
}

/// Archive handling: what happens after a download completes.
impl CoreState {
    /// A download finished. Look at what it produced.
    ///
    /// Detection runs whatever the policy is, so Properties can say what a
    /// file is and the user can extract it by hand later. Only `Auto` starts
    /// anything.
    async fn after_completion(&self, id: DownloadId) {
        self.run_completion_pipeline(id, false).await;
    }

    /// What follows a completion, for a download that completed in an
    /// earlier run whose pipeline was cut off (`JobRecord::post_pending`).
    /// The same steps, each one only where it has not happened: a scan
    /// that already exists is not queued again, an archive already known
    /// is not extracted again, a planned export already made is not made
    /// twice. Nothing here deletes anything; what a settled pipeline is to
    /// remove is still `settle_local_copies`'s, after it.
    async fn resume_completion_pipelines(&self) {
        let pending: Vec<DownloadId> = {
            let inner = self.inner.lock().await;
            inner.jobs.iter().filter(|(_, j)| j.post_pending && j.state == DownloadState::Completed).map(|(id, _)| *id).collect()
        };
        for id in pending {
            tracing::info!(%id, "a completion's pipeline was cut off; running it now");
            self.run_completion_pipeline(id, true).await;
        }
    }

    async fn run_completion_pipeline(&self, id: DownloadId, recovering: bool) {
        if let Some(job) = self.inner.lock().await.jobs.get_mut(&id) {
            job.retry = None;
            // A torrent made here of the user's own files did not download
            // them: nothing that follows a download is theirs to have.
            if job.torrent.as_ref().is_some_and(|t| t.made_here) {
                job.post_pending = false;
                return;
            }
        }
        // A watch's new version takes its place (and older ones go) before
        // anything records what the file is — with scanning off. With it on,
        // nothing the watch has goes before the scan has settled clean
        // (MED-D7): taken in at the end of this pipeline, or when the scan
        // settles, whichever is later.
        self.finish_watch_version(id, false).await;
        // The finished file is what opens now; a preview of it is done with.
        preview::clear(&self.config.state_dir, Some(id));
        // Every route marks its files before the record says Completed (see
        // `mark_finished`); this is the backstop, and a no-op on a file that
        // already carries the same mark. It still runs before anything
        // records what the files are, so a scan's identity is taken of the
        // file as it will stay.
        mark_finished(&self.inner, id, None).await;
        // Queued before anything looks at the files, so an automatic
        // extraction finds a scan under way and waits for its result. A run
        // that was cut off may have queued it already, or even had it
        // settle: then it stands.
        let scanned = recovering && self.inner.lock().await.jobs.get(&id).is_some_and(|j| j.scan.is_some());
        if !scanned {
            self.queue_scan(id).await;
        }
        let Some(destination) = self.inner.lock().await.jobs.get(&id).map(|j| j.destination.clone()) else {
            return;
        };
        // Walking a finished torrent's folder is disk work, and this is
        // called from the task that has just finished a download.
        let found = tokio::task::spawn_blocking(move || {
            archive_job::ArchiveJob::detect(&archive_job::completed_files(&destination))
        })
        .await;
        if let Ok(Some(archive)) = found {
            let (policy, scan_allows, fresh) = {
                let mut inner = self.inner.lock().await;
                match inner.jobs.get_mut(&id) {
                    // A download re-run over a folder that was already
                    // extracted keeps what it knows rather than forgetting it.
                    Some(job) => {
                        let fresh = job.archive.is_none();
                        if fresh {
                            job.archive = Some(archive);
                        }
                        // The scan queued above may already have ended while
                        // the files were being looked at; a failed one does
                        // not let the archive extract on its own.
                        let scan_allows = job.scan.as_ref().is_none_or(scan_job::ScanJob::leaves_auto_extraction_open);
                        (inner.settings.archive.policy, scan_allows, fresh)
                    }
                    None => return,
                }
            };
            self.announce(id).await;
            // Recovering, an archive the cut-off run already knew keeps
            // whatever its extraction got to: never extracted twice.
            if policy == ArchivePolicy::Auto && scan_allows && (fresh || !recovering) {
                self.want_extraction(id, false).await;
            }
            if let Err(e) = self.persist().await {
                tracing::warn!(error = %e, "could not record what a finished download holds");
            }
        }
        // Whatever this download turned out to be — an archive, one volume of
        // somebody else's set, or nothing at all — finishing it may be what
        // another download was waiting for. Six parts of a RAR are six
        // downloads, and the one holding the archive finishes first.
        self.pump_extractions().await;
        // The exports it asked for when it was created (a rule's, or the
        // caller's): queued now; a rule's waits for the scan's verdict.
        self.queue_planned_exports(id).await;
        // The pipeline has run: a crash from here on finds nothing to redo.
        let ran = match self.inner.lock().await.jobs.get_mut(&id) {
            Some(job) if job.post_pending => {
                job.post_pending = false;
                true
            }
            _ => false,
        };
        if ran {
            if let Err(e) = self.persist().await {
                tracing::warn!(error = %e, "could not record that a completion's pipeline has run");
            }
            // What was held back for this pipeline may go now.
            self.settle_local_copies().await;
        }
        // A watch's version whose scan settled while this ran: the scan left
        // it to this pipeline, which has now done with the file.
        self.finish_watch_version(id, false).await;
    }

    /// Start, or start again, the extraction of `id`.
    ///
    /// The password is used for this attempt and is not kept: a wrong one is
    /// retried by asking again, and there is nowhere for a right one to be
    /// written down.
    pub async fn start_extraction(&self, id: DownloadId, password: Option<String>) -> ApiResult<()> {
        // 7-Zip is given the password as one line on its stdin, never as an
        // argument any process could read; a line break cannot be sent.
        if password.as_deref().is_some_and(|p| p.contains(['\r', '\n', '\0'])) {
            return Err(CoreApiError::InvalidRequest("a password cannot contain a line break".into()));
        }
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let state = job.state;
            let archive = job.archive.as_mut().ok_or(CoreApiError::InvalidRequest(
                "this download does not hold an archive".into(),
            ))?;
            if state != DownloadState::Completed {
                return Err(CoreApiError::InvalidTransition { action: "extract", state });
            }
            if job.scan.as_ref().is_some_and(|s| s.state == ScanState::Threat) {
                return Err(CoreApiError::InvalidRequest("the malware scanner reported a threat in this download".into()));
            }
            if !archive.can_start() {
                return Err(CoreApiError::InvalidTransition {
                    action: "extract",
                    state: DownloadState::Completed,
                });
            }
            archive.state = ExtractionState::Pending;
            archive.fault = None;
            archive.engine_detail = None;
            archive.current = archive.next_task().unwrap_or(0);
        }
        self.passwords.lock().await.insert(id, password);
        self.want_extraction(id, true).await;
        Ok(())
    }

    /// Stop the extraction of `id`. The download itself is untouched.
    pub async fn cancel_extraction(&self, id: DownloadId) -> ApiResult<()> {
        let running = {
            let mut inner = self.inner.lock().await;
            // Running now: the engine has to be told and then report back.
            // Only queued: it never started, so it is simply stopped.
            let live = inner.extracting.get(&id).map(|e| e.cancel.clone());
            if let Some(archive) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) {
                // Only something that is actually going anywhere can be
                // stopped. An extraction that had already finished — or
                // failed, or was never started — keeps what it says: a
                // cancel that arrived a moment too late must not turn a
                // folder full of extracted files into "Cancelled".
                if archive.state.is_active() || archive.state == ExtractionState::Pending {
                    archive.state = if live.is_some() { ExtractionState::Cancelling } else { ExtractionState::Cancelled };
                    archive.fault = None;
                }
                archive.wanted = false;
            }
            live
        };
        match running {
            Some(cancel) => cancel.store(true, Ordering::Relaxed),
            // Not running: it was queued, and taking it out of the queue is
            // the whole of stopping it.
            None => {
                self.announce(id).await;
                let _ = self.persist().await;
            }
        }
        Ok(())
    }

    /// Mark an archive as wanted and let the limit decide when it runs.
    ///
    /// Wanting is not permission: the scan gate is checked again when the
    /// pump picks it and once more immediately before it starts, so a scan
    /// that ends between the request and the start still has its say.
    async fn want_extraction(&self, id: DownloadId, by_user: bool) {
        {
            let mut inner = self.inner.lock().await;
            if let Some(archive) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) {
                archive.state = ExtractionState::Pending;
                archive.wanted = true;
                archive.by_user = by_user;
            }
        }
        self.announce(id).await;
        self.pump_extractions().await;
    }

    /// Start as many waiting extractions as the limit allows.
    ///
    /// The mirror of `dispatch`, and deliberately a different one: an
    /// extraction contends for the disk, a download for the line, and one
    /// must never take the other's slot.
    ///
    /// The return type is written out rather than inferred because the calls
    /// form a cycle — pump starts a task, the task finishes and pumps again —
    /// and an inferred future cannot be proved `Send` by looking at itself.
    /// Saying so here cuts the knot in one place.
    fn pump_extractions(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
        let _guard = self.extract_lock.lock().await;
        // Whatever could not start in this pass is not picked again in it.
        let mut tried: Vec<DownloadId> = Vec::new();
        loop {
            let next = {
                let mut inner = self.inner.lock().await;
                let concurrency = usize::from(inner.settings.archive.concurrency.clamp(1, MAX_EXTRACTIONS));
                if inner.extracting.len() >= concurrency {
                    return;
                }
                // A set that failed for a volume which has since arrived
                // goes back to the queue before anything else is decided.
                let arrived: Vec<DownloadId> = inner
                    .jobs
                    .values_mut()
                    .filter(|j| j.archive.as_ref().is_some_and(|a| a.state == ExtractionState::Failed))
                    .filter_map(|j| j.archive.as_mut().map(|a| (j.id, a.volume_arrived())))
                    .filter_map(|(id, changed)| changed.then_some(id))
                    .collect();
                // `Pending` alone means only that an archive was found:
                // under `Off` and `Ask` that is where it stays. `wanted` is
                // what the policy or the user set, and the scans of every
                // volume decide whether it may go now, later, or not at all.
                let mut ready = Vec::new();
                let mut refused = Vec::new();
                for j in inner.jobs.values() {
                    if inner.extracting.contains_key(&j.id)
                        || tried.contains(&j.id)
                        || !j.archive.as_ref().is_some_and(|a| a.wanted && a.state == ExtractionState::Pending)
                    {
                        continue;
                    }
                    match extraction_gate(&inner, j) {
                        scan_job::ExtractGate::Go => ready.push(j.id),
                        scan_job::ExtractGate::Wait => {}
                        scan_job::ExtractGate::Refuse => refused.push(j.id),
                    }
                }
                for id in &refused {
                    if let Some(a) = inner.jobs.get_mut(id).and_then(|j| j.archive.as_mut()) {
                        a.wanted = false;
                    }
                }
                let picked = ready.into_iter().find(|id| volumes_settled(&mut inner, *id));
                (picked, arrived.into_iter().chain(refused).collect::<Vec<_>>())
            };
            let (next, changed) = next;
            for id in changed {
                self.announce(id).await;
            }
            let Some(id) = next else { return };
            if !self.spawn_extraction(id).await {
                tried.push(id);
            }
        }
        })
    }

    /// Run the current task of `id`'s archive. `false` if it could not start.
    async fn spawn_extraction(&self, id: DownloadId) -> bool {
        if !self.authorise_extraction(id).await {
            return false;
        }
        let password = self.passwords.lock().await.get(&id).cloned().flatten();
        let (task, conflict) = {
            let mut inner = self.inner.lock().await;
            let settings = inner.settings.archive.clone();
            let Some(job) = inner.jobs.get_mut(&id) else { return false };
            let Some(archive) = job.archive.as_mut() else { return false };
            let Some(index) = archive.next_task() else {
                archive.state = ExtractionState::Complete;
                return false;
            };
            archive.current = index;
            archive.state = ExtractionState::Inspecting;
            archive.permille = 0;
            self.journal.record(Some(id.0), journal::EventKind::ExtractionStarted, None, None);
            let record = &archive.tasks[index];
            (record.as_task(), archive_job::conflict_of(settings.conflict))
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let run = archive_job::Run {
            engine: self.archive.read().unwrap().clone(),
            task,
            password,
            conflict,
            limits: self.config.archive_limits,
        };
        let me = self.me.clone();
        let inner_arc = self.inner.clone();
        let progress_inner = self.inner.clone();
        let (placing_inner, placing_store) = (self.inner.clone(), self.store.clone());
        let run_cancel = cancel.clone();
        // The lock is taken *before* the task is started and held until it
        // has been recorded. A scripted engine — and a very small archive —
        // can finish before this function gets to the insert, and an entry
        // inserted after its own task removed it never comes out again: the
        // slot stays occupied and nothing else ever extracts.
        let mut running = self.inner.lock().await;
        let handle = tokio::spawn(async move {
            let inspected_inner = inner_arc.clone();
            let result = archive_job::run(
                run,
                run_cancel,
                move |total_bytes, encrypted| {
                    // Reading the archive told us how big it is; the state
                    // moves off Inspecting and the bar has something to
                    // weigh this task by.
                    if let Ok(mut inner) = inspected_inner.try_lock() {
                        if let Some(a) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) {
                            let current = a.current;
                            if let Some(t) = a.tasks.get_mut(current) {
                                // bzip2 does not record what it expands to,
                                // so inspection legitimately answers zero.
                                // Unknown is better said as unknown than as
                                // "0 B", and better than losing a size that
                                // an earlier pass already established.
                                if total_bytes > 0 {
                                    t.total_bytes = Some(total_bytes);
                                }
                                t.encrypted = encrypted;
                            }
                            a.state = ExtractionState::Extracting;
                        }
                    }
                },
                move |permille| {
                    // A progress reading is worth a frame, never a wait: if
                    // the state is busy the next reading will do.
                    if let Ok(mut inner) = progress_inner.try_lock() {
                        if let Some(a) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) {
                            a.permille = permille;
                        }
                    }
                },
                // Saved before the move into the user's folder, so a crash
                // between the move and recording it is recognised (IR-5).
                move |to: PathBuf| async move {
                    if let Some(t) = placing_inner.lock().await.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()).and_then(|a| {
                        let current = a.current;
                        a.tasks.get_mut(current)
                    }) {
                        t.placing = Some(to);
                    }
                    if let Err(e) = placing_store.save(&placing_inner).await {
                        tracing::warn!(error = %e, "could not record where an extraction is moving its files");
                    }
                },
            )
            .await;

            if let Some(core) = me.upgrade() {
                if result.is_ok() && core.crash_after_placing.load(Ordering::Relaxed) {
                    return;
                }
                core.finish_extraction(id, result).await;
            }
        });

        running.extracting.insert(id, Extraction { cancel, task: handle });
        drop(running);
        self.announce(id).await;
        true
    }

    /// The last check before an extraction writes anything, made at the
    /// moment it would start rather than when it was asked for: every scan
    /// covering the archive still allows it, the files are the ones those
    /// scans were about, and every volume is a plain file in the download's
    /// own place.
    ///
    /// A clean verdict about a file that has since changed becomes `Changed`,
    /// and the request is withdrawn: an automatic one for good, a user's
    /// until they ask again, now seeing that the file changed.
    async fn authorise_extraction(&self, id: DownloadId) -> bool {
        // Identities are read off the lock: a torrent's folder can be many
        // files. What is compared is the identity each clean scan recorded.
        let covered: Vec<(DownloadId, PathBuf, Option<archive_job::ArchiveJob>)> = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return false };
            archive_set_members(&inner, job)
                .filter(|j| j.scan.as_ref().is_some_and(|s| s.state == ScanState::Clean))
                .map(|j| (j.id, j.destination.clone(), j.archive.clone()))
                .collect()
        };
        let seen = tokio::task::spawn_blocking(move || {
            covered.into_iter().map(|(i, d, a)| (i, scan_job::download_identity(&d, a.as_ref()))).collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();

        let (allowed, changed) = {
            let mut inner = self.inner.lock().await;
            let rescan = inner.settings.scan.enabled;
            let mut changed = Vec::new();
            for (i, now) in seen {
                if let Some(scan) = inner.jobs.get_mut(&i).and_then(|j| j.scan.as_mut()) {
                    if scan.state == ScanState::Clean && !scan_job::same(scan.identity.as_ref(), now.as_ref()) {
                        // Scanned again when scanning is on, and the
                        // extraction waits for that verdict; otherwise the
                        // old one is only `Changed`, which is the user's call.
                        *scan = if rescan {
                            scan_job::ScanJob { extracted: scan.extracted, ..scan_job::ScanJob::queued() }
                        } else {
                            scan_job::ScanJob { state: ScanState::Changed, ..scan.clone() }
                        };
                        changed.push(i);
                    }
                }
            }
            let Some(job) = inner.jobs.get(&id) else { return false };
            let gate = extraction_gate(&inner, job);
            let owned = volumes_owned(job);
            let allowed = gate == scan_job::ExtractGate::Go && owned && changed.is_empty();
            if !allowed && gate != scan_job::ExtractGate::Wait {
                if let Some(a) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) {
                    a.wanted = false;
                }
                if !owned {
                    tracing::warn!(%id, "an archive volume is not a plain file this download owns; not extracting");
                }
            }
            (allowed, changed)
        };
        for i in changed.iter().copied().chain((!allowed).then_some(id)) {
            self.announce(i).await;
        }
        if !changed.is_empty() {
            let _ = self.persist().await;
            self.pump_scans().await;
        }
        allowed
    }

    /// Record what an extraction did and move on to the next.
    async fn finish_extraction(&self, id: DownloadId, result: Result<archive_job::Done, voltget_archive::ArchiveError>) {
        let mut extracted_all = false;
        let more = {
            let mut inner = self.inner.lock().await;
            inner.extracting.remove(&id);
            let delete_after = inner.settings.archive.delete_after;
            let Some(archive) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) else {
                return;
            };
            archive.permille = 0;
            let more = match result {
                Ok(done) => {
                    let current = archive.current;
                    if let Some(t) = archive.tasks.get_mut(current) {
                        t.placing = None;
                        t.output = Some(done.output);
                        // The engine counted what it wrote, so a size the
                        // listing could not give is known by now.
                        if let Some(n) = [done.total_bytes, done.bytes].into_iter().find(|n| *n > 0) {
                            t.total_bytes = Some(n);
                        }
                        t.encrypted = done.encrypted;
                        t.done = true;
                    }
                    match archive.next_task() {
                        Some(next) => {
                            archive.current = next;
                            archive.state = ExtractionState::Pending;
                            true
                        }
                        None => {
                            archive.state = ExtractionState::Complete;
                            archive.fault = None;
                            archive.wanted = false;
                            // Not now: once nothing else needs it.
                            archive.delete_pending = delete_after;
                            extracted_all = true;
                            self.journal.record(Some(id.0), journal::EventKind::ExtractionCompleted, None, None);
                            false
                        }
                    }
                }
                Err(voltget_archive::ArchiveError::Cancelled) => {
                    if let Some(t) = archive.tasks.get_mut(archive.current) {
                        t.placing = None;
                    }
                    archive.state = ExtractionState::Cancelled;
                    archive.fault = None;
                    archive.wanted = false;
                    false
                }
                Err(e) => {
                    if let Some(t) = archive.tasks.get_mut(archive.current) {
                        t.placing = None;
                    }
                    // A missing password is a question, not a failure: the
                    // state says what is wanted and the user can answer it.
                    archive.state = if e.needs_password() {
                        ExtractionState::WaitingForPassword
                    } else {
                        ExtractionState::Failed
                    };
                    if let voltget_archive::ArchiveError::Engine(detail) = &e {
                        archive.engine_detail = Some(detail.clone());
                    }
                    archive.fault = Some(archive_job::fault_of(&e));
                    archive.wanted = false;
                    let code = archive.fault.as_ref().map(|f| vault::snake(&f.code)).unwrap_or_default();
                    self.journal.record(Some(id.0), journal::EventKind::ExtractionFailed, Some(&code), None);
                    false
                }
            };
            // What came out is scanned too, and is due under the same lock
            // that says the extraction is done: nothing in between may see
            // a finished extraction whose scan is not yet to come, and
            // delete an archive the settings delete after extracting.
            if extracted_all {
                scan_job::mark_extracted_scan(&mut inner, id);
            }
            more
        };
        // A password is good for one attempt. Keeping it would mean keeping
        // it somewhere, and there is nowhere it should be kept.
        if !more {
            self.passwords.lock().await.remove(&id);
        }
        self.announce(id).await;
        if let Err(e) = self.persist().await {
            tracing::warn!(error = %e, "could not record how an extraction ended");
        }
        if extracted_all {
            self.pump_scans().await;
        }
        self.pump_extractions().await;
        self.settle_local_copies().await;
    }

    /// The last step of finished downloads' pipelines: removing what was
    /// asked to go once nothing still needs it (MP3 Phase L, IR-2).
    ///
    /// - An archive the settings delete after extracting goes once the scan
    ///   of what came out lets it (clean, or no scanner to ask), no export
    ///   of any of its volumes is unfinished, no extraction needs it, and
    ///   it is still the file its clean scan was about. A threat in what came
    ///   out, or a scan that failed, keeps it: the user decides.
    /// - A verified export's local copy that an extraction still needed
    ///   goes once none does (`LocalKept::Extracting`), checked against
    ///   what was exported as always.
    ///
    /// Called whenever a step of a pipeline ends and once at start-up.
    /// What cannot go yet waits for the next call; nothing is ever removed
    /// early, only kept longer.
    pub(crate) async fn settle_local_copies(&self) {
        type Due = (DownloadId, PathBuf, archive_job::ArchiveJob, Option<Option<scan_job::Identity>>, Vec<PathBuf>);
        let (released, due, touched) = {
            let mut inner = self.inner.lock().await;
            let released: Vec<(DownloadId, u32, PathBuf)> = inner
                .jobs
                .values()
                // A download whose own pipeline has not run to its end
                // (`post_pending`) keeps its copy until it has.
                .filter(|j| !j.post_pending)
                .flat_map(|j| j.exports.iter().filter(|e| e.local_kept == Some(cloud::LocalKept::Extracting)).map(move |e| (j.id, e.seq, j.destination.clone())))
                .filter(|(_, _, path)| !extraction_needs(&inner, path))
                .collect();
            for (id, seq, _) in &released {
                if let Some(e) = inner.jobs.get_mut(id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == *seq)) {
                    e.local_kept = None;
                }
            }
            // A verified export that waited for the download's other exports
            // (O-CLD-D1): once none is left to send the file, the copy goes,
            // once for all of them, or waits for an extraction as any would.
            let mut released = released;
            let waited: Vec<(DownloadId, PathBuf)> = inner
                .jobs
                .values()
                .filter(|j| {
                    !j.post_pending
                        && !j.scan.as_ref().is_some_and(|s| s.state.is_active())
                        && j.exports.iter().all(|e| e.state.is_finished())
                        && j.exports.iter().any(|e| e.delete_deferred)
                })
                .map(|j| (j.id, j.destination.clone()))
                .collect();
            for (id, path) in waited {
                let extracting = extraction_needs(&inner, &path);
                let Some(job) = inner.jobs.get_mut(&id) else { continue };
                let mut first = None;
                for e in job.exports.iter_mut().filter(|e| e.delete_deferred) {
                    e.delete_deferred = false;
                    if extracting {
                        e.local_kept = Some(cloud::LocalKept::Extracting);
                    } else if first.is_none() {
                        first = Some(e.seq);
                    } else {
                        // The one removal below stands for every export that
                        // asked for it.
                        e.local_removed = true;
                    }
                }
                if let Some(seq) = first {
                    released.push((id, seq, path));
                }
            }
            let pending: Vec<DownloadId> = inner.jobs.values().filter(|j| j.archive.as_ref().is_some_and(|a| a.delete_pending)).map(|j| j.id).collect();
            let mut due: Vec<Due> = Vec::new();
            let mut touched: Vec<DownloadId> = released.iter().map(|(id, _, _)| *id).collect();
            for id in pending {
                let Some(job) = inner.jobs.get(&id) else { continue };
                let Some(archive) = job.archive.as_ref() else { continue };
                let volumes: Vec<PathBuf> = archive.volumes().map(Path::to_path_buf).collect();
                let extracted = job.scan.as_ref().and_then(|s| s.extracted);
                // An interrupted scan of what came out is scanned again
                // after a restart: still to come, not a verdict.
                let scanning = job.scan.as_ref().is_some_and(|s| s.state.is_active()) || extracted.is_some_and(|x| x.is_active() || x == ScanState::Interrupted);
                let exporting = inner.jobs.values().any(|j| {
                    j.exports.iter().any(|e| !e.state.is_finished()) && volumes.iter().any(|v| v == &j.destination || v.starts_with(&j.destination))
                });
                // A volume that is a download whose pipeline a crash cut off
                // has not been scanned or exported yet: not deleted before.
                let unsettled = inner.jobs.values().any(|j| j.post_pending && volumes.iter().any(|v| v == &j.destination || v.starts_with(&j.destination)));
                if archive.needs_volumes() || scanning || exporting || unsettled {
                    continue;
                }
                let lets_go = extracted.is_none_or(|x| matches!(x, ScanState::Clean | ScanState::Unavailable));
                let clean = job.scan.as_ref().filter(|s| s.state == ScanState::Clean).map(|s| s.identity);
                let (destination, record) = (job.destination.clone(), archive.clone());
                if let Some(a) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) {
                    a.delete_pending = false;
                }
                touched.push(id);
                if lets_go {
                    due.push((id, destination, record, clean, volumes));
                } else {
                    tracing::info!(%id, "what came out of the archive was not found clean; the archive is kept");
                }
            }
            (released, due, touched)
        };
        for (id, seq, path) in released {
            self.remove_local_after_export(id, seq, &path).await;
        }
        for (id, destination, record, clean, volumes) in due {
            // The archive the clean scan was about, not a file that has
            // since taken its place.
            if let Some(expected) = clean {
                let at = destination.clone();
                let now = tokio::task::spawn_blocking(move || scan_job::download_identity(&at, Some(&record))).await.unwrap_or(None);
                if !scan_job::same(expected.as_ref(), now.as_ref()) {
                    tracing::info!(%id, "the archive changed after it was scanned; it is kept");
                    continue;
                }
            }
            // Every volume, and only now — and only a volume that is this
            // download's own file or sits beside it or inside its folder,
            // whatever the record says (SEC-01).
            for volume in &volumes {
                if !archive_job::volume_belongs_to(&destination, volume) {
                    tracing::warn!(%id, "an archive volume outside the download's folder is kept");
                    continue;
                }
                // And shown to be a file VoltGet fetched: a torrent's folder
                // can hold the user's own archives as well.
                if !self.made_by_a_download(id, volume).await {
                    tracing::info!(%id, "an extracted archive's file is not shown to be one that was downloaded; it is kept");
                    continue;
                }
                match tokio::fs::remove_file(volume).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!(%id, error = %e, "could not delete an extracted archive"),
                }
            }
            tracing::info!(%id, "the extracted archive was deleted, as the settings ask");
        }
        if !touched.is_empty() {
            if let Err(e) = self.persist().await {
                tracing::warn!(error = %e, "could not record what was removed after a download's pipeline");
            }
            for id in touched {
                self.announce(id).await;
            }
        }
    }

    /// Tell subscribers that this download's archive moved.
    ///
    /// A progress event rather than a state change: the *download* has not
    /// changed state and saying it had would be a lie. The numbers in it are
    /// the download's own, unchanged, which is the point.
    async fn announce(&self, id: DownloadId) {
        let progress = {
            let inner = self.inner.lock().await;
            inner.jobs.get(&id).map(|job| DownloadProgress {
                id,
                state: job.state,
                downloaded_bytes: job.downloaded_bytes,
                total_bytes: job.total_bytes,
                speed_bps: 0,
                eta_seconds: None,
                multi_link_active: job.multi_link_active,
                per_interface: job.per_interface.clone(),
                volt_boost: None,
                segments: None,
                retrying: false,
                torrent: job.torrent.as_deref().map(torrent_job::TorrentJob::summary),
                debrid: job.debrid.as_ref().map(debrid_job::DebridJob::summary),
                archive: job.archive.as_ref().map(archive_job::ArchiveJob::summary),
                scan: job.scan.as_ref().map(scan_job::ScanJob::summary),
                exports: job.exports.iter().map(cloud::ExportJob::summary).collect(),
                source: None,
                range_map: None,
                capture: job.capture,
            })
        };
        if let Some(progress) = progress {
            self.emit(CoreEvent::DownloadProgress(progress));
        }
    }

    /// Follow a running extraction, so its bar moves.
    ///
    /// The engine reports as often as it likes; this turns that into one
    /// event per progress interval, the same cadence a download reports on.
    fn start_extraction_ticker(state: &Arc<CoreState>) {
        let me = Arc::downgrade(state);
        let interval = state.config.progress_interval.max(Duration::from_millis(100));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(core) = me.upgrade() else { return };
                if core.shutting_down.load(Ordering::Relaxed) {
                    return;
                }
                let running: Vec<DownloadId> = core.inner.lock().await.extracting.keys().copied().collect();
                for id in running {
                    core.announce(id).await;
                }
            }
        });
    }

    /// The archive settings, as they are now.
    pub async fn archive_settings(&self) -> ArchiveSettings {
        self.with_engine(self.inner.lock().await.settings.archive.clone())
    }

    /// Change the archive settings. Everything is validated, and nothing
    /// here can start or stop an extraction on its own.
    pub async fn set_archive_settings(&self, mut update: ArchiveSettings) -> ApiResult<()> {
        update.concurrency = update.concurrency.clamp(1, MAX_EXTRACTIONS);
        // The engine is found, not set: whatever a caller sends is ignored.
        // A chosen 7-Zip is set only through `set_archive_engine_path`, which
        // checks it; this keeps the one already chosen.
        update.engine_path = None;
        update.engine_version = None;
        update.engine_problem = None;
        {
            let mut inner = self.inner.lock().await;
            update.custom_engine = inner.settings.archive.custom_engine.clone();
            inner.settings.archive = update;
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        // A raised limit may let a waiting extraction start.
        self.pump_extractions().await;
        Ok(())
    }

    /// Fill in what was found to run. The three engine fields are never
    /// stored, so they cannot go stale in the job store.
    fn with_engine(&self, mut settings: ArchiveSettings) -> ArchiveSettings {
        settings.concurrency = settings.concurrency.clamp(1, MAX_EXTRACTIONS);
        let found = self.archive_engine.read().unwrap().clone();
        settings.engine_path = found.path;
        settings.engine_version = found.version;
        settings.engine_problem = found.problem;
        settings
    }

    /// Waits at `place`, where a test holds a torrent there ([`Self::hold_torrent_for_test`]).
    /// In the program nothing ever does.
    pub(crate) async fn torrent_gate(&self, place: &'static str) {
        let gate = self.torrent_gates.lock().unwrap_or_else(|e| e.into_inner()).remove(place);
        if let Some((reached, go)) = gate {
            let _ = reached.send(());
            let _ = go.await;
        }
    }

    /// Use a particular 7-Zip, or go back to looking for one (`None`).
    ///
    /// The chosen file is checked before anything changes: it has to be
    /// the 7-Zip console program (`7z.exe`; `7zz` or `7z` on Linux), a real
    /// file at an absolute path, and say it is a 7-Zip this
    /// adapter understands. One that is not is refused with the reason, and
    /// the 7-Zip in use stays in use. An extraction already running goes on
    /// with the one it started with.
    pub async fn set_archive_engine_path(&self, path: Option<String>) -> ApiResult<ArchiveSettings> {
        let scratch = self.config.state_dir.join("archive");
        let path = path.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
        let engine: Arc<dyn ArchiveEngine> = match &path {
            Some(p) => {
                let named = std::path::Path::new(p);
                let is_7z = named.file_name().is_some_and(voltget_archive::sevenzip::is_console_name);
                if !named.is_absolute() || !is_7z {
                    let why = if cfg!(target_os = "linux") {
                        "choose 7zz or 7z, the 7-Zip console program"
                    } else {
                        "choose 7z.exe, the 7-Zip console program"
                    };
                    return Err(CoreApiError::InvalidRequest(why.into()));
                }
                Arc::new(voltget_archive::sevenzip::SevenZip::at(p, scratch).await)
            }
            None => Arc::new(voltget_archive::sevenzip::SevenZip::discover(scratch).await),
        };
        let found = engine.availability().await.unwrap_or_default();
        if path.is_some() && !found.present() {
            return Err(CoreApiError::InvalidRequest(format!(
                "that 7-Zip cannot be used: {}",
                found.problem.unwrap_or_else(|| "it did not say what it is".into())
            )));
        }
        *self.archive.write().unwrap() = engine;
        *self.archive_engine.write().unwrap() = found;
        let settings = {
            let mut inner = self.inner.lock().await;
            inner.settings.archive.custom_engine = path;
            inner.settings.archive.clone()
        };
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        self.pump_extractions().await;
        Ok(self.with_engine(settings))
    }
}

/// Putting the Core into a state a test needs, without the time it would
/// normally take to get there.
#[cfg(feature = "test-support")]
impl CoreState {
    /// Register a download that has already finished, with `destination`
    /// already on disk, and run everything that happens when one does.
    ///
    /// Archive handling starts where a download ends, and a test about it
    /// should not have to run a transfer first.
    #[doc(hidden)]
    pub async fn complete_for_test(&self, destination: &Path) -> DownloadId {
        let parent = destination.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut req = CreateDownloadRequest::new("https://example.invalid/finished".to_string(), parent.to_string_lossy().into_owned());
        req.start_immediately = false;
        let id = self.create_download(req).await.expect("a job can be registered");
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).expect("the job that was just made");
            job.destination = destination.to_path_buf();
            job.state = DownloadState::Completed;
            job.completed_at_unix = Some(unix_now());
            job.post_pending = true;
            job.total_bytes = Some(1);
            job.downloaded_bytes = 1;
            job.wanted = false;
            job.owned = owned::record_for_test(destination);
        }
        self.after_completion(id).await;
        id
    }

    /// Ask for the automatic extraction of `id` now, whatever its scan has
    /// said: the moment at which `after_completion` used to ask when the
    /// scan ended while the archive was being detected. For proving that
    /// the request is not the permission.
    #[doc(hidden)]
    pub async fn want_auto_extraction_for_test(&self, id: DownloadId) {
        self.want_extraction(id, false).await;
    }

    /// Register a download that is *not* finished, with `destination` as the
    /// file it is writing. For testing what happens to something else while
    /// this one is still going.
    #[doc(hidden)]
    pub async fn hold_for_test(&self, destination: &Path) -> DownloadId {
        let parent = destination.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut req = CreateDownloadRequest::new("https://example.invalid/holding".to_string(), parent.to_string_lossy().into_owned());
        req.start_immediately = false;
        let id = self.create_download(req).await.expect("a job can be registered");
        let mut inner = self.inner.lock().await;
        let job = inner.jobs.get_mut(&id).expect("the job that was just made");
        job.destination = destination.to_path_buf();
        job.state = DownloadState::Downloading;
        id
    }

    /// The next seeding start stops after reading the torrent's choices and
    /// before giving it to the engine: the first receiver hears it got there,
    /// the sender lets it go on.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn hold_seeding_start_for_test(&self) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel();
        *self.seed_start_gate.lock().unwrap() = Some((reached_tx, go_rx));
        (reached_rx, go_tx)
    }

    /// The next torrent that comes to `place` says so (first) and waits
    /// there (second). "look": it found files at its places which may be
    /// someone else's, and is in the engine without leave to write. "choice":
    /// it is about to be told of other files chosen. "finish": its run is
    /// over, and that is not recorded yet.
    #[doc(hidden)]
    pub fn hold_torrent_for_test(&self, place: &'static str) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel();
        self.torrent_gates.lock().unwrap().insert(place, (reached_tx, go_rx));
        (reached_rx, go_tx)
    }

    /// A start of torrent `id` that is cut off once what is in its folder is
    /// written down, before its run looks into it.
    #[doc(hidden)]
    pub async fn cut_off_torrent_start_for_test(&self, id: DownloadId) {
        let engine = self.torrent.lock().await.clone().expect("the torrent engine runs");
        self.look_before_torrent(id, &engine).await;
    }

    /// From now on an extraction that has moved its files into place stops
    /// there without recording it, as a process ended at that moment would.
    #[doc(hidden)]
    pub fn crash_after_placing_for_test(&self) {
        self.crash_after_placing.store(true, Ordering::Relaxed);
    }

    /// Record `destination` as a download that completed, persisted as the
    /// routes persist a completion, and stop there, as a crash right after
    /// would: nothing of the pipeline that follows a completion runs.
    #[doc(hidden)]
    pub async fn complete_cut_off_for_test(&self, destination: &Path) -> DownloadId {
        let parent = destination.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut req = CreateDownloadRequest::new("https://example.invalid/cut-off".to_string(), parent.to_string_lossy().into_owned());
        req.start_immediately = false;
        let id = self.create_download(req).await.expect("a job can be registered");
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).expect("the job that was just made");
            job.destination = destination.to_path_buf();
            job.state = DownloadState::Completed;
            job.completed_at_unix = Some(unix_now());
            job.post_pending = true;
            job.total_bytes = Some(1);
            job.downloaded_bytes = 1;
            job.wanted = false;
            job.owned = owned::record_for_test(destination);
        }
        self.persist().await.expect("the completion is recorded");
        id
    }

    /// Run the pipeline that follows a completion again, as a start-up
    /// finding it cut off would. For proving each step happens once.
    #[doc(hidden)]
    pub async fn rerun_completion_pipeline_for_test(&self, id: DownloadId) {
        self.run_completion_pipeline(id, true).await;
    }

    /// Let a held download finish, and run everything a completion runs.
    #[doc(hidden)]
    pub async fn finish_held_for_test(&self, id: DownloadId) {
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.state = DownloadState::Completed;
                job.completed_at_unix = Some(unix_now());
                job.post_pending = true;
                job.owned = owned::record_for_test(&job.destination);
            }
        }
        self.after_completion(id).await;
    }
}

/// Whether every file this download's next archive is made of has finished
/// downloading.
///
/// A multi-volume set is usually several downloads, and the one that holds
/// the archive finishes first. Extracting then would read files another
/// download is still writing — which is not a hypothetical: 7-Zip refuses
/// with "the process cannot access the file", and a set that got past that
/// would be extracted from a hole.
///
/// The volume list is refreshed from the folder at the same time, because a
/// part that had not arrived when the first one finished has arrived by now.
fn volumes_settled(inner: &mut Inner, id: DownloadId) -> bool {
    let Some(job) = inner.jobs.get(&id) else { return false };
    let Some(archive) = job.archive.as_ref() else { return false };
    let Some(index) = archive.next_task() else { return false };
    let Some(record) = archive.tasks.get(index) else { return false };
    let Some(first) = record.volumes.first() else { return false };

    // By name rather than by what is on disk: a part that has not arrived
    // yet is precisely the case this exists for, and it is not a file to
    // compare against. 7-Zip opens every volume of a set, not just the one
    // it is pointed at, so one part still being written stops the lot.
    let first = first.clone();
    let busy = inner
        .jobs
        .values()
        .any(|j| j.state != DownloadState::Completed && voltget_archive::detect::same_set(&first, &j.destination));
    if busy {
        return false;
    }
    let volumes = voltget_archive::detect::siblings(&first);
    if let Some(record) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()).and_then(|a| a.tasks.get_mut(index)) {
        record.volumes = volumes;
    }
    true
}

/// `job` and every other finished download holding a volume of the archive
/// `job` would extract next: a set of RAR parts is often several downloads,
/// and each one's scan has a say.
/// Whether an extraction still reads `path`, or a file inside it (a
/// torrent's folder): a volume of an archive that is running, waiting its
/// turn, waiting for its password, or can be run again.
fn extraction_needs(inner: &Inner, path: &Path) -> bool {
    inner.jobs.values().any(|j| j.archive.as_ref().is_some_and(|a| a.needs_volumes() && a.volumes().any(|v| v == path || v.starts_with(path))))
}

fn archive_set_members<'a>(inner: &'a Inner, job: &'a JobRecord) -> impl Iterator<Item = &'a JobRecord> + 'a {
    let first = job
        .archive
        .as_ref()
        .and_then(|a| a.next_task().and_then(|i| a.tasks.get(i)))
        .and_then(|t| t.volumes.first());
    std::iter::once(job).chain(inner.jobs.values().filter(move |other| {
        other.id != job.id
            && other.state == DownloadState::Completed
            && first.is_some_and(|f| voltget_archive::detect::same_set(f, &other.destination))
    }))
}

/// What the scans of every download in the set say about extracting now.
fn extraction_gate(inner: &Inner, job: &JobRecord) -> scan_job::ExtractGate {
    let by_user = job.archive.as_ref().is_some_and(|a| a.by_user);
    archive_set_members(inner, job).fold(scan_job::ExtractGate::Go, |gate, j| {
        gate.and(scan_job::ExtractGate::of(j.scan.as_ref(), by_user))
    })
}

/// Every volume of the archive `job` would extract next is a plain file —
/// not a link to somewhere else — where this download put its data: inside
/// its folder, or beside its file. A part the user placed there themselves
/// belongs to the set (that is how sets arrive); a path that leads out of
/// the download's own place does not.
fn volumes_owned(job: &JobRecord) -> bool {
    let Some(task) = job.archive.as_ref().and_then(|a| a.next_task().and_then(|i| a.tasks.get(i))) else {
        return false;
    };
    let home = if job.destination.is_dir() { Some(job.destination.as_path()) } else { job.destination.parent() };
    let Some(home) = home else { return false };
    task.volumes.iter().all(|v| {
        let plain = std::fs::symlink_metadata(v).is_ok_and(|m| m.file_type().is_file());
        let inside = v.starts_with(home) && !v.components().any(|c| matches!(c, std::path::Component::ParentDir));
        plain && inside
    })
}

/// The largest `.torrent` file the Core accepts. Real ones are kilobytes to a
/// few megabytes; the ceiling is the shell's own.
pub const MAX_TORRENT_FILE: usize = 32 * 1024 * 1024;

/// The most extractions VoltGet will run at once, whatever is configured.
/// They contend for one disk; more of them is slower, not faster.
const MAX_EXTRACTIONS: u8 = 4;

/// How often a free file name is looked for again when another download took
/// it meanwhile.
const NAME_TRIES: usize = 8;

    impl CoreState {

    /// Subscribe to Core events.
    ///
    /// A subscriber that falls behind will be told it lagged rather than
    /// silently given stale data; the correct response is to call
    /// [`Self::snapshot`] and resynchronise.
    /// The application updater, if this Core has one.
    pub fn updater(&self) -> Option<Arc<voltget_update::UpdateService>> {
        self.updater.clone()
    }

    /// What loading the job store had to recover from this start, if
    /// anything: for a notice the user can act on, and for diagnostics.
    pub fn store_recovery(&self) -> Option<StoreRecovery> {
        self.store_recovery.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CoreEvent> {
        self.events.subscribe()
    }

    fn emit(&self, event: CoreEvent) {
        // Nothing about an Add dialog's pre-download reaches the shells.
        if !self.hidden.allows(&event) {
            return;
        }
        // An error here only means nobody is listening.
        let _ = self.events.send(event);
    }

    // ── downloads ──────────────────────────────────────────────────────────

    /// Register a download. Starts it when the request says so.
    pub async fn create_download(&self, req: CreateDownloadRequest) -> ApiResult<DownloadId> {
        self.create_download_keyed(req).await.map(|(id, _)| id)
    }

    /// Register a download and report whether it already existed.
    ///
    /// When the request carries an `idempotency_key` already used by an
    /// existing download, that download's id is returned with `true` and
    /// nothing is created. Otherwise the job is written to the job store,
    /// synced to disk, before this returns; if that write fails the job is
    /// removed again and the error returned, so a success always means the
    /// download survives a crash. Browser handoffs depend on exactly that: the
    /// browser's own download is only cancelled after this returns `Ok`.
    pub async fn create_download_keyed(
        &self,
        req: CreateDownloadRequest,
    ) -> ApiResult<(DownloadId, bool)> {
        // A Metalink document is not the download: each file it describes
        // is, with its mirrors and digest. The first file's id is returned;
        // the others are announced like any new download.
        if req.torrent.is_none() && req.media.is_none() && metalink::is_metalink_url(&req.url) {
            // Its files would come without an agent's bounds.
            if req.agent {
                return Err(CoreApiError::InvalidRequest(automation::NO_METALINK.into()));
            }
            let ids = self.create_from_metalink(req).await?;
            return Ok((ids[0], false));
        }
        self.warm_folder_of(&req).await;
        let creating = self.create_lock.lock().await;
        let (id, summary) = match self.register(&req).await? {
            Registered::Existing(id) => return Ok((id, true)),
            Registered::New(id, summary) => (id, summary),
        };
        if let Err(e) = self.persist().await {
            // Not durable, so it does not exist: nothing may act on it, and a
            // retry with the same key must create it rather than find it.
            self.unregister(&[id]).await;
            return Err(e);
        }
        drop(creating);
        self.emit(CoreEvent::DownloadCreated(*summary));

        if req.start_immediately && req.hold.is_none() {
            self.dispatch().await;
        }
        Ok((id, false))
    }

    /// Create many downloads with one write of the job store, not one per
    /// download: a 1,000-line batch into a large library would otherwise
    /// rewrite the whole store 1,000 times. The same guarantee as a single
    /// create holds for the set: `Ok` entries are on disk; if the one write
    /// fails, none of them exists and each is reported with the error.
    pub(crate) async fn create_downloads(&self, reqs: Vec<CreateDownloadRequest>) -> Vec<ApiResult<DownloadId>> {
        if let Some(first) = reqs.first() {
            self.warm_folder_of(first).await;
        }
        let creating = self.create_lock.lock().await;
        let mut out = Vec::with_capacity(reqs.len());
        let mut made = Vec::new();
        for req in &reqs {
            match self.register(req).await {
                Ok(Registered::New(id, summary)) => {
                    made.push((id, summary, req.start_immediately && req.hold.is_none()));
                    out.push(Ok(id));
                }
                Ok(Registered::Existing(id)) => out.push(Ok(id)),
                Err(e) => out.push(Err(e)),
            }
        }
        if made.is_empty() {
            return out;
        }
        if let Err(e) = self.persist().await {
            let ids: Vec<DownloadId> = made.iter().map(|m| m.0).collect();
            self.unregister(&ids).await;
            let message = e.to_string();
            for r in &mut out {
                if matches!(r, Ok(id) if ids.contains(id)) {
                    *r = Err(CoreApiError::Store(message.clone()));
                }
            }
            return out;
        }
        drop(creating);
        let start = made.iter().any(|m| m.2);
        for (_, summary, _) in made {
            self.emit(CoreEvent::DownloadCreated(*summary));
        }
        if start {
            self.dispatch().await;
        }
        out
    }

    /// Take created-but-not-durable jobs back out.
    async fn unregister(&self, ids: &[DownloadId]) {
        let mut inner = self.inner.lock().await;
        for id in ids {
            inner.jobs.remove(id);
            inner.queues.forget(*id);
        }
    }

    /// Validate a request and add its job in memory (not yet on disk).
    /// Callers hold `create_lock` and persist.
    async fn register(&self, req: &CreateDownloadRequest) -> ApiResult<Registered> {
        self.register_at(req, None).await
    }

    /// [`Self::register`], with the destination given exactly rather than
    /// worked out: a torrent made of files already there (Torrent Creator)
    /// is checked where they are, never given a folder of its own.
    pub(crate) async fn register_at(&self, req: &CreateDownloadRequest, exact: Option<String>) -> ApiResult<Registered> {
        self.register_with(req, exact, None).await
    }

    /// [`Self::register_at`]; with `pre`, the job is an Add dialog's hidden
    /// pre-download (`predownload`): hidden from the moment it exists, in no
    /// queue until Download Now, and journaled then, not now.
    pub(crate) async fn register_with(&self, req: &CreateDownloadRequest, exact: Option<String>, pre: Option<predownload::PreDownload>) -> ApiResult<Registered> {
        if req.url.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest("url is empty".into()));
        }
        // A torrent is checked as a torrent. Its URL is a magnet link, and
        // its identity is the info hash rather than the URL, so the same
        // torrent offered twice is recognised however it was written — as a
        // link, as a file, with trackers or without.
        let mut req = req.clone();
        // A login written into the URL is moved to where logins are kept
        // (sealed), so the URL stored and shown never carries a password.
        credentials::lift_userinfo(&mut req)?;
        let torrent = match req.torrent.clone() {
            Some(t) => match self.plan_torrent(&mut req, &t).await? {
                PlannedTorrent::Existing(id) => return Ok(Registered::Existing(id)),
                PlannedTorrent::New(job) => {
                    // The `.torrent` the user gave is the metadata: it goes
                    // where metadata fetched from the swarm goes, so the
                    // first start uses it rather than asking peers for what
                    // is already here, and it leaves the request, which the
                    // job store writes out as JSON on every save.
                    if let Some(bytes) = req.torrent.as_mut().and_then(|t| t.torrent_file.take()) {
                        self.keep_torrent_metadata(&job.info_hash, &bytes).await?;
                    }
                    Some(*job)
                }
            },
            None => {
                // Validate at the boundary: the shell's input is untrusted,
                // and a bad scheme should be refused here rather than deep in
                // the connector.
                let parsed: http::Uri = req
                    .url
                    .parse()
                    .map_err(|_| CoreApiError::InvalidRequest("not a valid URL".into()))?;
                match parsed.scheme_str().map(str::to_ascii_lowercase).as_deref() {
                    Some("http") | Some("https") | Some("ftp") | Some("ftps") | Some("ftpes") => {}
                    // Windows Media streams: only as media, which FFmpeg records.
                    Some("mms") | Some("mmsh") | Some("mmst") => {
                        if req.media.is_none() {
                            req.media = Some(MediaRequest::new(MediaKind::Mms, voltget_media::Quality::Best));
                        }
                    }
                    other => {
                        return Err(CoreApiError::InvalidRequest(format!(
                            "unsupported scheme: {}",
                            other.unwrap_or("(none)")
                        )))
                    }
                }
                None
            }
        };
        // Rules first, so what they set goes through every check below like
        // anything the user typed (`rules`).
        let given = req.destination_dir.clone();
        let (rules_applied, _) = self.apply_rules(&mut req).await;
        // An agent's download starts only while its folder is the one it was
        // given (`spawn_session`): a rule's folder is kept as resolved too.
        if req.agent && req.destination_dir != given && !req.destination_dir.trim().is_empty() {
            req.destination_dir = automation::resolved_folder(PathBuf::from(req.destination_dir.trim())).await.map_err(CoreApiError::InvalidRequest)?.to_string_lossy().into_owned();
        }
        let (tags, sources, checksum, mirror_logins) = vault::vault_parts(&mut req)?;
        let req = &req;

        credentials::validate(req)?;
        // Media that needs a helper VoltGet cannot run is refused now, with
        // the reason, rather than accepted to fail later.
        if let Some(media) = &req.media {
            self.check_media_helpers(media).await?;
            if media.audio_language.as_deref().is_some_and(|l| !MediaRequest::is_language_tag(l)) {
                return Err(CoreApiError::InvalidRequest("the audio language must be a language tag, such as de or pt-BR".into()));
            }
            media_analysis::validate_media_request(media)?;
        }
        // The same placement rules as a batch: a folder that is a full path,
        // and a queue and a category that exist.
        if !req.destination_dir.trim().is_empty() && !std::path::Path::new(req.destination_dir.trim()).is_absolute() {
            return Err(CoreApiError::InvalidRequest("the folder must be a full path".into()));
        }
        {
            let inner = self.inner.lock().await;
            if req.queue.is_some_and(|q| inner.queues.get(q).is_none()) {
                return Err(CoreApiError::InvalidRequest(queues::QueueError::Unknown.to_string()));
            }
            if req.category.as_deref().is_some_and(|c| inner.categories.get(c).is_none()) {
                return Err(CoreApiError::InvalidRequest(categories::CategoryError::Unknown.to_string()));
            }
        }
        // A planned media download (F18) that cannot fit is refused now.
        if let Some(need) = req.media.as_ref().and_then(|m| m.space_needed) {
            let folder = if req.destination_dir.trim().is_empty() {
                self.default_dir(&self.inner.lock().await.settings)
            } else {
                PathBuf::from(req.destination_dir.trim())
            };
            media_analysis::check_room(&folder, need)?;
        }
        if let Some(key) = &req.idempotency_key {
            if key.is_empty() || key.len() > 128 || key.chars().any(char::is_control) {
                return Err(CoreApiError::InvalidRequest("invalid idempotency key".into()));
            }
        }

        if let Some(key) = &req.idempotency_key {
            let inner = self.inner.lock().await;
            if let Some(existing) = inner
                .jobs
                .values()
                .find(|j| j.request.idempotency_key.as_deref() == Some(key.as_str()))
            {
                return Ok(Registered::Existing(existing.id));
            }
        }

        let (destination, category) = self.plan_destination(req).await;
        // A torrent whose files are known lands exactly here, which for a
        // single file whose name is taken means a folder of its own.
        let destination = match torrent.as_ref().and_then(|t| t.info.as_ref()) {
            Some(_) if exact.is_some() => exact.map(Into::into).unwrap_or_default(),
            Some(info) => {
                let others: Vec<String> = self.inner.lock().await.jobs.values().map(|j| path_key(&j.destination)).collect();
                torrent_job::settle_destination(&destination, info, |p| {
                    voltget_core::naming::path_in_use(p) || others.contains(&path_key(p))
                })
            }
            None => destination,
        };

        let id = DownloadId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let record = JobRecord {
            id,
            request: req.clone(),
            destination,
            state: DownloadState::Queued,
            total_bytes: None,
            downloaded_bytes: 0,
            speed_bps: 0,
            created_at_unix: unix_now(),
            final_url: None,
            content_type: None,
            range_capable: false,
            validator: None,
            segmentation_note: None,
            resumed_bytes: 0,
            sha256: None,
            consistency: None,
            error: None,
            multi_link_active: false,
            multi_link_reason: None,
            per_interface: Vec::new(),
            sealed_cookie: None,
            sealed_secrets: None,
            sealed_torrent: None,
            torrent_secrets_not_kept: false,
            mirror_logins,
            network_bytes: None,
            torrent_network: 0,
            media_output: None,
            post_pending: false,
            owned: Vec::new(),
            receipt: None,
            staging: None,
            hold: req.hold,
            predownload: None,
            volt_boost: None,
            retrying: false,
            range_map: None,
            capture: None,
            throughput: Default::default(),
            queue: req.queue.unwrap_or_default(),
            wanted: req.start_immediately && req.hold.is_none(),
            category,
            waiting: None,
            waiting_until: None,
            retry: None,
            metered_held: false,
            active_millis: 0,
            finishing_millis: None,
            active_bytes: Some(0),
            peak_bps: 0,
            live_run: None,
            completed_at_unix: None,
            torrent: torrent.clone().map(Box::new),
            // Decided when the download starts, not when it is created: the
            // account can be connected, turned on or disconnected in
            // between, and what the user sees must be what happens.
            debrid: None,
            // Decided when it finishes: there is nothing on disk to look at
            // until then.
            archive: None,
            scan: None,
            watch: None,
            superseded: false,
            tags,
            sources,
            started_at_unix: None,
            resume_as: None,
            history: vec![StateChange { at_unix: unix_now(), state: DownloadState::Queued, reason: None }],
            retries: Vec::new(),
            rules_applied,
            checksum,
            exports: Vec::new(),
            unknown: Default::default(),
        };
        let rule_names: Vec<String> = record.rules_applied.iter().map(|r| r.name.clone()).collect();

        let hidden = pre.is_some();
        let summary = {
            let mut record = record;
            let mut inner = self.inner.lock().await;
            // A download that starts now may have taken the name since it was
            // found free (`replan_unstarted`): the next free one then. A
            // torrent's was settled against its own files above.
            for _ in 0..NAME_TRIES {
                if record.torrent.is_some() || !inner.jobs.destinations().contains_key(&path_key(&record.destination)) {
                    break;
                }
                drop(inner);
                record.destination = self.free_destination(&record.destination, None).await;
                inner = self.inner.lock().await;
            }
            if hidden {
                // Hidden before it is in the map: no event about it escapes.
                self.hidden.insert(id);
                record.predownload = pre.map(Box::new);
            } else {
                record.queue = inner.queues.add(id, record.queue);
            }
            let summary = record.summary();
            inner.jobs.insert(id, record);
            summary
        };
        if !rule_names.is_empty() && !hidden {
            let mut names = rule_names;
            let mut seen = std::collections::HashSet::new();
            names.retain(|n| seen.insert(n.clone()));
            self.journal.record(Some(id.0), journal::EventKind::RuleApplied, None, Some(&names.join(", ")));
        }
        Ok(Registered::New(id, Box::new(summary)))
    }

    /// Check a torrent request and work out what the job will hold.
    ///
    /// The request's URL is replaced with the canonical magnet link for the
    /// torrent, so a `.torrent` file's job has a source the user can copy and
    /// two spellings of one link cannot become two rows. The name is settled
    /// here too: from the metadata when there is any, from the link's own
    /// `dn` otherwise, and from the info hash when there is neither.
    async fn plan_torrent(
        &self,
        req: &mut CreateDownloadRequest,
        t: &crate::dto::TorrentRequest,
    ) -> ApiResult<PlannedTorrent> {
        let mut magnet = MagnetLink::parse(&req.url).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;
        // A `.torrent` file is the whole truth: the link is rebuilt from it,
        // and a file that does not match the link it came with is refused
        // rather than quietly downloaded instead of what was asked for.
        let info = match &t.torrent_file {
            Some(bytes) => {
                // The same ceiling the shell reads a file with; the Core does
                // not rely on every caller having applied it.
                if bytes.len() > MAX_TORRENT_FILE {
                    return Err(CoreApiError::InvalidRequest("this .torrent file is too large".into()));
                }
                let info = TorrentInfo::from_bytes(bytes).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;
                if info.info_hash != magnet.info_hash {
                    return Err(CoreApiError::InvalidRequest(
                        "this .torrent file is not the torrent the link names".into(),
                    ));
                }
                for t in &info.trackers {
                    if !magnet.trackers.contains(t) {
                        magnet.trackers.push(t.clone());
                    }
                }
                // Its web seeds too: the copy of the file VoltGet keeps holds
                // no address that may carry a secret, so the job's link (sealed
                // on disk) is where they live, and every run is given them.
                for w in &info.web_seeds {
                    if !magnet.web_seeds.contains(w) {
                        magnet.web_seeds.push(w.clone());
                    }
                }
                magnet.display_name = Some(info.name.clone());
                Some(info)
            }
            None => None,
        };
        if let Some(files) = &t.files {
            if let Some(info) = &info {
                if files.iter().any(|i| *i >= info.files.len()) {
                    return Err(CoreApiError::InvalidRequest("that file is not in this torrent".into()));
                }
            }
            if files.is_empty() {
                return Err(CoreApiError::InvalidRequest("choose at least one file to download".into()));
            }
        }

        // One job per torrent, per route. A torrent already here — even
        // cancelled and restartable — is returned rather than started a
        // second time: two jobs writing one set of files would corrupt both.
        //
        // The route is part of the identity because the two are not the same
        // download: one joins a swarm from this machine, the other asks a
        // paid account to fetch it. Someone who has one and then explicitly
        // asks for the other is asking for something different, and gets it —
        // under a name of its own, because the destination is deduped like
        // any other.
        let hash = magnet.info_hash;
        // Every identity it is known by: a hybrid given as a btih link, a
        // btmh link or a .torrent file is one torrent, whichever comes first.
        let identities = info.as_ref().map(|i| i.hashes()).unwrap_or(magnet.hashes);
        let route = req.policy.route.unwrap_or_default();
        {
            let inner = self.inner.lock().await;
            if let Some(existing) = inner.jobs.values().find(|j| {
                j.torrent.as_ref().is_some_and(|t| {
                    let theirs = t.info.as_ref().map(|i| i.hashes()).unwrap_or_else(|| voltget_torrent::InfoHashes::of(t.info_hash));
                    t.info_hash == hash || identities.same(&theirs)
                })
                    && j.request.policy.route.unwrap_or_default() == route
                    && j.state != DownloadState::Cancelled
            }) {
                let id = existing.id;
                // One that lost an address with a secret gets it back from the
                // link or file given now.
                // An agent's link changes nothing about the user's own.
                if torrent_secrets::is_lost(existing) && (!req.agent || existing.request.agent) {
                    drop(inner);
                    let mut given = magnet.clone();
                    if let Some(info) = &info {
                        for t in &info.trackers {
                            if !given.trackers.contains(t) {
                                given.trackers.push(t.clone());
                            }
                        }
                        for w in &info.web_seeds {
                            if !given.web_seeds.contains(w) {
                                given.web_seeds.push(w.clone());
                            }
                        }
                    }
                    {
                        let mut inner = self.inner.lock().await;
                        if let Some(job) = inner.jobs.get_mut(&id) {
                            torrent_secrets::revive(job, given.to_uri(), info.clone(), req.start_immediately);
                        }
                    }
                    self.persist().await?;
                    self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Queued, reason: Some("its link was given again".into()) });
                    self.dispatch().await;
                }
                return Ok(PlannedTorrent::Existing(id));
            }
        }

        req.url = magnet.to_uri();
        if req.file_name.as_deref().is_none_or(|n| n.trim().is_empty()) {
            req.file_name = Some(match &info {
                Some(info) => info.name.clone(),
                None => magnet.provisional_name(),
            });
        }
        // The link's peers (`x.pe`) are left out of the rebuilt link: the job
        // keeps them for its searches.
        let mut job = torrent_job::TorrentJob::new(hash, info, t.files.clone());
        job.peers = magnet.peers.clone();
        Ok(PlannedTorrent::New(Box::new(job)))
    }

    /// Say that torrents' resume data cannot be saved, or can again: once per
    /// change, not at every try (A-12). The engine does the trying.
    pub(crate) async fn torrent_saves_tick(&self) {
        let Some(saves) = self.torrent.lock().await.as_ref().and_then(|e| e.resume_saves()) else { return };
        let why = saves.err();
        let changed = {
            let mut said = self.torrent_resume_failing.lock().unwrap();
            let changed = said.is_some() != why.is_some();
            *said = why.clone();
            changed
        };
        if changed {
            self.emit(CoreEvent::TorrentResumeFailing { why });
        }
    }

    /// The torrent engine, started on first use.
    ///
    /// A VoltGet that never downloads a torrent never opens a peer port, and
    /// never joins the DHT.
    pub(crate) async fn torrent_engine(&self) -> ApiResult<Arc<TorrentEngine>> {
        let mut guard = self.torrent.lock().await;
        if let Some(engine) = guard.as_ref() {
            // Running already when a VPN connects, it hears of it on the next
            // route check; a torrent that starts now does not wait for that.
            // Only the check lifts it again (A-01).
            let (routes, adapters) = self.routes_and_adapters();
            let outside = {
                let inner = self.inner.lock().await;
                ipv6_outside_the_tunnel(&adapters, &inner.settings.default_interfaces, routes)
            };
            if outside {
                engine.set_ipv6_blocked(true).map_err(|e| CoreApiError::Engine(e.to_string()))?;
            }
            return Ok(engine.clone());
        }
        let mut config = self.config.torrent.clone();
        config.state_dir = voltget_torrent::engine::engine_state_dir(&self.config.state_dir);
        // Through the user's SOCKS5 proxy when there is one; an unreadable
        // proxy password stops torrents rather than sending them direct.
        config.socks5_proxy = self.torrent_socks5().await?;
        *self.torrent_proxy.lock().unwrap() = config.socks5_proxy.clone();
        config.port_forwarding = self.inner.lock().await.settings.torrent_port_forwarding;
        self.torrent_port_forwarding.store(config.port_forwarding, Ordering::Relaxed);
        config.encryption = self.inner.lock().await.settings.torrent_encryption.into();
        {
            let inner = self.inner.lock().await;
            config.connections_limit = inner.settings.torrent_connections_limit;
            config.upload_slots = inner.settings.torrent_upload_slots;
            // Listening only where the adapter rules allow from the first
            // socket, not from the first route tick (O-TOR-D1).
            let (routes, adapters) = self.routes_and_adapters();
            let spent = quota::spent_adapters(&inner.quotas, &quota::metered_names(&adapters));
            config.listen_only = torrent_listen_only(&adapters, &inner.settings.default_interfaces, &spent, routes);
            config.block_ipv6 = ipv6_outside_the_tunnel(&adapters, &inner.settings.default_interfaces, routes);
        }
        // A filter the user set and VoltGet cannot read now stops torrents
        // rather than letting them run unfiltered (fail closed).
        if self.inner.lock().await.settings.torrent_ip_filter.is_some() {
            let path = self.torrent_ip_filter_path();
            let read = tokio::task::spawn_blocking(move || voltget_torrent::ipfilter::IpFilter::load(&path)).await;
            match read {
                Ok(Ok(f)) => config.ip_filter = Arc::new(f.ranges),
                _ => {
                    return Err(CoreApiError::Engine(
                        "the torrent IP filter set in Options could not be read; torrents stay stopped until it is set again or turned off".into(),
                    ))
                }
            }
        }
        // The port the user fixed, when it is free; else a free one, as when
        // none is set (the status says which is in use).
        if let Some(p) = self.inner.lock().await.settings.torrent_listen_port {
            if voltget_torrent::engine::port_free(p) {
                config.listen_port = Some(p);
            } else {
                tracing::warn!(port = p, "the torrent port set in Options is in use or kept by the system; a free one is used instead");
            }
        }
        tokio::fs::create_dir_all(&config.state_dir)
            .await
            .map_err(|e| CoreApiError::Store(e.to_string()))?;
        let engine = Arc::new(
            TorrentEngine::start(config)
                .await
                .map_err(|e| CoreApiError::Engine(e.to_string()))?,
        );
        // Whatever the user has already set applies from the first byte;
        // the broker shares the download limit once transfers are running.
        let settings = self.inner.lock().await.settings.clone();
        engine.set_global_limits(settings.global_limit_bps, settings.global_upload_limit_bps);
        // What the engine's store brought back waits for the Core.
        self.reconcile_torrent_engine(&engine).await;
        *guard = Some(engine.clone());
        Ok(engine)
    }

    /// Tell the engine and the HTTP budget about a changed overall limit.
    async fn push_torrent_limits(&self) {
        self.balance_download_cap().await;
    }

    /// One global download limit, whoever is downloading.
    ///
    /// HTTP, FTP and media transfers pace against the Core's shared budget;
    /// torrents against the engine's own limiter. Each at the full limit
    /// would let the two together use twice it. So the limit is split by
    /// what is transferring: all of it to one side when the other is idle,
    /// otherwise in proportion to how many of each are running. Checked on
    /// the Core's one-second beat and whenever a limit changes.
    pub(crate) async fn balance_download_cap(&self) {
        let (cap, upload, http, torrents, alternative) = {
            let inner = self.inner.lock().await;
            let (mut http, mut torrents) = (0usize, 0usize);
            for id in inner.running.keys() {
                match inner.jobs.get(id) {
                    Some(j) if j.torrent.is_some() => torrents += 1,
                    Some(_) => http += 1,
                    None => {}
                }
            }
            // The alternative speed replaces the torrents' limits only.
            let alt = &inner.settings.torrent_alt_speed;
            let alternative = inner.alt_active.then_some((alt.download_bps, alt.upload_bps));
            // The scheduled limit replaces the global one while it applies
            // (ENG-027); here, so the per-second rebalance keeps it.
            let cap = if inner.limit_alt_active { inner.settings.limit_schedule.download_bps } else { inner.settings.global_limit_bps };
            (cap, inner.settings.global_upload_limit_bps, http, torrents, alternative)
        };
        let (http_cap, torrent_cap) = split_download_cap(cap, http, torrents);
        self.traffic.set_limit(voltget_core::limiter::Direction::Download, http_cap);
        let engine = { self.torrent.lock().await.clone() };
        if let Some(engine) = engine {
            let (down, up) = alternative.unwrap_or((torrent_cap, upload));
            engine.set_global_limits(down, up);
        }
    }

    /// Where the `.torrent` bytes for an info hash are kept, so a magnet is
    /// resolved once and a restart never asks the swarm again.
    fn torrent_metadata_path(&self, hash: &voltget_torrent::InfoHash) -> PathBuf {
        self.config.state_dir.join("torrents").join(format!("{hash}.torrent"))
    }

    /// Keep validated `.torrent` bytes as this torrent's metadata. Written
    /// to a temporary name and renamed, so a crash never leaves half a file
    /// that a later start would read as the torrent.
    async fn keep_torrent_metadata(&self, hash: &voltget_torrent::InfoHash, bytes: &[u8]) -> ApiResult<()> {
        let path = self.torrent_metadata_path(hash);
        let tmp = path.with_extension("torrent.tmp");
        let store = |e: std::io::Error| CoreApiError::Store(format!("could not keep the torrent's metadata: {e}"));
        // Kept without any address that may carry a secret (the job's link,
        // sealed on disk, holds them); one that cannot be cleaned is not kept.
        let cleaned = voltget_torrent::share::addresses(bytes)
            .and_then(|(tiers, seeds)| voltget_torrent::share::clean_torrent(bytes, &tiers, &seeds))
            .map_err(|_| CoreApiError::Store("could not keep the torrent's metadata".into()))?;
        let bytes = &cleaned.bytes[..];
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(store)?;
        }
        tokio::fs::write(&tmp, bytes).await.map_err(store)?;
        tokio::fs::rename(&tmp, &path).await.map_err(store)
    }

    /// The metadata kept for a torrent job, falling back to bytes a store
    /// written before metadata was kept separately still holds in the
    /// request — which are then moved to where they belong. `Ok(None)`: none
    /// was kept. Kept but not readable (too many files open, a scanner
    /// holding it) is tried again for a moment and is then an error: taken
    /// for none, the torrent asked the swarm for its details and began again
    /// in a second folder beside its own.
    async fn torrent_metadata(&self, id: DownloadId, hash: &voltget_torrent::InfoHash) -> ApiResult<Option<Vec<u8>>> {
        let path = self.torrent_metadata_path(hash);
        let mut wait = Duration::from_millis(50);
        loop {
            match tokio::fs::read(&path).await {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) if wait > Duration::from_millis(400) => {
                    return Err(CoreApiError::Store(format!("could not read the torrent's kept details: {e}")));
                }
                Err(_) => tokio::time::sleep(wait).await,
            }
            wait *= 2;
        }
        let legacy = {
            let mut inner = self.inner.lock().await;
            inner.jobs.get_mut(&id).and_then(|j| j.request.torrent.as_mut()).and_then(|t| t.torrent_file.take())
        };
        let Some(legacy) = legacy else { return Ok(None) };
        if self.keep_torrent_metadata(hash, &legacy).await.is_ok() {
            let _ = self.persist().await;
        }
        Ok(Some(legacy))
    }

    /// Where a download would be saved and under which category: the
    /// explicit folder, or the default folder (and the category's subfolder
    /// when category folders are on); never a path something already lives
    /// at — `report.pdf` taken makes it `report (1).pdf`.
    ///
    /// Creation uses exactly this, under `create_lock`; the Add window calls
    /// it through `preview_destination` so what it shows is what happens.
    async fn plan_destination(&self, req: &CreateDownloadRequest) -> (PathBuf, String) {
        let explicit_dir = !req.destination_dir.trim().is_empty();
        let (base_dir, category_folders) = {
            let inner = self.inner.lock().await;
            (self.default_dir(&inner.settings), inner.settings.category_folders)
        };
        // A name the user typed is authoritative; one derived from the URL is
        // a placeholder until the probe reads `Content-Disposition`. Which of
        // the two this is gets decided again in `spawn_session`, from the same
        // field, and passed to the engine as `allow_origin_file_name`.
        // A media download is named from the title the person saw (the
        // site's metadata or the page), when there is one.
        let title = req.media.as_ref().and_then(|m| m.title_hint.as_deref()).map(str::trim).filter(|t| !t.is_empty());
        let name = req
            .file_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| title.map(|t| t.chars().take(150).collect()))
            .unwrap_or_else(|| if req.media.is_some() { media_name_from_url(&req.url) } else { file_name_from_url(&req.url) });
        let name = sanitise_file_name(&name);
        let (dir, category) = {
            let inner = self.inner.lock().await;
            let chosen = req.category.as_deref().filter(|c| inner.categories.get(c).is_some());
            let category = chosen.unwrap_or_else(|| inner.categories.detect(&name, req.mime_hint.as_deref())).to_string();
            let dir = if explicit_dir {
                PathBuf::from(&req.destination_dir)
            } else if category_folders {
                inner.categories.folder_for(&base_dir, &category)
            } else {
                base_dir.clone()
            };
            (dir, category)
        };
        // A stream's extension is only known once its manifest is read, so a
        // media job records the name without one until it completes.
        //
        // Never a path something already lives at: the writer opens without
        // truncating, so a second download of `report.pdf` would write over
        // the finished one in place. The new one becomes `report (1).pdf`,
        // as a browser would name it.
        (self.free_destination(&dir.join(&name), None).await, category)
    }

    /// The first of `wanted`, `wanted (1)`, … that no file has and no
    /// download is to have, `besides` this one. The disk is asked with no
    /// lock held: a server that is off answers after most of a minute
    /// ([`far_disk`]), and everything else the Core does needs the lock.
    ///
    /// Every download's destination comes from the job map's index (by
    /// `path_key`), not from asking each download again: that made adding
    /// N downloads cost N² (Program 06: 29 s for 20,000).
    pub(crate) async fn free_destination(&self, wanted: &Path, besides: Option<DownloadId>) -> PathBuf {
        let mut on_disk = std::collections::HashSet::new();
        loop {
            let free = {
                let mut inner = self.inner.lock().await;
                let own = besides.and_then(|id| inner.jobs.get(&id)).map(|j| path_key(&j.destination));
                let taken = inner.jobs.destinations();
                voltget_core::naming::first_free(wanted, |p| {
                    let key = path_key(p);
                    let others = taken.get(&key).copied().unwrap_or(0) - usize::from(own.as_ref() == Some(&key));
                    others > 0 || on_disk.contains(&key)
                })
            };
            // Asked before and in use: there is no free name left to find.
            if on_disk.contains(&path_key(&free)) || !far_disk::in_use(free.clone()).await {
                return free;
            }
            on_disk.insert(path_key(&free));
        }
    }

    /// Ask once for the folder `req` is to be saved in, before a lock others
    /// wait for is taken, when it is on another computer ([`far_disk`]).
    pub(crate) async fn warm_folder_of(&self, req: &CreateDownloadRequest) {
        let dir = match req.destination_dir.trim() {
            "" => self.default_dir(&self.inner.lock().await.settings),
            dir => PathBuf::from(dir),
        };
        far_disk::warm(dir).await;
    }

    /// Whether the user chose this job's category (when adding it, or later
    /// from Category ›). Only an automatic one is ever decided again.
    fn category_is_automatic(req: &CreateDownloadRequest) -> bool {
        req.category.is_none()
    }

    /// The folder a job's file belongs in by the current rules: the folder
    /// the user named for it, else the default folder (with its category's
    /// subfolder when category folders are on).
    fn folder_for_job(&self, inner: &Inner, req: &CreateDownloadRequest, category: &str) -> PathBuf {
        if !req.destination_dir.trim().is_empty() {
            return PathBuf::from(req.destination_dir.trim());
        }
        let base = self.default_dir(&inner.settings);
        if inner.settings.category_folders {
            inner.categories.folder_for(&base, category)
        } else {
            base
        }
    }

    /// Move a job that has written nothing to the folder its category now
    /// calls for, under a name nothing else uses. `name` replaces the file
    /// name when given. Returns the job's destination either way. A job with
    /// data on disk (or a resume manifest) is never moved.
    async fn replan_unstarted(&self, id: DownloadId, req: &CreateDownloadRequest, name: Option<&str>) -> ApiResult<PathBuf> {
        let (current, wanted) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let current = job.destination.clone();
            if req.media.is_some() || job.downloaded_bytes > 0 {
                return Ok(current);
            }
            let dir = self.folder_for_job(&inner, req, &job.category);
            let file = match name {
                Some(n) => std::ffi::OsString::from(n),
                None => match current.file_name() {
                    Some(n) => n.to_os_string(),
                    None => return Ok(current),
                },
            };
            (current, dir.join(&file))
        };
        if path_key(&wanted) == path_key(&current) || far_disk::in_use(current.clone()).await {
            return Ok(current);
        }
        for tries in 0..=NAME_TRIES {
            let destination = self.free_destination(&wanted, Some(id)).await;
            let mut inner = self.inner.lock().await;
            // Another download may have taken the name while the disk was
            // asked (several start at the same time): the next free one then.
            let key = path_key(&destination);
            if tries < NAME_TRIES && key != path_key(&current) && inner.jobs.destinations().contains_key(&key) {
                continue;
            }
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            // Moved, or begun, while the disk was asked: that stands.
            if job.destination != current || job.downloaded_bytes > 0 {
                return Ok(job.destination.clone());
            }
            job.destination = destination.clone();
            return Ok(destination);
        }
        Ok(current)
    }

    /// Decide an automatic category again from what the origin said, and
    /// return the new destination if that changes the job's folder.
    async fn recategorise(&self, id: DownloadId, req: &CreateDownloadRequest, final_name: &str, content_type: Option<&str>) -> Option<PathBuf> {
        if !Self::category_is_automatic(req) || final_name.is_empty() {
            return None;
        }
        let before = {
            let mut inner = self.inner.lock().await;
            let detected = inner.categories.detect(final_name, content_type).to_string();
            // Only better information counts: a generic answer from the origin
            // (`application/octet-stream`, no extension) says nothing, and must
            // not undo what the name or a browser's MIME type already told us.
            if detected == crate::categories::OTHER {
                return None;
            }
            let job = inner.jobs.get_mut(&id)?;
            if job.category == detected {
                return None;
            }
            let before = self.folder_for_job(&inner, req, &inner.jobs.get(&id)?.category);
            inner.jobs.get_mut(&id)?.category = detected;
            before
        };
        let dest = self.replan_unstarted(id, req, Some(final_name)).await.ok()?;
        (dest.parent() != Some(before.as_path())).then_some(dest)
    }

    /// What creating `req` would do, without doing it: the resolved
    /// destination (category folder applied, numbered if the name is
    /// taken) and the category. Nothing is created or written.
    pub async fn preview_destination(&self, req: &CreateDownloadRequest) -> DestinationPreview {
        let (destination, category) = self.plan_destination(req).await;
        let requested = destination.with_file_name(sanitise_file_name(
            &req.file_name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| file_name_from_url(&req.url)),
        ));
        DestinationPreview {
            renamed: destination != requested,
            folder: destination.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            file_name: destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            category,
        }
    }

    /// The folder a category's downloads go to when they name none: the
    /// default folder, or the category's subfolder under it when category
    /// folders are on.
    pub async fn category_folder(&self, category: &str) -> PathBuf {
        let inner = self.inner.lock().await;
        let base = self.default_dir(&inner.settings);
        if inner.settings.category_folders {
            inner.categories.folder_for(&base, category)
        } else {
            base
        }
    }

    /// Ask the origin about `url` without creating anything: the name it
    /// would be saved as, its size, whether it can be split, and its category.
    ///
    /// One ranged request of a single byte on one adapter, through the
    /// configured proxy exactly as a download would go — a proxy that cannot
    /// be used fails the probe; it is never bypassed.
    ///
    /// A page where the address names a file (a share page) is read for the
    /// file the way a download reads it, so the dialog shows the file's name
    /// and size rather than the page's. The link found is temporary and is
    /// never shown: the address the user gave stands for it.
    pub async fn probe_url(&self, url: &str) -> ApiResult<ProbeInfo> {
        self.probe_url_in(url, &ProbeContext::default()).await
    }

    /// [`Self::probe_url`] with what the browser sent with the link
    /// (GUI-006): its cookie, referer and user agent, sealed and scoped to the
    /// link's origin as the download's will be, so a signed-in link shows the
    /// file's name and size, not a sign-in page's.
    ///
    /// The probe counts against the origin's connection cap as a download's
    /// requests do (ENG-020). What it finds is kept for the download the
    /// address may become (see `preflight`): its connection, its answer with
    /// the request it asked (ENG-019), and, where the file allows, its first
    /// bytes (ENG-017).
    pub async fn probe_url_in(&self, url: &str, browser: &ProbeContext) -> ApiResult<ProbeInfo> {
        self.probe_url_from(url, browser, None).await
    }

    /// [`Self::probe_url_in`] for a link that came from somewhere other than
    /// the user's typing, with where it came from: a browser's link (its
    /// source whatever headers it came with), or one read from the clipboard
    /// or a dropped file ([`DownloadSourceKind::Clipboard`]). The probe, and
    /// the first bytes fetched with its context, ask as the download made
    /// from it will: a page's rules, the Windows logon only at a site the
    /// user listed and nothing on this computer (audit run 3, F7; run 5).
    pub async fn probe_url_from(&self, url: &str, browser: &ProbeContext, source: Option<DownloadSource>) -> ApiResult<ProbeInfo> {
        let Some(core) = self.me.upgrade() else {
            return Err(CoreApiError::Engine("VoltGet is shutting down".into()));
        };
        // Registered before anything is awaited, so a call-off that comes
        // while the clients are made is not missed (GUI-017).
        let probe = self.probes.lock().unwrap().begin(url);
        let set_up = async {
            let transport = self.probe_clients(url).await?;
            let ctx = self.probe_context(url, browser, source.as_ref()).await?;
            Ok::<_, CoreApiError>((transport, ctx))
        };
        let (transport, ctx) = match set_up.await {
            Ok(v) => v,
            Err(e) => {
                self.probes.lock().unwrap().finished(url, probe);
                return Err(e);
            }
        };
        let permits = ConnectionPermits::shared(self.global_permits.clone(), self.origin_permits_for(url));
        // A task of its own, so the dialog can call it off when its address
        // changes or it closes (`release_probe`).
        let task = tokio::spawn({
            let (url, transport, ctx) = (url.to_string(), transport.clone(), ctx);
            async move {
                let _permit = permits.acquire_connection().await;
                core.probe_resolving(&transport, &url, ctx).await
            }
        });
        if !self.probes.lock().unwrap().started(url, probe, task.abort_handle()) {
            return Err(CoreApiError::Engine("the probe was called off".into()));
        }
        let joined = task.await;
        let wanted = self.probes.lock().unwrap().finished(url, probe);
        let (outcome, resolved, answered, asked) = match joined {
            Ok(answer) => answer?,
            Err(e) if e.is_cancelled() => return Err(CoreApiError::Engine("the probe was called off".into())),
            Err(e) => return Err(CoreApiError::Engine(e.to_string())),
        };
        if !wanted {
            return Err(CoreApiError::Engine("the probe was called off".into()));
        }
        // Its clients, with the connection it used, are kept for the download
        // this address may become, for as long as that connection would be
        // kept idle anyway; with its answer, unless that came from a page
        // (the link found there is temporary).
        let keep_for = self.config.session.client.idle_timeout;
        let answer = (!resolved).then(|| (outcome.clone(), asked.clone()));
        let generation = self.probes.lock().unwrap().keep(url, transport.clone(), answer);
        let (probes, key) = (self.probes.clone(), url.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(keep_for).await;
            probes.lock().unwrap().expire(&key, generation);
        });
        // Fetching any of the file ahead is the user's choice (RC2 issue 12):
        // only with downloading while Add Download is open turned on.
        if !resolved && self.predownload_enabled().await {
            self.start_prefetch(url, generation, &transport, answered, &outcome, &asked);
        }
        let identity = &outcome.identity;
        let file_name = outcome
            .suggested_file_name
            .as_deref()
            .map(sanitise_file_name)
            .unwrap_or_else(|| sanitise_file_name(&voltget_core::naming::name_after_redirects(url, &identity.final_url)));
        let category = self
            .inner
            .lock()
            .await
            .categories
            .detect(&file_name, identity.content_type.as_deref())
            .to_string();
        Ok(ProbeInfo {
            final_url: if resolved { url.to_string() } else { identity.final_url.clone() },
            file_name,
            size: (outcome.range_support != voltget_core::probe::RangeSupport::UnknownLength && identity.size > 0)
                .then_some(identity.size),
            content_type: identity.content_type.clone(),
            range_capable: outcome.range_support.allows_segmentation(),
            category,
        })
    }

    /// The Add dialog called off its probe of `url`: its address changed, or
    /// it closed. A probe still running is stopped, and the connections kept
    /// for the download it might have become are closed.
    pub fn release_probe(&self, url: &str) {
        self.probes.lock().unwrap().release(url);
    }

    /// Addresses whose dialog probes are holding connections open for a
    /// download. Diagnostics.
    pub fn probes_kept(&self) -> usize {
        self.probes.lock().unwrap().kept()
    }

    /// As [`Self::probe_with`] over `transport`, and when the answer is a
    /// page where the address names a file, what the file the page offers
    /// answers instead (`true`), if one stands out with high confidence.
    /// Otherwise the page's own answer, as before.
    /// Also the client that answered, and the context as the probe left it
    /// (what the server set with its answer).
    pub(crate) async fn probe_resolving(
        &self,
        transport: &voltget_core::session::Transport,
        url: &str,
        ctx: RequestContext,
    ) -> ApiResult<(voltget_core::probe::ProbeOutcome, bool, usize, RequestContext)> {
        use voltget_core::source::{classify, Need, UniversalResolver};
        let clients = transport.clients();
        let (outcome, answered, ctx) = tokio::time::timeout(Duration::from_secs(20), voltget_core::session::probe_http_at_once(clients, url, &ctx))
            .await
            .map_err(|_| CoreApiError::Engine("the server did not answer in time".into()))?
            .map_err(|e| CoreApiError::Engine(e.to_string()))?;
        if !(classify::leads_to_file(&outcome, url) && (classify::file_expected(url) || classify::file_expected(&outcome.identity.final_url))) {
            return Ok((outcome, false, answered, ctx));
        }
        let client = &clients[answered];
        let resolver = UniversalResolver::new(url).fallback(resolvers::select(url));
        let found = tokio::time::timeout(Duration::from_secs(45), resolver.resolve_through(client, &ctx, Need::Certain, &[])).await;
        let Ok(Ok(found)) = found else { return Ok((outcome, false, answered, ctx)) };
        match tokio::time::timeout(Duration::from_secs(20), voltget_core::probe::probe(client, &found.url, &ctx)).await {
            Ok(Ok(file)) if !classify::leads_to_file(&file, url) => Ok((file, true, answered, ctx)),
            _ => Ok((outcome, false, answered, ctx)),
        }
    }

    /// The request the Add dialog's probe makes for `url`: the one a download
    /// created from the dialog with `browser`'s values makes (GUI-006,
    /// ENG-019), built by the same function, with the same saved login and
    /// Windows sign-in policy, and confined to the same destinations
    /// (`confine_to_typed_host`, as `create` confines the download's).
    ///
    /// Left at `Allow` while the download's was confined, the two never asked
    /// alike for any address but this computer's: the download's requests
    /// went to another pool than the one holding the probe's connection, so
    /// it opened a second one, and asked again what the probe had answered
    /// (W2 GUI-016 PB-8, in the real app on a LAN address). The probe was
    /// also the one request a typed link could lead into this computer.
    async fn probe_context(&self, url: &str, browser: &ProbeContext, source: Option<&DownloadSource>) -> ApiResult<RequestContext> {
        let given = |v: &Option<String>| v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        let mut req = CreateDownloadRequest::new(url, "");
        req.referer = given(&browser.referrer);
        req.cookie = given(&browser.cookie);
        req.user_agent = given(&browser.user_agent);
        // Where the link came from, as the download's `source` will say: a
        // page's rules in `request_context` (F7, run 5).
        req.source = source.cloned();
        let mut sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
        // A probe with the browser's page, cookie or agent, or from a source
        // other than the user's typing, is a link a page chose: the Windows
        // logon only at a site the user listed (SEC-03).
        let from_page = req.referer.is_some() || req.cookie.is_some() || req.user_agent.is_some() || req.source.is_some();
        if from_page {
            sign_in.intranet = false;
        }
        let mut ctx = request_context(&req, self.site_login_for(url).await, &sign_in)?;
        self.confine_to_typed_host(&mut ctx, &req).await;
        // A link a page chose, named by a host name that leads to this
        // computer (a DNS name resolving to loopback: the bridge refuses
        // only literal addresses): its probe stays off this computer, as its
        // download would (source set: `LocalDestinations::Deny`). Round 93:
        // Add Download probes and pre-downloads browser links on its own.
        if from_page && ctx.local_destinations != LocalDestinations::Deny && host_is_name(url) {
            ctx.local_destinations = LocalDestinations::Deny;
        }
        Ok(ctx)
    }

    /// Fetch the first bytes of the file the dialog's probe found, into
    /// memory, while the dialog is open (ENG-017). Only where it costs
    /// nothing the user would mind: a file served in ranges, of a known
    /// length and version, over a link not believed metered, from an origin
    /// that has not asked this address to wait, within one budget for all
    /// dialogs. What came is the download's start if it is confirmed and its
    /// own probe finds the same file; else it is zeroed and dropped.
    fn start_prefetch(
        &self,
        url: &str,
        generation: u64,
        transport: &voltget_core::session::Transport,
        answered: usize,
        outcome: &voltget_core::probe::ProbeOutcome,
        ctx: &RequestContext,
    ) {
        use voltget_core::probe::{RangeSupport, Validator};
        let identity = &outcome.identity;
        let planned = self.config.preflight_prefetch.min(identity.size);
        let Some(client) = transport.clients().get(answered).cloned() else { return };
        let Ok(uri) = identity.final_url.parse::<http::Uri>() else { return };
        let worth_it = planned > 0
            && outcome.range_support == RangeSupport::Supported
            && matches!(identity.validator, Validator::Strong(_) | Validator::LastModified(_))
            && client.interface().metered_hint == voltget_core::interfaces::MeteredHint::Unmetered
            && !voltget_core::net::deadlines::held_off(client.interface().id, &uri);
        if !worth_it {
            return;
        }
        let mut slots = self.probes.lock().unwrap();
        if slots.prefetch_planned() + planned > preflight::PREFETCH_BUDGET {
            return;
        }
        let (size, validator) = (identity.size, identity.validator.clone());
        let buf = Arc::new(std::sync::Mutex::new(preflight::PrefetchBuf::new(size, validator.clone(), planned)));
        let permits = ConnectionPermits::shared(self.global_permits.clone(), self.origin_permits_for(url));
        let task = tokio::spawn({
            let (buf, ctx) = (buf.clone(), ctx.clone());
            async move {
                let _permit = permits.acquire_connection().await;
                let same_file = |a: &voltget_core::net::fetch::PrefixAnswer| {
                    a.total == Some(size) && Validator::from_headers(a.etag.as_deref(), a.last_modified.as_deref()) == validator
                };
                let got = voltget_core::net::fetch::fetch_prefix(&client, &ctx, &uri, planned, Duration::from_secs(10), same_file, |d| {
                    buf.lock().unwrap().data.extend_from_slice(d)
                })
                .await;
                match got {
                    Ok(n) if n == planned => buf.lock().unwrap().done = true,
                    // What came before a cut is still the file's start.
                    Ok(_) | Err(_) => tracing::debug!("the dialog's prefetch ended early"),
                }
            }
        });
        slots.prefetching(url, generation, preflight::Prefetch { buf, task: task.abort_handle() });
    }

    /// Prefetched bytes the open dialogs hold in memory. Diagnostics.
    pub fn prefetched_bytes(&self) -> u64 {
        self.probes.lock().unwrap().prefetched_bytes()
    }

    /// Ask an origin what it serves, as a download's first request does:
    /// racing every usable adapter (the first to succeed answers),
    /// through the proxy, with `ctx`.
    pub(crate) async fn probe_with(&self, url: &str, ctx: RequestContext) -> ApiResult<voltget_core::probe::ProbeOutcome> {
        let transport = self.probe_clients(url).await?;
        tokio::time::timeout(Duration::from_secs(20), voltget_core::session::probe_http_at_once(transport.clients(), url, &ctx))
            .await
            .map_err(|_| CoreApiError::Engine("the server did not answer in time".into()))?
            .map(|(outcome, _, _)| outcome)
            .map_err(|e| CoreApiError::Engine(e.to_string()))
    }

    /// A client per usable adapter, through the proxy, for asking `url`.
    async fn probe_clients(&self, url: &str) -> ApiResult<voltget_core::session::Transport> {
        let parsed: http::Uri = url
            .parse()
            .map_err(|_| CoreApiError::InvalidRequest("not a valid URL".into()))?;
        if !matches!(parsed.scheme_str(), Some("http") | Some("https")) {
            return Err(CoreApiError::InvalidRequest("only http and https can be probed".into()));
        }
        let mut client_cfg = self.config.session.client.clone();
        client_cfg.proxy = self.engine_proxy(url).await?;
        client_cfg.proxy_route = self.proxy_route().await;
        // The options the download's clients will have, or the download
        // cannot use these (ENG-018): HTTP/3 is set the same way.
        client_cfg.http3 = self.inner.lock().await.settings.http3;
        let adapters = self.select_interfaces(&DownloadPolicy::default(), false).await.adapters;
        if adapters.is_empty() {
            return Err(CoreApiError::Engine("no usable network adapter is available".into()));
        }
        voltget_core::session::Transport::new(&adapters, &client_cfg).map_err(|e| CoreApiError::Engine(e.to_string()))
    }

    /// Bytes `start..=end` of `url`, over the first usable adapter that
    /// answers, through the proxy, with `ctx`; at most `end - start + 1`
    /// bytes are accepted. For comparing a mirror's content with what is on
    /// disk (`vault::fingerprint`).
    pub(crate) async fn fetch_range_with(&self, url: &str, ctx: RequestContext, start: u64, end: u64) -> ApiResult<bytes::Bytes> {
        let uri: http::Uri = url.parse().map_err(|_| CoreApiError::InvalidRequest("not a valid URL".into()))?;
        let mut client_cfg = self.config.session.client.clone();
        client_cfg.proxy = self.engine_proxy(url).await?;
        client_cfg.proxy_route = self.proxy_route().await;
        let adapters = self.select_interfaces(&DownloadPolicy::default(), false).await.adapters;
        let tls = voltget_core::net::tls::client_config().map_err(|e| CoreApiError::Engine(e.to_string()))?;
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let limits = voltget_core::net::fetch::FetchLimits { max_bytes: end.saturating_sub(start) + 1, idle: Duration::from_secs(20) };
        let mut last = CoreApiError::Engine("no usable network adapter is available".into());
        for a in adapters {
            let client = voltget_core::net::client::InterfaceClient::new(a, tls.clone(), client_cfg.clone(), counter.clone());
            let got = tokio::time::timeout(Duration::from_secs(30), voltget_core::net::fetch::fetch(&client, &ctx, &uri, Some((start, end)), limits)).await;
            match got {
                Ok(Ok(f)) => return Ok(f.body),
                Ok(Err(e)) => last = CoreApiError::Engine(e.to_string()),
                Err(_) => last = CoreApiError::Engine("the server did not answer in time".into()),
            }
        }
        Err(last)
    }

    /// The download created with this idempotency key, if any.
    pub async fn find_by_idempotency_key(&self, key: &str) -> Option<DownloadSummary> {
        let inner = self.inner.lock().await;
        inner
            .jobs
            .values()
            .find(|j| j.request.idempotency_key.as_deref() == Some(key))
            .map(|j| j.summary())
    }

    /// Begin, or resume, transferring: as soon as the download's queue has a
    /// free slot, which is at once unless the queue is full or stopped. See
    /// [`queues`].
    pub async fn start_download(&self, id: DownloadId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let running = inner.running.contains_key(&id);
            let job = inner
                .jobs
                .get_mut(&id)
                .ok_or(CoreApiError::UnknownDownload(id))?;
            if job.hold.is_some() {
                return Err(CoreApiError::AwaitingConfirmation(id));
            }
            if torrent_secrets::is_lost(job) {
                return Err(CoreApiError::InvalidRequest(torrent_secrets::LOST.into()));
            }
            match job.state {
                DownloadState::Queued | DownloadState::Paused | DownloadState::Failed => {}
                state => {
                    return Err(CoreApiError::InvalidTransition {
                        action: "start",
                        state,
                    })
                }
            }
            if running {
                // Paused in the moment its session was being registered: it
                // says Paused already, and the Resume was dropped here.
                let paused = job.state == DownloadState::Paused && !job.wanted;
                let state = match inner.running.get_mut(&id) {
                    // Stopped since (`honour_late_stop`), and still ending: it
                    // ends back in its queue instead, which starts it again.
                    Some(r) if r.intent == StopIntent::Pause => {
                        r.intent = StopIntent::Requeue;
                        DownloadState::Queued
                    }
                    // Not stopped yet: `honour_late_stop` finds it wanted
                    // again and lets it run.
                    Some(r) if r.intent == StopIntent::RunToCompletion && paused => DownloadState::Probing,
                    _ => return Ok(()),
                };
                if let Some(job) = inner.jobs.get_mut(&id) {
                    job.wanted = true;
                    job.state = state;
                }
                drop(inner);
                self.emit(CoreEvent::DownloadStateChanged { id, state, reason: None });
                return self.persist().await;
            }
            job.wanted = true;
            // Round 97 (E2): paused while its first start was still being
            // set up (before its session is registered). That start carries
            // on as if never paused; a second launch would run two sessions
            // for one download, the first of them out of reach of any stop.
            if inner.launching.contains_key(&id) {
                if let Some(job) = inner.jobs.get_mut(&id) {
                    job.state = DownloadState::Probing;
                }
                drop(inner);
                self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Probing, reason: None });
                return self.persist().await;
            }
        }
        self.persist().await?;
        self.dispatch().await;
        Ok(())
    }

    /// Start a download now. Only the dispatcher calls this, for a download
    /// whose queue has room.
    /// A job's secrets kept sealed because no key was available when the
    /// store was read (L4): opened again now, off the store's lock (asking the
    /// keyring may wait for its prompt). What opens is put back; what still
    /// cannot be opened stays sealed; what does not open is dropped, and a
    /// torrent whose addresses are lost that way asks for its link again.
    async fn reopen_kept_secrets(&self, id: DownloadId) {
        let blobs = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return };
            if job.sealed_cookie.is_none() && job.sealed_secrets.is_none() && job.sealed_torrent.is_none() {
                return;
            }
            (job.sealed_cookie.clone(), job.sealed_secrets.clone(), job.sealed_torrent.clone())
        };
        let asked = blobs.clone();
        let Ok(opened) = tokio::task::spawn_blocking(move || open_job_secrets(asked.0.as_deref(), asked.1.as_deref(), asked.2.as_deref(), &secret::open)).await else { return };
        let lost = {
            let mut inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get_mut(&id) else { return };
            // Changed meanwhile (a link given again): what was opened is not
            // this job's any more.
            if (job.sealed_cookie.clone(), job.sealed_secrets.clone(), job.sealed_torrent.clone()) != blobs {
                return;
            }
            let lost = apply_job_secrets(job, opened);
            if lost {
                tracing::warn!(id = %job.id, "a torrent's address with a secret could not be unsealed; it needs its link again");
                torrent_secrets::mark_lost(job, unix_now());
            }
            lost.then_some(job.state)
        };
        if let Some(state) = lost {
            let _ = self.persist().await;
            self.emit(CoreEvent::DownloadStateChanged { id, state, reason: Some("needs its link or .torrent again".into()) });
            self.announce(id).await;
        }
    }

    async fn launch(&self, id: DownloadId) -> ApiResult<()> {
        // A shutdown that began after the dispatcher reserved this slot: do
        // not start a transfer the shutdown has already stopped waiting for.
        // The narrower race — the flag being set just after this check — is
        // closed by `honour_late_stop`, which runs once the session is
        // registered and can therefore still be cancelled.
        if self.shutting_down.load(Ordering::Relaxed) {
            self.start_ended(&mut *self.inner.lock().await, id, false);
            return Ok(());
        }
        // Secrets kept sealed while no key was available (L4) are tried
        // again before the request is taken.
        self.reopen_kept_secrets(id).await;
        let request = {
            let mut inner = self.inner.lock().await;
            if inner.running.contains_key(&id) {
                return Ok(());
            }
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            // Paused, cancelled or removed since the dispatcher reserved it.
            if !job.wanted || job.state != DownloadState::Probing {
                return Ok(());
            }
            job.waiting = None;
            job.error = None;
            // A download restored from another computer's backup stays not
            // its destination's owner when it starts: the path it names may be
            // a file of this computer's user, kept when it is in use, and a
            // run that fails or is paused before publishing writes nothing
            // there. Only a run that publishes makes the file its own (see
            // `owns_its_file`; SEC-01, audit run 3).
            let request = job.request.clone();
            inner.launching.insert(id, tokio::sync::watch::channel(false).0);
            request
        };
        // Round 97 (E2): the job is Probing already (checked above, under the
        // lock); only announced here. Writing it again after the lock is gone
        // turned a Pause that landed in between back into Probing, and the
        // Resume that followed was refused.
        self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Probing, reason: None });
        let started = self.spawn_session(id, request).await;
        if started.is_ok() {
            self.honour_late_stop(id).await;
        }
        let mut inner = self.inner.lock().await;
        let given_up = inner.launching.remove(&id).is_some_and(|s| *s.borrow());
        self.start_ended(&mut inner, id, given_up);
        drop(inner);
        started
    }

    /// A start has ended with no session: the job must not go on reading
    /// Probing, which holds a slot of its queue, refuses a Resume, and looks
    /// like a download at work in an application that has closed. Given up
    /// and wanted again since (a Resume before it had ended): back in its
    /// queue, and the caller dispatches. Otherwise it is paused, until
    /// whoever gave it up says what it is.
    fn start_ended(&self, inner: &mut Inner, id: DownloadId, given_up: bool) {
        if inner.running.contains_key(&id) || !(given_up || self.shutting_down.load(Ordering::Relaxed)) {
            return;
        }
        if let Some(job) = inner.jobs.get_mut(&id).filter(|j| j.state == DownloadState::Probing) {
            job.state = if given_up && job.wanted { DownloadState::Queued } else { DownloadState::Paused };
        }
    }

    /// Give up a start that is still waiting for its server's first answer:
    /// the user has paused, cancelled or removed it, or stopped its queue. One
    /// whose session is registered is stopped through that session instead.
    pub(crate) fn give_up_start(inner: &Inner, id: DownloadId) {
        if let Some(start) = inner.launching.get(&id) {
            start.send_replace(true);
        }
    }

    /// [`Self::give_up_start`], and wait until it has ended, so that what it
    /// may have written goes with the clean-up that follows. Bounded: a start
    /// that cannot be given up (a provider being asked) is stopped when its
    /// session is registered, see `honour_late_stop`.
    async fn end_start(&self, id: DownloadId) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            {
                let inner = self.inner.lock().await;
                if !inner.launching.contains_key(&id) || inner.running.contains_key(&id) {
                    return;
                }
                Self::give_up_start(&inner, id);
            }
            if std::time::Instant::now() > deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The user's decision on a held download: clear the hold and, when
    /// `start` is set, start it. Only the desktop app calls this; nothing a
    /// browser sends reaches it.
    pub async fn release_hold(&self, id: DownloadId, expected: DownloadHold, start: bool) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.hold != Some(expected) {
                return Err(CoreApiError::InvalidRequest("that download is not waiting for this decision".into()));
            }
            job.hold = None;
        }
        if let Err(e) = self.persist().await {
            if let Some(job) = self.inner.lock().await.jobs.get_mut(&id) {
                job.hold = Some(expected);
            }
            return Err(e);
        }
        self.emit(CoreEvent::DownloadStateChanged {
            id,
            state: DownloadState::Queued,
            reason: Some("confirmed".into()),
        });
        if start {
            self.start_download(id).await?;
        }
        Ok(())
    }

    /// Stop transferring but keep everything on disk, resumable.
    ///
    /// This goes through the same stop path as cancellation, which is what
    /// guarantees a worker from the stopped attempt cannot commit afterwards.
    /// The difference is only in what happens to the partial file.
    pub async fn pause(&self, id: DownloadId) -> ApiResult<()> {
        let mut inner = self.inner.lock().await;
        let job = inner
            .jobs
            .get(&id)
            .ok_or(CoreApiError::UnknownDownload(id))?;
        if !job.state.is_active() && job.state != DownloadState::Queued {
            return Err(CoreApiError::InvalidTransition {
                action: "pause",
                state: job.state,
            });
        }
        if let Some(job) = inner.jobs.get_mut(&id) {
            job.wanted = false;
            job.waiting = None;
            // The user's pause replaces any retry that was scheduled.
            job.retry = None;
        }
        if let Some(running) = inner.running.get_mut(&id) {
            // Cancellation is terminal and outranks a pause that arrives after
            // it. The session task finalises the state asynchronously, so a job
            // the user has already cancelled still reads as `Downloading` here
            // and would pass the guard above; overwriting the intent would
            // resurrect it as `Paused` and keep the partial file the user asked
            // to be rid of. Both orders of the two clicks must end cancelled.
            if running.intent != StopIntent::Cancel {
                running.intent = StopIntent::Pause;
            }
            running.handle.cancel();
        } else if let Some(job) = inner.jobs.get_mut(&id) {
            // Queued but never started: pausing is just a state change. One
            // still waiting for its server's first answer is given up, so it
            // holds no slot of its queue meanwhile (RC4).
            job.state = DownloadState::Paused;
            Self::give_up_start(&inner, id);
            drop(inner);
            self.emit(CoreEvent::DownloadStateChanged {
                id,
                state: DownloadState::Paused,
                reason: Some("paused by user".into()),
            });
            let _ = self.persist().await;
        }
        Ok(())
    }

    /// Resume a paused download.
    ///
    /// Implemented as a fresh attempt against the persisted manifest, which
    /// re-validates the resource identity before reusing a single byte. That is
    /// stricter than continuing in place, and it reuses the resume path that is
    /// already tested.
    pub async fn resume(&self, id: DownloadId) -> ApiResult<()> {
        {
            let inner = self.inner.lock().await;
            let job = inner
                .jobs
                .get(&id)
                .ok_or(CoreApiError::UnknownDownload(id))?;
            if torrent_secrets::is_lost(job) {
                return Err(CoreApiError::InvalidRequest(torrent_secrets::LOST.into()));
            }
            if job.state != DownloadState::Paused && job.state != DownloadState::Failed {
                return Err(CoreApiError::InvalidTransition {
                    action: "resume",
                    state: job.state,
                });
            }
        }
        // Resumed by hand: a fresh run of retries if it fails again.
        if let Some(job) = self.inner.lock().await.jobs.get_mut(&id) {
            job.retry = None;
        }
        self.start_download(id).await
    }

    /// Stop a live capture and keep what it captured (MP3 Phase J): the
    /// segments already whole on disk become the file, as when the stream
    /// ends, and the download completes. Neither a pause nor a cancel. Only
    /// for a live capture that is running; anything else is refused.
    pub async fn stop_capture(&self, id: DownloadId) -> ApiResult<()> {
        let inner = self.inner.lock().await;
        let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
        let capturing = job.capture.is_some_and(|c| c.end.is_none());
        match inner.running.get(&id).map(|r| &r.handle) {
            Some(StopHandle::Media { finish, .. }) if capturing => {
                finish.store(true, Ordering::Relaxed);
                Ok(())
            }
            _ => Err(CoreApiError::InvalidRequest("only a live capture that is running can be stopped and kept".into())),
        }
    }

    /// Abandon a download. Partial data and resume state are discarded.
    ///
    /// A completed download has no partial data: its file is the user's, and
    /// cancelling it is refused.
    pub async fn cancel(&self, id: DownloadId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else {
                return Err(CoreApiError::UnknownDownload(id));
            };
            if job.state == DownloadState::Completed {
                return Err(CoreApiError::InvalidTransition { action: "cancel", state: job.state });
            }
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.wanted = false;
                job.waiting = None;
            }
            if let Some(running) = inner.running.get_mut(&id) {
                running.intent = StopIntent::Cancel;
                // Its files are discarded once it stops: it syncs none of them.
                running.handle.cancel_discarding();
                // The session task finalises the state transition.
                return Ok(());
            }
        }
        self.end_start(id).await;
        self.discard_partial(id).await;
        self.set_state(id, DownloadState::Cancelled, Some("cancelled by user".into()))
            .await;
        self.persist().await
    }

    /// Forget a download entirely, optionally deleting the file it produced.
    ///
    /// Without `delete_file` this only forgets: a completed download's file
    /// and a torrent's content, finished or not, stay exactly where they are.
    /// What is discarded is VoltGet's own partial data of an unfinished
    /// download, which nothing can use once its record is gone.
    pub async fn remove(&self, id: DownloadId, delete_file: bool) -> ApiResult<()> {
        self.remove_with(id, delete_file, false, false).await
    }

    /// Remove a download from the list in a way Undo can take back for
    /// [`UNDO_REMOVE_FOR`] (GUI-048): its file is never deleted, and every
    /// byte it has, finished or not, is kept until then: it is stopped as a
    /// pause stops it, not cancelled. When the time passes (or VoltGet
    /// closes), what [`Self::remove`] would have discarded is discarded.
    pub async fn remove_undoable(&self, id: DownloadId) -> ApiResult<()> {
        self.remove_with(id, false, true, false).await
    }

    /// Remove a download from the list only if every byte it has stays: one
    /// that is complete, or a torrent. Any other is refused, because
    /// [`Self::remove`] discards an unfinished download's part.
    pub async fn remove_keeping_files(&self, id: DownloadId) -> ApiResult<()> {
        self.remove_with(id, false, false, true).await
    }

    /// Bring back a download removed by [`Self::remove_undoable`], as it was:
    /// the same id, its record, its queue and place, its data. One that was
    /// transferring, or waiting in its queue to, carries on. Refused once the
    /// time has passed, if it was brought back already, or if a download
    /// added since has taken its file name.
    pub async fn restore_removed(&self, id: DownloadId) -> ApiResult<()> {
        let Some(removed) = self.undo_removed.lock().unwrap().remove(&id) else {
            return Err(CoreApiError::InvalidRequest("that download can no longer be brought back".into()));
        };
        let summary = {
            let mut inner = self.inner.lock().await;
            let key = path_key(&removed.record.destination);
            if inner.jobs.contains_key(&id) || inner.jobs.values().any(|j| path_key(&j.destination) == key) {
                drop(inner);
                // Not brought back; still undoable until its time passes.
                self.undo_removed.lock().unwrap().insert(id, removed);
                return Err(CoreApiError::InvalidRequest("a download added since uses its file name, so it cannot be brought back".into()));
            }
            let RemovedJob { mut record, queue, position, was_wanted, .. } = removed;
            record.wanted = false;
            // Round 97 (E5): one that was waiting to try again, for a network or
            // for a login waits again, as a restart brings it back (`load_state`);
            // with no reason it was Queued and nothing ever started it.
            record.waiting = match (record.state, record.retry) {
                (DownloadState::Queued, Some(r)) => Some(r.reason()),
                _ => None,
            };
            let summary = record.summary();
            let queue_id = inner.queues.add(id, queue.unwrap_or(QueueId::MAIN));
            record.queue = queue_id;
            let _ = inner.queues.reorder(id, position);
            inner.jobs.insert(id, record);
            (summary, was_wanted)
        };
        let (summary, was_wanted) = summary;
        self.persist().await?;
        self.emit(CoreEvent::DownloadCreated(summary));
        if was_wanted {
            // It was running or about to: as if it had never been removed.
            self.start_download(id).await.ok();
        }
        Ok(())
    }

    /// Downloads Undo can still bring back. Diagnostics and tests.
    pub fn removed_undoable(&self) -> Vec<DownloadId> {
        self.undo_removed.lock().unwrap().keys().copied().collect()
    }

    async fn remove_with(&self, id: DownloadId, delete_file: bool, undoable: bool, only_keeping: bool) -> ApiResult<()> {
        let (keeps_data, was_wanted) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if only_keeping && job.state != DownloadState::Completed && job.torrent.is_none() {
                return Err(CoreApiError::InvalidRequest("this download is not finished: taking it off the list would discard what has arrived, so only the user can, in VoltGet".into()));
            }
            (
                undoable || job.state == DownloadState::Completed || job.torrent.is_some(),
                job.wanted || job.state.is_active(),
            )
        };
        if keeps_data {
            // Stop it without the cancel clean-up: a pause keeps every byte.
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.wanted = false;
                job.waiting = None;
            }
            if let Some(running) = inner.running.get_mut(&id) {
                // A cancel already under way outranks the removal's keep, as
                // it outranks a pause (`pause`): the Core was told its files
                // are discarded (`cancel_discarding`) and takes no final
                // checkpoint, so the files must go as the cancel said, not
                // be kept for Undo without it (RC2 issue 11 review). Undo
                // then brings back a cancelled download.
                if running.intent != StopIntent::Cancel {
                    running.intent = StopIntent::Pause;
                }
                running.handle.cancel();
            }
            drop(inner);
            self.end_start(id).await;
        } else {
            self.cancel(id).await.ok();
        }
        // An extraction of this download's files has to stop too, whatever
        // happens to the files themselves: it is reading them, and its
        // record is about to go.
        self.cancel_extraction(id).await.ok();
        // So must a scan: the scanner is reading the same files.
        self.cancel_scan(id).await.ok();
        self.passwords.lock().await.remove(&id);
        // Cancelling a running download only signals its session. Removing the
        // record before that session has stopped left the partial file behind:
        // the delete below failed against a file the session still had open,
        // and the session's own clean-up then found no record to clean up for.
        // Wait for it to stop first; a session wedged past the window is
        // aborted, as shutdown does.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let running = self.inner.lock().await.running.contains_key(&id);
            if !running {
                break;
            }
            if std::time::Instant::now() > deadline {
                if let Some(job) = self.inner.lock().await.running.remove(&id) {
                    tracing::warn!(%id, "aborting a download that did not stop before removal");
                    job.task.abort();
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // A torrent leaves the engine too: no more seeding, and nothing held
        // for a job that is gone.
        let torrent_hash = self.inner.lock().await.jobs.get(&id).and_then(|j| j.torrent.as_ref().map(|t| t.info_hash));
        if let Some(hash) = torrent_hash {
            self.release_torrent(id, hash).await;
        }
        let (record, queue, position) = {
            let mut inner = self.inner.lock().await;
            let queue = inner.queues.queue_of(id);
            let position = queue.and_then(|q| inner.queues.get(q)).and_then(|q| q.order.iter().position(|d| *d == id)).unwrap_or(usize::MAX);
            inner.queues.forget(id);
            (inner.jobs.remove(&id), queue, position)
        };
        let Some(mut record) = record else {
            return Err(CoreApiError::UnknownDownload(id));
        };
        if undoable {
            // Its start could not be given up in time: brought back, it must
            // not read as still starting, or nothing could start it.
            if record.state == DownloadState::Probing {
                record.state = DownloadState::Paused;
            }
            // Kept, data and all, for Undo; cleaned up when its time passes.
            let generation = UNDO_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
            self.undo_removed.lock().unwrap().insert(id, RemovedJob { record, queue, position, was_wanted, generation });
            if let Some(core) = self.me.upgrade() {
                tokio::spawn(async move {
                    tokio::time::sleep(UNDO_REMOVE_FOR).await;
                    core.forget_removed(id, Some(generation)).await;
                });
            }
            let saved = self.persist().await;
            self.emit(CoreEvent::DownloadRemoved { id });
            return saved;
        }
        // Round 97 (E4): an unfinished download (not a torrent, which writes in
        // place) has its bytes staged; its destination is only the name it
        // plans to publish under, and another program may have saved a file of
        // that name since. Its own data goes with `discard_removed`; the file
        // of that name is deleted only once this download published it.
        if delete_file && (record.torrent.is_some() || record.state == DownloadState::Completed) {
            // Only the files this download made, one by one, and only while
            // each is still the one it made (`owned`; F01, B-37, B-41).
            let files = record.clone();
            let removal = tokio::task::spawn_blocking(move || owned::remove(&files)).await.map_err(|e| CoreApiError::Store(e.to_string()));
            let (failed, told) = match &removal {
                Ok(r) => (r.failed(), r.told(&record, r.failed() > 0)),
                // It ended in the middle: what it left is not known.
                Err(_) => (1, None),
            };
            if let Some(kept) = told {
                let mut reasons: Vec<&str> = kept.kept.iter().map(|k| k.reason.code()).collect();
                reasons.sort_unstable();
                reasons.dedup();
                tracing::info!(%id, deleted = kept.deleted, kept = kept.kept_total, why = ?reasons, "a download was removed with its files; some of them stay");
                self.journal.record(Some(id.0), journal::EventKind::FilesKept, Some(&reasons.join(",")), Some(&format!("{} deleted, {} kept", kept.deleted, kept.kept_total)));
                self.emit(CoreEvent::FilesKept(kept));
            }
            if failed > 0 {
                // Files of its own are still there: so is the download, for
                // the user to see and to try again.
                record.wanted = false;
                record.waiting = None;
                record.retry = None;
                if !matches!(record.state, DownloadState::Completed | DownloadState::Cancelled | DownloadState::Failed) {
                    record.state = DownloadState::Paused;
                }
                let summary = record.summary();
                {
                    let mut inner = self.inner.lock().await;
                    let q = inner.queues.add(id, queue.unwrap_or(QueueId::MAIN));
                    record.queue = q;
                    let _ = inner.queues.reorder(id, position);
                    inner.jobs.insert(id, record);
                }
                let _ = self.persist().await;
                self.emit(CoreEvent::DownloadCreated(summary));
                removal?;
                return Err(CoreApiError::FilesInUse(failed));
            }
        }
        self.discard_removed(&record).await;
        let saved = self.persist().await;
        self.emit(CoreEvent::DownloadRemoved { id });
        saved
    }

    /// What a removed download leaves that nothing can use without its
    /// record: a torrent's fetched metadata, resume state and any part file
    /// (staged or beside it), previews, media working folders. Never a
    /// finished file.
    async fn discard_removed(&self, record: &JobRecord) {
        let id = record.id;
        // Finished, and its list could not be saved yet: what waited for that
        // is of no use now, and is filed under the name it was fetched to.
        if let Some(receipt) = &record.receipt {
            receipts::clear(&self.config.state_dir, record, receipt).await;
        }
        if let Some(t) = &record.torrent {
            // The metadata this job fetched is of no use to anything else.
            let _ = tokio::fs::remove_file(self.torrent_metadata_path(&t.info_hash)).await;
        }
        // A record whose destination is not its own (another computer's,
        // restored and never run here, or a replaced watch version) owns
        // nothing beside it either (SEC-01).
        if !record.superseded {
            // Nothing in a recorded staging folder that fails its check (F15).
            staging::discard(&self.config.state_dir, id, record.staging.as_deref(), &record.destination).await;
        }
        preview::clear(&self.config.state_dir, Some(id));
        if record.request.media.is_some() && !record.superseded {
            for dir in media_dirs(&self.config.state_dir, record.staging.as_deref(), &record.destination) {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
        }
    }

    /// Undo for a removed download is over: discard what it kept. With a
    /// `generation`, only that removal (the download may have been brought
    /// back and removed again since).
    async fn forget_removed(&self, id: DownloadId, generation: Option<u64>) {
        let removed = {
            let mut undo = self.undo_removed.lock().unwrap();
            match undo.get(&id) {
                Some(r) if generation.is_none_or(|g| g == r.generation) => undo.remove(&id),
                _ => None,
            }
        };
        if let Some(r) = removed {
            self.discard_removed(&r.record).await;
        }
    }

    pub async fn list_downloads(&self) -> Vec<DownloadSummary> {
        let inner = self.inner.lock().await;
        inner.jobs.values().filter(|j| j.predownload.is_none()).map(|j| j.summary()).collect()
    }

    pub async fn get_download(&self, id: DownloadId) -> Option<DownloadDetails> {
        let (mut details, facts, destination, remaining) = {
            let inner = self.inner.lock().await;
            // Whether torrents go through the proxy is the settings', not the job's.
            let proxied = inner.settings.proxy.as_ref().is_some_and(|p| p.kind == ProxyKind::Socks5);
            let j = inner.jobs.get(&id)?;
            let mut details = j.details();
            if let Some(t) = details.torrent.as_mut() {
                t.proxied = proxied;
            }
            let remaining = j.total_bytes.unwrap_or(0).saturating_sub(j.downloaded_bytes);
            (details, CoreState::advice_facts(j), j.destination.clone(), remaining)
        };
        details.advice = Some(self.advise_with(facts, &destination, remaining));
        Some(details)
    }

    // ── settings ───────────────────────────────────────────────────────────

    /// Which files of a torrent to download.
    ///
    /// Takes effect at once for a running torrent and is remembered for every
    /// later run. Everything not chosen is left alone: bytes already on disk
    /// for a file the user has just deselected are not deleted, because the
    /// user removing a tick is not the user asking for data to be destroyed.
    pub async fn set_torrent_files(&self, id: DownloadId, files: Vec<usize>) -> ApiResult<()> {
        if files.is_empty() {
            return Err(CoreApiError::InvalidRequest("choose at least one file to download".into()));
        }
        let (more, beyond) = {
            let mut inner = self.inner.lock().await;
            let busy = seeding_busy(&inner, id);
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(torrent) = job.torrent.as_mut() else {
                return Err(CoreApiError::InvalidRequest("that download is not a torrent".into()));
            };
            if let Some(info) = &torrent.info {
                if files.iter().any(|i| *i >= info.files.len()) {
                    return Err(CoreApiError::InvalidRequest("that file is not in this torrent".into()));
                }
            }
            let mut next = torrent.clone();
            next.files = Some(files);
            let beyond = next.wants_other_than(|i| torrent.wants(i));
            let more = wants_more(job.state, job.downloaded_bytes, torrent, &next, &job.owned);
            if more && busy {
                return Err(CoreApiError::InvalidRequest("this torrent is seeding: stop seeding first to download more of its files".into()));
            }
            *torrent = next;
            job.total_bytes = torrent.selected_bytes();
            (more, beyond)
        };
        // Priorities the user set stay what they were for the files still
        // chosen.
        let _ = self.tell_file_choice(id, beyond).await;
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        if more {
            self.reopen_torrent(id).await?;
        }
        Ok(())
    }

    /// A finished torrent given more of its files to download: it runs again
    /// (what it has is checked, not fetched again), and finishes again once
    /// the new files are verified. Never while it seeds (refused before).
    async fn reopen_torrent(&self, id: DownloadId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get_mut(&id) else { return Ok(()) };
            if job.state != DownloadState::Completed {
                return Ok(());
            }
            job.state = DownloadState::Queued;
            job.wanted = true;
            job.error = None;
        }
        tracing::info!(%id, "a finished torrent was given more files; it downloads again");
        self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Queued, reason: Some("more of its files were chosen".into()) });
        self.persist().await?;
        self.dispatch().await;
        Ok(())
    }

    /// Each file's priority, one per file in the torrent's details (padding
    /// files are not listed there, nor given one), in that order: Skip is not
    /// downloaded, the others are all downloaded, the higher first. Live for a running torrent and kept
    /// for every later run; the file choice follows (Skip = not chosen), and
    /// as with [`Self::set_torrent_files`] nothing already on disk is deleted.
    /// Set a torrent's trackers (the whole list, in order; empty: none but
    /// the DHT and the peers it meets), replacing its own and the magnet
    /// link's; `None` goes back to those. Each must be an http, https or udp
    /// address, at most 50. Live for a running or seeding torrent and kept
    /// for every later run.
    pub async fn set_torrent_trackers(&self, id: DownloadId, trackers: Option<Vec<String>>) -> ApiResult<()> {
        let (hash, effective) = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let magnet = voltget_torrent::MagnetLink::parse(&job.request.url).map(|m| m.trackers).unwrap_or_default();
            let Some(torrent) = job.torrent.as_mut() else {
                return Err(CoreApiError::InvalidRequest("that download is not a torrent".into()));
            };
            // The renderer only ever saw them masked: a hidden line sent back
            // stands for the address it was shown for.
            let known: Vec<String> = torrent
                .trackers
                .iter()
                .flatten()
                .chain(torrent.info.as_ref().map(|i| &i.trackers).into_iter().flatten())
                .chain(magnet.iter())
                .cloned()
                .collect();
            let trackers = trackers.map(|t| unmask_trackers(t, &known)).transpose()?.map(clean_trackers).transpose()?;
            torrent.trackers = trackers.clone();
            // What the engine should ask now: the user's list, or the
            // torrent's own with the magnet link's.
            let effective = trackers.unwrap_or_else(|| {
                let mut all = torrent.info.as_ref().map(|i| i.trackers.clone()).unwrap_or_default();
                for t in magnet {
                    if !all.contains(&t) {
                        all.push(t);
                    }
                }
                all
            });
            (torrent.info_hash, effective)
        };
        let engine = { self.torrent.lock().await.clone() };
        if let Some(engine) = engine {
            if let Some(handle) = engine.find(hash) {
                engine.set_trackers(handle, &effective).map_err(|e| CoreApiError::Engine(e.to_string()))?;
            }
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// Announce a running or seeding torrent to its trackers now.
    pub async fn reannounce_torrent(&self, id: DownloadId) -> ApiResult<()> {
        let hash = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            job.torrent.as_ref().ok_or_else(|| CoreApiError::InvalidRequest("that download is not a torrent".into()))?.info_hash
        };
        let engine = { self.torrent.lock().await.clone() };
        match engine.and_then(|e| e.find(hash).map(|h| (e, h))) {
            Some((engine, handle)) => engine.reannounce(handle).map_err(|e| CoreApiError::Engine(e.to_string())),
            None => Err(CoreApiError::InvalidRequest("the torrent is not running".into())),
        }
    }

    /// The order a torrent asks for its pieces in: rarest first (the
    /// default, best for everyone), in order from the start, or each wanted
    /// file's first and last stretch first. Live for a running torrent and
    /// kept for every later run.
    pub async fn set_torrent_piece_mode(&self, id: DownloadId, mode: crate::PieceMode) -> ApiResult<()> {
        let hash = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(torrent) = job.torrent.as_mut() else {
                return Err(CoreApiError::InvalidRequest("that download is not a torrent".into()));
            };
            torrent.piece_mode = mode;
            torrent.info_hash
        };
        let engine = { self.torrent.lock().await.clone() };
        if let Some(engine) = engine {
            if let Some(handle) = engine.find(hash) {
                engine.set_piece_mode(handle, torrent_job::engine_piece_mode(mode)).map_err(|e| CoreApiError::Engine(e.to_string()))?;
            }
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    pub(crate) fn torrent_ip_filter_path(&self) -> PathBuf {
        self.config.state_dir.join("torrent-ipfilter.bin")
    }

    /// Set the torrent IP filter from a list (every format in
    /// [`voltget_torrent::ipfilter`]), or turn it off (`None`). Kept beside
    /// the settings and in force at once on every running session: a
    /// connection to an address it now blocks is closed. A list from which no
    /// rule could be read is refused, leaving the filter as it was.
    pub async fn set_torrent_ip_filter(&self, list: Option<String>) -> ApiResult<Option<IpFilterInfo>> {
        use voltget_torrent::ipfilter::IpFilter;
        let path = self.torrent_ip_filter_path();
        let (info, ranges) = match list {
            None => {
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(CoreApiError::Store(format!("the IP filter could not be removed: {e}"))),
                }
                (None, Vec::new())
            }
            Some(text) => {
                let save_to = path.clone();
                let f = tokio::task::spawn_blocking(move || {
                    let f = IpFilter::parse(&text);
                    if f.rules > 0 {
                        f.save(&save_to)?;
                    }
                    Ok::<_, std::io::Error>(f)
                })
                .await
                .map_err(|e| CoreApiError::Store(e.to_string()))?
                .map_err(|e| CoreApiError::Store(format!("the IP filter could not be kept: {e}")))?;
                if f.rules == 0 {
                    return Err(CoreApiError::InvalidRequest(format!(
                        "no address or range could be read from that list ({} lines could not be read)",
                        f.rejected
                    )));
                }
                let info = IpFilterInfo { ranges: f.ranges.len() as u64, rules: f.rules as u64, rejected: f.rejected as u64, updated_unix: unix_now() };
                (Some(info), f.ranges)
            }
        };
        self.inner.lock().await.settings.torrent_ip_filter = info;
        self.persist().await?;
        let engine = { self.torrent.lock().await.clone() };
        if let Some(engine) = engine {
            engine.set_ip_filter(Arc::new(ranges)).map_err(|e| CoreApiError::Engine(e.to_string()))?;
        }
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(info)
    }

    /// The torrent IP filter set now, if any.
    pub async fn torrent_ip_filter(&self) -> Option<IpFilterInfo> {
        self.inner.lock().await.settings.torrent_ip_filter
    }

    /// How many ranges the running torrent engine blocks (`None` before it starts).
    pub async fn torrent_ip_filter_applied(&self) -> Option<usize> {
        let engine = { self.torrent.lock().await.clone() }?;
        Some(engine.ip_filter_ranges())
    }

    /// Super seeding (BEP 16) for a torrent: while it seeds, each peer is
    /// offered one piece at a time. Kept with the job and applied whenever it
    /// seeds, live if it is in the engine now; it does nothing while the
    /// torrent downloads.
    pub async fn set_torrent_super_seeding(&self, id: DownloadId, on: bool) -> ApiResult<()> {
        self.change_torrent_options(id, |t| t.super_seeding = on).await
    }

    /// A torrent's own limits: peer connections (at least 2) and peers it
    /// uploads to at once (at least 1); `None` leaves only the limits shared
    /// by every torrent. Kept with the job, live, and given to libtorrent on
    /// every add.
    pub async fn set_torrent_peer_limits(&self, id: DownloadId, max_connections: Option<u32>, max_uploads: Option<u32>) -> ApiResult<()> {
        if max_connections.is_some_and(|c| !(2..=65_535).contains(&c)) {
            return Err(CoreApiError::InvalidRequest("a torrent's connections: from 2 to 65535".into()));
        }
        if max_uploads.is_some_and(|u| !(1..=1_000).contains(&u)) {
            return Err(CoreApiError::InvalidRequest("a torrent's upload slots: from 1 to 1000".into()));
        }
        self.change_torrent_options(id, |t| {
            t.max_connections = max_connections;
            t.max_uploads = max_uploads;
        })
        .await
    }

    /// Change a torrent's own choices, keep them, and apply them live.
    async fn change_torrent_options(&self, id: DownloadId, change: impl FnOnce(&mut torrent_job::TorrentJob)) -> ApiResult<()> {
        let (hash, options) = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(torrent) = job.torrent.as_mut() else {
                return Err(CoreApiError::InvalidRequest("that download is not a torrent".into()));
            };
            change(torrent);
            (torrent.info_hash, torrent.options())
        };
        let engine = { self.torrent.lock().await.clone() };
        if let Some(engine) = engine {
            if let Some(handle) = engine.find(hash) {
                engine.set_options(handle, options).map_err(|e| CoreApiError::Engine(e.to_string()))?;
            }
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// The connection limit and upload slots shared by every torrent (`None`:
    /// libtorrent's own, 200 and 8), kept in the settings and live.
    pub async fn set_torrent_connection_limits(&self, connections: Option<u32>, upload_slots: Option<u32>) -> ApiResult<()> {
        if connections.is_some_and(|c| !(2..=65_535).contains(&c)) {
            return Err(CoreApiError::InvalidRequest("torrent connections: from 2 to 65535".into()));
        }
        if upload_slots.is_some_and(|u| !(1..=1_000).contains(&u)) {
            return Err(CoreApiError::InvalidRequest("torrent upload slots: from 1 to 1000".into()));
        }
        {
            let mut inner = self.inner.lock().await;
            inner.settings.torrent_connections_limit = connections;
            inner.settings.torrent_upload_slots = upload_slots;
        }
        self.persist().await?;
        let engine = { self.torrent.lock().await.clone() };
        if let Some(engine) = engine {
            engine.set_connection_limits(connections, upload_slots);
        }
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// What libtorrent holds now for each running torrent session (standard
    /// first): its connection limit and upload slots. Empty before the
    /// engine starts.
    pub async fn torrent_session_counts(&self) -> Vec<(Option<i64>, Option<i64>)> {
        // The lock is let go before the engine is asked.
        let engine = self.torrent.lock().await.clone();
        match engine {
            Some(engine) => engine.session_counts(),
            None => Vec::new(),
        }
    }

    /// A torrent just added to the engine: whatever of its choices changed
    /// since its run read them (`started_with`) is applied to `handle` now.
    pub(crate) async fn reapply_torrent_choices(
        &self,
        id: DownloadId,
        handle: voltget_torrent::engine::TorrentHandleId,
        started_with: (Option<Vec<String>>, crate::PieceMode, Option<Vec<u8>>, voltget_torrent::engine::TorrentOptions, Option<Vec<usize>>),
    ) {
        let now = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return };
            let Some(t) = job.torrent.as_ref() else { return };
            let magnet = voltget_torrent::MagnetLink::parse(&job.request.url).map(|m| m.trackers).unwrap_or_default();
            let effective = t.trackers.clone().unwrap_or_else(|| {
                let mut all = t.info.as_ref().map(|i| i.trackers.clone()).unwrap_or_default();
                for tr in magnet {
                    if !all.contains(&tr) {
                        all.push(tr);
                    }
                }
                all
            });
            let beyond = t.wants_other_than(|i| started_with.4.as_ref().is_none_or(|f| f.contains(&i)));
            ((t.trackers.clone(), t.piece_mode, t.levels(), t.options(), t.selected()), effective, beyond)
        };
        let ((trackers, piece_mode, levels, options, files), effective, beyond) = now;
        let Some(engine) = ({ self.torrent.lock().await.clone() }) else { return };
        if trackers != started_with.0 {
            let _ = engine.set_trackers(handle, &effective);
        }
        if piece_mode != started_with.1 {
            let _ = engine.set_piece_mode(handle, torrent_job::engine_piece_mode(piece_mode));
        }
        if levels != started_with.2 || files != started_with.4 {
            let _ = self.tell_file_choice(id, beyond).await;
        }
        if options != started_with.3 {
            let _ = engine.set_options(handle, options);
        }
    }

    /// A torrent's own download and upload limits as libtorrent holds them
    /// now (`None` inside: none of its own). `None` when the engine holds no
    /// torrent for this download.
    pub async fn torrent_applied_rates(&self, id: DownloadId) -> Option<(Option<u64>, Option<u64>)> {
        let hash = self.inner.lock().await.jobs.get(&id)?.torrent.as_ref()?.info_hash;
        let engine = { self.torrent.lock().await.clone() }?;
        engine.torrent_rates(engine.find(hash)?)
    }

    /// The torrent choices the engine has applied to a torrent it holds now
    /// (not what was asked: what libtorrent reports). `None` when it holds
    /// none for this download.
    pub async fn torrent_applied_options(&self, id: DownloadId) -> Option<voltget_torrent::engine::TorrentOptions> {
        let hash = self.inner.lock().await.jobs.get(&id)?.torrent.as_ref()?.info_hash;
        let engine = { self.torrent.lock().await.clone() }?;
        engine.options(engine.find(hash)?)
    }

    pub async fn set_torrent_file_priorities(&self, id: DownloadId, priorities: Vec<FilePriority>) -> ApiResult<()> {
        if priorities.iter().all(|p| *p == FilePriority::Skip) {
            return Err(CoreApiError::InvalidRequest("choose at least one file to download".into()));
        }
        let (more, beyond) = {
            let mut inner = self.inner.lock().await;
            let busy = seeding_busy(&inner, id);
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(torrent) = job.torrent.as_mut() else {
                return Err(CoreApiError::InvalidRequest("that download is not a torrent".into()));
            };
            let Some(shown) = torrent.shown_files() else {
                return Err(CoreApiError::InvalidRequest("this torrent's details have not arrived yet".into()));
            };
            if priorities.len() != shown {
                return Err(CoreApiError::InvalidRequest("one priority for each of the torrent's files".into()));
            }
            let mut next = torrent.clone();
            next.set_priorities(priorities);
            let beyond = next.wants_other_than(|i| torrent.wants(i));
            let more = wants_more(job.state, job.downloaded_bytes, torrent, &next, &job.owned);
            if more && busy {
                return Err(CoreApiError::InvalidRequest("this torrent is seeding: stop seeding first to download more of its files".into()));
            }
            *torrent = next;
            job.total_bytes = torrent.selected_bytes();
            (more, beyond)
        };
        self.tell_file_choice(id, beyond).await?;
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        if more {
            self.reopen_torrent(id).await?;
        }
        Ok(())
    }

    /// The bandwidth limit for everything VoltGet downloads. Applies to
    /// running downloads at once.
    pub async fn set_global_limit(&self, bytes_per_sec: Option<u64>) -> ApiResult<()> {
        self.set_direction_limit(voltget_core::limiter::Direction::Download, bytes_per_sec).await?;
        // Torrents are charged to the same overall cap as everything else.
        self.push_torrent_limits().await;
        Ok(())
    }

    /// The bandwidth limit for everything VoltGet uploads (torrents); see
    /// [`GlobalSettings::global_upload_limit_bps`].
    pub async fn set_global_upload_limit(&self, bytes_per_sec: Option<u64>) -> ApiResult<()> {
        self.set_direction_limit(voltget_core::limiter::Direction::Upload, bytes_per_sec).await?;
        // The upload budget existed for torrents; this is what spends it.
        self.push_torrent_limits().await;
        Ok(())
    }

    async fn set_direction_limit(&self, direction: voltget_core::limiter::Direction, bytes_per_sec: Option<u64>) -> ApiResult<()> {
        let bytes_per_sec = checked_limit(bytes_per_sec)?;
        {
            let mut inner = self.inner.lock().await;
            match direction {
                voltget_core::limiter::Direction::Download => inner.settings.global_limit_bps = bytes_per_sec,
                voltget_core::limiter::Direction::Upload => inner.settings.global_upload_limit_bps = bytes_per_sec,
            }
        }
        self.traffic.set_limit(direction, bytes_per_sec);
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// One download's own limit. Applies at once if it is running (a
    /// torrent: downloading or seeding).
    pub async fn set_download_limit(&self, id: DownloadId, bytes_per_sec: Option<u64>) -> ApiResult<()> {
        let bytes_per_sec = checked_limit(bytes_per_sec)?;
        {
            let mut inner = self.inner.lock().await;
            let job = inner
                .jobs
                .get_mut(&id)
                .ok_or(CoreApiError::UnknownDownload(id))?;
            job.request.policy.limit_bps = bytes_per_sec;
            if let Some(r) = inner.running.get(&id) {
                r.rate.set_rate(bytes_per_sec);
            }
        }
        self.apply_torrent_limits(id).await?;
        // Windows showing the download (its row, Properties) read the new
        // limit from the snapshot this makes them take.
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// Collect download `id`'s per-request rows (`VoltBoostTelemetry::requests`)
    /// while `on` (RC2 issue 10): a window sets it while it shows them and
    /// clears it when it stops. Applies at once to a running HTTP download
    /// and to any run it starts while set; nothing is persisted. Clearing
    /// never fails, so a window that closes after its download was removed
    /// is not refused.
    pub async fn set_request_rows(&self, id: DownloadId, on: bool) -> ApiResult<()> {
        let mut inner = self.inner.lock().await;
        if on {
            if !inner.jobs.contains_key(&id) {
                return Err(CoreApiError::UnknownDownload(id));
            }
            inner.request_rows.insert(id);
        } else {
            inner.request_rows.remove(&id);
        }
        if let Some(RunningJob { handle: StopHandle::Session(h), .. }) = inner.running.get(&id) {
            h.set_request_rows(on);
        }
        Ok(())
    }

    /// Whether download `id`'s per-request rows are being collected
    /// ([`Self::set_request_rows`]).
    pub async fn request_rows(&self, id: DownloadId) -> bool {
        self.inner.lock().await.request_rows.contains(&id)
    }

    /// Tell the engine a torrent's own limits now, if it holds the torrent
    /// (a torrent's limits otherwise reached it only when it was added).
    pub(crate) async fn apply_torrent_limits(&self, id: DownloadId) -> ApiResult<()> {
        let (hash, down, up) = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return Ok(()) };
            let Some(t) = job.torrent.as_ref() else { return Ok(()) };
            (t.info_hash, job.request.policy.limit_bps, job.request.policy.upload_limit_bps)
        };
        let Some(engine) = ({ self.torrent.lock().await.clone() }) else { return Ok(()) };
        if let Some(handle) = engine.find(hash) {
            engine.set_limits(handle, down, up).map_err(|e| CoreApiError::Engine(e.to_string()))?;
        }
        Ok(())
    }

    /// The torrent has just been added with the limits it had when its start
    /// began. A magnet can wait minutes for its details first, and a limit
    /// set meanwhile found nothing in the engine to change: it was shown, and
    /// the torrent ran without it until its next start (103).
    async fn reapply_torrent_limits(&self, id: DownloadId, at_start: (Option<u64>, Option<u64>)) {
        let now = self.inner.lock().await.jobs.get(&id).map(|j| (j.request.policy.limit_bps, j.request.policy.upload_limit_bps));
        if now.is_some_and(|now| now != at_start) {
            if let Err(e) = self.apply_torrent_limits(id).await {
                tracing::warn!(download = %id, error = %e, "a limit set while the torrent was starting could not be applied");
            }
        }
    }

    pub async fn set_interface_policy(&self, policy: InterfacePolicy) -> ApiResult<()> {
        if policy.pinned.is_some() {
            return Err(CoreApiError::InvalidRequest("pin a download to an adapter, not the default".into()));
        }
        {
            let mut inner = self.inner.lock().await;
            inner.settings.default_interfaces = policy;
        }
        self.persist().await?;
        // Running downloads follow at the next adapter check.
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// Which adapters one download may use: its own include list, exclusions
    /// and pin. A running download applies it within one adapter check: an
    /// adapter taken away stops carrying its bytes, one allowed joins.
    pub async fn set_download_interfaces(&self, id: DownloadId, policy: InterfacePolicy) -> ApiResult<()> {
        if policy.pinned.is_some() && (!policy.allowed.is_empty() || policy.excluded.contains(&policy.pinned.unwrap_or(0))) {
            return Err(CoreApiError::InvalidRequest("a pinned download uses only its pinned adapter".into()));
        }
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            job.request.policy.interfaces = policy;
        }
        self.persist().await?;
        self.refresh_running_adapters().await;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// What every paused download has, from its resume state: the ranges a
    /// resume will take back. A download the previous process was transferring
    /// when it ended (a crash, a kill, a power cut) comes back Paused, and the
    /// job store's count is whatever was last saved, often from before most
    /// of its bytes: real-app QA saw one come back "paused at 0 B" with 16 MB
    /// on disk. What the resume state proves is what it shows instead. Plain
    /// segmented downloads only; streams and torrents keep their own counts.
    ///
    /// Not for one kept on a network folder that did not answer (`silent`):
    /// its resume reads the state itself.
    async fn restore_paused_progress(&self, silent: &std::collections::HashSet<PathBuf>) {
        let paused: Vec<(DownloadId, PathBuf, Option<PathBuf>, u64)> = {
            let inner = self.inner.lock().await;
            inner
                .jobs
                .values()
                .filter(|j| j.state == DownloadState::Paused && j.request.torrent.is_none() && j.request.media.is_none() && j.debrid.is_none())
                .filter(|j| j.staging.is_some() || !far_disk::on_any(silent, &j.destination))
                .map(|j| (j.id, j.destination.clone(), j.staging.clone(), j.downloaded_bytes))
                .collect()
        };
        let boot = voltget_core::resume::BootStamp::current();
        let mut changed = false;
        for (id, destination, payload, shown) in paused {
            let store = staging::of(&self.config.state_dir, id, payload.as_deref()).resume_store(&destination);
            let Ok(Some(m)) = store.load_with_written(boot).await else { continue };
            if m.bytes_committed == shown {
                continue;
            }
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                tracing::info!(%id, from = shown, to = m.bytes_committed, "a paused download's progress taken from its resume state");
                job.downloaded_bytes = m.bytes_committed;
                if job.total_bytes.is_none() && m.identity.size > 0 {
                    job.total_bytes = Some(m.identity.size);
                }
                changed = true;
            }
        }
        if changed {
            let _ = self.persist().await;
        }
    }

    /// The adapters Windows routes Internet traffic through now.
    pub(crate) fn default_routes(&self) -> voltget_core::interfaces::DefaultRoutes {
        match &self.config.route_probe {
            Some(probe) => probe(),
            None => voltget_core::interfaces::default_routes(),
        }
    }

    /// The way out now, and the adapters to judge it by: the list is read
    /// again, once, when it does not know the adapter the route is over. A
    /// VPN that has just connected is in the route at once and was missing
    /// from the list for some seconds, in which a download started outside
    /// it (A-01).
    pub(crate) fn routes_and_adapters(&self) -> (voltget_core::interfaces::DefaultRoutes, Vec<NetInterface>) {
        let routes = self.default_routes();
        let listed = self.adapters.list();
        // Android's list is never old.
        if !cfg!(target_os = "android") && routes.unknown_to(&listed) {
            return (routes, self.adapters.list_now());
        }
        (routes, listed)
    }

    /// Stop every running torrent whose traffic Windows would now carry over
    /// an adapter the user ruled out; the dispatcher holds it until that
    /// changes ([`WaitReason::ExcludedRoute`]). Seeding torrents are held the
    /// same way and seed again by themselves (TD-03); while the user's own
    /// adapter rules rule out Windows' route, the engine's own traffic (DHT,
    /// local discovery, port mapping, listener) is quiet too (TD-04). A
    /// torrent bound to adapters leaves them when a VPN takes the way out,
    /// and no torrent uses IPv6 while that VPN carries none (A-01). On the
    /// retry ticker.
    pub(crate) async fn torrent_route_tick(&self) {
        let engine = self.torrent.lock().await.clone();
        let (stopped, freed, multi_wan_push, seed_again, quiet, listen_only, block_ipv6) = {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            let torrents: Vec<DownloadId> = inner
                .running
                .iter()
                .filter(|(_, r)| r.intent == StopIntent::RunToCompletion)
                .filter(|(id, _)| inner.jobs.get(id).is_some_and(|j| j.torrent.is_some() && j.debrid.is_none()))
                .map(|(id, _)| *id)
                .collect();
            let seeding: Vec<DownloadId> = inner.seeding.keys().copied().collect();
            let waiting: Vec<DownloadPolicy> = inner
                .jobs
                .values()
                .filter(|j| j.waiting == Some(WaitReason::ExcludedRoute))
                .map(|j| j.request.policy.clone())
                .collect();
            if torrents.is_empty() && seeding.is_empty() && waiting.is_empty() && inner.seeding_route_held.is_empty() && inner.torrent_quota_route_held.is_empty() && engine.is_none() {
                return;
            }
            let (routes, adapters) = self.routes_and_adapters();
            let spent = quota::spent_adapters(&inner.quotas, &quota::metered_names(&adapters));
            // The user's own adapter rules, for no download in particular:
            // what the engine's session-wide traffic answers to.
            let quiet = torrent_route_ruled_out(&adapters, &inner.settings, &DownloadPolicy::default(), routes).is_some()
                || torrent_route_spent(&adapters, &inner.settings, &spent, routes).is_some();
            let listen_only = torrent_listen_only(&adapters, &inner.settings.default_interfaces, &spent, routes);
            let block_ipv6 = ipv6_outside_the_tunnel(&adapters, &inner.settings.default_interfaces, routes);
            // A seeding torrent held for its route seeds again once the route
            // changed, or once it can seed over its own adapters; not before
            // it has stopped, or asking it to seed would change nothing.
            let seed_again: Vec<DownloadId> = inner
                .seeding_route_held
                .iter()
                .copied()
                .filter(|id| !inner.seeding.contains_key(id))
                .filter(|id| {
                    inner.jobs.get(id).is_some_and(|j| {
                        torrent_route_ruled_out(&adapters, &inner.settings, &j.request.policy, routes).is_none()
                            || multi_wan_adapters(&inner.settings, adapters.clone(), &spent, &j.request.policy, routes).is_some()
                    })
                })
                .collect();
            for id in &seed_again {
                inner.seeding_route_held.remove(id);
            }
            // One that waited for the route may go now: the route changed, or
            // it can run over its own adapters instead.
            let freed = waiting.iter().any(|p| {
                torrent_route_ruled_out(&adapters, &inner.settings, p, routes).is_none()
                    || multi_wan_adapters(&inner.settings, adapters.clone(), &spent, p, routes).is_some()
            });
            // One held for its route's used-up quota goes once Windows routes
            // elsewhere, or it can run over its own adapters (O-TOR-D2).
            let route_spent = torrent_route_spent(&adapters, &inner.settings, &spent, routes).is_some();
            let quota_freed: Vec<DownloadId> = inner
                .torrent_quota_route_held
                .iter()
                .copied()
                .filter(|id| {
                    inner.jobs.get(id).is_none_or(|j| {
                        j.waiting != Some(WaitReason::Quota) || !route_spent || multi_wan_adapters(&inner.settings, adapters.clone(), &spent, &j.request.policy, routes).is_some()
                    })
                })
                .collect();
            for id in &quota_freed {
                inner.torrent_quota_route_held.remove(id);
            }
            let freed = freed || quota_freed.iter().any(|id| inner.jobs.get(id).is_some_and(|j| j.waiting == Some(WaitReason::Quota)));
            // Multi-WAN torrents share one session, so it gets only the
            // adapters every one of them may use; none pauses them all.
            // Seeding ones count: they upload over those adapters too. So
            // does one still starting: forgotten here, it would run on its
            // adapters unwatched.
            inner.multi_wan_torrents.retain(|id| torrents.contains(id) || seeding.contains(id) || inner.launching.contains_key(id));
            // A VPN took the way out since they started (A-01): bound to the
            // cards, they would go on showing the cards' addresses to peers
            // and trackers. They leave them at once.
            let into_tunnel: Vec<DownloadId> = inner
                .multi_wan_torrents
                .iter()
                .copied()
                .filter(|id| {
                    inner.jobs.get(id).is_some_and(|j| route_through_tunnel(&adapters, &inner.settings.default_interfaces, &j.request.policy, routes).is_some())
                })
                .collect();
            let mut shared: Option<Vec<std::net::IpAddr>> = None;
            for id in &inner.multi_wan_torrents {
                let Some(policy) = inner.jobs.get(id).map(|j| j.request.policy.clone()) else { continue };
                let allowed = if into_tunnel.contains(id) { Vec::new() } else { bound_ipv4(&inner.settings, adapters.clone(), &spent, &policy) };
                shared = Some(match shared {
                    None => allowed,
                    Some(prev) => prev.into_iter().filter(|a| allowed.contains(a)).collect(),
                });
            }
            let torrents: Vec<DownloadId> = torrents.into_iter().filter(|id| !inner.multi_wan_torrents.contains(id)).collect();
            let mut stopped = Vec::new();
            // Each starts again, or seeds again, the way every torrent goes
            // under a VPN. One still starting is seen on the next check.
            for id in &into_tunnel {
                if let Some(r) = inner.running.get_mut(id).filter(|r| r.intent == StopIntent::RunToCompletion) {
                    tracing::info!(%id, "a VPN carries the Internet now; this torrent leaves the adapters it is bound to and starts again through the VPN");
                    r.intent = StopIntent::Requeue;
                    r.handle.cancel();
                    stopped.push(*id);
                }
                if let Some(task) = inner.seeding.get(id) {
                    if inner.seeding_route_held.insert(*id) {
                        tracing::info!(%id, "a VPN carries the Internet now; this torrent leaves the adapters it is bound to and seeds again through the VPN");
                    }
                    task.route_held.store(true, std::sync::atomic::Ordering::Relaxed);
                    task.keep.store(true, std::sync::atomic::Ordering::Relaxed);
                    task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            for id in torrents {
                let Some(policy) = inner.jobs.get(&id).map(|j| j.request.policy.clone()) else { continue };
                // Ruled out, or out of data quota (O-TOR-D2).
                if let Some(adapter) = torrent_route_ruled_out(&adapters, &inner.settings, &policy, routes).or_else(|| torrent_route_spent(&adapters, &inner.settings, &spent, routes)) {
                    if let Some(r) = inner.running.get_mut(&id) {
                        tracing::info!(%id, %adapter, "Windows now routes this torrent over an adapter it may not use; it waits");
                        r.intent = StopIntent::Requeue;
                        r.handle.cancel();
                        stopped.push(id);
                    }
                }
            }
            for id in seeding.into_iter().filter(|id| !inner.multi_wan_torrents.contains(id)) {
                let Some(policy) = inner.jobs.get(&id).map(|j| j.request.policy.clone()) else { continue };
                if let Some(adapter) = torrent_route_ruled_out(&adapters, &inner.settings, &policy, routes) {
                    if let Some(task) = inner.seeding.get(&id) {
                        tracing::info!(%id, %adapter, "Windows now routes this seeding torrent over an adapter it may not use; it waits");
                        task.route_held.store(true, std::sync::atomic::Ordering::Relaxed);
                        task.keep.store(true, std::sync::atomic::Ordering::Relaxed);
                        task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        inner.seeding_route_held.insert(id);
                    }
                }
            }
            (stopped, freed, shared, seed_again, quiet, listen_only, block_ipv6)
        };
        if let Some(engine) = &engine {
            // Tried again on the next check when it fails.
            if let Err(e) = engine.set_ipv6_blocked(block_ipv6) {
                tracing::warn!(blocked = block_ipv6, error = %e, "the torrent engine's use of IPv6 could not be changed");
            }
            engine.set_standard_listen(listen_only);
            engine.set_standard_traffic(!quiet);
            if let Some(adapters) = multi_wan_push {
                engine.set_multi_wan_adapters(adapters);
            }
        }
        for id in seed_again {
            if let Err(e) = self.seed_after_route(id).await {
                tracing::warn!(%id, error = %e, "a torrent held for its route could not seed again");
            }
        }
        if !stopped.is_empty() || freed {
            self.dispatch_aside();
        }
    }

    /// The adapter rules follow an adapter Windows gave a new interface
    /// number (O-NET-D3a): every rule naming its old number, the global ones
    /// and each download's, moves to the new one. Run on the retry ticker,
    /// before running downloads re-read their adapters.
    pub(crate) async fn follow_renumbered_adapters(&self) {
        let listed = self.adapters.list();
        if listed.is_empty() {
            return;
        }
        let (moved, learnt) = {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            let before = inner.settings.adapter_names.clone();
            let moved = follow_renumbered(&mut inner.settings.adapter_names, &listed);
            if !moved.is_empty() {
                let remap = |v: &mut Vec<u32>| {
                    let mut seen = std::collections::BTreeSet::new();
                    *v = v.iter().map(|x| moved.get(x).copied().unwrap_or(*x)).filter(|x| seen.insert(*x)).collect();
                };
                remap(&mut inner.settings.default_interfaces.excluded);
                remap(&mut inner.settings.default_interfaces.allowed);
                for job in inner.jobs.values_mut() {
                    let p = &mut job.request.policy.interfaces;
                    remap(&mut p.excluded);
                    remap(&mut p.allowed);
                    if let Some(pin) = p.pinned.as_mut() {
                        *pin = moved.get(pin).copied().unwrap_or(*pin);
                    }
                }
                tracing::info!(adapters = moved.len(), "adapters Windows renumbered keep their rules");
            }
            (!moved.is_empty(), inner.settings.adapter_names != before)
        };
        if moved || learnt {
            if let Err(e) = self.persist().await {
                tracing::warn!(error = %e, "could not record the adapters' numbers");
            }
        }
        if moved {
            self.emit(CoreEvent::ConfigurationChanged);
        }
    }

    /// Send back to its queue every job that stays on the adapters it was
    /// started on, when a VPN that is not one of them has taken the way out:
    /// it goes on through the VPN. A stream opens a connection for every
    /// segment, and each one left by the network card (A-01). A job that
    /// would lose what it has (a live recording, a file its server cannot
    /// resume) stays where it is, and so does one whose server is in the
    /// user's own network, which a VPN does not lead to.
    async fn requeue_outside_the_tunnel(&self) {
        let mut inner = self.inner.lock().await;
        let inner = &mut *inner;
        if !inner.running.values().any(|r| r.fixed.is_some()) {
            return;
        }
        let (routes, adapters) = self.routes_and_adapters();
        for (id, r) in inner.running.iter_mut() {
            let Some(fixed) = r.fixed.as_ref().filter(|_| r.intent == StopIntent::RunToCompletion) else { continue };
            let Some(job) = inner.jobs.get(id) else { continue };
            let Some(tunnel) = route_through_tunnel(&adapters, &inner.settings.default_interfaces, &job.request.policy, routes) else { continue };
            if !fixed.leaves_for(&tunnel) {
                if !fixed.near && !fixed.on.contains(&tunnel.id.if_index) && !fixed.said.swap(true, Ordering::Relaxed) {
                    tracing::info!(%id, adapter = %tunnel.name, "a VPN took the way out; stopped now this download would lose what it has, so it finishes over its own adapter");
                }
                continue;
            }
            tracing::info!(%id, adapter = %tunnel.name, "a VPN took the way out; the download goes on through it");
            r.intent = StopIntent::Requeue;
            r.handle.cancel();
        }
    }

    /// Re-decide the adapters of every running segmented download and hand
    /// any change to its session. Run on a timer and after a policy change.
    pub(crate) async fn refresh_running_adapters(&self) {
        self.requeue_outside_the_tunnel().await;
        let candidates: Vec<(DownloadId, DownloadPolicy, Acceleration)> = {
            let inner = self.inner.lock().await;
            inner
                .running
                .iter()
                .filter(|(_, r)| r.adapters.is_some() && r.intent == StopIntent::RunToCompletion)
                .filter_map(|(id, _)| {
                    let job = inner.jobs.get(id)?;
                    let mode = job.request.policy.acceleration.unwrap_or(inner.settings.acceleration);
                    Some((*id, job.request.policy.clone(), mode))
                })
                .collect()
        };
        for (id, policy, mode) in candidates {
            let chosen = self.select_interfaces(&policy, mode == Acceleration::Automatic).await.adapters;
            let signature = adapter_signature(&chosen);
            let mut inner = self.inner.lock().await;
            let spent = !quota::spent_adapters(&inner.quotas, &quota::metered_names(&self.adapters.list())).is_empty();
            let Some(r) = inner.running.get_mut(&id) else { continue };
            if r.adapters.as_ref() == Some(&signature) {
                continue;
            }
            // Its last adapter's quota is used up: it does not fail for want
            // of an adapter, it waits, and the dispatcher says why.
            if chosen.is_empty() && spent {
                if r.intent == StopIntent::RunToCompletion {
                    tracing::info!(%id, "every adapter this download may use has used its quota; it waits");
                    r.intent = StopIntent::Requeue;
                    r.handle.cancel();
                }
                continue;
            }
            if let StopHandle::Session(h) = &r.handle {
                tracing::info!(%id, adapters = %adapter_names(&chosen), "a running download's adapters changed");
                h.set_interfaces(chosen);
                r.adapters = Some(signature);
            }
        }
    }

    pub async fn settings(&self) -> GlobalSettings {
        let mut settings = self.inner.lock().await.settings.clone();
        settings.archive = self.with_engine(settings.archive);
        settings
    }

    // ── interfaces ─────────────────────────────────────────────────────────

    pub fn list_interfaces(&self) -> Vec<InterfaceStatus> {
        self.adapters.list().iter().map(to_interface_status).collect()
    }

    // ── snapshot ───────────────────────────────────────────────────────────

    /// The authoritative picture. A shell that missed events calls this.
    pub async fn snapshot(&self) -> CoreSnapshot {
        let inner = self.inner.lock().await;
        let downloads: Vec<DownloadSummary> = inner.jobs.values().filter(|j| j.predownload.is_none()).map(|j| j.summary()).collect();
        let aggregate = downloads
            .iter()
            .filter(|d| d.state == DownloadState::Downloading)
            .map(|d| d.speed_bps)
            .sum();
        let now = unix_now() as i64;
        let next = inner.schedule.next_runs(now, &chrono::Local);
        CoreSnapshot {
            contract_version: CONTRACT_VERSION,
            downloads,
            interfaces: self.list_interfaces(),
            settings: GlobalSettings {
                // Where 7-Zip is and what it is was read at start-up and is
                // not part of what gets saved, so it is filled in here
                // rather than kept in a store that could go stale.
                archive: self.with_engine(inner.settings.archive.clone()),
                scan: self.with_scanner(inner.settings.scan.clone()),
                ..inner.settings.clone()
            },
            aggregate_speed_bps: aggregate,
            queues: inner.queues.list().to_vec(),
            schedule: inner
                .schedule
                .rules()
                .iter()
                .map(|r| ScheduleRuleView {
                    rule: r.clone(),
                    next_run_unix: if r.enabled { next.get(&r.id).copied() } else { None },
                })
                .collect(),
            categories: inner.categories.list().iter().map(|c| c.for_shell()).collect(),
            default_download_dir: self.default_dir(&inner.settings).to_string_lossy().into_owned(),
            completion_action: self.completion_action(),
            store_failing: self.store.failure(),
            torrent_resume_failing: self.torrent_resume_failing.lock().unwrap().clone(),
            media_helpers: self.cached_media_helpers(),
        }
    }

    /// Stop everything cleanly and flush state.
    pub async fn shutdown(&self) -> ApiResult<()> {
        self.shutting_down.store(true, Ordering::Relaxed);
        self.stopping.send_replace(true);
        // Removals that could still be undone are final now: what they kept
        // is discarded, as their time passing would have.
        let pending: Vec<DownloadId> = self.undo_removed.lock().unwrap().keys().copied().collect();
        for id in pending {
            self.forget_removed(id, None).await;
        }
        // A torrent being made stops; nothing half-made is saved.
        self.cancel_all_creations();
        // Exports stop where they are and go on from their sessions next
        // time (`cloud`).
        for cancel in self.inner.lock().await.exporting.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        // So do the File Explorer's uploads.
        self.explorer_shutdown();
        let ids: Vec<DownloadId> = {
            let inner = self.inner.lock().await;
            inner.running.keys().copied().collect()
        };
        for id in ids {
            // A shutdown is a pause, not a cancellation: the user gets their
            // progress back next launch. It is not the user pausing, though:
            // the download stays wanted only if it was waiting, see `queues`.
            let mut inner = self.inner.lock().await;
            if let Some(running) = inner.running.get_mut(&id) {
                // A cancel or a queue stop already under way keeps its meaning;
                // turning a queue stop into a pause lost its place in the queue.
                if running.intent == StopIntent::RunToCompletion {
                    running.intent = StopIntent::Pause;
                }
                running.handle.cancel();
            }
        }
        // Give the sessions a moment to checkpoint their resume manifests.
        // Starts under way are given a moment too: one whose server has just
        // answered registers its session, which stops at once
        // (`honour_late_stop`), instead of asking for its first bytes after
        // this has returned.
        let began = std::time::Instant::now();
        loop {
            let (remaining, launching) = {
                let inner = self.inner.lock().await;
                (inner.running.len(), inner.launching.len())
            };
            let waited = began.elapsed();
            if (remaining == 0 && (launching == 0 || waited > Duration::from_secs(1))) || waited > Duration::from_secs(10) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Anything still running past the deadline is wedged. Aborting loses
        // at most the bytes since its last checkpoint, which resume recovers.
        let stragglers: Vec<RunningJob> = {
            let mut inner = self.inner.lock().await;
            std::mem::take(&mut inner.running).into_values().collect()
        };
        for job in stragglers {
            tracing::warn!("aborting a download task that did not stop within the shutdown window");
            job.task.abort();
        }
        // Extractions are stopped rather than waited for. Nothing of one
        // has reached the user's folder yet, so there is nothing to lose by
        // ending it, and a 7-Zip still writing after VoltGet has gone would
        // be worse than one that did not finish. The staging folder it was
        // writing into is left behind and is cleaned up when the extraction
        // is started again; the next start finds the job `Interrupted`.
        {
            let mut inner = self.inner.lock().await;
            let extracting = std::mem::take(&mut inner.extracting);
            for (id, extraction) in extracting {
                extraction.cancel.store(true, Ordering::Relaxed);
                extraction.task.abort();
                if let Some(archive) = inner.jobs.get_mut(&id).and_then(|j| j.archive.as_mut()) {
                    archive.state = ExtractionState::Interrupted;
                    archive.fault = Some(ArchiveFault::new(ArchiveFaultCode::Interrupted));
                    archive.permille = 0;
                }
            }
        }
        // Scans are stopped too, and recorded as interrupted: a scan that
        // did not finish is never a clean one. The next start queues them
        // again.
        {
            let mut inner = self.inner.lock().await;
            let scanning = std::mem::take(&mut inner.scanning);
            for (id, scan) in scanning {
                scan.cancel.store(true, Ordering::Relaxed);
                scan.task.abort();
                if let Some(s) = inner.jobs.get_mut(&id).and_then(|j| j.scan.as_mut()) {
                    s.recover();
                }
            }
        }
        // Seeding stops too, and resumes on the next start.
        self.stop_all_seeding(true).await;
        // The torrent engine last: its tasks hold the files the jobs above
        // were writing, and its port stays open until it is told to stop.
        let engine = { self.torrent.lock().await.take() };
        if let Some(engine) = engine {
            engine.shutdown().await;
        }
        self.stop_local_api();
        self.journal.flush().await;
        self.flush_rollup().await;
        // The last count: what came in since the beat stopped, and what the
        // stopped downloads' connections still had when they closed (104).
        let _ = self.quota_tick().await; // nothing starts any more
        self.persist().await
    }

    // ── internals ──────────────────────────────────────────────────────────

    async fn spawn_session(&self, id: DownloadId, req: CreateDownloadRequest) -> ApiResult<()> {
        if req.agent && !req.destination_dir.trim().is_empty() && !automation::still_there(req.destination_dir.trim()).await {
            let e = DownloadError::new(DownloadErrorKind::Storage, "the folder an agent chose now leads somewhere else, so nothing was saved").code(ErrorCode::BlockedDestination);
            self.fail(id, e.security(SecurityLevel::Warning)).await;
            return Ok(());
        }
        if let Some(media) = req.media.clone() {
            return self.spawn_media(id, req, media).await;
        }
        if req.torrent.is_some() {
            return match self.route_for(&req).await {
                debrid::Routed::Debrid => self.spawn_debrid_torrent(id, req).await,
                debrid::Routed::Native(_) => self.spawn_torrent(id, req).await,
                debrid::Routed::Refuse(e) => {
                    self.fail(id, debrid::map_error(&e)).await;
                    Ok(())
                }
            };
        }

        // A link the debrid account can turn into a direct one. Everything
        // after this point is an ordinary download: the engine, the queue,
        // the destination and the limits do not know the difference.
        let mut req = req;
        let mut source_url = req.url.clone();
        // Mirrors (B2.1): the source in use, and whether its identity rests
        // on evidence the engine cannot see (a trusted checksum, a size and
        // date the user confirmed) rather than on the origin's validator.
        let (mirror_url, mirror_login, vouched, vouched_validator, has_sources) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id);
            match job.and_then(|j| j.sources.as_ref()) {
                Some(s) => {
                    let active = s.active_source();
                    (
                        active.filter(|a| a.id != 0).map(|a| a.url.clone()),
                        active.and_then(|a| job.and_then(|j| j.mirror_logins.get(&a.id).cloned())),
                        // Evidence the engine cannot see for itself: a trusted
                        // checksum, a content fingerprint VoltGet took, a date
                        // the user confirmed. Never anything an origin says.
                        active.is_some_and(|a| {
                            matches!(
                                a.compatibility,
                                sources::Compatibility::SameByChecksum
                                    | sources::Compatibility::SameByFingerprint
                                    | sources::Compatibility::SameBySizeAndDateConfirmed
                            )
                        }),
                        // What it showed when that evidence was taken: a
                        // vouched source that changed since is not resumed
                        // from (O-NET-D5).
                        active.and_then(|a| a.seen.as_ref()).and_then(|s| {
                            match voltget_core::probe::Validator::from_headers(s.strong_etag.as_deref(), s.last_modified.as_deref()) {
                                voltget_core::probe::Validator::None => None,
                                v => Some(v),
                            }
                        }),
                        true,
                    )
                }
                None => (None, None, false, None, false),
            }
        };
        if let Some(u) = mirror_url {
            source_url = u;
        }
        let mut debrid_name: Option<String> = None;
        // The account supplied the link this attempt downloads from.
        let mut via_debrid = false;
        // An installed resolver that serves this host (B4) supplies the link
        // instead; it is fetched with none of the download's credentials.
        let mut via_provider: Option<String> = None;
        // A file from a Cloud account is fetched as itself: no provider
        // resolves it and no debrid account is asked.
        if req.torrent.is_none() && req.media.is_none() && req.cloud_file.is_none() {
            match self.resolve_with_provider(&req.url).await {
                None => {}
                Some(Ok((provider, resolved))) => {
                    source_url = resolved.url;
                    if req.file_name.as_deref().is_none_or(|n| n.trim().is_empty()) {
                        debrid_name = resolved.file_name;
                    }
                    self.journal.record(Some(id.0), journal::EventKind::ProviderUsed, None, Some(&provider));
                    via_provider = Some(provider);
                }
                Some(Err(why)) => {
                    self.fail(id, DownloadError::new(DownloadErrorKind::Rejected, format!("the provider could not resolve this address: {why}")).code(ErrorCode::ProviderFailed)).await;
                    return Ok(());
                }
            }
        }
        let routed = if req.cloud_file.is_some() { debrid::Routed::Native(None) } else { self.route_for(&req).await };
        match routed {
            debrid::Routed::Native(note) => {
                if note.is_some() {
                    self.record_debrid_note(id, note).await;
                }
            }
            debrid::Routed::Refuse(e) => {
                self.fail(id, debrid::map_error(&e)).await;
                return Ok(());
            }
            debrid::Routed::Debrid => match self.debrid_unrestrict(&req.url).await {
                Ok(link) => {
                    source_url = link.url;
                    via_debrid = true;
                    // A provider is authenticated, not trusted: the name
                    // it reports is still whatever the hoster wrote, and it
                    // is about to become a path. Every other origin-supplied
                    // name goes through the sanitiser; this one reached
                    // `replan_unstarted`, which joins it to the folder as
                    // given, so it goes through it here, where it arrives.
                    debrid_name = (!link.file_name.trim().is_empty()).then(|| sanitise_file_name(&link.file_name));
                    self.begin_debrid_link(id, link.host).await;
                }
                // Auto asked the account because it said it serves this
                // host; it did not work, and the source is still a link
                // VoltGet can fetch itself. Going direct is better than
                // failing, and the reason is recorded rather than hidden.
                Err(e) if req.policy.route.unwrap_or_default() == dto::DownloadRoute::Auto => {
                    tracing::info!(id = %id, error = %e, "the debrid provider could not help; downloading directly");
                    self.record_debrid_note(id, Some(dto::DebridNote::ResolutionFailed)).await;
                }
                // The user chose the account by name. Swapping it for
                // something else without saying so is the one thing a route
                // must never do.
                Err(e) => {
                    self.fail(id, debrid::map_error(&e)).await;
                    return Ok(());
                }
            },
        }
        if let Some(name) = &debrid_name {
            if req.file_name.as_deref().map(|n| n.trim().is_empty()).unwrap_or(true) {
                // The provider knows what the file is called; a hoster URL
                // usually does not.
                req.file_name = Some(name.clone());
            }
        }
        let req = req;
        // A job that has nothing on disk yet goes to the folder of its
        // category as it is now: the user may have recategorised it, or
        // changed the folder rules, while it waited.
        let record_dest = self.replan_unstarted(id, &req, debrid_name.as_deref()).await?;

        let mut engine_req = DownloadRequest::new(&source_url, &record_dest)
            .map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;
        // The resume state that says which file was published stays until
        // this download's record says so too, on disk (`receipts`).
        engine_req.keep_receipt = true;
        engine_req.expected_sha256 = req.expected_sha256.clone();
        // A checksum in another algorithm (B16). SHA-256 in `checksum` is the
        // same check as `expected_sha256`.
        if let Some(spec) = &req.checksum {
            use voltget_core::session::{DigestAlgorithm, ExpectedDigest};
            match spec.algorithm {
                ChecksumAlgorithm::Sha256 => engine_req.expected_sha256 = Some(spec.value.clone()),
                ChecksumAlgorithm::Sha512 => engine_req.expected_digest = Some(ExpectedDigest { algorithm: DigestAlgorithm::Sha512, hex: spec.value.clone() }),
                ChecksumAlgorithm::Md5 => engine_req.expected_digest = Some(ExpectedDigest { algorithm: DigestAlgorithm::Md5, hex: spec.value.clone() }),
            }
        }
        // A debrid link is signed afresh on every attempt. The download is
        // known by the link the user gave instead, so it resumes across fresh
        // links, and no signed link is written to disk.
        if via_debrid {
            engine_req.resume_key = Some(format!("debrid:{}", req.url));
        } else if let Some(provider) = &via_provider {
            // Like a debrid link: known by the address the user gave.
            engine_req.resume_key = Some(format!("provider:{provider}:{}", req.url));
        } else if has_sources {
            // Every source resumes the one partial file: it is known by the
            // address the download was created with, whichever source serves it
            // (and after its link was refreshed, by the address it had then).
            let resume_as = self.inner.lock().await.jobs.get(&id).and_then(|j| j.resume_as.clone());
            engine_req.resume_key = Some(resume_as.unwrap_or_else(|| req.url.clone()));
            engine_req.identity_vouched = vouched;
            engine_req.vouched_validator = vouched_validator;
        }
        // The engine may improve on a URL-derived name once it has seen the
        // origin's headers; it may never overrule one the user typed.
        engine_req.allow_origin_file_name = req.file_name
            .as_deref()
            .map(|n| n.trim().is_empty())
            .unwrap_or(true);
        // Always the request's own context: its cookie, login, headers and
        // policies, every one scoped to the origin of the URL the user gave.
        // A debrid download fetches a generated link on another host, which
        // therefore gets none of them.
        let sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
        engine_req.context = request_context(&req, self.site_login_for(&req.url).await, &sign_in)?;
        self.confine_to_typed_host(&mut engine_req.context, &req).await;
        // A file from a Cloud account (the File Explorer): the account's
        // `Authorization` for its server's origin, made now from its sealed
        // credentials (never kept in the download), and the account's
        // network rules; nothing else of the request's.
        if let Some(src) = &req.cloud_file {
            if let Err(why) = self.cloud_file_context(src, &req.url, &mut engine_req.context).await {
                self.fail(id, DownloadError::new(DownloadErrorKind::Rejected, why)).await;
                return Ok(());
            }
        }
        // A debrid link is the provider's answer, as untrusted as a link on a
        // page: it may reach this computer only when the provider itself is
        // here (a development or test provider), never from the real service.
        if via_debrid && req.source.is_none() {
            let proxied = self.inner.lock().await.settings.proxy.is_some();
            engine_req.context.local_destinations = if aims_at_this_computer(&self.debrid_api_base(), proxied).await {
                LocalDestinations::Allow
            } else {
                LocalDestinations::Deny
            };
        }
        // Resuming from a server that proves identity only weakly: the
        // engine would start over unless the bytes on disk are shown to be
        // the bytes it serves now. On such servers every Pause used to
        // become a restart from zero.
        // Where the unfinished data is kept: staged on the destination's
        // volume, moving an earlier build's partial there first.
        engine_req.staging = self.staging_for_start(id, &record_dest).await;
        let beside = !engine_req.staging.is_staged();
        if !via_debrid && via_provider.is_none() && source_url == req.url {
            engine_req.content_proven = self.weak_resume_proof(id, &source_url, engine_req.context.clone(), &record_dest).await;
        }
        // How a network turned away, a link that expired, or a page in
        // place of the file gets the file's link: the engine's universal
        // resolver (the address followed again, the page it lands on or the
        // browser came from read for the file), with a specialised fallback
        // only for a source it cannot infer (see `resolvers`). Every link is
        // proven the same file before a byte of it is used. A link an
        // account or an installed provider generated is only ever followed
        // again: no page is read for it.
        engine_req.page_resolution = !via_debrid && via_provider.is_none() && req.cloud_file.is_none();
        // What the browser saw succeed, if it handed this download over: a
        // candidate the engine verifies, kept in memory only.
        if !via_debrid && via_provider.is_none() && req.cloud_file.is_none() {
            engine_req.browser_evidence = req.browser_evidence.0.clone().filter(|e| e.is_live());
        }
        if !via_debrid && via_provider.is_none() && req.cloud_file.is_none() {
            engine_req.resolver = resolvers::select(&source_url);
        }
        // Marked as from the Internet before the file takes its name, so no
        // shell can offer Open on it unmarked (ENG-067). The very mark
        // `mark_finished` writes, so its backstop leaves the file untouched.
        engine_req.mark_of_the_web = Some(voltget_core::motw::ZoneMark { host_url: Some(req.url.clone()), referrer: req.referer.clone() });
        // An Add dialog's pre-download transfers now and takes its name only
        // at Download Now (RC2 issue 12). A start after Download Now has none.
        engine_req.publish_gate = self.inner.lock().await.jobs.get(&id).and_then(|j| j.predownload.as_ref()).map(|p| p.gate.clone());
        // A mirror on another site is fetched as that site: its own login
        // (written into its address, or saved for its site), or the Windows
        // logon where the policy offers it there; none of the original
        // site's cookie, login, Authorization or headers. The referer and a
        // custom User-Agent are not credentials and go with it.
        if !via_debrid
            && via_provider.is_none()
            && source_url != req.url
            && credentials::origin_of(&source_url).ok() != credentials::origin_of(&req.url).ok()
        {
            let mut as_mirror = req.clone();
            as_mirror.url = source_url.clone();
            as_mirror.cookie = None;
            as_mirror.authorization = None;
            as_mirror.headers = Vec::new();
            as_mirror.login = mirror_login.clone();
            engine_req.context = request_context(&as_mirror, self.site_login_for(&source_url).await, &sign_in)?;
            self.confine_to_typed_host(&mut engine_req.context, &as_mirror).await;
        }
        // A provider's answer is untrusted, like a link on a page: never an
        // address inside this computer, never a step down to plain HTTP.
        // And it is fetched with nothing of the user's, even on the same site
        // (found by the B21 docs review: a same-site answer was sent the
        // download's cookie and login).
        if via_provider.is_some() {
            engine_req.context.local_destinations = LocalDestinations::Deny;
            engine_req.context.insecure_redirects = InsecureRedirects::Refuse;
            engine_req.context.cookie = None;
            engine_req.context.login = None;
            engine_req.context.integrated = None;
            engine_req.context.authorization = None;
            engine_req.context.origin_headers = Default::default();
        }

        // Verified simultaneous multi-source (MP3 Phase F): the download's
        // other sources feed the file at once, each as a mirror lane of the
        // engine on every adapter, when a SHA-2 checksum the user supplied (or
        // the document they chose to download, `ChecksumTrust::User`) proves
        // the result. The engine proves each mirror serves this file (the same
        // length, the same bytes as on disk) before it writes a byte of it.
        // Never: a link an account or a provider generated; a source known to
        // be another file; a mirror with a login of its own (it fails over, one
        // at a time, as before); anything but http(s). Each mirror is held to
        // this download's destination policy (a Metalink document fetched from
        // elsewhere: never this computer). Lane k is `mirror_sources[k - 1]`.
        let mut mirror_sources: Vec<u32> = Vec::new();
        if !via_debrid && via_provider.is_none() && sha2_trusted(&req) {
            let inner = self.inner.lock().await;
            if let Some((sources, logins)) = inner.jobs.get(&id).and_then(|j| Some((j.sources.as_ref()?, &j.mirror_logins))) {
                for src in sources.list.iter().filter(|s| s.id != sources.active) {
                    let http = url::Url::parse(&src.url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
                    if !http || src.compatibility == sources::Compatibility::Different || logins.contains_key(&src.id) {
                        continue;
                    }
                    if engine_req.mirrors.len() >= voltget_core::session::MAX_MIRRORS {
                        break;
                    }
                    engine_req.mirrors.push(voltget_core::session::Mirror::new(src.url.clone(), engine_req.context.local_destinations));
                    mirror_sources.push(src.id);
                }
            }
        }

        let mode = match req.policy.acceleration {
            Some(m) => m,
            None => self.inner.lock().await.settings.acceleration,
        };
        let Selection { adapters: chosen, metered_held } = self
            .select_interfaces(&req.policy, mode == Acceleration::Automatic)
            .await;
        if chosen.is_empty() {
            self.fail(id, no_adapter_error(&req.policy)).await;
            return Ok(());
        }
        let chosen_now = chosen.clone();

        // Names for the adapters this attempt may use, captured before the
        // list is handed to the session, so the completion path can report
        // per-adapter credit without a second interface lookup.
        let adapter_names: BTreeMap<u32, String> = chosen
            .iter()
            .map(|i| (i.id.if_index, i.name.clone()))
            .collect();

        let mut cfg = self.config.session.clone();
        cfg.telemetry_interval = self.config.progress_interval;
        let rate = RateLimiter::new(req.policy.limit_bps);
        cfg.rate = self.rates_for(id, &rate).await;
        // Every connection this download makes goes through the configured
        // proxy. If one is configured and cannot be used, the download fails
        // and says so; it is never quietly sent direct.
        cfg.client.proxy_route = self.proxy_route().await;
        match self.engine_proxy(&req.url).await {
            Ok(proxy) => cfg.client.proxy = proxy,
            Err(e) => {
                self.fail(id, DownloadError::new(DownloadErrorKind::AuthRequired, e.to_string()).code(ErrorCode::ProxyFailed))
                    .await;
                return Ok(());
            }
        }
        if let Some(ceiling) = self.inner.lock().await.settings.max_connections_per_download {
            cfg.limits.per_download = ceiling as usize;
            cfg.limits.per_interface = cfg.limits.per_interface.min(ceiling as usize);
        }
        // Its site's own cap (IDM-REA feature 5): no more workers than its
        // server's pool holds — the server it is fetched from (a mirror, a
        // provider's link), as the pool is. The pool enforces it, after
        // redirects too. Not with mirror lanes: the per-download limit would
        // hold back mirrors on other hosts as well (CDN-MULTISOURCE-AUDIT §8);
        // the pool still caps this site.
        if let Some(cap) = self.server_cap_for(&source_url).filter(|_| engine_req.mirrors.is_empty()) {
            cfg.limits.per_download = cfg.limits.per_download.min(cap);
            cfg.limits.per_interface = cfg.limits.per_interface.min(cap);
        }
        let through_proxy = cfg.client.proxy.is_some();
        cfg.boost = match mode {
            Acceleration::Automatic => BoostMode::Auto,
            Acceleration::SingleConnection => BoostMode::SingleConnection,
        };
        // Start each link where earlier downloads from this origin, over the
        // same kind of link, found the useful level. Learned only from
        // Automatic downloads, and only ever a starting point.
        let learn_origin = (mode == Acceleration::Automatic).then(|| perf_history::origin_of(&source_url)).flatten();
        let link_classes: BTreeMap<voltget_core::interfaces::InterfaceId, perf_history::LinkClass> =
            chosen.iter().map(|i| (i.id, perf_history::LinkClass::of(i))).collect();
        if let Some(origin) = &learn_origin {
            let perf = self.perf.lock().unwrap();
            let now = unix_now() as i64;
            for (id, class) in &link_classes {
                if let Some(hint) = perf.hint(origin, *class, now) {
                    if let Some(level) = hint.connections {
                        cfg.start_hints.insert(*id, level);
                    }
                    if hint.throttled {
                        cfg.start_held.insert(*id);
                    }
                    if let Some(level) = hint.ceiling {
                        cfg.start_ceilings.insert(*id, level);
                    }
                    if let Some(level) = hint.unsafe_at {
                        cfg.start_unsafe.insert(*id, level);
                    }
                    if let Some(pace) = hint.pace {
                        cfg.start_pace.insert(*id, pace);
                    }
                }
            }
        }
        cfg.permits = ConnectionPermits::shared(
            self.global_permits.clone(),
            self.origin_permits_for(&source_url),
        );
        cfg.coordinator = Some(self.coordinator.clone());
        cfg.client.http3 = self.inner.lock().await.settings.http3;
        cfg.client.traffic = self.traffic_of(id).await;
        if let Some(strict) = req.policy.strict_resume {
            cfg.strict_resume = strict;
        }

        // The Add dialog's probe of this address, if its connection is still
        // warm: the download is prepared over it (revalidated, without DNS,
        // TCP or TLS). Clients made for other adapters or options are not
        // used.
        // When it asked as this download asks, its answer is used as it is,
        // without asking again (ENG-019); otherwise it is asked again over
        // that connection. Its prefetched bytes are taken further down, once
        // the download's own preparation has confirmed the file (ENG-017).
        // A prefetch about to finish is given a moment (at most
        // PREFETCH_SETTLE): stopping it mid-body would close the connection
        // the download is about to reuse, which costs a new handshake.
        let settle = std::time::Instant::now() + preflight::PREFETCH_SETTLE;
        while self.probes.lock().unwrap().prefetch_in_flight(&engine_req.url) && std::time::Instant::now() < settle {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let warm = self.probes.lock().unwrap().take(&engine_req.url, self.config.session.client.idle_timeout);
        let mut prefetched = None;
        let prepare = async { match warm {
            Some(preflight::Taken { transport, answer, prefix }) => {
                prefetched = prefix;
                match answer.filter(|(_, asked)| asked.same_request_as(&engine_req.context)) {
                    Some((outcome, asked)) => match voltget_core::session::Probed::ahead(&engine_req.url, transport, &chosen, &cfg.client, outcome, asked) {
                        Ok(probed) => DownloadSession::prepare_probed(engine_req.clone(), cfg.clone(), probed).await,
                        Err(_) => DownloadSession::prepare(engine_req.clone(), cfg.clone(), chosen.clone()).await,
                    },
                    None => DownloadSession::prepare_over(engine_req.clone(), cfg.clone(), chosen.clone(), transport).await,
                }
            }
            None => DownloadSession::prepare(engine_req.clone(), cfg.clone(), chosen.clone()).await,
        } };
        let mut stopping = self.stopping.subscribe();
        let mut given_up = match self.inner.lock().await.launching.get(&id) {
            Some(start) => start.subscribe(),
            None => tokio::sync::watch::channel(false).1,
        };
        let prepared = tokio::select! {
            p = prepare => p,
            // `launch` leaves it paused, as a transfer is at a shutdown.
            _ = stopping.wait_for(|s| *s) => return Ok(()),
            // Paused, cancelled or removed: whoever did that has set the state.
            Ok(_) = given_up.wait_for(|s| *s) => return Ok(()),
        };
        let session = match prepared {
            Ok(s) => s,
            // The account's link had already run out when it was first asked
            // for: a fresh one, at once, as for one that runs out mid-way.
            Err(e) if via_debrid && debrid::link_expired(&e) => {
                self.record_debrid_note(id, Some(dto::DebridNote::LinkRenewed)).await;
                self.fail(id, debrid::expired_link_error()).await;
                return Ok(());
            }
            Err(e) => {
                let err = map_engine_error(&e);
                self.fail(id, err).await;
                return Ok(());
            }
        };
        // The engine takes the origin's file name only onto a free path, but
        // "free" is judged on disk: another queued job may have been offered
        // the same name and not have created its file yet. Two jobs must never
        // share a destination, so this one keeps the unique name it was given.
        // A free name is this job's from the same moment on: several started
        // together, each called the same by its origin, would otherwise all
        // find it free and write into one file.
        let clash = {
            let key = path_key(session.destination());
            let mut inner = self.inner.lock().await;
            let clash = inner.jobs.values().any(|j| j.id != id && path_key(&j.destination) == key);
            if !clash && inner.jobs.get(&id).is_some_and(|j| j.destination != session.destination()) {
                if let Some(job) = inner.jobs.get_mut(&id) {
                    job.destination = session.destination().to_path_buf();
                }
            }
            clash
        };
        // With the origin's final name and type known, an automatic category
        // is decided again (a URL like `/get?id=7` said nothing; the header
        // said `movie.mkv`). A category the user chose is never overruled.
        // If that moves the download to another category folder, it is
        // prepared again there — nothing has been written yet, so nothing
        // moves on disk — from what this preparation found out about the
        // source, without probing it again.
        let recategorised = if !clash && session.restored_bytes() == 0 && !voltget_core::naming::path_in_use(session.destination()) {
            let final_name = session
                .destination()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let content_type = session.identity().content_type.clone();
            self.recategorise(id, &req, &final_name, content_type.as_deref()).await
        } else {
            None
        };
        let session = if let Some(dest) = recategorised {
            let probed = session.into_probed();
            let mut again = engine_req;
            again.destination = dest;
            again.allow_origin_file_name = false;
            match DownloadSession::prepare_probed(again, cfg, probed).await {
                Ok(s) => s,
                Err(e) => {
                    let err = map_engine_error(&e);
                    self.fail(id, err).await;
                    return Ok(());
                }
            }
        } else if clash {
            let probed = session.into_probed();
            let mut again = engine_req;
            again.allow_origin_file_name = false;
            match DownloadSession::prepare_probed(again, cfg, probed).await {
                Ok(s) => s,
                Err(e) => {
                    let err = map_engine_error(&e);
                    self.fail(id, err).await;
                    return Ok(());
                }
            }
        } else {
            session
        };
        // The per-origin cap counts connections to the origin the download
        // landed on, not the address it was given (ENG-013): two downloads
        // a redirector sends to one host share that host's limit.
        let mut session = session;
        let origin_key = |u: &str| voltget_core::net::context::Origin::parse(u).ok().map(|o| o.to_string());
        if let Some(landed) = origin_key(&session.identity().final_url).filter(|k| origin_key(&source_url).as_ref() != Some(k)) {
            session.set_origin_permits(self.origin_permits_for(&landed));
        }
        // The dialog's prefetched bytes start the file, when this
        // preparation found the very file they came from (ENG-017).
        if let Some(prefix) = prefetched.take() {
            match session.adopt_prefix(&prefix.data, prefix.size, &prefix.validator).await {
                Ok(0) => tracing::debug!("the dialog's prefetch was not for this file; fetched as usual"),
                Ok(n) => tracing::info!(bytes = n, "the download starts with the dialog's prefetched bytes"),
                Err(e) => tracing::warn!(error = %e, "the dialog's prefetched bytes could not be written; fetched as usual"),
            }
        }

        // Capture what the probe learned before the session is consumed.
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                // The engine may have adopted the origin's suggested name, so
                // the record's destination is re-read from the session rather
                // than assumed to be the one we passed in. A stale path here
                // would point the UI, "open containing folder", pause/resume
                // and delete at a file that does not exist.
                job.destination = session.destination().to_path_buf();
                let ident = session.identity();
                // No length is no total: nothing is invented until the stream
                // ends and the count is the length.
                job.total_bytes = (ident.size > 0).then_some(ident.size);
                // A generated debrid link is signed, tied to the account
                // and short-lived. It is not a fact worth keeping and not
                // one worth showing: the source the user gave us is in
                // `url`, and the hoster is in the debrid details.
                // Nor is a link the source profile calls temporary: signed,
                // handed out by a redirect to another host, or found on a
                // page. The download is known by its own address.
                let signed = job.debrid.as_ref().is_some_and(|d| d.used) || session.source_profile().temporary;
                job.final_url = (!signed).then(|| ident.final_url.clone());
                job.content_type = ident.content_type.clone();
                job.range_capable = ident.range_capable;
                job.validator = Some(ident.validator.describe());
                job.resumed_bytes = session.restored_bytes();
                job.downloaded_bytes = session.restored_bytes();
                // A metered link only matters to a download that can be split.
                job.metered_held =
                    metered_held && session.range_support().allows_segmentation();
                if !session.range_support().allows_segmentation() {
                    job.segmentation_note =
                        Some(session.range_support().user_reason().to_string());
                    // Said before the first progress reading arrives, so the
                    // row explains itself from the start.
                    job.volt_boost = Some(Box::new(VoltBoostTelemetry {
                        mode,
                        state: if mode == Acceleration::SingleConnection {
                            VoltBoostState::SingleConnection
                        } else {
                            VoltBoostState::Unavailable
                        },
                        active_connections: 1,
                        active_segments: 1,
                        active_interfaces: 1,
                        useful_bps: 0,
                        interfaces: Vec::new(),
                        // The engine's own words: its readings repeat them.
                        reason: session
                            .range_support()
                            .boost_reason()
                            .filter(|_| mode == Acceleration::Automatic)
                            .map(str::to_string),
                        target_connections: 1,
                        wire_bps: 0,
                        wire: WireTraffic::default(),
                        last_change: None,
                        // Not read yet: the engine has not reported.
                        transport: None,
                        // One stream: no segments to list.
                        requests: Vec::new(),
                    }));
                }
            }
        }

        // Kept beside its file, its resume state is found by the file's name:
        // the list has to hold the name the origin gave before anything is
        // written under it. (Staged, it is found by the download itself, and
        // says the name.)
        if beside && session.restored_bytes() == 0 {
            if let Err(e) = self.persist().await {
                tracing::warn!(%id, error = %e, "the name a download was given could not be saved before it began");
            }
        }

        let handle = session.handle();
        // FTP keeps its adapter for as long as it runs.
        let fixed = if session.range_support() == voltget_core::probe::RangeSupport::OneConnection {
            let resumes = resumes_with_its_bytes(session.range_support(), session.identity());
            let near = in_own_network(&session.identity().final_url, through_proxy).await;
            Some(Fixed::new(&chosen_now, Arc::new(AtomicBool::new(resumes)), near))
        } else {
            None
        };
        // What its resume state is filed under, wherever its file goes.
        let receipt_at = session.destination().to_path_buf();
        // Read once `run` returns: what a stopped download learned.
        let learned_on_stop = handle.clone();
        let inner_arc = self.inner.clone();
        let events = predownload::EventTap::new(self.events.clone(), self.hidden.clone());
        let store = self.store.clone();
        let me = self.me.clone();
        let perf = self.perf.clone();
        let state_dir_for_cancel = self.config.state_dir.clone();

        let progress_inner = inner_arc.clone();
        let progress_events = events.clone();
        let mut stall = RetryWatch::default();
        // What this download shares with other transfers: a link's levels
        // are kept only if nothing shared its origin or that link
        // (`perf_history`, "Only from what a download had to itself").
        let fetching = perf_history::origin_of(&source_url).map_or(perf_history::Fetching::Unknown, perf_history::Fetching::Origin);
        let running = Arc::new(self.running.start(fetching, Some(chosen_now.iter().map(|i| i.id).collect())));
        let running_seen = running.clone();
        let task = tokio::spawn(async move {
            let run_started = std::time::Instant::now();
            // Live from now: its time, and the bytes the engine says this
            // attempt committed (RC2 issue 04).
            if let Some(job) = inner_arc.lock().await.jobs.get_mut(&id) {
                job.begin_run(true);
            }
            // Set when the account's link ran out mid-transfer.
            let mut link_renewed = false;
            // Its finishing has been announced (RC2 issue 11): once per run,
            // again only after it transferred again.
            let mut finishing_announced = false;
            let result = session
                .run(move |snap| {
                    running_seen.using(snap.links.iter().map(|l| voltget_core::interfaces::InterfaceId::new(l.interface_id)));
                    // The last byte is in: from here the run is finishing
                    // (the final save to disk, the checks, the publish).
                    let finishing = transfer_complete(snap.length_known, snap.total_bytes, snap.committed_bytes);
                    let at = unix_now_ms();
                    let errors: u64 = snap.links.iter().map(|l| l.errors).sum();
                    let retrying = stall.observe(snap.committed_bytes, errors, std::time::Instant::now());
                    // Aggregation already happened in the engine; this is the
                    // cadence the shell sees.
                    let per_interface: Vec<InterfaceContribution> = snap
                        .links
                        .iter()
                        .map(|l| InterfaceContribution {
                            interface_id: l.interface_id,
                            interface_name: l.name.clone(),
                            bytes: l.bytes_committed,
                            speed_bps: l.rate_bps,
                            received_bytes: l.bytes_received,
                        })
                        .collect();
                    let network = snap.boost.wire.network.total();
                    let boost = volt_boost_telemetry(&snap);
                    let mut progress = DownloadProgress {
                        id,
                        state: DownloadState::Downloading,
                        downloaded_bytes: snap.committed_bytes,
                        total_bytes: snap.length_known.then_some(snap.total_bytes),
                        speed_bps: snap.aggregate_bps,
                        eta_seconds: snap.eta.map(|d| d.as_secs()),
                        multi_link_active: snap.multi_link_active,
                        per_interface: per_interface.clone(),
                        volt_boost: Some(boost.clone()),
                        segments: None,
                        retrying,
                        torrent: None,
                        // A debrid link is an ordinary download from here on;
                        // the row already knows it is one from its summary.
                        debrid: None,
                        archive: None,
                        scan: None,
                        exports: Vec::new(),
                        source: None,
                        range_map: snap.range_map.as_ref().map(|m| m.0.clone()),
                        capture: None,
                    };
                    if finishing {
                        as_finishing(&mut progress);
                    }

                    if let Ok(mut guard) = progress_inner.try_lock() {
                        if let Some(job) = guard.jobs.get_mut(&id) {
                            job.state = DownloadState::Downloading;
                            job.downloaded_bytes = snap.committed_bytes;
                            job.multi_link_active = snap.multi_link_active;
                            job.multi_link_reason = snap.multi_link_reason.clone();
                            job.per_interface = per_interface;
                            job.network_bytes = Some(network);
                            // The per-request rows go on the event only: a
                            // stopped run's details never list requests.
                            job.volt_boost = Some(Box::new(VoltBoostTelemetry { requests: Vec::new(), ..boost }));
                            job.retrying = retrying;
                            job.range_map = progress.range_map.clone();
                            // What this attempt wrote that came from the
                            // network: never the bytes a resume found.
                            job.run_moved(snap.boost.wire.useful_bytes);
                            if finishing {
                                // No speed: the last one measured would read
                                // frozen while the disk finishes.
                                job.begin_finishing(at);
                            } else {
                                job.note_speed(snap.aggregate_bps);
                                job.transfer_resumed();
                            }
                            progress.source = Some(job.source_presentation());
                            // A download the account resolved says so on
                            // every event, so a row that missed the creation
                            // still knows what it is looking at.
                            progress.debrid = job.debrid.as_ref().map(debrid_job::DebridJob::summary);
                        }
                    } else if finishing && !finishing_announced {
                        // Not lost to a busy Core: no event follows this one
                        // until the run ends (as a media file's phase). Its
                        // bytes too, or the record reads short of whole
                        // while it finishes (review D4).
                        let inner = progress_inner.clone();
                        let (committed, moved) = (snap.committed_bytes, snap.boost.wire.useful_bytes);
                        tokio::spawn(async move {
                            if let Some(job) = inner.lock().await.jobs.get_mut(&id) {
                                job.last_byte_in(committed, network, per_interface, moved, at);
                            }
                        });
                    }
                    let _ = progress_events.send(CoreEvent::DownloadProgress(progress));
                    if finishing && !finishing_announced {
                        let _ = progress_events.send(CoreEvent::DownloadStateChanged {
                            id,
                            state: DownloadState::Verifying,
                            reason: Some(FINISHING_REASON.into()),
                        });
                    }
                    finishing_announced = finishing;
                })
                .await;
            // The Core's own measure of the finishing work, for a run whose
            // last byte was not seen live (`DownloadSummary::finishing_ms`;
            // both 0: not measured).
            let ran_at = unix_now_ms();
            let core_finishing_since =
                result.as_ref().ok().filter(|s| s.transfer_ms > 0 || s.finishing_ms > 0).map(|s| ran_at.saturating_sub(s.finishing_ms));

            // Decide the terminal state, honouring what the user asked for.
            let intent = {
                let inner = inner_arc.lock().await;
                inner
                    .running
                    .get(&id)
                    .map(|r| r.intent)
                    .unwrap_or(StopIntent::RunToCompletion)
            };

            // Remember what each link found useful, for the next download
            // from this origin, and for this one's own resume. Written off the
            // async threads. A download stopped but still wanted (paused, its
            // queue stopped, restarting on other adapters) ends without a
            // summary, and its resume would otherwise climb from the
            // size-based start again: what it measured is kept as a finished
            // download's is.
            // What each link's controller learned (77): its clean levels, an
            // unsafe level and its refusals, each its own fact
            // (`perf_history`). The download-wide "throttled" is not one: it
            // counted an outage's refusals as the origin's answer.
            let learning = match &result {
                Ok(summary) => Some((summary.boost.learned.clone(), summary.boost.pace.clone())),
                Err(_) if matches!(intent, StopIntent::Pause | StopIntent::Requeue | StopIntent::Restart) => {
                    learned_on_stop.learned().map(|l| (l.levels, l.pace))
                }
                Err(_) => None,
            };
            if let (Some((levels, paces)), Some(origin)) = (learning, &learn_origin) {
                let now = unix_now() as i64;
                let changed = {
                    let mut p = perf.lock().unwrap();
                    let mut changed = false;
                    // Every link that judged a level or was paced: a pace is
                    // worth remembering on its own.
                    let ids: std::collections::BTreeSet<_> = levels.keys().chain(paces.keys()).copied().collect();
                    for id in &ids {
                        if let Some(class) = link_classes.get(id).filter(|_| running.alone_on(*id)) {
                            changed |= p.record(origin, *class, levels.get(id), paces.get(id).copied(), now);
                        }
                    }
                    changed
                };
                if changed {
                    let perf = perf.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(e) = perf.lock().unwrap().save() {
                            tracing::warn!(error = %e, "could not save the Volt Boost profile");
                        }
                    })
                    .await;
                }
            }
            let finished_bytes = result.as_ref().ok().map(|s| s.total_bytes);
            let finished_consistency = result.as_ref().ok().and_then(|s| dto::FileConsistency::of(&s.integrity.consistency));
            let finished_wire = result.as_ref().ok().map(|s| s.boost.wire);
            // What each mirror wrote of the file, by source: credited to it,
            // and not to the source in use (`Sources::credit_mirrors`).
            let mirror_credits: Vec<(u32, u64)> = result
                .as_ref()
                .ok()
                .map(|s| {
                    s.per_source_bytes
                        .iter()
                        .filter(|(lane, bytes)| **lane > 0 && **bytes > 0)
                        .filter_map(|(lane, bytes)| Some((*mirror_sources.get(usize::from(*lane) - 1)?, *bytes)))
                        .collect()
                })
                .unwrap_or_default();
            let (mut state, mut reason, mut failure, completed) = match result {
                Ok(summary) => {
                    // Take per-adapter credit from the engine's own totals, not
                    // from whatever the last progress sample happened to leave
                    // behind. Progress is sampled on a cadence and uses
                    // try_lock, so a download that finishes between samples
                    // would otherwise report that no adapter contributed.
                    let credited: Vec<InterfaceContribution> = summary
                        .per_interface_bytes
                        .iter()
                        .filter(|(_, bytes)| **bytes > 0)
                        .map(|(iface, bytes)| InterfaceContribution {
                            interface_id: iface.if_index,
                            interface_name: adapter_names
                                .get(&iface.if_index)
                                .cloned()
                                .unwrap_or_else(|| iface.to_string()),
                            bytes: *bytes,
                            // The transfer is over; a rate here would be noise.
                            speed_bps: 0,
                            received_bytes: 0,
                        })
                        .collect();
                    (
                        DownloadState::Completed,
                        None,
                        None,
                        Some((
                            summary.destination.clone(),
                            summary.sha256.clone(),
                            credited,
                        )),
                    )
                }
                Err(EngineError::Cancelled) => match intent {
                    StopIntent::Cancel => (
                        DownloadState::Cancelled,
                        Some("cancelled by user".to_string()),
                        None,
                        None,
                    ),
                    StopIntent::Requeue => (
                        DownloadState::Queued,
                        Some("its queue was stopped".to_string()),
                        None,
                        None,
                    ),
                    StopIntent::Restart => (
                        DownloadState::Queued,
                        Some("restarting to add a network".to_string()),
                        None,
                        None,
                    ),
                    _ => (
                        DownloadState::Paused,
                        Some("paused by user".to_string()),
                        None,
                        None,
                    ),
                },
                // The account's link ran out mid-transfer. Every start asks
                // for a fresh one, and the resume key carries on from what is
                // on disk: so this is a retry, straight away, not a failure.
                Err(e) if via_debrid && debrid::link_expired(&e) => {
                    link_renewed = true;
                    let mapped = debrid::expired_link_error();
                    (DownloadState::Failed, Some(mapped.message.clone()), Some(mapped), None)
                }
                Err(e) => {
                    let mapped = map_engine_error(&e);
                    (
                        DownloadState::Failed,
                        Some(mapped.message.clone()),
                        Some(mapped),
                        None,
                    )
                }
            };

            // Cancelling a *running* download took an early return in `cancel`
            // that never reached `discard_partial`, so the partial file and its
            // resume manifest were left on disk. `cancel`'s own contract says
            // both are discarded, and a surviving manifest is worse than a
            // surviving file: a later attempt at the same destination can find
            // it and resume from progress the user asked to throw away.
            //
            // This happens *before* the record is marked Cancelled. A shell
            // polling for a terminal state would otherwise see `Cancelled` and
            // go looking at a destination the cleanup had not reached yet.
            if state == DownloadState::Cancelled {
                let dest = {
                    let inner = inner_arc.lock().await;
                    inner.jobs.get(&id).map(|j| (j.destination.clone(), j.staging.clone()))
                };
                if let Some((dest, payload)) = dest {
                    staging::discard(&state_dir_for_cancel, id, payload.as_deref(), &dest).await;
                }
            }
            // Likewise the mark of the Web: written before the record says
            // Completed, never after.
            let mut made = Vec::new();
            if let (DownloadState::Completed, Some((path, _, _))) = (state, &completed) {
                mark_finished(&inner_arc, id, Some(path.clone())).await;
                // Which file it is: what Remove and Delete may delete.
                let at = path.clone();
                made = tokio::task::spawn_blocking(move || owned::record_file(&at)).await.unwrap_or_default();
                // Its resume state still says which file was published, and
                // goes once the record that says so is on disk (`receipts`).
            }

            // A paused download shows what its resume state holds, not the
            // last progress sample: chunks committed while it wound down
            // count, as they do once VoltGet starts again
            // (`restore_paused_progress`). Progress is sampled on a cadence,
            // so the sample can be behind by what the last moments wrote.
            let committed_at_pause = if state == DownloadState::Paused {
                let place = {
                    let inner = inner_arc.lock().await;
                    inner
                        .jobs
                        .get(&id)
                        .filter(|j| j.request.torrent.is_none() && j.request.media.is_none() && j.debrid.is_none())
                        .map(|j| (j.destination.clone(), j.staging.clone()))
                };
                match place {
                    Some((dest, payload)) => staging::of(&state_dir_for_cancel, id, payload.as_deref())
                        .resume_store(&dest)
                        .load_with_written(voltget_core::resume::BootStamp::current())
                        .await
                        .ok()
                        .flatten()
                        .map(|m| m.bytes_committed),
                    None => None,
                }
            } else {
                None
            };

            // A failure that may pass is decided here, in the same update that
            // ends the attempt: a download about to be retried is never seen
            // as Failed, and no failure is announced for it.
            let retry_ctx = me.upgrade().map(|c| c.retry_context());
            {
                let mut inner = inner_arc.lock().await;
                session_ended(&mut inner, id, &mut state, &mut reason);
                let retry_policy = inner.settings.retry;
                if let Some(job) = inner.jobs.get_mut(&id) {
                    job.state = state;
                    job.speed_bps = 0;
                    if let Some(bytes) = committed_at_pause {
                        job.downloaded_bytes = bytes;
                    }
                    // The engine's own total, not the last sample's.
                    if let Some(w) = finished_wire {
                        job.run_moved(w.useful_bytes);
                    }
                    if let Some(at) = core_finishing_since {
                        job.finishing_since(at);
                    }
                    // Its transfer up to its last byte, its finishing apart
                    // (RC2 issue 11).
                    job.end_run(run_started.elapsed());
                    if state == DownloadState::Completed {
                        job.completed_at_unix = Some(unix_now());
                        job.post_pending = true;
                        if let Some(s) = job.sources.as_mut() {
                            s.credit_mirrors(&mirror_credits, unix_now());
                        }
                    }
                    // Nothing is transferring any more; telemetry would be a
                    // description of the past presented as the present.
                    job.volt_boost = None;
                    job.metered_held = false;
                    job.retrying = false;
                    if link_renewed {
                        if let Some(d) = job.debrid.as_mut() {
                            d.note = Some(dto::DebridNote::LinkRenewed);
                        }
                    }
                    if state != DownloadState::Queued {
                        job.wanted = false;
                    } else {
                        // Back in its queue because the queue was stopped. The
                        // reason is known here, and the dispatcher would only
                        // fill it in a moment later: until then the download
                        // would be waiting with nothing to show for it.
                        job.waiting = Some(WaitReason::QueueStopped);
                    }
                    job.error = failure.clone();
                    if state == DownloadState::Failed {
                        if let Some((network, timing)) = retry_ctx {
                            if let Some(why) = retry::plan_retry(job, retry_policy, network, timing) {
                                state = DownloadState::Queued;
                                reason = Some(why);
                                failure = None;
                            }
                        }
                    }
                    if let Some((path, sha, credited)) = &completed {
                        // Where the file was finished, which is the planned
                        // name unless something took it in the meantime.
                        job.destination = path.clone();
                        owns_its_file(job);
                        job.owned = std::mem::take(&mut made);
                        job.receipt = Some(receipt_at.clone());
                        job.sha256 = sha.clone();
                        job.consistency = finished_consistency.clone();
                        // What arrived is the length, including for a stream
                        // that never said.
                        if let Some(total) = finished_bytes {
                            job.total_bytes = Some(total);
                        }
                        if let Some(total) = job.total_bytes {
                            job.downloaded_bytes = total;
                        }
                        if !credited.is_empty() {
                            // What each adapter read never goes down at the
                            // end: data quotas count from it.
                            let read: std::collections::BTreeMap<u32, u64> =
                                job.per_interface.iter().map(|c| (c.interface_id, c.received_bytes)).collect();
                            job.per_interface = credited
                                .iter()
                                .cloned()
                                .map(|mut c| {
                                    c.received_bytes = read.get(&c.interface_id).copied().unwrap_or(0).max(c.bytes);
                                    c
                                })
                                .collect();
                        }
                        if let Some(w) = finished_wire {
                            let total = w.network.total();
                            job.network_bytes = Some(job.network_bytes.unwrap_or(0).max(total));
                        }
                    }
                }
            }

            let _ = events.send(CoreEvent::DownloadStateChanged { id, state, reason });
            if let Some((path, sha256, _)) = completed {
                let _ = events.send(CoreEvent::DownloadCompleted {
                    id,
                    path: path.to_string_lossy().into_owned(),
                    sha256,
                });
            }
            if let Some(err) = failure {
                let _ = events.send(CoreEvent::DownloadFailed { id, error: err });
            }

            // Persist from inside the task: the shell may be gone by now, and
            // the Core still owns the record.
            let saved = store.save(&inner_arc).await;
            if let Err(e) = &saved {
                tracing::error!(error = %e, "could not persist job state after a download finished");
            }
            // A slot is free: let the next waiting download in.
            if let Some(core) = me.upgrade() {
                if saved.is_ok() && state == DownloadState::Completed {
                    core.settle_receipt(id).await;
                }
                // A download that finished may have produced an archive.
                // Looking is cheap and is the same question for every kind
                // of transfer, which is why it is asked here rather than
                // four different ways inside them.
                if state == DownloadState::Completed {
                    core.after_completion(id).await;
                }
                // A failure that may pass is tried again, the same way for
                // every route.
                if state == DownloadState::Failed {
                    core.consider_retry(id).await;
                }
                core.dispatch().await;
            }
        });

        {
            let mut inner = self.inner.lock().await;
            // A window already showing its requests (RC2 issue 10): this run
            // collects them too.
            if inner.request_rows.contains(&id) {
                handle.set_request_rows(true);
            }
            limit_as_set_now(&inner, id, &rate);
            inner.running.insert(
                id,
                RunningJob {
                    handle: StopHandle::Session(handle),
                    task,
                    intent: StopIntent::RunToCompletion,
                    rate,
                    adapters: Some(adapter_signature(&chosen_now)),
                    fixed,
                    may_write: Default::default(),
                },
            );
        }
        Ok(())
    }

    /// Start a streamed-media download. See [`media_job`].
    /// What the stream `req` asks for is, before anything is downloaded:
    /// live or not, how it is protected, the qualities and languages it
    /// offers, and whether VoltGet would download it (MP3 Phase J
    /// request 1). One request for the manifest, reached exactly as a
    /// stream download of the same request would reach it: its context,
    /// sign-ins and confinement, its adapter policy and proxy. Nothing is
    /// created or written.
    pub async fn probe_stream(&self, req: &CreateDownloadRequest) -> ApiResult<StreamProbe> {
        Ok(stream_probe(self.probe_stream_report(req).await?))
    }

    /// [`Self::probe_stream`], as the media crate reports it (formats, tracks,
    /// frame rates, representation ids) for Video Intelligence.
    pub(crate) async fn probe_stream_report(&self, req: &CreateDownloadRequest) -> ApiResult<voltget_media::probe::StreamReport> {
        self.probe_stream_coded(req).await.map_err(|(e, _)| e)
    }

    /// [`Self::probe_stream_report`], a failure with its code.
    pub(crate) async fn probe_stream_coded(&self, req: &CreateDownloadRequest) -> Result<voltget_media::probe::StreamReport, (CoreApiError, ErrorCode)> {
        let plain = |e: CoreApiError| (e, ErrorCode::Unspecified);
        credentials::validate(req).map_err(plain)?;
        let url: http::Uri = req.url.parse().map_err(|_| plain(CoreApiError::InvalidRequest("not a valid URL".into())))?;
        if !matches!(url.scheme_str(), Some("http" | "https")) {
            return Err(plain(CoreApiError::InvalidRequest("a stream's address starts with http:// or https://".into())));
        }
        let sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
        let mut ctx = request_context(req, self.site_login_for(&req.url).await, &sign_in).map_err(plain)?;
        self.confine_to_typed_host(&mut ctx, req).await;
        let interfaces = self.select_interfaces(&req.policy, false).await.adapters;
        let Some(iface) = interfaces.first().cloned() else {
            return Err((CoreApiError::Engine(no_adapter_error(&req.policy).message), ErrorCode::NoAdapter));
        };
        let mut client = self.config.session.client.clone();
        client.http3 = self.inner.lock().await.settings.http3;
        client.proxy = self.engine_proxy(&req.url).await.map_err(|e| (CoreApiError::Engine(e.to_string()), ErrorCode::ProxyFailed))?;
        client.proxy_route = self.proxy_route().await;
        media_job::probe_stream(&url, &ctx, (*iface).clone(), client).await.map_err(|f| {
            let said = map_media_failure(&f);
            let code = said.code;
            let said = said.message;
            let e = match f {
                media_job::MediaFailure::Engine(_) => CoreApiError::Engine(said),
                _ => CoreApiError::InvalidRequest(said),
            };
            (e, code)
        })
    }

    async fn spawn_media(&self, id: DownloadId, req: CreateDownloadRequest, media: MediaRequest) -> ApiResult<()> {
        let destination = {
            let inner = self.inner.lock().await;
            inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?.destination.clone()
        };
        let url: http::Uri = req
            .url
            .parse()
            .map_err(|_| CoreApiError::InvalidRequest("not a valid URL".into()))?;
        let sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
        let mut ctx = request_context(&req, self.site_login_for(&req.url).await, &sign_in)?;
        self.confine_to_typed_host(&mut ctx, &req).await;
        // One adapter: a stream is fetched segment by segment on one link.
        let interfaces = self.select_interfaces(&req.policy, false).await.adapters;
        let Some(iface) = interfaces.first().cloned() else {
            self.fail(id, no_adapter_error(&req.policy))
                .await;
            return Ok(());
        };
        let mut session_cfg = self.config.session.clone();
        session_cfg.telemetry_interval = self.config.progress_interval;
        session_cfg.permits = ConnectionPermits::shared(self.global_permits.clone(), self.origin_permits_for(&req.url));
        session_cfg.coordinator = Some(self.coordinator.clone());
        session_cfg.client.http3 = self.inner.lock().await.settings.http3;
        session_cfg.client.traffic = self.traffic_of(id).await;
        let rate = RateLimiter::new(req.policy.limit_bps);
        session_cfg.rate = self.rates_for(id, &rate).await;
        // Manifests, segments and yt-dlp's own requests follow the same proxy
        // as a plain file download; see `media_job`.
        session_cfg.client.proxy_route = self.proxy_route().await;
        match self.engine_proxy(&req.url).await {
            Ok(proxy) => session_cfg.client.proxy = proxy,
            Err(e) => {
                self.fail(id, DownloadError::new(DownloadErrorKind::AuthRequired, e.to_string()).code(ErrorCode::ProxyFailed))
                    .await;
                return Ok(());
            }
        }
        let media_parts = self.media_parts_for(id, &destination).await;
        let finish = Arc::new(AtomicBool::new(false));
        let capture_record = Arc::new(std::sync::Mutex::new(None));
        // Until the job says otherwise, stopping it could lose something.
        let movable = Arc::new(AtomicBool::new(false));
        let near = in_own_network(&req.url, session_cfg.client.proxy.is_some()).await;
        let fixed = Fixed::new(&interfaces, movable.clone(), near);
        let receipt_of = format!("{}-{}", id.0, self.inner.lock().await.jobs.get(&id).map_or(0, |j| j.created_at_unix));
        let job = media_job::MediaJob {
            receipt_of,
            url,
            ctx,
            quality: media.quality,
            container: media.container,
            audio_language: media.audio_language.clone(),
            source: match media.kind {
                MediaKind::Stream => media_job::Source::Stream,
                MediaKind::Page => media_job::Source::Page,
                MediaKind::Mms => media_job::Source::Mms,
                MediaKind::File => media_job::Source::File,
            },
            selection: media.selection.clone(),
            video_pick: media_analysis::video_pick(media.selection.as_ref()),
            mp3_preset: media.mp3_preset,
            subtitles: media.subtitles.clone(),
            subtitle_mode: media.subtitle_mode,
            title_hint: media.title_hint.clone(),
            dest_dir: destination.parent().map(Path::to_path_buf).unwrap_or_default(),
            parts_dir: media_parts.clone(),
            name_stem: destination
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "video".into()),
            name_from_user: req.file_name.as_deref().is_some_and(|n| !n.trim().is_empty()),
            iface: (*iface).clone(),
            interfaces,
            session_cfg,
            // The pace decides how many segments below this.
            concurrency: self
                .inner
                .lock()
                .await
                .settings
                .max_connections_per_download
                .map_or(media_pace::MAX_SEGMENTS, |c| (c as usize).clamp(1, media_pace::MAX_SEGMENTS)),
            helpers: self.current_helpers(),
            track_tool: self.config.track_tool.clone(),
            private: req.source.as_ref().is_some_and(|s| s.private),
            finish: finish.clone(),
            capture: capture_record.clone(),
            movable,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let inner_arc = self.inner.clone();
        let events = predownload::EventTap::new(self.events.clone(), self.hidden.clone());
        let store = self.store.clone();
        let me = self.me.clone();
        let progress_inner = inner_arc.clone();
        let progress_events = events.clone();
        let task_cancel = cancel.clone();
        let phase_inner = inner_arc.clone();
        let phase_events = events.clone();
        // Counted as running: a stream's segment hosts are not known before
        // it runs, so a download beside it may share its origin.
        let running = self.running.start(perf_history::Fetching::Unknown, Some([iface.id].into()));
        let task = tokio::spawn(async move {
            let _running = running;
            let run_started = std::time::Instant::now();
            // Its time counts from now. Its bytes include segments an earlier
            // attempt left on disk, so they are not claimed (RC2 issue 04).
            if let Some(job) = inner_arc.lock().await.jobs.get_mut(&id) {
                job.begin_run(false);
            }
            // Combining, converting and checking the output: not Complete yet.
            let on_phase = move |phase: media_job::Phase| {
                // Not `try_lock`: a busy Core must not lose the state change.
                // From the first phase on, its time is finishing, not
                // transfer (RC2 issue 11), and it has no speed.
                let inner = phase_inner.clone();
                let at = unix_now_ms();
                tokio::spawn(async move {
                    if let Some(job) = inner.lock().await.jobs.get_mut(&id) {
                        job.begin_finishing(at);
                    }
                });
                let (reason, named) = match phase {
                    media_job::Phase::Finalising => ("finishing the media file", None),
                    media_job::Phase::Merging => ("combining the video and audio", Some(MediaPhase::Merging)),
                    media_job::Phase::Converting => ("converting to MP3", Some(MediaPhase::Converting)),
                    media_job::Phase::Verifying => ("checking the finished file", Some(MediaPhase::Verifying)),
                };
                let _ = phase_events.send(CoreEvent::DownloadStateChanged {
                    id,
                    state: DownloadState::Verifying,
                    reason: Some(reason.into()),
                });
                if let Some(phase) = named {
                    let _ = phase_events.send(CoreEvent::MediaPhase { id, phase, fraction: None });
                }
            };
            let processing_events = progress_events.clone();
            let result = media_job::run(job, task_cancel, move |p| {
                // Finishing with a measurable end (an MP3 encode): how far.
                if let Some(fraction) = p.processing {
                    let _ = processing_events.send(CoreEvent::MediaPhase { id, phase: MediaPhase::Converting, fraction: Some(fraction) });
                    return;
                }
                if let Ok(mut guard) = progress_inner.try_lock() {
                    if let Some(job) = guard.jobs.get_mut(&id) {
                        // Never over "verifying": finishing has begun.
                        if job.state == DownloadState::Verifying {
                            return;
                        }
                        job.state = DownloadState::Downloading;
                        job.downloaded_bytes = p.bytes;
                        job.retrying = p.retrying;
                        job.note_speed(p.speed_bps);
                        if p.capture.is_some() {
                            job.capture = p.capture;
                            // Live: kept bytes, and no size to reach.
                            job.total_bytes = None;
                        }
                    }
                }
                if p.capture.is_some() {
                    let _ = progress_events.send(CoreEvent::DownloadProgress(DownloadProgress {
                        id,
                        state: DownloadState::Downloading,
                        downloaded_bytes: p.bytes,
                        total_bytes: None,
                        speed_bps: p.speed_bps,
                        eta_seconds: None,
                        multi_link_active: false,
                        per_interface: Vec::new(),
                        volt_boost: None,
                        segments: None,
                        retrying: p.retrying,
                        torrent: None,
                        debrid: None,
                        archive: None,
                        scan: None,
                        exports: Vec::new(),
                        source: None,
                        range_map: None,
                        capture: p.capture,
                    }));
                    return;
                }
                // An estimate from the average segment so far; labelled as such
                // by `segments`, which is the real measure.
                let estimate = (p.segments_done > 0 && p.segments_total > 0)
                    .then(|| p.bytes / p.segments_done * p.segments_total);
                let eta = estimate
                    .filter(|_| p.speed_bps > 0)
                    .map(|total| total.saturating_sub(p.bytes) / p.speed_bps);
                let _ = progress_events.send(CoreEvent::DownloadProgress(DownloadProgress {
                    id,
                    state: DownloadState::Downloading,
                    downloaded_bytes: p.bytes,
                    total_bytes: estimate,
                    speed_bps: p.speed_bps,
                    eta_seconds: eta,
                    multi_link_active: false,
                    per_interface: Vec::new(),
                    volt_boost: None,
                    segments: Some(SegmentProgress {
                        done: p.segments_done,
                        total: p.segments_total,
                    }),
                    retrying: p.retrying,
                    torrent: None,
                    debrid: None,
                    archive: None,
                    scan: None,
                    exports: Vec::new(),
                    source: None,
                    range_map: None,
                    capture: p.capture,
                }));
            }, on_phase)
            .await;

            let intent = inner_arc
                .lock()
                .await
                .running
                .get(&id)
                .map(|r| r.intent)
                .unwrap_or(StopIntent::RunToCompletion);
            let (mut state, mut reason, mut failure, completed) = match result {
                Ok(outcome) => (DownloadState::Completed, None, None, Some(outcome)),
                Err(media_job::MediaFailure::Cancelled) if intent == StopIntent::Cancel => {
                    (DownloadState::Cancelled, Some("cancelled by user".to_string()), None, None)
                }
                Err(media_job::MediaFailure::Cancelled) if intent == StopIntent::Requeue => {
                    (DownloadState::Queued, Some("its queue was stopped".to_string()), None, None)
                }
                Err(media_job::MediaFailure::Cancelled) => {
                    (DownloadState::Paused, Some("paused by user".to_string()), None, None)
                }
                Err(e) => {
                    let mapped = map_media_failure(&e);
                    (DownloadState::Failed, Some(mapped.message.clone()), Some(mapped), None)
                }
            };
            if state == DownloadState::Cancelled {
                let _ = tokio::fs::remove_dir_all(&media_parts).await;
            }
            let mut made = Vec::new();
            if let (DownloadState::Completed, Some(o)) = (state, &completed) {
                mark_finished(&inner_arc, id, Some(o.path.clone())).await;
                let at = o.path.clone();
                made = tokio::task::spawn_blocking(move || owned::record_file(&at)).await.unwrap_or_default();
            }
            // A failure that may pass is decided here, in the same update that
            // ends the attempt: a download about to be retried is never seen
            // as Failed, and no failure is announced for it.
            let retry_ctx = me.upgrade().map(|c| c.retry_context());
            {
                let mut inner = inner_arc.lock().await;
                session_ended(&mut inner, id, &mut state, &mut reason);
                let retry_policy = inner.settings.retry;
                if let Some(job) = inner.jobs.get_mut(&id) {
                    job.state = state;
                    job.speed_bps = 0;
                    job.end_run(run_started.elapsed());
                    if state == DownloadState::Completed {
                        job.completed_at_unix = Some(unix_now());
                        job.post_pending = true;
                    }
                    job.retrying = false;
                    if state != DownloadState::Queued {
                        job.wanted = false;
                    } else {
                        // Back in its queue because the queue was stopped. The
                        // reason is known here, and the dispatcher would only
                        // fill it in a moment later: until then the download
                        // would be waiting with nothing to show for it.
                        job.waiting = Some(WaitReason::QueueStopped);
                    }
                    job.error = failure.clone();
                    // A live capture: exactly what it kept, however the run ended.
                    if let Some(c) = *capture_record.lock().unwrap() {
                        job.capture = Some(c);
                    }
                    if state == DownloadState::Failed {
                        if let Some((network, timing)) = retry_ctx {
                            if let Some(why) = retry::plan_retry(job, retry_policy, network, timing) {
                                state = DownloadState::Queued;
                                reason = Some(why);
                                failure = None;
                            }
                        }
                    }
                    if let Some(o) = &completed {
                        // Its working folder still holds which file was
                        // published, under the name it was planned with
                        // (`receipts`).
                        job.receipt = Some(std::mem::replace(&mut job.destination, o.path.clone()));
                        owns_its_file(job);
                        job.owned = std::mem::take(&mut made);
                        job.total_bytes = Some(o.bytes);
                        job.downloaded_bytes = o.bytes;
                        job.sha256 = Some(o.sha256.clone());
                        job.media_output = Some(Box::new(o.output.clone()));
                        if o.capture.is_some() {
                            job.capture = o.capture;
                        }
                    }
                }
            }
            let _ = events.send(CoreEvent::DownloadStateChanged { id, state, reason });
            if let Some(o) = completed {
                let _ = events.send(CoreEvent::DownloadCompleted {
                    id,
                    path: o.path.to_string_lossy().into_owned(),
                    sha256: Some(o.sha256),
                });
            }
            if let Some(err) = failure {
                let _ = events.send(CoreEvent::DownloadFailed { id, error: err });
            }
            let saved = store.save(&inner_arc).await;
            if let Err(e) = &saved {
                tracing::error!(error = %e, "could not persist job state after a stream finished");
            }
            if let Some(core) = me.upgrade() {
                if saved.is_ok() && state == DownloadState::Completed {
                    core.settle_receipt(id).await;
                }
                // A download that finished may have produced an archive.
                // Looking is cheap and is the same question for every kind
                // of transfer, which is why it is asked here rather than
                // four different ways inside them.
                if state == DownloadState::Completed {
                    core.after_completion(id).await;
                }
                // A failure that may pass is tried again, the same way for
                // every route.
                if state == DownloadState::Failed {
                    core.consider_retry(id).await;
                }
                core.dispatch().await;
            }
        });

        let mut inner = self.inner.lock().await;
        limit_as_set_now(&inner, id, &rate);
        inner.running.insert(
            id,
            RunningJob {
                handle: StopHandle::Media { cancel, finish },
                task,
                intent: StopIntent::RunToCompletion,
                rate,
                adapters: None,
                fixed: Some(fixed),
                may_write: Default::default(),
            },
        );
        Ok(())
    }

    /// Start a torrent. See [`torrent_job`].
    ///
    /// The shape is the file download's: one task owns the transfer, reports
    /// on the Core's progress interval, and writes the outcome back under the
    /// same lock. What differs is only what is inside — metadata that may
    /// have to be fetched first, and a swarm instead of an origin.
    async fn spawn_torrent(&self, id: DownloadId, req: CreateDownloadRequest) -> ApiResult<()> {
        // Its addresses with a secret are still sealed and no key is
        // available (L4: `reopen_kept_secrets` tried at launch): it does not
        // run without them (fail closed), and the blob is kept for later.
        let sealed_still = self.inner.lock().await.jobs.get(&id).is_some_and(|j| j.sealed_torrent.is_some());
        if sealed_still {
            let message = format!("this torrent's tracker or web seed addresses are kept sealed, and {} cannot open them now (locked or not running); unlock it and start the download again", secret::STORE);
            // Not `TorrentSecretUnavailable`: that one asks for the link again
            // and refuses a restart, where here a restart once the keyring
            // is open is all it takes.
            self.fail(id, DownloadError::new(DownloadErrorKind::AuthRequired, message)).await;
            return Ok(());
        }
        // A move of its data that did not finish is finished first: it never
        // runs reading from two places.
        if let Err(e) = self.settle_torrent_move(id).await {
            self.fail(id, DownloadError::new(DownloadErrorKind::Storage, e.to_string()).code(ErrorCode::StorageFailed)).await;
            return Ok(());
        }
        // So is a rename VoltGet did not see finish.
        if let Err(e) = self.settle_torrent_rename(id).await {
            self.fail(id, DownloadError::new(DownloadErrorKind::Storage, e.to_string()).code(ErrorCode::StorageFailed)).await;
            return Ok(());
        }
        let engine = match self.torrent_engine().await {
            Ok(e) => e,
            Err(e) => {
                self.fail(id, DownloadError::new(DownloadErrorKind::Internal, e.to_string()).code(ErrorCode::TorrentEngineFailed)).await;
                return Ok(());
            }
        };
        let magnet = match MagnetLink::parse(&req.url) {
            Ok(m) => m,
            Err(e) => {
                self.fail(id, torrent_job::map_failure(&e)).await;
                return Ok(());
            }
        };
        let (job, destination) = {
            let inner = self.inner.lock().await;
            let record = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            (record.torrent.clone(), record.destination.clone())
        };
        let job = job.map(|j| *j).unwrap_or_else(|| torrent_job::TorrentJob::new(magnet.info_hash, None, None));
        // The peers the user's link named, which its rebuilt link no longer
        // holds: the metadata search asks them too.
        let magnet = MagnetLink { peers: job.peers.clone(), ..magnet };
        // The folder the user chose: the destination itself is inside it.
        let dir = match &job.info {
            Some(info) if !info.single_file => destination.parent().map(Path::to_path_buf).unwrap_or_default(),
            Some(info) => torrent_job::output_dir_for(&destination, info),
            None => destination.parent().map(Path::to_path_buf).unwrap_or_default(),
        };
        // Metadata from an earlier run, so a restart asks the swarm for
        // nothing it has already been told.
        let metadata_path = self.torrent_metadata_path(&job.info_hash);
        let torrent_bytes = match self.torrent_metadata(id, &job.info_hash).await {
            Ok(kept) => kept.map(bytes::Bytes::from),
            // For now, not for good: tried again like a lost connection.
            Err(e) => {
                self.fail(id, DownloadError::new(DownloadErrorKind::Storage, e.to_string()).code(ErrorCode::StorageFailed).retryable(true)).await;
                return Ok(());
            }
        };
        // The kept copy holds no address that may carry a secret; the link's
        // own web seeds (a signed one among them) go back in, in memory.
        let torrent_bytes = match torrent_bytes {
            Some(b) if !magnet.web_seeds.is_empty() => Some(voltget_torrent::share::with_web_seeds(&b, &magnet.web_seeds).map(bytes::Bytes::from).unwrap_or(b)),
            other => other,
        };
        let info = job.info.clone().filter(|_| torrent_bytes.is_some());
        // Its own limits only: the global ones are the engine's session caps
        // (balance_download_cap), so a change to them reaches it while it runs.
        // Its own over its category's (S12 row 6).
        let category = category_policy_of(&mut *self.inner.lock().await, id);
        let limit = req.policy.limit_bps.or(category.and_then(|c| c.download_limit_bps));
        let upload_limit = req.policy.upload_limit_bps.or(category.and_then(|c| c.upload_limit_bps));
        let seed_engine = run_engine_for_seeding(&engine);
        // Known metadata was settled against the disk when the job was
        // planned: the engine writes exactly where the record says.
        let settled = info.as_ref().map(|_| destination.clone());
        // Over its own adapters when the user turned Torrent Multi-WAN on and
        // the policy allows two or more, or when Windows would route it over
        // an adapter it may not use; otherwise on Windows' route, held to the
        // route rule as always (`multi_wan_adapters`).
        let multi_wan = if engine.proxied() {
            None
        } else {
            let (routes, listed) = self.routes_and_adapters();
            let mut inner = self.inner.lock().await;
            let spent = quota::spent_adapters(&inner.quotas, &quota::metered_names(&listed));
            let chosen = multi_wan_adapters(&inner.settings, listed, &spent, &req.policy, routes);
            if chosen.is_some() {
                inner.multi_wan_torrents.insert(id);
            } else {
                inner.multi_wan_torrents.remove(&id);
            }
            chosen
        };

        // A Multi-WAN torrent's bytes came over its own adapters: they are
        // charged to those, never to whichever adapter Windows routes over.
        let over_multi_wan = multi_wan.is_some();
        let (added_tx, added_rx) = tokio::sync::oneshot::channel();
        let found = self.look_before_torrent(id, &engine).await;
        let may_write = torrent_job::MayWrite::default();
        let mut run = torrent_job::TorrentRun {
            engine,
            magnet,
            info,
            torrent_bytes,
            files: job.selected(),
            dir,
            destination: settled,
            download_limit_bps: limit,
            upload_limit_bps: upload_limit,
            poll_interval: self.config.progress_interval,
            multi_wan,
            uploaded_before: job.uploaded_bytes,
            file_levels: job.levels(),
            piece_mode: job.piece_mode,
            trackers: job.trackers.clone(),
            options: job.options(),
            added: Some(added_tx),
            renamed: job.renamed.clone(),
            look: None,
            may_write: may_write.clone(),
        };
        // Choices made while it starts (before the engine holds it, a live
        // change has nothing to change) reach it the moment it is added.
        // Files already there when it is added (a resumed or re-checked
        // torrent) lose execute bits a torrent's metadata gave them (L2); the
        // ones it writes from now on lose them as each one is finished. Not
        // the user's own files a torrent made here shares.
        let clear = !cfg!(windows) && !job.made_here && job.info.is_some();
        if let Some(core) = self.me.upgrade() {
            let started_with = (job.trackers.clone(), job.piece_mode, job.levels(), job.options(), job.selected());
            let limits_at_start = (req.policy.limit_bps, req.policy.upload_limit_bps);
            tokio::spawn(async move {
                if let Ok(handle) = added_rx.await {
                    if clear {
                        // Its own, where they are by now; no one else's.
                        let job = core.inner.lock().await.jobs.get(&id).cloned();
                        tokio::task::spawn_blocking(move || {
                            for file in job.and_then(|j| owned::of_the_torrent(&j)).unwrap_or_default() {
                                clear_torrent_exec(&file);
                            }
                        });
                    }
                    core.reapply_torrent_choices(id, handle, started_with).await;
                    core.reapply_torrent_limits(id, limits_at_start).await;
                }
            });
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let inner_arc = self.inner.clone();
        let events = predownload::EventTap::new(self.events.clone(), self.hidden.clone());
        let store = self.store.clone();
        let me = self.me.clone();
        let task_cancel = cancel.clone();
        let meta_inner = inner_arc.clone();
        let meta_events = events.clone();
        let progress_inner = inner_arc.clone();
        let progress_events = events.clone();
        let metadata_file = metadata_path.clone();
        // Where a magnet's data goes by the category rules, once its files
        // are known (`torrent_job::category_name`).
        let base_dir = {
            let inner = self.inner.lock().await;
            self.default_dir(&inner.settings)
        };
        // Which adapter carried what (TD-17): the Core's adapter list and
        // Windows' route, read as the bytes arrive.
        let tally_me = self.me.clone();
        let mut last_by_adapter: std::collections::HashMap<std::net::IpAddr, u64> = std::collections::HashMap::new();
        // Files of this torrent already marked as from the Internet (SEC-10).
        let mut marked_files: Vec<bool> = Vec::new();
        // Files of this torrent already written down as its own, and when to
        // look for more (`owned`).
        // Those that were there before it are not looked at again.
        let known_files: Arc<std::sync::Mutex<std::collections::HashSet<usize>>> = {
            let inner = self.inner.lock().await;
            let theirs = inner.jobs.get(&id).and_then(|j| j.torrent.as_ref()).map(|t| t.not_its_own.iter().copied().collect());
            Arc::new(std::sync::Mutex::new(theirs.unwrap_or_default()))
        };
        let look_again: Arc<std::sync::Mutex<Option<Instant>>> = Arc::new(std::sync::Mutex::new(Some(Instant::now())));
        if !found.is_empty() {
            let (me, known) = (self.me.clone(), known_files.clone());
            run.look = Some(torrent_job::Look {
                found,
                gate: self.torrent_gates.lock().unwrap().remove("look"),
                beside: Box::new(move |files| {
                    Box::pin(async move {
                        let saved = me.upgrade()?.save_beside(id, files.clone()).await;
                        // At their new places they are its own.
                        known.lock().unwrap_or_else(|e| e.into_inner()).retain(|i| !files.contains(i));
                        saved
                    })
                }),
            });
        }
        // Counted as running: no origin to share, but the system routes it,
        // so it may be on any link.
        let running = self.running.start(perf_history::Fetching::Peers, None);
        // Nothing of the run is seen before it is listed as running.
        let mut listing = self.inner.lock().await;
        let task = tokio::spawn(async move {
            let _running = running;
            let run_started = std::time::Instant::now();
            // Live from now: its time, and the pieces it fetches from the
            // network and verifies; never what a check finds on disk.
            if let Some(job) = inner_arc.lock().await.jobs.get_mut(&id) {
                job.begin_run(true);
            }
            let result = torrent_job::run(
                run,
                task_cancel,
                move |info, bytes| {
                    // The swarm has answered: the torrent has a name, a size
                    // and a file list, and the row stops saying "unknown".
                    //
                    // This happens once per torrent, so it waits for the lock
                    // rather than trying for it: a progress reading that
                    // arrives a moment late is nothing, and a file list that
                    // never arrives is a torrent that reads as unknown for
                    // the rest of its life.
                    //
                    // Where the data goes is settled here, before anything is
                    // written: the torrent's real name may be a folder or a
                    // file that is already somebody else's.
                    // Kept under the torrent's stable key: its v1 identity
                    // when it has one, even if the link named only its v2
                    // (a hybrid given by btmh) -- the key every other form
                    // of it is filed under (engine contract, identity).
                    let path = metadata_file.with_file_name(format!("{}.torrent", info.info_hash));
                    // Kept without any address that may carry a secret (a
                    // tracker passkey, a signed web seed): the link the user
                    // gave holds those, and the engine is given them from
                    // there; the copy on disk never does. Not kept at all if
                    // it cannot be cleaned (the next start asks the swarm).
                    let bytes = voltget_torrent::share::addresses(bytes)
                        .and_then(|(tiers, seeds)| voltget_torrent::share::clean_torrent(bytes, &tiers, &seeds))
                        .map(|c| c.bytes)
                        .ok();
                    let inner = meta_inner.clone();
                    let info = info.clone();
                    let events = meta_events.clone();
                    let base_dir = base_dir.clone();
                    Box::pin(async move {
                        if let Some(parent) = path.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        let tmp = path.with_extension("torrent.tmp");
                        if let Some(bytes) = &bytes {
                            if tokio::fs::write(&tmp, bytes).await.is_ok() {
                                let _ = tokio::fs::rename(&tmp, &path).await;
                            }
                        }
                        // Asked for before the lock is taken ([`far_disk`]).
                        far_disk::warm(base_dir.clone()).await;
                        let planned = inner.lock().await.jobs.get(&id).and_then(|j| j.destination.parent().map(Path::to_path_buf));
                        if let Some(folder) = planned {
                            far_disk::warm(folder).await;
                        }
                        let settled = {
                            let mut guard = inner.lock().await;
                            let others: Vec<String> =
                                guard.jobs.values().filter(|j| j.id != id).map(|j| path_key(&j.destination)).collect();
                            // A category VoltGet chose by itself (from the link, which
                            // says little) is decided again from the files themselves,
                            // as a download's is once its server names the file;
                            // nothing has been written yet. One the user chose, or a
                            // folder the user named, is never changed.
                            let category_folders = guard.settings.category_folders;
                            let redecided = {
                                let job = guard.jobs.get(&id)?;
                                let automatic = job.request.category.is_none() && job.request.destination_dir.trim().is_empty();
                                let detected = guard.categories.detect(&torrent_job::category_name(&info), None).to_string();
                                (automatic && detected != crate::categories::OTHER && detected != job.category).then(|| {
                                    let dir = if category_folders { guard.categories.folder_for(&base_dir, &detected) } else { base_dir.clone() };
                                    (detected, dir)
                                })
                            };
                            let job = guard.jobs.get_mut(&id)?;
                            let dir = match redecided {
                                Some((category, dir)) => {
                                    job.category = category;
                                    dir
                                }
                                None => job.destination.parent().map(Path::to_path_buf).unwrap_or_default(),
                            };
                            let planned = dir.join(sanitise_file_name(&info.name));
                            let settled = torrent_job::settle_destination(&planned, &info, |p| {
                                voltget_core::naming::path_in_use(p) || others.contains(&path_key(p))
                            });
                            job.destination = settled.clone();
                            // Settled on a path nothing else uses: what the
                            // torrent writes there is this computer's.
                            owns_its_file(job);
                            if let Some(t) = job.torrent.as_mut() {
                                t.info_hash = info.info_hash;
                                t.info = Some(info);
                                job.total_bytes = t.selected_bytes();
                            }
                            settled
                        };
                        let _ = events.send(CoreEvent::DownloadStateChanged {
                            id,
                            state: DownloadState::Downloading,
                            reason: Some("the torrent's details arrived".into()),
                        });
                        Some(settled)
                    })
                },
                move |snapshot, phase| {
                    let mut summary = None;
                    let mut recorded = false;
                    let mut per_interface = Vec::new();
                    // What each Multi-WAN adapter carried since the last look
                    // (all it carried, the first time nothing new shows), or
                    // the adapter Windows routes over now.
                    let core = tally_me.upgrade();
                    let listed = core.as_ref().map(|c| c.adapters.list()).unwrap_or_default();
                    let by_ip = |ip: std::net::IpAddr| {
                        listed.iter().find(|i| i.ipv4.iter().any(|a| std::net::IpAddr::V4(*a) == ip)).map(|i| (i.id.if_index, i.name.clone()))
                    };
                    let mut shares: Vec<(u32, String, u64)> = snapshot
                        .adapters
                        .iter()
                        .filter_map(|a| {
                            let was = last_by_adapter.insert(a.local, a.verified).unwrap_or(0);
                            let new = if a.verified >= was { a.verified - was } else { a.verified };
                            by_ip(a.local).map(|(id, name)| (id, name, new))
                        })
                        .collect();
                    if shares.iter().all(|(_, _, w)| *w == 0) {
                        shares = snapshot.adapters.iter().filter_map(|a| by_ip(a.local).map(|(id, name)| (id, name, a.verified))).collect();
                    }
                    let route = if snapshot.adapters.is_empty() && !over_multi_wan {
                        core.as_ref().and_then(|c| {
                            let r = c.default_routes();
                            listed.iter().find(|i| r.v4 == Some(i.id.if_index)).map(|i| (i.id.if_index, i.name.clone()))
                        })
                    } else {
                        None
                    };
                    // What the chosen files add up to, which the Core works
                    // out from the metadata. The engine's own total counts
                    // whole pieces and reads as the torrent's full size while
                    // it is still checking the disk, so it is only a fallback
                    // for a torrent whose file list has not arrived.
                    let mut total = (snapshot.selected_bytes > 0).then_some(snapshot.selected_bytes);
                    if let Ok(mut guard) = progress_inner.try_lock() {
                        recorded = true;
                        if let Some(job) = guard.jobs.get_mut(&id) {
                            job.state = DownloadState::Downloading;
                            job.downloaded_bytes = snapshot.downloaded_bytes;
                            // What quotas count: pieces fetched from the
                            // network and verified, never what a check found
                            // already on disk (a restart, "check again", a
                            // migration) — and per adapter, what each carried.
                            let (was, now) = (job.network_bytes.unwrap_or(0), snapshot.network_verified_bytes);
                            let delta = torrent_job::network_delta(was, now);
                            job.network_bytes = Some(now);
                            job.torrent_network = job.torrent_network.saturating_add(delta);
                            job.run_moved_more(delta);
                            let route_id = route.as_ref().map(|(id, _)| *id);
                            torrent_job::charge_adapters(&mut job.per_interface, delta, &shares, route);
                            for c in &mut job.per_interface {
                                c.speed_bps = if snapshot.adapters.is_empty() {
                                    if route_id == Some(c.interface_id) { snapshot.download_bps } else { 0 }
                                } else {
                                    snapshot
                                        .adapters
                                        .iter()
                                        .filter(|a| by_ip(a.local).is_some_and(|(id, _)| id == c.interface_id))
                                        .map(|a| a.download_bps)
                                        .sum()
                                };
                            }
                            per_interface = job.per_interface.clone();
                            job.note_speed(snapshot.download_bps);
                            if let Some(chosen) = job.torrent.as_deref().and_then(torrent_job::TorrentJob::selected_bytes) {
                                total = Some(chosen);
                            }
                            job.total_bytes = total;
                            if let Some(t) = job.torrent.as_mut() {
                                t.uploaded_bytes = t.uploaded_bytes.max(snapshot.uploaded_bytes);
                                t.phase = phase;
                                t.live = Some(torrent_job::TorrentLive {
                                    upload_bps: snapshot.upload_bps,
                                    uploaded_bytes: snapshot.uploaded_bytes,
                                    peers_connected: snapshot.peers_connected,
                                    peers_known: snapshot.peers_known,
                                    file_progress: snapshot.file_progress.clone(),
                                    seeds_connected: snapshot.seeds_connected,
                                    wire_downloaded_bytes: snapshot.wire_downloaded_bytes,
                                    redundant_bytes: snapshot.redundant_bytes,
                                    failed_bytes: snapshot.failed_bytes,
                                });
                                summary = Some(t.summary());
                            }
                            // Its new files are written down as its own while
                            // it runs: a crash must not leave them unknown.
                            let due = { look_again.lock().unwrap_or_else(|e| e.into_inner()).take_if(|t| Instant::now() >= *t).is_some() };
                            if due {
                                let ours = job.torrent.as_deref().is_some_and(|t| !t.made_here && t.info.is_some());
                                if let Some(core) = core.clone().filter(|_| ours) {
                                    let (places, known, again) = (owned::places(job), known_files.clone(), look_again.clone());
                                    tokio::spawn(async move { core.note_torrent_files(id, places, known, again).await });
                                } else {
                                    *look_again.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + Duration::from_secs(1));
                                }
                            }
                            // Each file verified whole is marked now, off this
                            // thread (SEC-10); the completion marks them all again.
                            if let Some(t) = job.torrent.as_deref().filter(|t| !t.made_here) {
                                if let Some(info) = t.info.as_ref() {
                                    let mut done = torrent_job::newly_finished(info, &snapshot.file_progress, &mut marked_files);
                                    // One not chosen that came along with a piece of one that was: it is
                                    // not written to its place. Looked at again, for when it is chosen.
                                    done.retain(|i| {
                                        marked_files[*i] = t.wants(*i);
                                        marked_files[*i]
                                    });
                                    let theirs = |i: &usize| t.not_its_own.contains(i) && !t.unsure.contains(i);
                                    let files: Vec<PathBuf> = done.into_iter().filter(|i| !theirs(i)).filter_map(|i| t.path_of(i)).map(|rel| rel.iter().fold(job.destination.clone(), |p, c| p.join(c))).collect();
                                    if !files.is_empty() {
                                        let (url, referer) = (job.request.url.clone(), job.request.referer.clone());
                                        tokio::task::spawn_blocking(move || {
                                            for file in files {
                                                // Never left executable, even when the torrent never completes (L2).
                                                clear_torrent_exec(&file);
                                                match voltget_core::motw::mark(&file, Some(&url), referer.as_deref()) {
                                                    Ok(()) => {}
                                                    // Verified whole, yet not where VoltGet named it: the
                                                    // engine wrote it elsewhere, unmarked until the
                                                    // completion walk (audit run 3, F27). Never quietly.
                                                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                                        tracing::warn!(%id, error = %e, "a finished torrent file is not where VoltGet named it, so it is not marked as from the Internet yet")
                                                    }
                                                    Err(e) => tracing::debug!(error = %e, "a finished torrent file could not be marked as from the Internet"),
                                                }
                                            }
                                        });
                                    }
                                }
                            }
                        }
                    }
                    let eta = match (total, snapshot.download_bps) {
                        (Some(total), bps) if bps > 0 && total > snapshot.downloaded_bytes => {
                            Some((total - snapshot.downloaded_bytes) / bps)
                        }
                        _ => None,
                    };
                    let _ = progress_events.send(CoreEvent::DownloadProgress(DownloadProgress {
                        id,
                        state: DownloadState::Downloading,
                        downloaded_bytes: snapshot.downloaded_bytes,
                        total_bytes: total,
                        speed_bps: snapshot.download_bps,
                        eta_seconds: eta,
                        multi_link_active: false,
                        per_interface,
                        volt_boost: None,
                        segments: None,
                        retrying: false,
                        torrent: summary,
                        debrid: None,
                        archive: None,
                        scan: None,
                        exports: Vec::new(),
                        source: None,
                        range_map: None,
                        capture: None,
                    }));
                    recorded
                },
            )
            .await;

            let (intent, told) = {
                let inner = inner_arc.lock().await;
                (inner.running.get(&id).map_or(StopIntent::RunToCompletion, |r| r.intent), owned::written_by_run(&inner, id))
            };
            let told = match &result {
                Ok(torrent_job::TorrentOutcome::Complete { files, .. }) => Some(files.clone()),
                _ => told,
            };
            // A file is chosen that the run was not told of.
            let more_chosen = |inner: &Inner| {
                let t = inner.jobs.get(&id).and_then(|j| j.torrent.as_ref());
                told.as_ref().zip(t).is_some_and(|(told, t)| t.wants_other_than(|i| told.contains(&i)))
            };
            let mut more = more_chosen(&*inner_arc.lock().await);
            let chosen = || Some("more of its files were chosen".to_string());
            let stopped = |intent: StopIntent, more: bool| match intent {
                StopIntent::Cancel => (DownloadState::Cancelled, Some("cancelled by user".to_string())),
                StopIntent::Requeue if more => (DownloadState::Queued, chosen()),
                StopIntent::Requeue => (DownloadState::Queued, Some("its queue was stopped".to_string())),
                _ => (DownloadState::Paused, Some("paused by user".to_string())),
            };
            let mut finished_live = None;
            let mut doubt = None;
            let (mut state, mut reason, mut failure) = match result {
                Ok(torrent_job::TorrentOutcome::Complete { engine_id, unconfirmed, .. }) => {
                    finished_live = Some(engine_id);
                    doubt = unconfirmed.clone();
                    if let Some(why) = &unconfirmed {
                        tracing::warn!(%id, why, "a torrent is complete, and not all of it could be confirmed");
                    }
                    (DownloadState::Completed, unconfirmed, None)
                }
                Ok(torrent_job::TorrentOutcome::Stopped) => {
                    let (state, reason) = stopped(intent, more);
                    (state, reason, None)
                }
                Err(e) => {
                    let mapped = torrent_job::map_failure(&e);
                    (DownloadState::Failed, Some(mapped.message.clone()), Some(mapped))
                }
            };
            let mut completed_path = None;
            // A failure that may pass is decided here, in the same update that
            // ends the attempt: a download about to be retried is never seen
            // as Failed, and no failure is announced for it.
            let retry_ctx = me.upgrade().map(|c| c.retry_context());
            {
                let (made, mut inner) = loop {
                    if let (true, Some(engine_id)) = (more, finished_live) {
                        // All it was told to fetch is here, and one more of its
                        // files was chosen since: it is not finished. It goes
                        // on, unless the user stopped it meanwhile.
                        let _ = seed_engine.hold(engine_id).await;
                        finished_live = None;
                        let intent = inner_arc.lock().await.running.get(&id).map_or(StopIntent::RunToCompletion, |r| r.intent);
                        (state, reason) = stopped(if intent == StopIntent::RunToCompletion { StopIntent::Requeue } else { intent }, true);
                    }
                    if state == DownloadState::Completed {
                        mark_finished(&inner_arc, id, None).await;
                    }
                    // Which files are its own, as they are now: whole, or as
                    // far as it got.
                    let made = owned::of_torrent(&inner_arc, id, state == DownloadState::Completed).await;
                    if let Some(core) = me.upgrade() {
                        core.torrent_gate("finish").await;
                    }
                    let inner = inner_arc.lock().await;
                    more = more_chosen(&inner);
                    if finished_live.is_none() || !more {
                        break (made, inner);
                    }
                };
                session_ended(&mut inner, id, &mut state, &mut reason);
                let retry_policy = inner.settings.retry;
                if let Some(job) = inner.jobs.get_mut(&id) {
                    job.state = state;
                    job.speed_bps = 0;
                    job.end_run(run_started.elapsed());
                    job.retrying = false;
                    job.error = failure.clone();
                    let mut all = None;
                    if let Some(made) = made {
                        (job.owned, all) = made;
                    }
                    if state == DownloadState::Failed {
                        if let Some((network, timing)) = retry_ctx {
                            if let Some(why) = retry::plan_retry(job, retry_policy, network, timing) {
                                state = DownloadState::Queued;
                                reason = Some(why);
                                failure = None;
                            }
                        }
                    }
                    if let Some(t) = job.torrent.as_mut() {
                        // Not one that never came to write: as it was.
                        if let Some(all) = all {
                            t.cut_off = !all;
                        }
                        t.absent.clear();
                        // Nothing is transferring any more: a row must not go
                        // on showing peers and an upload rate. What each file
                        // has is still true, and Properties goes on showing it.
                        let files = t.live.take().map(|l| l.file_progress).unwrap_or_default();
                        t.live = Some(torrent_job::TorrentLive { file_progress: files, ..Default::default() });
                        if state == DownloadState::Completed {
                            t.phase = crate::dto::TorrentPhase::Complete;
                            t.unconfirmed = doubt.take();
                        }
                    }
                    if state == DownloadState::Completed {
                        job.completed_at_unix = Some(unix_now());
                        job.post_pending = true;
                        if let Some(total) = job.total_bytes {
                            job.downloaded_bytes = total;
                        }
                        completed_path = Some(job.destination.clone());
                    }
                    if state != DownloadState::Queued {
                        job.wanted = false;
                    } else if !matches!(job.waiting, Some(WaitReason::Retrying | WaitReason::Offline)) {
                        // Back because its queue stopped. A retry planned
                        // above keeps its own reason: the retry ticker only
                        // starts downloads that say they are retrying.
                        job.waiting = Some(WaitReason::QueueStopped);
                    }
                }
            }
            let _ = events.send(CoreEvent::DownloadStateChanged { id, state, reason });
            if let Some(path) = completed_path {
                // A torrent has no single hash of its own to report: every
                // piece was checked against the torrent's own hashes on the
                // way in, which is a stronger statement than one sum at the end.
                let _ = events.send(CoreEvent::DownloadCompleted {
                    id,
                    path: path.to_string_lossy().into_owned(),
                    sha256: None,
                });
            }
            if let Some(err) = failure {
                let _ = events.send(CoreEvent::DownloadFailed { id, error: err });
            }
            if let Err(e) = store.save(&inner_arc).await {
                tracing::error!(error = %e, "could not persist job state after a torrent finished");
            }
            if let Some(core) = me.upgrade() {
                // Seed by the rule, or hold it in the engine for next time.
                if let Some(engine_id) = finished_live {
                    core.after_torrent_complete(id, seed_engine.clone(), engine_id).await;
                }
                // A download that finished may have produced an archive.
                // Looking is cheap and is the same question for every kind
                // of transfer, which is why it is asked here rather than
                // four different ways inside them.
                if state == DownloadState::Completed {
                    core.after_completion(id).await;
                }
                // A failure that may pass is tried again, the same way for
                // every route.
                if state == DownloadState::Failed {
                    core.consider_retry(id).await;
                }
                core.dispatch().await;
            }
        });

        listing.running.insert(
            id,
            RunningJob {
                handle: StopHandle::Torrent(cancel),
                task,
                intent: StopIntent::RunToCompletion,
                rate: RateLimiter::new(limit),
                adapters: None,
                fixed: None,
                may_write,
            },
        );
        Ok(())
    }

    /// A torrent the debrid account fetches for us, and VoltGet then
    /// downloads over HTTP.
    ///
    /// The shape is the same as [`Self::spawn_torrent`] — a cancel flag, a
    /// task, callbacks that write into the job record — because everything
    /// outside this method treats it as the same kind of thing. What differs
    /// is who does the fetching.
    async fn spawn_debrid_torrent(&self, id: DownloadId, req: CreateDownloadRequest) -> ApiResult<()> {
        let Some(provider) = self.debrid_provider().await else {
            self.fail(id, debrid::map_error(&voltget_debrid::DebridError::NotConfigured)).await;
            return Ok(());
        };
        let dto_provider = {
            let inner = self.inner.lock().await;
            match inner.settings.debrid.as_ref() {
                Some(d) => d.provider,
                None => {
                    drop(inner);
                    self.fail(id, debrid::map_error(&voltget_debrid::DebridError::NotConfigured)).await;
                    return Ok(());
                }
            }
        };

        let mut request = req.torrent.clone().unwrap_or(TorrentRequest { torrent_file: None, files: None });
        // The `.torrent` the user gave is kept as the torrent's metadata,
        // not in the request.
        if let Some(hash) = self.inner.lock().await.jobs.get(&id).and_then(|j| j.torrent.as_ref()).map(|t| t.info_hash) {
            let kept = tokio::fs::read(self.torrent_metadata_path(&hash)).await.ok();
            let known = kept.as_deref().is_some_and(|b| TorrentInfo::from_bytes(b).is_ok());
            if request.torrent_file.is_none() && known {
                request.torrent_file = kept;
            }
        }
        let (existing, destination, info_hash, known) = {
            let mut inner = self.inner.lock().await;
            let record = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let info_hash = record.torrent.as_ref().map(|t| t.info_hash.to_hex());
            // The files we already know about come from the `.torrent` the
            // user gave us; a magnet has none until the provider looks.
            let known = record
                .torrent
                .as_ref()
                .map(|t| t.details().files)
                .unwrap_or_default();
            let job = record
                .debrid
                .get_or_insert_with(|| debrid_job::DebridJob::torrent(dto_provider, known.clone()));
            (job.clone(), record.destination.clone(), info_hash, known)
        };
        self.persist().await?;

        let Selection { adapters: chosen, .. } = self.select_interfaces(&req.policy, true).await;
        if chosen.is_empty() {
            self.fail(id, no_adapter_error(&req.policy))
                .await;
            return Ok(());
        }
        let chosen_links: std::collections::BTreeSet<_> = chosen.iter().map(|i| i.id).collect();
        let mut cfg = self.config.session.clone();
        cfg.telemetry_interval = self.config.progress_interval;
        let rate = RateLimiter::new(req.policy.limit_bps);
        cfg.rate = self.rates_for(id, &rate).await;
        // The provider's link is not known yet; its API decides the route.
        match self.engine_proxy(&self.debrid_api_base()).await {
            Ok(proxy) => cfg.client.proxy = proxy,
            Err(e) => {
                self.fail(id, DownloadError::new(DownloadErrorKind::AuthRequired, e.to_string()).code(ErrorCode::ProxyFailed)).await;
                return Ok(());
            }
        }
        if let Some(ceiling) = self.inner.lock().await.settings.max_connections_per_download {
            cfg.limits.per_download = ceiling as usize;
            cfg.limits.per_interface = cfg.limits.per_interface.min(ceiling as usize);
        }
        // Its site's own cap (IDM-REA feature 5): no more workers than its
        // server's pool holds. The pool enforces it, after redirects too.
        if let Some(cap) = self.server_cap_for(&req.url) {
            cfg.limits.per_download = cfg.limits.per_download.min(cap);
            cfg.limits.per_interface = cfg.limits.per_interface.min(cap);
        }
        cfg.permits = ConnectionPermits::shared(self.global_permits.clone(), self.origin_permits_for(&req.url));
        cfg.coordinator = Some(self.coordinator.clone());
        cfg.client.http3 = self.inner.lock().await.settings.http3;
        cfg.client.traffic = self.traffic_of(id).await;
        // The provider's links reach this computer only when its API is here,
        // as for a single debrid link (audit run 3).
        let proxied = self.inner.lock().await.settings.proxy.is_some();
        let links_here = if aims_at_this_computer(&self.debrid_api_base(), proxied).await {
            LocalDestinations::Allow
        } else {
            LocalDestinations::Deny
        };

        let movable = Arc::new(AtomicBool::new(false));
        // The provider's file hosts are on the Internet.
        let fixed = Fixed::new(&chosen, movable.clone(), false);
        let run = debrid_job::TorrentRun {
            provider,
            magnet: req.url.clone(),
            torrent_bytes: request.torrent_file.clone(),
            remote_id: existing.remote_id.clone(),
            info_hash,
            stall: self.config.debrid_stall,
            chosen: request.files.clone(),
            known,
            // The folder the Core planned for this torrent. One selected file
            // lands as that path; several land inside it.
            dir: destination.clone(),
            session_cfg: cfg,
            interfaces: chosen,
            links_here,
            movable,
            had: self.inner.lock().await.jobs.get(&id).map(owned::fetched).unwrap_or_default(),
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let task_cancel = cancel.clone();
        let inner_arc = self.inner.clone();
        let events = predownload::EventTap::new(self.events.clone(), self.hidden.clone());
        let store = self.store.clone();
        let me = self.me.clone();
        let id_inner = inner_arc.clone();
        let id_store = store.clone();
        let files_inner = inner_arc.clone();
        let files_store = store.clone();
        let made_inner = inner_arc.clone();
        let made_store = store.clone();
        let progress_inner = inner_arc.clone();
        let progress_events = events.clone();

        // Counted as running: the service's file host is not known before
        // it runs, so a download beside it may share its origin.
        let running = self.running.start(perf_history::Fetching::Unknown, Some(chosen_links));
        let task = tokio::spawn(async move {
            let _running = running;
            let run_started = std::time::Instant::now();
            // Its time counts from now. Its bytes are the service's progress,
            // a resume's included, so they are not claimed (RC2 issue 04).
            if let Some(job) = inner_arc.lock().await.jobs.get_mut(&id) {
                job.begin_run(false);
            }
            let result = debrid_job::run(
                run,
                task_cancel,
                move |remote_id| {
                    // Written to disk before the first poll, and the job
                    // waits for it: a VoltGet that stops in the next second
                    // comes back to the task it created instead of submitting
                    // another.
                    let inner = id_inner.clone();
                    let store = id_store.clone();
                    Box::pin(async move {
                        {
                            let mut guard = inner.lock().await;
                            if let Some(d) = guard.jobs.get_mut(&id).and_then(|job| job.debrid.as_mut()) {
                                d.remote_id = Some(remote_id);
                            }
                        }
                        if let Err(e) = store.save(&inner).await {
                            tracing::error!(error = %e, "could not persist a debrid torrent's remote task");
                        }
                    })
                },
                move |files| {
                    let inner = files_inner.clone();
                    let store = files_store.clone();
                    tokio::spawn(async move {
                        {
                            let mut guard = inner.lock().await;
                            if let Some(job) = guard.jobs.get_mut(&id) {
                                if let Some(d) = job.debrid.as_mut() {
                                    d.files = files;
                                    job.total_bytes = d.selected_bytes();
                                }
                            }
                        }
                        // The file list is the answer to "what is in this",
                        // which a restart should not have to ask again.
                        if let Err(e) = store.save(&inner).await {
                            tracing::error!(error = %e, "could not persist a debrid torrent's file list");
                        }
                    });
                },
                move |made| {
                    // Which files are its own, and where: written down before
                    // the next is fetched.
                    let inner = made_inner.clone();
                    let store = made_store.clone();
                    Box::pin(async move {
                        let planned = made.planned.clone();
                        if let Some(job) = inner.lock().await.jobs.get_mut(&id) {
                            owned::note_fetched(job, made);
                        }
                        match store.save(&inner).await {
                            // The record says it now; its resume state was
                            // the only thing that did (`receipts`).
                            Ok(()) => debrid_job::drop_receipt(&planned).await,
                            Err(e) => tracing::error!(error = %e, "could not record a file a debrid torrent saved"),
                        }
                    })
                },
                move |p| {
                    let mut summary = None;
                    let mut state = DownloadState::Downloading;
                    if let Ok(mut guard) = progress_inner.try_lock() {
                        if let Some(job) = guard.jobs.get_mut(&id) {
                            job.state = state;
                            job.downloaded_bytes = p.downloaded_bytes;
                            job.note_speed(p.speed_bps);
                            if let Some(total) = p.total_bytes {
                                job.total_bytes = Some(total);
                            }
                            if let Some(d) = job.debrid.as_mut() {
                                d.phase = p.phase;
                                d.cached = d.cached || p.cached;
                                d.remote_progress_permille = p.remote_progress_permille;
                                // Which files those bytes went to, so
                                // Properties shows a finished torrent's
                                // files as finished.
                                d.spread(p.downloaded_bytes);
                                summary = Some(d.summary());
                            }
                            state = job.state;
                        }
                    }
                    let eta = match (p.total_bytes, p.speed_bps) {
                        (Some(total), bps) if bps > 0 && total > p.downloaded_bytes => {
                            Some((total - p.downloaded_bytes) / bps)
                        }
                        _ => None,
                    };
                    let _ = progress_events.send(CoreEvent::DownloadProgress(DownloadProgress {
                        id,
                        state,
                        downloaded_bytes: p.downloaded_bytes,
                        total_bytes: p.total_bytes,
                        speed_bps: p.speed_bps,
                        eta_seconds: eta,
                        multi_link_active: false,
                        per_interface: Vec::new(),
                        volt_boost: None,
                        segments: None,
                        retrying: false,
                        torrent: None,
                        debrid: summary,
                        archive: None,
                        scan: None,
                        exports: Vec::new(),
                        source: None,
                        range_map: None,
                        capture: None,
                    }));
                },
            )
            .await;

            let intent = inner_arc.lock().await.running.get(&id).map(|r| r.intent).unwrap_or(StopIntent::RunToCompletion);
            // A task the provider lost or gave up on is not come back to: the
            // next attempt submits afresh (or finds one the user made).
            let forget_remote = matches!(
                &result,
                Err(voltget_debrid::DebridError::RemoteGone | voltget_debrid::DebridError::RemoteFailed(_))
            );
            // A token or subscription problem is the account's, not this
            // download's: Settings says so.
            let account_refused = result.as_ref().err().filter(|e| e.needs_attention()).cloned();
            let (mut state, mut reason, mut failure) = match result {
                Ok(debrid_job::Outcome::Complete) => (DownloadState::Completed, None, None),
                Ok(debrid_job::Outcome::Stopped) => match intent {
                    StopIntent::Cancel => (DownloadState::Cancelled, Some("cancelled by user".to_string()), None),
                    StopIntent::Requeue => (DownloadState::Queued, Some("its queue was stopped".to_string()), None),
                    _ => (DownloadState::Paused, Some("paused by user".to_string()), None),
                },
                Err(e) => {
                    let mapped = debrid::map_error(&e);
                    (DownloadState::Failed, Some(mapped.message.clone()), Some(mapped))
                }
            };
            if state == DownloadState::Completed {
                mark_finished(&inner_arc, id, None).await;
            }
            let mut completed_path = None;
            // A failure that may pass is decided here, in the same update that
            // ends the attempt: a download about to be retried is never seen
            // as Failed, and no failure is announced for it.
            let retry_ctx = me.upgrade().map(|c| c.retry_context());
            let attention = {
                let mut inner = inner_arc.lock().await;
                session_ended(&mut inner, id, &mut state, &mut reason);
                // The account's own refusal is on the account in the same
                // update that ends the download for it: nobody sees the
                // download failed without the reason Settings gives.
                let attention = account_refused
                    .as_ref()
                    .and_then(debrid::account_attention)
                    .filter(|a| debrid::note_attention(&mut inner, *a));
                let retry_policy = inner.settings.retry;
                if let Some(job) = inner.jobs.get_mut(&id) {
                    job.state = state;
                    job.speed_bps = 0;
                    job.end_run(run_started.elapsed());
                    job.retrying = false;
                    job.error = failure.clone();
                    if state == DownloadState::Failed {
                        if let Some((network, timing)) = retry_ctx {
                            if let Some(why) = retry::plan_retry(job, retry_policy, network, timing) {
                                state = DownloadState::Queued;
                                reason = Some(why);
                                failure = None;
                            }
                        }
                    }
                    if let Some(d) = job.debrid.as_mut() {
                        d.remote_progress_permille = None;
                        if forget_remote {
                            d.remote_id = None;
                        }
                        if state == DownloadState::Completed {
                            d.phase = dto::DebridPhase::Complete;
                            // The last progress reading may have been
                            // sampled before the final file finished.
                            if let Some(total) = d.selected_bytes() {
                                d.spread(total);
                            }
                        }
                    }
                    if state == DownloadState::Completed {
                        job.completed_at_unix = Some(unix_now());
                        job.post_pending = true;
                        if let Some(total) = job.total_bytes {
                            job.downloaded_bytes = total;
                        }
                        completed_path = Some(job.destination.clone());
                    }
                    if state != DownloadState::Queued {
                        job.wanted = false;
                    } else if !matches!(job.waiting, Some(WaitReason::Retrying | WaitReason::Offline)) {
                        // Back because its queue stopped. A retry planned
                        // above keeps its own reason: the retry ticker only
                        // starts downloads that say they are retrying.
                        job.waiting = Some(WaitReason::QueueStopped);
                    }
                }
                attention
            };
            let _ = events.send(CoreEvent::DownloadStateChanged { id, state, reason });
            if let Some(path) = completed_path {
                let _ = events.send(CoreEvent::DownloadCompleted {
                    id,
                    path: path.to_string_lossy().into_owned(),
                    sha256: None,
                });
            }
            if let Some(err) = failure {
                let _ = events.send(CoreEvent::DownloadFailed { id, error: err });
            }
            if let Err(e) = store.save(&inner_arc).await {
                tracing::error!(error = %e, "could not persist job state after a debrid torrent finished");
            }
            if let Some(core) = me.upgrade() {
                if let Some(a) = attention {
                    core.attention_noted(a).await;
                }
                // A download that finished may have produced an archive.
                // Looking is cheap and is the same question for every kind
                // of transfer, which is why it is asked here rather than
                // four different ways inside them.
                if state == DownloadState::Completed {
                    core.after_completion(id).await;
                }
                // A failure that may pass is tried again, the same way for
                // every route.
                if state == DownloadState::Failed {
                    core.consider_retry(id).await;
                }
                core.dispatch().await;
            }
        });

        // The limiter its files are fetched under, not another one like it: a
        // limit changed while it ran was shown and did nothing (103).
        let mut inner = self.inner.lock().await;
        limit_as_set_now(&inner, id, &rate);
        inner.running.insert(
            id,
            RunningJob {
                handle: StopHandle::Debrid(cancel),
                task,
                intent: StopIntent::RunToCompletion,
                rate,
                adapters: None,
                fixed: Some(fixed),
                may_write: Default::default(),
            },
        );
        Ok(())
    }

    /// Resolve a download's policy into concrete adapters.
    ///
    /// Every usable, eligible, unmetered adapter is included: multi-link is
    /// how VoltGet downloads, not an option, and the engine then measures
    /// which of them earn work. Metered adapters follow
    /// [`GlobalSettings::metered_networks`]. When metered adapters are all
    /// there is, one of them carries the download whatever the policy says —
    /// the policy is about spending data on *acceleration*, and refusing
    /// outright is what `exclude_metered` is for.
    ///
    /// `accelerate` is false for a single-connection download, which uses one
    /// adapter and so never has a metered one to ask about.
    async fn select_interfaces(&self, policy: &DownloadPolicy, accelerate: bool) -> Selection {
        let (routes, available) = self.routes_and_adapters();
        let metered = quota::metered_names(&available);
        let (defaults, metered_policy, spent) = {
            let inner = self.inner.lock().await;
            (inner.settings.default_interfaces.clone(), inner.settings.metered_networks, quota::spent_adapters(&inner.quotas, &metered))
        };
        if let Some(tunnel) = route_through_tunnel(&available, &defaults, policy, routes) {
            // The way out Windows chose; when the user refuses it (metered
            // refused, or its quota spent) nothing is sent around it either.
            let metered = matches!(tunnel.metered_hint, voltget_core::interfaces::MeteredHint::LikelyMetered);
            let refused = spent.contains(&tunnel.name.to_lowercase())
                || (metered && (defaults.exclude_metered || policy.interfaces.exclude_metered || metered_policy == MeteredPolicy::Never));
            let adapters = if refused { Vec::new() } else { vec![Arc::new(tunnel)] };
            return Selection { adapters, metered_held: false };
        }
        choose_adapters(available, &defaults, metered_policy, &spent, policy, accelerate)
    }

    async fn set_state(&self, id: DownloadId, state: DownloadState, reason: Option<String>) {
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.state = state;
            }
        }
        self.emit(CoreEvent::DownloadStateChanged { id, state, reason });
    }

    async fn fail(&self, id: DownloadId, error: DownloadError) {
        // Decided before anything is announced: a failure that will be
        // retried is a wait, not a failure (see `retry`).
        let (network, timing) = self.retry_context();
        let waiting = {
            let mut inner = self.inner.lock().await;
            let policy = inner.settings.retry;
            match inner.jobs.get_mut(&id) {
                // Round 97 (E1): paused or cancelled while its start was still being set
                // up (before a session was registered, `pause`/`cancel` set the state
                // themselves). A start that then fails leaves the user's decision as it
                // is: no Failed, no retry that would start it again by itself.
                Some(job) if !job.wanted && matches!(job.state, DownloadState::Paused | DownloadState::Cancelled) => {
                    tracing::debug!(%id, error = %error.message, "a start that failed after the user stopped it");
                    return;
                }
                Some(job) => {
                    job.state = DownloadState::Failed;
                    job.error = Some(error.clone());
                    job.speed_bps = 0;
                    job.wanted = false;
                    retry::plan_retry(job, policy, network, timing)
                }
                None => None,
            }
        };
        match waiting {
            Some(reason) => {
                self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Queued, reason: Some(reason) });
            }
            None => {
                self.emit(CoreEvent::DownloadStateChanged {
                    id,
                    state: DownloadState::Failed,
                    reason: Some(error.message.clone()),
                });
                self.emit(CoreEvent::DownloadFailed { id, error });
            }
        }
        let _ = self.persist().await;
    }

    async fn discard_partial(&self, id: DownloadId) {
        let dest = {
            let inner = self.inner.lock().await;
            inner.jobs.get(&id).map(|j| (j.destination.clone(), j.staging.clone()))
        };
        if let Some((dest, payload)) = dest {
            // The part file and resume state, staged or beside it, and never
            // the file with the final name.
            staging::discard(&self.config.state_dir, id, payload.as_deref(), &dest).await;
            for dir in media_dirs(&self.config.state_dir, payload.as_deref(), &dest) {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
        }
    }

    /// Where this start keeps the download's unfinished data (see
    /// `staging`): the recorded staging folder; else an interrupted move
    /// finished or undone; else an earlier build's partial moved there;
    /// else a staging folder chosen now. Beside the destination when none
    /// can be had, which loses nothing. The chosen payload is recorded
    /// before the old resume files are removed.
    async fn staging_for_start(&self, id: DownloadId, destination: &Path) -> voltget_core::storage::Staging {
        let state = self.config.state_dir.clone();
        // A recorded folder is used again only as a new one would be
        // (audit run 3, F15): one that fails is forgotten here and the
        // download goes on below as if it had never had one.
        if let Some(payload) = self.recorded_payload(id, destination).await {
            // A move whose record was saved but whose clean-up was not.
            staging::finish_migration(&state, id);
            return staging::of(&state, id, Some(&payload));
        }
        let (st, dest) = (state.clone(), destination.to_path_buf());
        let chosen = tokio::task::spawn_blocking(move || {
            if let Some(p) = staging::recover(&st, id) {
                return Some((p, true));
            }
            if staging::unresolved(&st, id) {
                return None;
            }
            if staging::has_legacy(&dest) {
                return match staging::migrate(&st, id, &dest) {
                    staging::Migrated::To(p) => Some((p, true)),
                    staging::Migrated::Kept => None,
                };
            }
            staging::choose(&st, &dest, id).map(|p| (p, false))
        })
        .await
        .ok()
        .flatten();
        let Some((payload, migrated)) = chosen else { return voltget_core::storage::Staging::Beside };
        let mut url = String::new();
        if let Some(job) = self.inner.lock().await.jobs.get_mut(&id) {
            job.staging = Some(payload.clone());
            url = job.request.url.clone();
        }
        match self.persist().await {
            Ok(()) if migrated => staging::finish_migration(&state, id),
            Ok(()) => staging::drop_leftover(destination, &url).await,
            // Not saved: the old resume files stay, and the intent with
            // them, so the next start finishes the move from what is on disk.
            Err(e) => tracing::warn!(id = %id, error = %e, "could not record where the download is staged"),
        }
        staging::of(&state, id, Some(&payload))
    }

    /// The download's recorded staging payload, if its folder may be used
    /// again (`staging::check_recorded`; audit run 3, F15). Every reuse of
    /// a saved path goes through here: a start or resume, a pre-download,
    /// a media download's segment folder.
    ///
    /// - Good, or its drive is away (the start then fails as it always
    ///   did, and the record waits for the drive): the payload.
    /// - Its last folder had to be closed: what it held for the download is
    ///   thrown away by name (`staging::distrust`) and it starts over there.
    /// - Refused (another user's folder, a junction, a folder others can
    ///   rename things out of, or a record naming no folder of ours):
    ///   nothing in it is read, written, changed or removed. The record
    ///   forgets it and the resume state in the data folder is cleared, so
    ///   no byte of it is trusted; `None`, and the caller chooses a folder
    ///   now, checked as any new one (or keeps the download beside its
    ///   file).
    async fn recorded_payload(&self, id: DownloadId, destination: &Path) -> Option<PathBuf> {
        let payload = self.inner.lock().await.jobs.get(&id).and_then(|j| j.staging.clone())?;
        let st = self.config.state_dir.clone();
        if tokio::task::spawn_blocking(move || staging::taken_in_place(&st, id)).await.unwrap_or(true) {
            // An earlier build had saved where it staged the download, and
            // what it put there may be a person's own file (A-02): it is put
            // back (`staging::recover`), and the download starts over.
            self.forget_staging(id, &payload, destination).await;
            return None;
        }
        let (st, p, dest) = (self.config.state_dir.clone(), payload.clone(), destination.to_path_buf());
        let found = tokio::task::spawn_blocking(move || match staging::check_recorded(&st, &p) {
            staging::Recorded::Closed if !staging::distrust(&st, id, &p, &dest) => {
                staging::Recorded::Refused("its last folder was open to other users, and what it holds could not be removed".into())
            }
            found => found,
        })
        .await
        .unwrap_or_else(|e| staging::Recorded::Refused(format!("the check did not finish: {e}")));
        match found {
            staging::Recorded::Good | staging::Recorded::Away => Some(payload),
            staging::Recorded::Closed => {
                tracing::warn!(id = %id, payload = %payload.display(), "the download's staging folder was open to other users; it is closed now, and the download starts over in it");
                Some(payload)
            }
            staging::Recorded::Refused(why) => {
                tracing::warn!(id = %id, payload = %payload.display(), reason = %why, "the download's staging folder is not a private folder of this user any more; nothing in it is used or touched, and the download starts over elsewhere");
                self.forget_staging(id, &payload, destination).await;
                None
            }
        }
    }

    /// A recorded staging folder that failed its check: the record no
    /// longer names it, and the resume state (in the data folder) that
    /// described its bytes goes. Nothing at the recorded path is touched.
    async fn forget_staging(&self, id: DownloadId, payload: &Path, destination: &Path) {
        let _ = staging::of(&self.config.state_dir, id, Some(payload)).resume_store(destination).clear().await;
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                if job.staging.as_deref() == Some(payload) {
                    job.staging = None;
                }
            }
        }
        if let Err(e) = self.persist().await {
            tracing::warn!(id = %id, error = %e, "could not record that the download's staging folder is forgotten; it is checked again at its next start");
        }
    }

    /// At start, before anything runs: finish or undo moves a crash
    /// interrupted, move every earlier build's unfinished download out of
    /// its folder (a rename each, on its own volume), and remove staged data
    /// no download owns. A download that cannot be moved stays beside its
    /// file and resumes from there. Torrents, media and debrid-torrent jobs
    /// keep their own layouts.
    /// Folders on a network folder that did not answer wait for a later start.
    async fn reclaim_extraction_staging(&self, silent: &std::collections::HashSet<PathBuf>) {
        let homes: Vec<(PathBuf, String)> = {
            let inner = self.inner.lock().await;
            inner.jobs.values().flat_map(|j| archive_job::staging_homes(j.archive.as_ref())).filter(|(home, _)| !far_disk::on_any(silent, home)).collect()
        };
        if homes.is_empty() {
            return;
        }
        let removed = tokio::task::spawn_blocking(move || archive_job::reclaim_orphaned_staging(&homes)).await.unwrap_or_default();
        if !removed.is_empty() {
            tracing::info!(count = removed.len(), "removed what extractions ended mid-way had left beside their archives");
        }
    }

    ///
    /// An earlier build's partial on a network folder that did not answer
    /// (`silent`) is looked for when its download starts instead.
    async fn tidy_staging(&self, silent: &std::collections::HashSet<PathBuf>) {
        let state = self.config.state_dir.clone();
        // Every staging folder a download recorded is checked again before
        // anything runs (F15): one that fails is forgotten now, so nothing
        // (a resume, Show in folder, a sweep) goes into it, and a legacy
        // folder of the user's is closed. First, so that the folders checked
        // below are the ones that are still recorded.
        let recorded: Vec<(DownloadId, PathBuf)> = {
            let inner = self.inner.lock().await;
            inner
                .jobs
                .values()
                .filter(|j| j.staging.is_some() && !j.superseded && !matches!(j.state, DownloadState::Completed | DownloadState::Cancelled))
                .map(|j| (j.id, j.destination.clone()))
                .collect()
        };
        for (id, destination) in recorded {
            self.recorded_payload(id, &destination).await;
        }
        type Ids = std::collections::HashSet<u64>;
        let (candidates, live, finished): (Vec<(DownloadId, PathBuf)>, Ids, Ids) = {
            let inner = self.inner.lock().await;
            let candidates = inner
                .jobs
                .values()
                .filter(|j| j.staging.is_none() && j.torrent.is_none() && j.request.media.is_none() && j.debrid.is_none())
                .filter(|j| !matches!(j.state, DownloadState::Completed | DownloadState::Cancelled))
                .filter(|j| !far_disk::on_any(silent, &j.destination))
                .map(|j| (j.id, j.destination.clone()))
                .collect();
            let finished = inner.jobs.values().filter(|j| j.state == DownloadState::Completed && !j.superseded).map(|j| j.id.0).collect();
            (candidates, inner.jobs.keys().map(|k| k.0).collect(), finished)
        };
        let st = state.clone();
        let started = std::time::Instant::now();
        let Ok((moved, swept)) = tokio::task::spawn_blocking(move || {
            // Staging folders an earlier build left open to other users are
            // closed before anything is resumed from them.
            #[cfg(any(windows, target_os = "linux", target_os = "android"))]
            for dir in staging::secure_known_roots(&st) {
                tracing::warn!(dir = %dir.display(), "a recorded staging folder is not a private folder of this user any more; no new download will use it");
            }
            let mut moved = Vec::new();
            for (id, dest) in candidates {
                if let Some(p) = staging::recover(&st, id) {
                    moved.push((id, p));
                } else if staging::has_legacy(&dest) {
                    if let staging::Migrated::To(p) = staging::migrate(&st, id, &dest) {
                        moved.push((id, p));
                    }
                }
            }
            (moved, staging::sweep_orphans(&st, &live, &finished))
        })
        .await
        else {
            return;
        };
        if swept > 0 {
            tracing::info!(swept, "removed staged data no download owns");
        }
        if moved.is_empty() {
            return;
        }
        {
            let mut inner = self.inner.lock().await;
            for (id, p) in &moved {
                if let Some(job) = inner.jobs.get_mut(id) {
                    job.staging = Some(p.clone());
                }
            }
        }
        match self.persist().await {
            Ok(()) => {
                for (id, _) in &moved {
                    staging::finish_migration(&state, *id);
                }
                tracing::info!(count = moved.len(), millis = started.elapsed().as_millis() as u64, "moved unfinished downloads out of their folders");
            }
            Err(e) => tracing::warn!(error = %e, "could not record staged downloads; the moves finish at their next start"),
        }
    }

    /// Where a download's unfinished data is now: its staged payload, or the
    /// part file beside its destination. The file need not exist.
    pub async fn partial_file(&self, id: DownloadId) -> Option<PathBuf> {
        let (destination, staging) = self.staging_of(id).await?;
        Some(staging.part_path(&destination))
    }

    /// The files a download's resume state is kept in (manifest, backup,
    /// written journal, and their temporary copies), wherever it is kept.
    pub async fn resume_state_files(&self, id: DownloadId) -> Vec<PathBuf> {
        match self.staging_of(id).await {
            Some((destination, staging)) => staging.resume_store(&destination).written_paths().iter().map(|p| p.to_path_buf()).collect(),
            None => Vec::new(),
        }
    }

    /// Where a media download's segments wait: an earlier build's folder
    /// beside the output while it exists (its segments are reused), else
    /// `<id>.media` in the download's staging folder, chosen and recorded
    /// like a file download's payload.
    async fn media_parts_for(&self, id: DownloadId, destination: &Path) -> PathBuf {
        let legacy = media_parts_dir(destination);
        if tokio::fs::try_exists(&legacy).await.unwrap_or(false) {
            return legacy;
        }
        // Checked again as any recorded folder is (F15).
        let recorded = self.recorded_payload(id, destination).await;
        let payload = match recorded {
            Some(p) => Some(p),
            None => {
                let (st, dest) = (self.config.state_dir.clone(), destination.to_path_buf());
                let chosen = tokio::task::spawn_blocking(move || staging::choose(&st, &dest, id)).await.ok().flatten();
                if let Some(p) = &chosen {
                    if let Some(job) = self.inner.lock().await.jobs.get_mut(&id) {
                        job.staging = Some(p.clone());
                    }
                    let _ = self.persist().await;
                }
                chosen
            }
        };
        payload.map(|p| staging::media_dir(&p)).unwrap_or(legacy)
    }

    /// A download's staging as its record says.
    pub(crate) async fn staging_of(&self, id: DownloadId) -> Option<(PathBuf, voltget_core::storage::Staging)> {
        let inner = self.inner.lock().await;
        let job = inner.jobs.get(&id)?;
        Some((job.destination.clone(), staging::of(&self.config.state_dir, id, job.staging.as_deref())))
    }

    /// The settings' secrets that an earlier VoltGet sealed before each
    /// purpose had its own protection (LEAK-D5), sealed again for their
    /// purpose, once, at start. A download's own are sealed again whenever its
    /// record is next written. Whether the store needs writing.
    async fn reseal_legacy_secrets(&self) -> bool {
        use secret::{reseal, Purpose};
        let mut inner = self.inner.lock().await;
        let inner = &mut *inner;
        let mut changed = false;
        if let Some(s) = inner.proxy_secret.as_mut() {
            changed |= reseal(Purpose::ProxyPassword, s);
        }
        if let Some(s) = inner.debrid.secret.as_mut() {
            changed |= reseal(Purpose::DebridToken, s);
        }
        for l in &mut inner.site_logins {
            changed |= reseal(Purpose::SiteLogin, &mut l.sealed_password);
        }
        for f in &mut inner.rss.feeds {
            if let Some(s) = f.sealed_url.as_mut() {
                changed |= reseal(Purpose::FeedAddress, s);
            }
        }
        let mut cloud = false;
        for s in inner.cloud_secrets.values_mut() {
            cloud |= reseal(Purpose::CloudCredentials, s);
        }
        if cloud {
            keep_pre_migration_copy(&cloud::secrets_path(&self.config.state_dir), "sealed-before-1.0");
            if let Err(e) = cloud::save_secrets(&self.config.state_dir, &inner.cloud_secrets) {
                tracing::warn!(error = %e, "cloud credentials sealed again could not be saved; they are sealed again at the next start");
            }
        }
        changed
    }

    async fn persist(&self) -> ApiResult<()> {
        self.store.save(&self.inner).await
    }

    async fn load_state(dir: &Path, resume_interrupted: bool) -> ApiResult<Loaded> {
        let path = dir.join(STATE_FILE);
        sweep_stale_temps(dir, std::time::SystemTime::now());
        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            // No store is a first start, or one the user removed: the
            // previous save is not brought back over that.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Loaded::default()),
            Err(e) => return Err(CoreApiError::Store(e.to_string())),
        };
        let (mut persisted, recovery, highest_id) = read_store(&path, &bytes, Some(&state_backup(dir)));
        // Scanning is opt-in: a stored "on" the user never chose is the old
        // default, not a preference (`ScanSettings::enabled_chosen`).
        if !persisted.settings.scan.enabled_chosen {
            persisted.settings.scan.enabled = false;
        }
        // A store that is here is an earlier start's, so what it holds for
        // downloading while Add Download is open stands: the new-install
        // default (`predownload_first_run_default`) is for a first start
        // only. RC2 kept a user's "off" without the marker, and the shell
        // asks for the default whenever its own preferences lack a language
        // (audit run 5).
        persisted.settings.predownload_chosen = true;
        let migrating_from = (persisted.contract_version < CONTRACT_VERSION).then_some(persisted.contract_version);

        let mut jobs: BTreeMap<DownloadId, JobRecord> = persisted
            .jobs
            .into_iter()
            .map(|j| (j.id, j))
            .collect();
        for job in jobs.values_mut() {
            // A cookie still in plaintext comes from a store written before
            // sealing existed; the next save seals it.
            //
            // A sealed secret that cannot be opened because no key is
            // available now (a locked keyring) is kept sealed, written back
            // unchanged and opened again when the download starts (L4); one
            // that does not open is dropped, as before.
            let opened = open_job_secrets(job.sealed_cookie.as_deref(), job.sealed_secrets.as_deref(), job.sealed_torrent.as_deref(), &secret::open);
            // A torrent's addresses with a secret: opened, kept sealed, or
            // the job asks for its link again. Never run without them (fail
            // closed).
            let mut lost = std::mem::take(&mut job.torrent_secrets_not_kept);
            lost |= apply_job_secrets(job, opened);
            if lost {
                tracing::warn!(id = %job.id, "a torrent's address with a secret could not be unsealed; it needs its link again");
                torrent_secrets::mark_lost(job, unix_now());
            }
        }
        let scan_extracted = persisted.settings.scan.enabled && persisted.settings.scan.scan_extracted;
        // Nothing is running yet; a job recorded as active was interrupted by
        // the previous process exiting, and its progress is on disk. Waiting
        // to run again is for an embedder whose process the system ends
        // (`CoreConfig::resume_interrupted`); it resumes as by hand.
        for job in jobs.values_mut() {
            let active = job.state.is_active();
            let finished = job.state == DownloadState::Completed;
            if let Some(t) = job.torrent.as_mut().filter(|t| active || (t.moving.is_some() && !finished)) {
                t.cut_off = true;
            }
            if active {
                job.state = if resume_interrupted { DownloadState::Queued } else { DownloadState::Paused };
                job.speed_bps = 0;
                job.wanted = resume_interrupted;
            }
            // Only a download that can still start may be waiting to.
            if !matches!(job.state, DownloadState::Queued) || job.hold.is_some() {
                job.wanted = false;
            }
            // A retry that was scheduled is still scheduled: the wait is not
            // written down, the retry is, and the ticker takes it from here.
            match (job.state, job.retry) {
                (DownloadState::Queued, Some(r)) => {
                    job.waiting = Some(r.reason());
                    job.wanted = false;
                }
                _ => job.retry = None,
            }
            // An extraction that was running when the process ended did not
            // finish, and nothing of it reached the user's folder. It is
            // not restarted here: starting a possibly-destructive operation
            // unasked, on every start, is how a crash becomes a loop.
            if let Some(archive) = job.archive.as_mut() {
                // An extraction that had moved its files into place before
                // the process ended is complete; what came out is still to
                // be scanned, as `mark_extracted_scan` would have made due.
                if archive.recover() && scan_extracted {
                    if let Some(scan) = job.scan.as_mut() {
                        if scan.extracted.is_none() {
                            scan.extracted = Some(ScanState::Interrupted);
                        }
                    }
                }
            }
            // A scan that was waiting or running did not finish, and is not
            // a clean one. It is queued again once the Core is up.
            if let Some(scan) = job.scan.as_mut() {
                scan.recover();
            }
            // An export that was running goes on from its session.
            for export in job.exports.iter_mut() {
                export.recover();
            }
        }

        // Queues, schedule and categories come from disk and are repaired
        // rather than trusted.
        let ids: std::collections::BTreeSet<DownloadId> = jobs.keys().copied().collect();
        let queues = persisted.queues.unwrap_or_default().repaired(&ids);
        let schedule = persisted
            .schedule
            .unwrap_or_default()
            .repaired(|q| queues.get(q).is_some(), unix_now() as i64);
        let categories = persisted.categories.map(|c| c.repaired()).unwrap_or_default();
        let quotas = persisted.quotas.unwrap_or_default().repaired(|q| queues.get(q).is_some());
        let watches = persisted.watches.unwrap_or_default().repaired(|q| queues.get(q).is_some());
        let rss = persisted.rss.unwrap_or_default().repaired();
        let rules = persisted.rules.unwrap_or_default().repaired();
        let organization = persisted.organization.unwrap_or_default().repaired();
        let now = unix_now();
        for job in jobs.values_mut() {
            if let Some(s) = job.sources.take() {
                job.sources = Some(s.repaired(&job.request.url, now));
            }
        }
        for job in jobs.values_mut() {
            job.queue = queues.queue_of(job.id).unwrap_or_default();
            if categories.get(&job.category).is_none() {
                let name = job.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                job.category = categories.detect(&name, None).to_string();
            }
        }
        let mut settings = persisted.settings;
        settings.global_limit_bps = voltget_core::limiter::validate_limit(settings.global_limit_bps).ok().flatten();
        settings.global_upload_limit_bps = voltget_core::limiter::validate_limit(settings.global_upload_limit_bps).ok().flatten();
        settings.max_connections_per_download = settings.max_connections_per_download.filter(|c| (1..=64).contains(c));
        settings.server_limits = hosts::repaired_server_limits(std::mem::take(&mut settings.server_limits));
        // Before contract 3 the only metered control was `exclude_metered`.
        // Someone who set it wanted metered links kept out; `Never` is that.
        if settings.default_interfaces.exclude_metered {
            settings.metered_networks = MeteredPolicy::Never;
        }
        let proxy_secret = persisted.proxy_secret;
        if settings.proxy.is_some() && power::validate_proxy_settings(settings.proxy.as_ref()).is_err() {
            settings.proxy = None;
        }
        // A kept "Connect directly to" list is only for a time with no proxy
        // (GUI-078), and only one a proxy could take.
        if settings.proxy.is_some() || power::validate_proxy_bypass(&settings.proxy_bypass_kept).is_err() {
            settings.proxy_bypass_kept.clear();
        }
        // An account whose token did not survive is not connected: saying so
        // is better than offering a Verify button that can only fail.
        let debrid_secret = persisted.debrid_secret;
        if debrid_secret.is_none() {
            settings.debrid = None;
        }
        Ok(Loaded {
            recovery,
            migrating_from,
            highest_id,
            jobs,
            settings,
            queues,
            schedule,
            categories,
            proxy_secret,
            debrid_secret,
            site_logins: persisted.site_logins,
            extras: persisted.extras,
            quotas,
            watches,
            rss,
            rules,
            organization,
        })
    }
}

/// Before this build first writes over a file an older VoltGet wrote, the
/// file as it was, byte for byte: `<file>.before-migration-<what>-<unix
/// time>.bak` beside it, synced. Once per `what`: a start that finds one
/// already there (an earlier start was interrupted before it wrote) keeps
/// that one. A copy that cannot be made is logged; the migration goes on, as
/// every later save would write the same anyway.
fn keep_pre_migration_copy(path: &Path, what: &str) -> Option<PathBuf> {
    use std::io::Write;
    let dir = path.parent()?;
    let prefix = format!("{}.before-migration-{what}-", path.file_name()?.to_string_lossy());
    if std::fs::read_dir(dir).ok()?.flatten().any(|e| e.file_name().to_string_lossy().starts_with(&prefix)) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let copy = dir.join(format!("{prefix}{}.bak", unix_now()));
    let made = (|| {
        let mut f = std::fs::File::create(&copy)?;
        f.write_all(&bytes)?;
        f.sync_all()
    })();
    match made {
        Ok(()) => {
            tracing::info!(copy = %copy.display(), "kept the file as an older VoltGet left it, before migrating it");
            Some(copy)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&copy);
            tracing::error!(error = %e, file = %path.display(), "could not keep a copy before migrating");
            None
        }
    }
}

/// Read the job store part by part. See `recovery`.
///
/// A store written by a newer VoltGet is read as far as this build
/// understands it — the old refusal left VoltGet unable to start at all after
/// a downgrade — and, like a damaged one, it is copied aside before this
/// build writes its own version over it, so nothing the newer build knew is
/// lost. The copy is made once per problem, not on every start.
///
/// `previous` is where the store's previous save is (`voltget-jobs.json.bak`,
/// kept by every save; ENG-066), read only when something here cannot be.
/// What cannot be read is taken from it: the whole store when it does not
/// read at all, and otherwise each download that would be set aside, when
/// the previous save has it readable. Either is reported, with a copy of the
/// store as it was.
fn read_store(path: &Path, bytes: &[u8], previous: Option<&Path>) -> (PersistedState, Option<StoreRecovery>, u64) {
    let mut notes = Vec::new();
    let mut report = StoreRecovery::default();
    let keep_copy = |why: &str, report: &mut StoreRecovery| {
        let copy = path.with_file_name(format!("{STATE_FILE}.{why}-{}.bak", unix_now()));
        match std::fs::write(&copy, bytes) {
            Ok(()) => report.backup = Some(copy.to_string_lossy().into_owned()),
            Err(e) => tracing::error!(error = %e, "could not keep a copy of the job store"),
        }
    };
    let as_object = |bytes: &[u8]| match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(v) if v.is_object() => Ok(v),
        other => Err(other.err().map(|e| e.to_string()).unwrap_or_else(|| "not a JSON object".into())),
    };
    let root: serde_json::Value = match as_object(bytes) {
        Ok(v) => v,
        Err(why) => {
            report.notes.push(format!("the job store could not be read: {why}"));
            keep_copy("unreadable", &mut report);
            if let Some(earlier) = previous.and_then(|p| std::fs::read(p).ok()).filter(|p| as_object(p).is_ok()) {
                tracing::error!(error = %why, "the job store could not be read; restored from its previous save");
                let (persisted, repaired, highest) = read_store(path, &earlier, None);
                report.restored_from_previous_save = true;
                report.notes.push("restored from the store's previous save".into());
                if let Some(r) = repaired {
                    report.newer_contract = r.newer_contract;
                    report.unreadable_downloads = r.unreadable_downloads;
                    report.notes.extend(r.notes);
                }
                return (persisted, Some(report), highest);
            }
            tracing::error!(error = %why, "the job store could not be read at all; starting empty");
            report.unreadable_store = true;
            return (PersistedState::empty(), Some(report), 0);
        }
    };
    // The previous save's downloads, by id, for any this one cannot read:
    // read the first time one cannot be.
    let mut earlier_jobs: Option<BTreeMap<u64, serde_json::Value>> = None;
    let mut earlier = |id: u64| -> Option<serde_json::Value> {
        earlier_jobs
            .get_or_insert_with(|| {
                previous
                    .and_then(|p| std::fs::read(p).ok())
                    .and_then(|b| as_object(&b).ok())
                    .and_then(|v| v.get("jobs").and_then(|j| j.as_array()).cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|j| Some((j.get("id")?.as_u64()?, j)))
                    .collect()
            })
            .get(&id)
            .cloned()
    };
    let version = root.get("contract_version").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    if version > CONTRACT_VERSION {
        report.newer_contract = Some(version);
        notes.push(format!("written by a newer VoltGet (contract {version}; this build reads {CONTRACT_VERSION})"));
    }

    const JOB_REPAIRS: &[recovery::Repair] = &[("state", || serde_json::json!("paused"))];
    // What this build does not read is kept only from a store at least as
    // new as it: those are fields a later build added. In an older store they
    // are fields this build removed on purpose, and are let go.
    let keep_unknown = version >= CONTRACT_VERSION;
    let unknown = |t: fn(Option<&serde_json::Value>) -> serde_json::Map<String, serde_json::Value>, v: Option<&serde_json::Value>| {
        if keep_unknown { t(v) } else { Default::default() }
    };
    let mut jobs = Vec::new();
    let mut highest = 0u64;
    for raw in root.get("jobs").and_then(|j| j.as_array()).cloned().unwrap_or_default() {
        let id = raw.get("id").and_then(|v| v.as_u64());
        highest = highest.max(id.unwrap_or(0));
        let mut job_notes = Vec::new();
        let extra = unknown(recovery::unknown_fields::<JobRecord>, Some(&raw));
        match recovery::record::<JobRecord>(raw, JOB_REPAIRS, &mut job_notes) {
            Ok(mut job) => {
                job.unknown = extra;
                notes.extend(job_notes.into_iter().map(|n| format!("download {}: {n}", job.id)));
                jobs.push(job);
            }
            Err(why) => {
                let restored = id.and_then(&mut earlier).and_then(|raw| {
                    let extra = unknown(recovery::unknown_fields::<JobRecord>, Some(&raw));
                    let mut ignored = Vec::new();
                    let mut job = recovery::record::<JobRecord>(raw, JOB_REPAIRS, &mut ignored).ok()?;
                    job.unknown = extra;
                    Some(job)
                });
                match restored {
                    Some(job) => {
                        report.restored_from_previous_save = true;
                        notes.push(format!("download {}: could not be read and was restored from the previous save: {why}", job.id));
                        jobs.push(job);
                    }
                    None => {
                        report.unreadable_downloads += 1;
                        notes.push(format!("download {}: could not be read and was set aside: {why}", id.map_or("?".into(), |i| i.to_string())));
                    }
                }
            }
        }
    }
    let settings: GlobalSettings = recovery::lenient(root.get("settings"), "settings", &mut notes);
    let queues = root.get("queues").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "queues", &mut notes));
    let schedule = root.get("schedule").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "schedule", &mut notes));
    let categories = root.get("categories").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "categories", &mut notes));
    let quotas = root.get("quotas").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "quotas", &mut notes));
    let watches = root.get("watches").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "watches", &mut notes));
    let rss = root.get("rss").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "rss", &mut notes));
    let rules = root.get("rules").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "rules", &mut notes));
    let organization = root.get("organization").filter(|v| !v.is_null()).map(|v| recovery::lenient(Some(v), "organization", &mut notes));
    let secret = |k: &str| root.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let persisted = PersistedState {
        contract_version: version,
        jobs,
        settings,
        queues,
        schedule,
        categories,
        proxy_secret: secret("proxy_secret"),
        debrid_secret: secret("debrid_secret"),
        quotas,
        watches,
        rss,
        rules,
        organization,
        extras: StoreExtras {
            top: unknown(recovery::unknown_fields::<PersistedState>, Some(&root)),
            settings: unknown(recovery::unknown_fields::<GlobalSettings>, root.get("settings")),
        },
        site_logins: root
            .get("site_logins")
            .filter(|v| !v.is_null())
            .map(|v| {
                serde_json::from_value(v.clone()).unwrap_or_else(|e| {
                    notes.push(format!("saved site logins could not be read: {e}"));
                    Vec::new()
                })
            })
            .unwrap_or_default(),
    };
    if notes.is_empty() {
        return (persisted, None, highest);
    }
    for n in &notes {
        tracing::warn!(note = %n, "job store recovery");
    }
    report.notes = notes;
    let why = if report.newer_contract.is_some() { format!("from-contract-{version}") } else { "recovered".to_string() };
    keep_copy(&why, &mut report);
    (persisted, Some(report), highest)
}

impl PersistedState {
    fn empty() -> Self {
        PersistedState {
            contract_version: CONTRACT_VERSION,
            jobs: Vec::new(),
            settings: GlobalSettings::default(),
            queues: None,
            schedule: None,
            categories: None,
            proxy_secret: None,
            debrid_secret: None,
            site_logins: Vec::new(),
            quotas: None,
            watches: None,
            rss: None,
            rules: None,
            organization: None,
            extras: StoreExtras::default(),
        }
    }
}

/// Resolve a download's policy into concrete adapters, from what is
/// available now; see `CoreState::select_interfaces`. `spent` are adapters
/// whose data quota is used up (names, lower case): they are left out like
/// an excluded one, so a download that has another carries on over it.
/// Which interface numbers now belong to an adapter last seen under
/// another (old -> new), by the adapter's name; `known` learns the numbers
/// seen for the first time (O-NET-D3a). A number whose adapter is gone keeps
/// that adapter's name, even when another adapter takes the number over, so
/// its rules follow the adapter when it comes back; until then they hold the
/// newcomer too (an exclusion errs towards excluding).
fn follow_renumbered(known: &mut std::collections::BTreeMap<u32, String>, listed: &[NetInterface]) -> std::collections::BTreeMap<u32, u32> {
    let mut moved = std::collections::BTreeMap::new();
    for (number, name) in known.iter() {
        if listed.iter().any(|i| i.id.if_index == *number && i.name == *name) {
            continue;
        }
        if let Some(now) = listed.iter().find(|i| i.name == *name && i.id.if_index != *number) {
            moved.insert(*number, now.id.if_index);
        }
    }
    let names: Vec<(u32, String)> = moved.iter().filter_map(|(old, new)| known.get(old).map(|n| (*new, n.clone()))).collect();
    for old in moved.keys() {
        known.remove(old);
    }
    for (new, name) in names {
        known.insert(new, name);
    }
    for i in listed {
        known.entry(i.id.if_index).or_insert_with(|| i.name.clone());
    }
    moved
}

/// The adapters the user has ruled out for a download with `policy`: the
/// global and the download's own exclusions, every other adapter when it is
/// pinned to one or limited to a list, and metered adapters when those are
/// refused outright. Only explicit decisions: an adapter that is merely not
/// chosen by default (a VPN, a virtual adapter) is not ruled out.
fn ruled_out_adapters<'a>(listed: &'a [NetInterface], defaults: &InterfacePolicy, policy: &DownloadPolicy) -> Vec<&'a NetInterface> {
    let explicit = !policy.interfaces.allowed.is_empty();
    let effective = if explicit { &policy.interfaces } else { defaults };
    let refuse_metered = effective.exclude_metered || policy.interfaces.exclude_metered;
    listed
        .iter()
        .filter(|i| {
            let id = i.id.if_index;
            defaults.excluded.contains(&id)
                || policy.interfaces.excluded.contains(&id)
                || policy.interfaces.pinned.is_some_and(|p| p != id)
                || (explicit && !policy.interfaces.allowed.contains(&id))
                || (refuse_metered && matches!(i.metered_hint, voltget_core::interfaces::MeteredHint::LikelyMetered))
        })
        .collect()
}

/// The adapters a torrent runs over on the adapter-bound (Multi-WAN)
/// session, or `None` when it runs the usual way, on Windows' route:
/// * Torrent Multi-WAN is on and the download's adapter policy (exclusions,
///   pinning, metered networks, spent quotas) allows two or more adapters
///   with an IPv4 address: all of them;
/// * Windows would carry it over an adapter that policy rules out, and the
///   policy allows another: bound to the one it allows (all it allows with
///   Torrent Multi-WAN on). The standard session's outgoing connections
///   follow Windows' route, so before Program 06 such a torrent waited for
///   ever: a user who chose Wi-Fi while Ethernet held the default route could
///   not download at all.
///
/// Never through a SOCKS5 proxy (one path: the proxy, reached over Windows'
/// route), never on a build without libtorrent; none allowed is `None`, and
/// the torrent waits for its route ([`WaitReason::ExcludedRoute`]).
pub(crate) fn multi_wan_adapters(
    settings: &GlobalSettings,
    listed: Vec<NetInterface>,
    spent: &std::collections::BTreeSet<String>,
    policy: &DownloadPolicy,
    routes: voltget_core::interfaces::DefaultRoutes,
) -> Option<Vec<std::net::IpAddr>> {
    if !TorrentEngine::multi_wan_available() {
        return None;
    }
    if settings.proxy.as_ref().is_some_and(|p| p.kind == ProxyKind::Socks5) {
        return None;
    }
    // SEC-06 for torrents (audit run 3): a VPN holding Windows' route, and
    // no adapters chosen for this download, means the torrent goes the way
    // Windows routes it (the standard session, which then listens on the
    // tunnel only), never bound to the physical cards outside the tunnel.
    if route_through_tunnel(&listed, &settings.default_interfaces, policy, routes).is_some() {
        return None;
    }
    let route_ruled_out = torrent_route_ruled_out(&listed, settings, policy, routes).is_some();
    let chosen = bound_ipv4(settings, listed, spent, policy);
    if settings.torrent_multi_wan && chosen.len() >= 2 {
        return Some(chosen);
    }
    (route_ruled_out && !chosen.is_empty()).then_some(chosen)
}

/// What the adapter-bound session may use for a torrent on it: every adapter
/// its policy allows with Torrent Multi-WAN on (a link lost leaves the
/// others), the first of them with it off (bound for its route, never spread
/// over several).
fn bound_ipv4(
    settings: &GlobalSettings,
    listed: Vec<NetInterface>,
    spent: &std::collections::BTreeSet<String>,
    policy: &DownloadPolicy,
) -> Vec<std::net::IpAddr> {
    let allowed = allowed_ipv4(settings, listed, spent, policy);
    if settings.torrent_multi_wan {
        allowed
    } else {
        allowed.into_iter().take(1).collect()
    }
}

/// Every adapter the policy allows a multi-link transfer, by its IPv4
/// address: what a Multi-WAN torrent may use now (possibly one, or none).
fn allowed_ipv4(
    settings: &GlobalSettings,
    listed: Vec<NetInterface>,
    spent: &std::collections::BTreeSet<String>,
    policy: &DownloadPolicy,
) -> Vec<std::net::IpAddr> {
    choose_adapters(listed, &settings.default_interfaces, settings.metered_networks, spent, policy, true)
        .adapters
        .iter()
        .filter_map(|i| i.ipv4.first().map(|a| std::net::IpAddr::V4(*a)))
        .collect()
}

/// The addresses the standard torrent session may listen on under the
/// user's own adapter rules, for no download in particular: `None` when the
/// rules rule nothing out (every adapter), else those of the usable adapters
/// neither ruled out nor out of quota. libtorrent announces to trackers and
/// runs a DHT node from every listen socket, so a ruled-out adapter must have
/// none, whichever adapter Windows' best route is (O-TOR-D1).
fn torrent_listen_only(
    listed: &[NetInterface],
    defaults: &InterfacePolicy,
    spent: &std::collections::BTreeSet<String>,
    routes: voltget_core::interfaces::DefaultRoutes,
) -> Option<Vec<std::net::IpAddr>> {
    // SEC-06 (audit run 3): while a VPN holds Windows' route, a listen
    // socket on a physical adapter announces and runs DHT from the real
    // address outside the tunnel. Only the tunnel's addresses then.
    if let Some(tunnel) = route_through_tunnel(listed, defaults, &DownloadPolicy::default(), routes) {
        if !spent.contains(&tunnel.name.to_lowercase()) {
            return Some(tunnel.ipv4.iter().map(|a| std::net::IpAddr::V4(*a)).chain(tunnel.ipv6.iter().map(|a| std::net::IpAddr::V6(*a))).collect());
        }
    }
    let ruled: std::collections::BTreeSet<u32> = ruled_out_adapters(listed, defaults, &DownloadPolicy::default())
        .into_iter()
        .map(|i| i.id.if_index)
        .chain(listed.iter().filter(|i| spent.contains(&i.name.to_lowercase())).map(|i| i.id.if_index))
        .collect();
    if ruled.is_empty() {
        return None;
    }
    Some(
        listed
            .iter()
            .filter(|i| i.is_usable() && !ruled.contains(&i.id.if_index))
            .flat_map(|i| i.ipv4.iter().map(|a| std::net::IpAddr::V4(*a)).chain(i.ipv6.iter().map(|a| std::net::IpAddr::V6(*a))))
            .collect(),
    )
}

/// Whether the VPN on the way out carries IPv4 alone (A-01). The torrent
/// engine's outgoing connections follow the system's routes, so over IPv6
/// they would then leave by a network card, outside the VPN and with the real
/// address: the engine uses no IPv6 while this is true. True as well while
/// IPv6 has no way out at all: nothing is lost, and a card may get one at any
/// moment. Not beside a device that translates IPv4 for a network with IPv6
/// alone (464XLAT's `clat`, DS-Lite), which has an address of the block set
/// aside for that (RFC 7335): that is no VPN.
fn ipv6_outside_the_tunnel(listed: &[NetInterface], defaults: &InterfacePolicy, routes: voltget_core::interfaces::DefaultRoutes) -> bool {
    let translates = |i: &NetInterface| i.ipv4.iter().any(|a| matches!(a.octets(), [192, 0, 0, last] if last < 8));
    route_through_tunnel(listed, defaults, &DownloadPolicy::default(), routes)
        .is_some_and(|tunnel| !translates(&tunnel) && !routes.v6.is_some_and(|v6| v6 != 0 && v6 == tunnel.ipv6_if_index))
}

/// The routes a torrent's traffic can take: not IPv6's while the engine
/// blocks all of IPv6 ([`ipv6_outside_the_tunnel`]). Through a SOCKS5 proxy it
/// does not, and the proxy itself may be reached over IPv6.
fn torrent_routes(listed: &[NetInterface], settings: &GlobalSettings, routes: voltget_core::interfaces::DefaultRoutes) -> voltget_core::interfaces::DefaultRoutes {
    let proxied = settings.proxy.as_ref().is_some_and(|p| p.kind == ProxyKind::Socks5);
    if !proxied && ipv6_outside_the_tunnel(listed, &settings.default_interfaces, routes) {
        return voltget_core::interfaces::DefaultRoutes { v6: None, ..routes };
    }
    routes
}

/// The adapter Windows would carry a torrent's traffic over, if its data
/// quota (its own, or the metered one) is used up (O-TOR-D2).
fn torrent_route_spent(listed: &[NetInterface], settings: &GlobalSettings, spent: &std::collections::BTreeSet<String>, routes: voltget_core::interfaces::DefaultRoutes) -> Option<String> {
    let routes = torrent_routes(listed, settings, routes);
    listed
        .iter()
        .filter(|i| spent.contains(&i.name.to_lowercase()))
        .find(|i| routes.v4 == Some(i.id.if_index) || routes.v6.is_some_and(|v6| v6 != 0 && v6 == i.ipv6_if_index))
        .map(|i| i.name.clone())
}

/// The adapter, ruled out for `policy`, that Windows would carry a torrent's
/// traffic over, if it would. The standard session listens only on allowed
/// adapters (`torrent_listen_only`, O-TOR-D1), but its outgoing peer
/// connections follow Windows' routing; when that route is an adapter the
/// user ruled out, the torrent may not run (MASTER PROMPT 2, A7: excluded
/// adapters carry no torrent traffic).
fn torrent_route_ruled_out(listed: &[NetInterface], settings: &GlobalSettings, policy: &DownloadPolicy, routes: voltget_core::interfaces::DefaultRoutes) -> Option<String> {
    let routes = torrent_routes(listed, settings, routes);
    ruled_out_adapters(listed, &settings.default_interfaces, policy)
        .into_iter()
        .find(|i| routes.v4 == Some(i.id.if_index) || routes.v6.is_some_and(|v6| v6 != 0 && v6 == i.ipv6_if_index))
        .map(|i| i.name.clone())
}

/// The VPN (or other tunnel) Windows sends Internet traffic through now,
/// when it does and the user has not chosen adapters for this download
/// (SEC-06). Every connection is pinned to the adapter it was given; pinned
/// to the physical card under a full-tunnel VPN, a download would leave
/// outside the tunnel with the real address. So it goes the way Windows
/// routes, over that one adapter, without bonding. With no VPN the route is
/// a physical adapter and this is `None`: the selection is as before.
fn route_through_tunnel(
    available: &[NetInterface],
    defaults: &InterfacePolicy,
    policy: &DownloadPolicy,
    routes: voltget_core::interfaces::DefaultRoutes,
) -> Option<NetInterface> {
    if policy.interfaces.pinned.is_some() || !policy.interfaces.allowed.is_empty() {
        return None;
    }
    let excluded = |i: &NetInterface| defaults.excluded.contains(&i.id.if_index) || policy.interfaces.excluded.contains(&i.id.if_index);
    routes.tunnel(available).filter(|i| !excluded(i)).cloned()
}

fn choose_adapters(
    available: Vec<NetInterface>,
    defaults: &InterfacePolicy,
    metered_policy: MeteredPolicy,
    spent: &std::collections::BTreeSet<String>,
    policy: &DownloadPolicy,
    accelerate: bool,
) -> Selection {
    let available: Vec<NetInterface> = available.into_iter().filter(|i| !spent.contains(&i.name.to_lowercase())).collect();
    // Excluded is excluded: the global list and the download's own.
    let excluded: std::collections::BTreeSet<u32> = defaults
        .excluded
        .iter()
        .chain(policy.interfaces.excluded.iter())
        .copied()
        .collect();
    // Pinned: that adapter and no other. Choosing it by hand is consent,
    // metered or not; an exclusion still wins.
    if let Some(pin) = policy.interfaces.pinned {
        let adapters = available
            .into_iter()
            .filter(|i| i.id.if_index == pin && i.is_usable() && !excluded.contains(&pin))
            .take(1)
            .map(Arc::new)
            .collect();
        return Selection { adapters, metered_held: false };
    }
    let explicit = !policy.interfaces.allowed.is_empty();
    let effective = if explicit { &policy.interfaces } else { defaults };
    let refuse_metered = effective.exclude_metered || policy.interfaces.exclude_metered;
    let is_metered = |i: &NetInterface| {
        matches!(i.metered_hint, voltget_core::interfaces::MeteredHint::LikelyMetered)
    };

    let (mut unmetered, mut metered): (Vec<NetInterface>, Vec<NetInterface>) = available
        .into_iter()
        .filter(|i| {
            i.is_usable()
                && !excluded.contains(&i.id.if_index)
                && !(refuse_metered && is_metered(i))
                && if explicit {
                    effective.allowed.contains(&i.id.if_index)
                } else {
                    i.eligible_by_default()
                }
        })
        .partition(|i| !is_metered(i));

    let metered_ok = match metered_policy {
        MeteredPolicy::Always => true,
        MeteredPolicy::Never => false,
        // Picking an adapter by hand is consent to use it.
        MeteredPolicy::Ask => explicit || policy.use_metered == Some(true),
    };
    let metered_held = if unmetered.is_empty() {
        // The only way out. Not acceleration, so not the policy's call;
        // but a second metered link would be, so only one is used unless
        // metered links are allowed.
        if !metered_ok {
            metered.truncate(1);
        }
        unmetered = std::mem::take(&mut metered);
        false
    } else if metered_ok || metered.is_empty() {
        unmetered.append(&mut metered);
        false
    } else {
        accelerate && metered_policy == MeteredPolicy::Ask && policy.use_metered.is_none()
    };
    Selection {
        adapters: unmetered.into_iter().map(Arc::new).collect(),
        metered_held,
    }
}

/// The job store. The desktop shell's `compat` module renames the
/// pre-migration file to this on first start, so a store written by an
/// older build is not silently ignored.
const STATE_FILE: &str = "voltget-jobs.json";

/// The store's previous save, kept beside it by every save (ENG-066), as the
/// resume manifest keeps its own: what a store that no longer reads is
/// restored from, whole or a download at a time (`read_store`).
fn state_backup(dir: &Path) -> PathBuf {
    dir.join(format!("{STATE_FILE}.bak"))
}

/// Before a save replaces the store: keep it as it is as the previous save.
/// A second name for the same file (a hard link), so nothing is copied and
/// the store itself is never missing; a volume without hard links gets a
/// copy. No store, no previous save: one left from before the store went is
/// not brought back later. Best effort: the save goes on regardless.
fn keep_previous_save(main: &Path, backup: &Path) {
    let _ = std::fs::remove_file(backup);
    if std::fs::symlink_metadata(main).is_ok_and(|m| m.is_file()) && std::fs::hard_link(main, backup).is_err() {
        if let Err(e) = std::fs::copy(main, backup) {
            tracing::debug!(error = %e, "the job store's previous save could not be kept");
        }
    }
}

/// A save's temp file a crash left (`voltget-jobs.json.<pid>.<n>.tmp`):
/// removed at start once it is a minute old, which no save in progress, in
/// this Core or another over the same folder, ever is (ENG-066).
fn sweep_stale_temps(dir: &Path, now: std::time::SystemTime) {
    const STALE: Duration = Duration::from_secs(60);
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let prefix = format!("{STATE_FILE}.");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(middle) = name.to_str().and_then(|n| n.strip_prefix(&prefix)).and_then(|n| n.strip_suffix(".tmp")) else { continue };
        let ours = middle.split_once('.').is_some_and(|(pid, n)| {
            !pid.is_empty() && !n.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && n.bytes().all(|b| b.is_ascii_digit())
        });
        let old = entry.metadata().ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()).and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age >= STALE);
        if ours && old {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => tracing::info!(file = %entry.path().display(), "removed a job store save a crash left unfinished"),
                Err(e) => tracing::debug!(error = %e, "an unfinished job store save could not be removed"),
            }
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedState {
    contract_version: u32,
    jobs: Vec<JobRecord>,
    settings: GlobalSettings,
    #[serde(default)]
    queues: Option<queues::QueueBook>,
    #[serde(default)]
    schedule: Option<schedule::Schedule>,
    #[serde(default)]
    categories: Option<categories::CategoryBook>,
    /// The proxy password, sealed with the OS secret store (hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_secret: Option<String>,
    /// The debrid token, sealed the same way. Never written in plain text,
    /// and never copied into a job record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    debrid_secret: Option<String>,
    /// Saved site logins; the passwords sealed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    site_logins: Vec<credentials::SiteLogin>,
    /// Data quotas and their usage in the current periods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quotas: Option<quota::QuotaBook>,
    /// Watched addresses and their versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    watches: Option<watch::WatchBook>,
    /// RSS feeds and the items each has seen (as hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rss: Option<rss::RssBook>,
    /// The rules applied at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rules: Option<rules::RuleBook>,
    /// The tag list and saved filters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    organization: Option<organize::Organization>,
    /// What a newer VoltGet wrote that this build does not read.
    #[serde(skip)]
    extras: StoreExtras,
}

/// The parts of the store a newer VoltGet wrote and this build does not
/// read, at the top level and in the settings. Kept so that running this
/// build in between does not erase them; see `recovery::unknown_fields`.
/// A download's own are on its record.
#[derive(Default, Clone)]
struct StoreExtras {
    top: serde_json::Map<String, serde_json::Value>,
    settings: serde_json::Map<String, serde_json::Value>,
}

/// What a previous run left.
#[derive(Default)]
struct Loaded {
    recovery: Option<StoreRecovery>,
    /// The contract of a store an older build wrote, which this start
    /// migrates (`None`: this build's, a newer one, or no store at all).
    migrating_from: Option<u32>,
    highest_id: u64,
    jobs: BTreeMap<DownloadId, JobRecord>,
    settings: GlobalSettings,
    queues: queues::QueueBook,
    schedule: schedule::Schedule,
    categories: categories::CategoryBook,
    proxy_secret: Option<String>,
    debrid_secret: Option<String>,
    site_logins: Vec<credentials::SiteLogin>,
    extras: StoreExtras,
    quotas: quota::QuotaBook,
    watches: watch::WatchBook,
    rss: rss::RssBook,
    rules: rules::RuleBook,
    organization: organize::Organization,
}

/// The job store on disk.
///
/// Writes are serialised through `write_lock`, and the snapshot is taken
/// *inside* that lock. Without it two saves race in two separate ways: they
/// collide on the temp file, and a slow writer holding an older snapshot can
/// land after a faster one and undo it. Session tasks persist on completion
/// while API calls persist on demand, so concurrent saves are the normal case,
/// not an edge case.
///
/// **Saves coalesce.** Every caller changes the state first and saves after,
/// so a save that took its snapshot after a caller's change already holds
/// it. Each call takes a ticket; each write records the highest ticket issued
/// before its snapshot; a caller that gets the lock and finds its ticket
/// already written returns at once. A burst of N saves is at most two
/// writes, never N (B1.1: at 10,000 downloads one write is a fifth of a
/// second).
///
/// **Compact JSON.** The store is read by VoltGet, not by people; indenting
/// it cost a third of its size and of every write.
///
/// **A failed write is logged here**, once per run of failures: most callers
/// drop the error, and a store that silently stopped being written is only
/// found at the next start, when the downloads it should have held are gone.
struct StateStore {
    dir: PathBuf,
    write_lock: Mutex<()>,
    /// Tickets issued, and the highest one a finished write covers.
    requested: AtomicU64,
    written: AtomicU64,
    /// The last write failed, and why; the failure has been logged and
    /// announced ([`CoreEvent::StoreFailing`]).
    failing: std::sync::Mutex<Option<StoreFailure>>,
    /// A save failed since receipts were last looked at (`receipts`): some
    /// may wait for a save that has succeeded since.
    owes: AtomicBool,
    events: broadcast::Sender<CoreEvent>,
}

struct StoreFailure {
    why: String,
    /// When a save was last tried.
    tried: Instant,
}

/// How long after a failed save it is tried again, with nothing else asking.
const SAVE_AGAIN_AFTER: Duration = Duration::from_secs(5);

impl StateStore {
    fn new(dir: PathBuf, events: broadcast::Sender<CoreEvent>) -> Self {
        Self {
            dir,
            write_lock: Mutex::new(()),
            requested: AtomicU64::new(0),
            written: AtomicU64::new(0),
            failing: std::sync::Mutex::new(None),
            owes: AtomicBool::new(false),
            events,
        }
    }

    /// Why the store cannot be saved now, if it cannot.
    fn failure(&self) -> Option<String> {
        self.failing.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|f| f.why.clone())
    }

    /// The last save failed, long enough ago to try again.
    fn try_again_now(&self) -> bool {
        self.failing.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|f| f.tried.elapsed() >= SAVE_AGAIN_AFTER)
    }

    /// Saves work again after some failed: what waited for one is due, once.
    fn caught_up(&self) -> bool {
        self.failure().is_none() && self.owes.swap(false, Ordering::Relaxed)
    }

    /// Say that the store stopped being written, or started again. The kind
    /// and the OS's text only: an `io::Error` from these calls carries no
    /// path, and the path would carry the user's name. The user is told too:
    /// what finishes now would be gone from the list if VoltGet stopped.
    fn report(&self, write: &std::io::Result<()>) {
        let mut failing = self.failing.lock().unwrap_or_else(|e| e.into_inner());
        match write {
            Err(e) => {
                self.owes.store(true, Ordering::Relaxed);
                let first = failing.is_none();
                *failing = Some(StoreFailure { why: e.to_string(), tried: Instant::now() });
                if first {
                    tracing::warn!(kind = ?e.kind(), error = %e, "the job store could not be saved; changes are kept in memory until a save succeeds");
                    let _ = self.events.send(CoreEvent::StoreFailing { why: Some(e.to_string()) });
                }
            }
            Ok(()) => {
                if failing.take().is_some() {
                    tracing::info!("the job store is being saved again");
                    let _ = self.events.send(CoreEvent::StoreFailing { why: None });
                }
            }
        }
    }

    async fn save(&self, inner: &Mutex<Inner>) -> ApiResult<()> {
        let ticket = self.requested.fetch_add(1, Ordering::SeqCst) + 1;
        let _writing = self.write_lock.lock().await;
        if self.written.load(Ordering::SeqCst) >= ticket {
            return Ok(());
        }
        // Everything asked for up to here is in the snapshot taken next.
        let covers = self.requested.load(Ordering::SeqCst);
        let snapshot = Snapshot::of(&*inner.lock().await);
        self.write(snapshot).await?;
        self.written.fetch_max(covers, Ordering::SeqCst);
        Ok(())
    }

    /// Change the categories (and the category-folders switch) on disk first,
    /// and in memory only once the disk has the change.
    ///
    /// `edit` is given the categories as they are now and changes a copy; what
    /// is written is the state as it is with that copy. The write lock is held
    /// from reading the categories until memory has the change, and every
    /// change to the categories comes through here, so none is lost between
    /// the two. A save that fails changes nothing, in memory or on disk, and a
    /// later save cannot write a change that was refused.
    async fn save_categories<R>(
        &self,
        inner: &Mutex<Inner>,
        jobs: CategoryJobs,
        edit: impl FnOnce(&mut categories::CategoryBook, &mut bool) -> ApiResult<R>,
    ) -> ApiResult<R> {
        let _writing = self.write_lock.lock().await;
        let covers = self.requested.load(Ordering::SeqCst);
        let (snapshot, book, folders, out) = {
            let guard = inner.lock().await;
            let mut book = guard.categories.clone();
            let mut folders = guard.settings.category_folders;
            let out = edit(&mut book, &mut folders)?;
            let mut snapshot = Snapshot::of(&guard);
            snapshot.categories = book.clone();
            snapshot.settings.category_folders = folders;
            jobs.apply(&book, snapshot.jobs.iter_mut());
            (snapshot, book, folders, out)
        };
        self.write(snapshot).await?;
        self.written.fetch_max(covers, Ordering::SeqCst);
        let mut guard = inner.lock().await;
        let Inner { jobs: live, categories, settings, .. } = &mut *guard;
        *categories = book;
        settings.category_folders = folders;
        jobs.apply(categories, live.values_mut());
        Ok(out)
    }

    async fn write(&self, snapshot: Snapshot) -> ApiResult<()> {
        let Snapshot { jobs, settings, queues, schedule, categories, proxy_secret, debrid_secret, site_logins, extras, quotas, watches, rss, rules, organization } = snapshot;
        let job_extras: Vec<_> = jobs.iter().map(|j| j.unknown.clone()).collect();
        let state = PersistedState {
            contract_version: CONTRACT_VERSION,
            jobs: jobs.into_iter().map(seal_for_disk).collect(),
            settings,
            queues: Some(queues),
            schedule: Some(schedule),
            categories: Some(categories),
            proxy_secret,
            debrid_secret,
            site_logins,
            quotas: (!quotas.quotas().is_empty()).then_some(quotas),
            watches: (!watches.list().is_empty()).then_some(watches),
            rss: (!rss.feeds.is_empty()).then_some(rss),
            rules: (!rules.rules().is_empty()).then_some(rules),
            organization: (organization != organize::Organization::default()).then_some(organization),
            extras: StoreExtras::default(),
        };
        // Fields a newer build wrote are merged back through a `Value`; with
        // none (the usual case) the store is serialised once, directly.
        let nothing_unknown = extras.top.is_empty() && extras.settings.is_empty() && job_extras.iter().all(|e| e.is_empty());
        let json = if nothing_unknown {
            serde_json::to_vec(&state).map_err(|e| CoreApiError::Store(e.to_string()))?
        } else {
            let mut root = serde_json::to_value(&state).map_err(|e| CoreApiError::Store(e.to_string()))?;
            recovery::restore_unknown(&mut root, &extras.top);
            recovery::restore_unknown(&mut root["settings"], &extras.settings);
            if let Some(written) = root.get_mut("jobs").and_then(|j| j.as_array_mut()) {
                for (job, extra) in written.iter_mut().zip(&job_extras) {
                    recovery::restore_unknown(job, extra);
                }
            }
            serde_json::to_vec(&root).map_err(|e| CoreApiError::Store(e.to_string()))?
        };
        let dir = self.dir.clone();

        // Same discipline as the resume manifest: temp file, sync, rename, so
        // a crash mid-write leaves the previous state rather than a truncated
        // file. The temp name is unique so that a second Core over the same
        // directory cannot pull the file out from under this one either.
        let write = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            std::fs::create_dir_all(&dir)?;
            let tmp = dir.join(format!(
                "{STATE_FILE}.{}.{}.tmp",
                std::process::id(),
                TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let main = dir.join(STATE_FILE);
            let write = (|| {
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&json)?;
                f.sync_all()?;
                drop(f);
                keep_previous_save(&main, &state_backup(&dir));
                std::fs::rename(&tmp, &main)
            })();
            if write.is_err() {
                // Do not leave debris behind for the next launch to trip over.
                let _ = std::fs::remove_file(&tmp);
            }
            write
        })
        .await
        .map_err(|e| CoreApiError::Store(e.to_string()))?;
        self.report(&write);
        write.map_err(|e| CoreApiError::Store(e.to_string()))
    }
}

/// What a save writes, taken under the state's lock.
struct Snapshot {
    jobs: Vec<JobRecord>,
    settings: GlobalSettings,
    queues: queues::QueueBook,
    schedule: schedule::Schedule,
    categories: categories::CategoryBook,
    proxy_secret: Option<String>,
    debrid_secret: Option<String>,
    site_logins: Vec<credentials::SiteLogin>,
    extras: StoreExtras,
    quotas: quota::QuotaBook,
    watches: watch::WatchBook,
    rss: rss::RssBook,
    rules: rules::RuleBook,
    organization: organize::Organization,
}

impl Snapshot {
    fn of(guard: &Inner) -> Self {
        Self {
            // An Add dialog's pre-download is never saved (`predownload`).
            jobs: guard.jobs.values().filter(|j| j.predownload.is_none()).cloned().collect(),
            settings: guard.settings.clone(),
            queues: guard.queues.clone(),
            schedule: guard.schedule.clone(),
            categories: guard.categories.clone(),
            proxy_secret: guard.proxy_secret.clone(),
            debrid_secret: guard.debrid.secret.clone(),
            site_logins: guard.site_logins.clone(),
            extras: guard.store_extras.clone(),
            quotas: guard.quotas.clone(),
            watches: guard.watches.clone(),
            rss: guard.rss.clone(),
            rules: guard.rules.clone(),
            organization: guard.organization.clone(),
        }
    }
}

/// What a change to the categories does to downloads already made, applied
/// to what is written and, once it is written, to memory.
pub(crate) enum CategoryJobs {
    Untouched,
    /// This category was removed: its downloads are categorised again, and
    /// the choice is automatic again.
    Removed(String),
    /// This category's torrent rules changed, and its torrents take them now.
    TorrentPolicy(String),
}

impl CategoryJobs {
    fn apply<'a>(&self, categories: &categories::CategoryBook, jobs: impl Iterator<Item = &'a mut JobRecord>) {
        match self {
            Self::Untouched => {}
            Self::Removed(id) => {
                for j in jobs.filter(|j| j.category == *id || j.request.category.as_deref() == Some(id)) {
                    let name = j.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    j.category = categories.detect(&name, j.request.mime_hint.as_deref()).to_string();
                    // The choice went with the category: automatic again, so
                    // the origin's name can still decide it when the download
                    // starts.
                    j.request.category = None;
                }
            }
            Self::TorrentPolicy(id) => {
                let now = categories.get(id).and_then(|c| c.torrent);
                for t in jobs.filter(|j| j.category == *id).filter_map(|j| j.torrent.as_mut()) {
                    t.category_policy = Some((id.clone(), now));
                }
            }
        }
    }
}

/// The on-disk form of a job: its cookie sealed, or dropped when it came from
/// a private window or cannot be sealed. A cookie is never written in plaintext.
///
/// A blob kept sealed because no key was available when the store was read
/// (L4: `sealed_*` set in memory, no plain value) is written back unchanged.
/// A plain value present (the user gave a new one) is sealed and replaces
/// it; when that value cannot be sealed it is not written, and neither is
/// the old blob it replaced.
fn seal_for_disk(mut job: JobRecord) -> JobRecord {
    let mirrors = std::mem::take(&mut job.mirror_logins);
    let secrets = match credentials::Secrets::take(&mut job.request) {
        Some(mut s) => {
            s.mirrors = mirrors;
            Some(s)
        }
        None if !mirrors.is_empty() => Some(credentials::Secrets { mirrors, ..Default::default() }),
        None => None,
    };
    if let Some(secrets) = secrets {
        job.sealed_secrets = None;
        let private = job.request.source.as_ref().is_some_and(|s| s.private);
        if !private {
            match secrets.seal() {
                Some(sealed) => job.sealed_secrets = Some(sealed),
                None => tracing::warn!(id = %job.id, "a download's login and headers were not persisted"),
            }
        }
    }
    // A torrent's addresses that may carry a secret: sealed, or not written
    // at all and the job marked (it asks for its link again when read).
    if let Some(addresses) = torrent_secrets::TorrentSecrets::take(&mut job) {
        job.sealed_torrent = None;
        let private = job.request.source.as_ref().is_some_and(|s| s.private);
        match (!private).then(|| addresses.seal()).flatten() {
            Some(sealed) => job.sealed_torrent = Some(sealed),
            None => {
                job.torrent_secrets_not_kept = true;
                tracing::warn!(id = %job.id, "a torrent's addresses with a secret were not persisted");
            }
        }
    }
    if let Some(cookie) = job.request.cookie.take() {
        job.sealed_cookie = None;
        let private = job.request.source.as_ref().is_some_and(|s| s.private);
        if !private {
            match secret::seal(secret::Purpose::JobCookie, cookie.as_bytes()) {
                Ok(sealed) => job.sealed_cookie = Some(hex::encode(sealed)),
                Err(e) => tracing::warn!(id = %job.id, error = %e, "cookie not persisted"),
            }
        }
    }
    job
}

/// What one sealed field of a job came to when it was opened (L4).
enum Unsealed<T> {
    /// The field holds nothing.
    Absent,
    Opened(T),
    /// No key is available now (the keyring is locked, absent, or being
    /// asked): the blob is kept as it is and tried again at the next start.
    Kept,
    /// It does not open (another key, a damaged store) or is not one:
    /// dropped, as before.
    Dropped,
}

impl<T> Unsealed<T> {
    fn of(sealed: Option<&str>, open: impl FnOnce(&str) -> Result<T, std::io::ErrorKind>) -> Self {
        match sealed.map(open) {
            None => Unsealed::Absent,
            Some(Ok(v)) => Unsealed::Opened(v),
            Some(Err(std::io::ErrorKind::Unsupported)) => Unsealed::Kept,
            Some(Err(_)) => Unsealed::Dropped,
        }
    }
}

/// A job's sealed cookie, login and torrent addresses, opened.
struct OpenedSecrets {
    cookie: Unsealed<String>,
    secrets: Unsealed<credentials::Secrets>,
    torrent: Unsealed<torrent_secrets::TorrentSecrets>,
}

/// Open a job's sealed fields with `open` (the secret store's, or a test's).
/// Reads nothing of the job but the blobs, so it can run without the store's
/// lock held.
fn open_job_secrets(cookie: Option<&str>, secrets: Option<&str>, torrent: Option<&str>, open: &dyn Fn(secret::Purpose, &[u8]) -> std::io::Result<Vec<u8>>) -> OpenedSecrets {
    OpenedSecrets {
        cookie: Unsealed::of(cookie, |sealed| {
            let blob = hex::decode(sealed).map_err(|_| std::io::ErrorKind::InvalidData)?;
            let plain = open(secret::Purpose::JobCookie, &blob).map_err(|e| e.kind())?;
            String::from_utf8(plain).map_err(|_| std::io::ErrorKind::InvalidData)
        }),
        secrets: Unsealed::of(secrets, |sealed| credentials::Secrets::open_with(sealed, open)),
        torrent: Unsealed::of(torrent, |sealed| torrent_secrets::TorrentSecrets::open_with(sealed, open)),
    }
}

/// Put what was opened into the job: a value opened goes back where it
/// belongs and its blob is gone from memory; a blob kept stays in the job's
/// `sealed_*` field (written back unchanged, `seal_for_disk`); one that does
/// not open is dropped. `true` when the torrent's addresses are lost for
/// good (the job then asks for its link again: `mark_lost`).
fn apply_job_secrets(job: &mut JobRecord, opened: OpenedSecrets) -> bool {
    if matches!(opened.cookie, Unsealed::Kept) || matches!(opened.secrets, Unsealed::Kept) || matches!(opened.torrent, Unsealed::Kept) {
        tracing::warn!(id = %job.id, store = secret::STORE, "a download's saved secrets cannot be opened now (no key is available); they are kept sealed and tried again when it starts");
    }
    match opened.cookie {
        Unsealed::Absent | Unsealed::Kept => {}
        Unsealed::Opened(cookie) => {
            job.request.cookie = Some(cookie);
            job.sealed_cookie = None;
        }
        Unsealed::Dropped => {
            job.sealed_cookie = None;
            tracing::warn!(id = %job.id, "a stored cookie could not be unsealed; the download will resume without it");
        }
    }
    match opened.secrets {
        Unsealed::Absent | Unsealed::Kept => {}
        Unsealed::Opened(mut secrets) => {
            job.mirror_logins = std::mem::take(&mut secrets.mirrors);
            secrets.restore(&mut job.request);
            job.sealed_secrets = None;
        }
        Unsealed::Dropped => {
            job.sealed_secrets = None;
            tracing::warn!(id = %job.id, "a stored login could not be unsealed; the download will resume without it");
        }
    }
    match opened.torrent {
        Unsealed::Absent | Unsealed::Kept => false,
        Unsealed::Opened(s) => {
            s.restore(job);
            job.sealed_torrent = None;
            false
        }
        Unsealed::Dropped => {
            job.sealed_torrent = None;
            true
        }
    }
}

/// Distinguishes temp files written by this process from each other.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

impl CoreState {
    /// The cap a site's own connection limit puts on `url`'s server, if one
    /// names it (IDM-REA feature 5).
    fn server_cap_for(&self, url: &str) -> Option<usize> {
        hosts::cap_for(&self.server_caps.read().unwrap(), url)
    }

    /// The sites' caps as the permits read them, after the setting changed.
    pub(crate) fn refresh_server_caps(&self, limits: &[ServerLimit]) {
        *self.server_caps.write().unwrap() = hosts::caps_of(limits);
    }

    /// The permit pool for a URL's origin, created on first use.
    ///
    /// Pools nobody else holds are dropped as new ones are added, so the map
    /// tracks origins with live downloads rather than every origin ever seen.
    fn origin_permits_for(&self, url: &str) -> Arc<Semaphore> {
        let key = voltget_core::net::context::Origin::parse(url)
            .map(|o| o.to_string())
            .unwrap_or_else(|_| url.to_string());
        let mut limit = self.config.session.limits.sanitised().per_origin;
        // A site's own cap (IDM-REA feature 5) sizes its servers' pools, and
        // is part of their key: a cap changed later applies to the downloads
        // started afterwards, and a pool in use keeps the size it was made at.
        let key = match self.server_cap_for(url) {
            Some(cap) if cap < limit => {
                limit = cap.max(1);
                format!("{key}#{limit}")
            }
            _ => key,
        };
        let mut map = self.origin_permits.lock().unwrap();
        map.retain(|k, v| k == &key || Arc::strong_count(v) > 1);
        map.entry(key)
            .or_insert_with(|| Arc::new(Semaphore::new(limit)))
            .clone()
    }
}

/// Map the engine's Volt Boost snapshot to the UI contract.
/// What identifies an adapter set for "did it change": each adapter's index
/// and addresses, in order.
fn adapter_signature(adapters: &[Arc<NetInterface>]) -> Vec<(u32, Vec<std::net::IpAddr>)> {
    let mut v: Vec<(u32, Vec<std::net::IpAddr>)> = adapters
        .iter()
        .map(|i| {
            let mut ips: Vec<std::net::IpAddr> = i.ipv4.iter().map(|a| std::net::IpAddr::V4(*a)).collect();
            ips.extend(i.ipv6.iter().map(|a| std::net::IpAddr::V6(*a)));
            (i.id.if_index, ips)
        })
        .collect();
    v.sort();
    v
}

/// An adapter set as a log line names it: by interface number (`if#3, if#12`),
/// never by the addresses its signature compares.
fn adapter_names(adapters: &[Arc<NetInterface>]) -> String {
    let mut ids: Vec<_> = adapters.iter().map(|i| i.id).collect();
    ids.sort_by_key(|id| id.if_index);
    ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// Why a download has no adapter: a pinned one that is missing says so.
fn no_adapter_error(policy: &DownloadPolicy) -> DownloadError {
    match policy.interfaces.pinned {
        Some(pin) => DownloadError::new(
            DownloadErrorKind::NoInterface,
            format!("the network adapter this download is pinned to (#{pin}) is not available"),
        )
        .code(ErrorCode::NoAdapter),
        None => DownloadError::new(DownloadErrorKind::NoInterface, "no usable network adapter is available").code(ErrorCode::NoAdapter),
    }
}

/// Why a file download is Verifying (RC2 issue 11): its last byte is in,
/// and the Core is saving it to disk, checking it and giving it its name.
const FINISHING_REASON: &str = "saving the file to disk and checking it";

/// Every byte of a file of known length is committed: the transfer is over
/// and the run is finishing (RC2 issue 11). The Core reports this snapshot
/// the moment its ledger is complete and none after it, unless a damaged
/// block is fetched again (`voltget_core::telemetry::ProgressSnapshot::committed_bytes`).
fn transfer_complete(length_known: bool, total: u64, committed: u64) -> bool {
    length_known && total > 0 && committed >= total
}

/// A progress event for a run that is finishing: Verifying, with no speed,
/// no time left and no live transfer telemetry. The last speed measured
/// would read frozen while the disk finishes (on a slow disk, seconds).
fn as_finishing(p: &mut DownloadProgress) {
    p.state = DownloadState::Verifying;
    p.speed_bps = 0;
    p.eta_seconds = None;
    p.retrying = false;
    p.multi_link_active = false;
    p.volt_boost = None;
    for c in &mut p.per_interface {
        c.speed_bps = 0;
    }
}

fn volt_boost_telemetry(snap: &ProgressSnapshot) -> VoltBoostTelemetry {
    let b = &snap.boost;
    VoltBoostTelemetry {
        mode: match b.mode {
            BoostMode::Auto => Acceleration::Automatic,
            BoostMode::SingleConnection => Acceleration::SingleConnection,
        },
        state: match b.state {
            BoostState::SingleConnection => VoltBoostState::SingleConnection,
            BoostState::Unavailable => VoltBoostState::Unavailable,
            BoostState::Standby => VoltBoostState::Standby,
            BoostState::Active => VoltBoostState::Active,
        },
        active_connections: b.active_connections,
        active_segments: b.active_segments,
        active_interfaces: b.contributing_interfaces,
        useful_bps: snap.aggregate_bps,
        interfaces: snap
            .links
            .iter()
            .map(|l| VoltBoostInterface {
                interface_id: l.interface_id,
                name: l.name.clone(),
                kind: l.kind.clone(),
                local_ip: l.local_ip.clone(),
                connections: l.active_connections,
                useful_bps: l.rate_bps,
                state: format!("{:?}", l.health).to_ascii_lowercase(),
                target_connections: l.target_connections,
                bytes: l.bytes_committed,
                errors: l.errors,
                failovers: l.failovers,
                rejoins: l.rejoins,
                last_error: l.last_error.clone(),
                failure: l.failure.map(|f| f.as_str().to_string()),
                http_status: l.http_status,
                source: l.source.map(|s| s.as_str().to_string()),
            })
            .collect(),
        reason: b.reason.clone(),
        target_connections: b.target_connections,
        wire_bps: snap.wire_bps,
        wire: WireTraffic {
            useful_bytes: b.wire.useful_bytes,
            received_bytes: b.wire.received_bytes,
            redundant_bytes: b.wire.redundant_bytes,
            abandoned_estimate_bytes: b.wire.abandoned_estimate_bytes,
            network_bytes: b.wire.network.total(),
            network_estimated_bytes: b.wire.network.in_air,
            lease_splits: b.wire.lease_splits,
            tail_steals: b.wire.tail_steals,
        },
        last_change: b.last_change.map(|c| VoltBoostChange {
            from: c.from,
            to: c.to,
            reason: serde_json::to_value(c.reason)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default(),
            ago_ms: c.ago_ms,
        }),
        // Sockets, not requests: counts only, nothing about where.
        transport: transport_counts(&b.transport),
        requests: request_rows_of(&snap.requests),
    }
}

/// The engine's per-request rows as the contract carries them (RC2 issue
/// 10): empty unless a window asked for them. Numbers and the protocol only.
fn request_rows_of(rows: &[voltget_core::telemetry::RequestTelemetry]) -> Vec<VoltBoostRequest> {
    rows.iter()
        .map(|r| VoltBoostRequest {
            interface_id: r.interface_id,
            range_start: r.range_start,
            range_end: r.range_end,
            received_bytes: r.received_bytes,
            speed_bps: r.bps,
            http: r.http.map(str::to_string),
            age_ms: r.age_ms,
            idle_ms: r.idle_ms,
        })
        .collect()
}

/// The transport's socket counts, when the engine measured them. A
/// segmented attempt reads them from its clients once it has sent a
/// request; a single stream or FTP snapshot leaves them all at 0 while one
/// or more connections carry it, so 0 there means "not measured" and is
/// sent as `None` ("—"), never as "0 sockets open".
fn transport_counts(t: &voltget_core::telemetry::TransportSnapshot) -> Option<VoltBoostTransport> {
    (t.open > 0 || t.opened > 0 || t.requests > 0).then_some(VoltBoostTransport { open: t.open, warm: t.warm })
}

fn to_interface_status(i: &NetInterface) -> InterfaceStatus {
    let unusable_reason = if i.is_usable() {
        None
    } else if !i.oper_state.is_up() {
        Some("link is down".to_string())
    } else if i.ipv4.is_empty() && i.ipv6.is_empty() {
        Some("no IP address".to_string())
    } else if !i.has_gateway {
        Some("no default gateway — cannot reach an origin".to_string())
    } else {
        Some("not usable".to_string())
    };
    InterfaceStatus {
        id: i.id.if_index,
        name: i.name.clone(),
        description: i.description.clone(),
        kind: i.kind.as_str().to_string(),
        is_up: i.oper_state.is_up(),
        usable: i.is_usable(),
        eligible_by_default: i.eligible_by_default(),
        multiwan_eligible: i.multiwan_eligible(),
        ipv4: i.ipv4.iter().map(|a| a.to_string()).collect(),
        ipv6: i.ipv6.iter().map(|a| a.to_string()).collect(),
        unusable_reason,
        metered: match i.metered_hint {
            voltget_core::interfaces::MeteredHint::Unmetered => "unmetered",
            voltget_core::interfaces::MeteredHint::LikelyMetered => "likely_metered",
            voltget_core::interfaces::MeteredHint::Unknown => "unknown",
        }
        .to_string(),
        link_speed_bps: i.link_speed_bps,
    }
}

/// Whether `req`'s result is checked against a SHA-2 digest the user
/// supplied, or the document they chose named (`ChecksumTrust::User`): the
/// proof that lets its sources feed the file at once. MD5, or a checksum
/// from anywhere else, is not.
fn sha2_trusted(req: &CreateDownloadRequest) -> bool {
    req.expected_sha256.is_some()
        || req.checksum.as_ref().is_some_and(|c| {
            c.trust == ChecksumTrust::User && matches!(c.algorithm, ChecksumAlgorithm::Sha256 | ChecksumAlgorithm::Sha512)
        })
}

/// Collapse the engine's error taxonomy into UI-actionable categories.
fn map_engine_error(e: &EngineError) -> DownloadError {
    use DownloadErrorKind as K;
    // Every link failed: the links' own reason, mapped as the engine would
    // have mapped it on one link, with the per-link detail as the message.
    if let EngineError::EveryLinkFailed { detail, .. } = e {
        let mut err = map_engine_error(&every_link_as_one(e));
        err.message = voltget_core::redact::urls(detail);
        return err;
    }
    let code = engine_error_code(e);
    let (kind, msg) = match e {
        EngineError::Cancelled => (K::Cancelled, "cancelled".to_string()),
        EngineError::ResourceChanged(w) => (K::ResourceChanged, w.clone()),
        EngineError::Integrity(w) => (K::Integrity, w.clone()),
        EngineError::MirrorBytesDiscarded(w) => (K::Integrity, w.clone()),
        EngineError::InconsistentSource(w) => (
            K::ResourceChanged,
            format!("the server sent different bytes for the same part of the file ({w}); nothing was kept"),
        ),
        EngineError::DiskWrite { offset, source } => {
            (K::Storage, format!("disk write failed at {offset}: {source}"))
        }
        EngineError::NoUsableInterface(w) | EngineError::InterfaceLost(w) => {
            (K::NoInterface, w.clone())
        }
        EngineError::InvalidUrl(w) | EngineError::UnsupportedScheme(w) => {
            (K::InvalidRequest, w.clone())
        }
        EngineError::Status { status, context } => match *status {
            401 | 403 => (K::AuthRequired, format!("HTTP {status} — {context}")),
            // FTP's "not logged in".
            530 => (K::AuthRequired, format!("FTP 530 — {context}")),
            _ => (K::Rejected, format!("HTTP {status} — {context}")),
        },
        EngineError::RangeNotSatisfiable => (
            K::Rejected,
            "the server rejected the requested byte range".to_string(),
        ),
        // Rejected rather than Network: the origin answered us, and it answered
        // "not yet". The wait is in the message because the user's next move is
        // to retry later, and "later" needs a number on it.
        EngineError::ThrottledTooLong {
            status,
            retry_after,
        } => (
            K::Rejected,
            format!(
                "HTTP {status} — the server asked us to wait {}s before trying again",
                retry_after.as_secs()
            ),
        ),
        EngineError::Dns { host, .. } => (K::Network, format!("could not resolve {host}")),
        EngineError::InsecureRedirect(host) => (
            K::Rejected,
            format!("{host} redirected this download from HTTPS to HTTP, so VoltGet stopped it"),
        ),
        EngineError::BlockedDestination(host) => (
            K::Rejected,
            format!("{host} points at this computer; a link from a site, a redirect or a provider may not reach it"),
        ),
        EngineError::Timeout(d) => (K::Network, format!("timed out after {}s", d.as_secs())),
        EngineError::Stalled(d) => (
            K::Network,
            format!("connection stalled: no data for {}s", d.as_secs()),
        ),
        EngineError::Tls(w) => (K::Network, format!("TLS: {w}")),
        // Refused by the certificate checks (ENG-051): the server's
        // certificate, not the network. Waiting does not change it.
        EngineError::Certificate(w) => (K::Rejected, w.clone()),
        EngineError::Io(w) => (K::Network, w.to_string()),
        EngineError::Http(w) => (K::Network, w.clone()),
        // The proxy is a setting, not the origin: retrying with the same wrong
        // user name and password would only lock the account out, so this is
        // fatal and the message says where to fix it. Never includes the
        // credentials themselves.
        EngineError::ProxyAuth => (
            K::AuthRequired,
            "the proxy did not accept the user name or password. Check them in Settings → Proxy."
                .to_string(),
        ),
        // Proxy unreachable or refusing a destination: transient, like any
        // other network trouble, and retried the same bounded way.
        EngineError::Proxy(w) => (K::Network, w.clone()),
        e @ EngineError::ProxyRefused { .. } => (K::Network, e.to_string()),
        EngineError::ResumeCorrupt(w) => (K::Storage, format!("resume state unusable: {w}")),
        EngineError::ResumeVersion { found, supported } => (
            K::Storage,
            format!("resume state is version {found}, this build understands {supported}"),
        ),
        // No link to the file could be had safely. Carries a reason, never
        // a URL.
        EngineError::Unresolved(why) => (
            match why {
                voltget_core::source::ResolveError::AuthRequired => K::AuthRequired,
                w if w.is_transient() => K::Network,
                _ => K::Rejected,
            },
            format!("the download's source could not be resolved safely: {}", why.describe()),
        ),
        // The origin stopped answering byte ranges and sent the whole file:
        // another attempt runs it as one stream.
        EngineError::RangeIgnored => (K::Rejected, "the server stopped answering byte ranges and sent the whole file instead".to_string()),
        // A page, or another body, where the file was: the link no longer
        // leads to the file. Nothing a retry changes.
        EngineError::NotTheFile { status, what } => (K::Rejected, format!("the link no longer leads to the file: HTTP {status} answered with {what}")),
        // Compressed although the file's own bytes were asked for: the
        // server's configuration, which a retry does not change.
        e @ EngineError::EncodedBody(_) => (K::Rejected, e.to_string()),
        other => (K::Internal, other.to_string()),
    };
    // Stored, shown and logged: no URL goes further than its host. The
    // engine's own messages are cut already; this covers every arm above,
    // and any added later.
    let msg = voltget_core::redact::urls(&msg);
    let mut err = DownloadError::new(kind, msg).code(code);
    if matches!(code, ErrorCode::InsecureRedirect | ErrorCode::BlockedDestination | ErrorCode::IntegrityMismatch) || matches!(e, EngineError::Certificate(_)) {
        err = err.security(SecurityLevel::Warning);
    }
    // Whether waiting can help, which the kind alone does not say.
    match e {
        // An origin that is overloaded, rate-limiting or timed out waiting
        // for the request may well answer next time; any other refusal will
        // not change by itself.
        // (530 is FTP's "not logged in", not a server error.)
        EngineError::Status { status, .. } => err.retryable = matches!(*status, 408 | 425 | 429 | 500..=529 | 531..=599),
        // A wait longer than a session sits through is still a wait: the
        // retry layer honours it to the second.
        EngineError::ThrottledTooLong { retry_after, .. } => {
            err.retryable = true;
            err.retry_after_secs = Some(retry_after.as_secs());
        }
        // A page that did not answer may answer later; a page with no file
        // on it, a guess refused or a sign-in needed will not change by
        // waiting.
        EngineError::Unresolved(why) => err.retryable = why.is_transient(),
        // A certificate the origin presents does not change by waiting: a
        // security refusal, not a network hiccup.
        EngineError::Tls(w) if w.to_ascii_lowercase().contains("certificate") => err.retryable = false,
        // Mirrors wrote part of a file that failed its digest; the engine let
        // that part go and turned them off for this download, so the next
        // attempt fetches only it, from the download's own source. A digest
        // failure with nothing let go is not retried: the same bytes would
        // fail again.
        EngineError::MirrorBytesDiscarded(_) => err.retryable = true,
        // Everything was let go, and the Core's ladder decides how the next
        // attempt fetches it (segmented, then one stream): worth that
        // attempt, a bounded number of times (`retry::two_versions`).
        EngineError::InconsistentSource(_) => err.retryable = true,
        // The next attempt adapts to an origin without ranges: one stream.
        EngineError::RangeIgnored => err.retryable = true,
        // Another program holds the file (a scan when it is published, a
        // backup): it lets go by itself, unlike a full disk or a lost drive.
        EngineError::DiskWrite { source, .. } if matches!(source.raw_os_error(), Some(32 | 33)) => err.retryable = true,
        _ => {}
    }
    err
}

/// The headers and policies a download's requests carry.
/// Paths compared the way Windows compares them: case-insensitively.
fn path_key(p: &std::path::Path) -> String {
    p.to_string_lossy().to_lowercase()
}

impl CoreState {
    /// A URL the user typed may point at this computer: a local service is
    /// a legitimate place to download from. What that URL leads to may not.
    /// A public server that redirects to `127.0.0.1`, or a page whose
    /// candidate link is `http://localhost:…/admin`, would otherwise use
    /// VoltGet to send requests to services bound to this machine (found in
    /// the MASTER PROMPT 2 resolver review: only browser and provider
    /// sources were confined).
    ///
    /// So a typed URL whose own host is not on this computer gets the same
    /// confinement a browser link gets for its addresses
    /// ([`LocalDestinations::Deny`]); one aimed here keeps
    /// [`LocalDestinations::Allow`]. Private LAN addresses stay allowed
    /// either way. With a proxy set, the name is judged as written and never
    /// looked up here: a local lookup would send the name around the proxy.
    pub(crate) async fn confine_to_typed_host(&self, ctx: &mut RequestContext, req: &CreateDownloadRequest) {
        if req.source.is_some() || ctx.local_destinations == LocalDestinations::Deny {
            return;
        }
        let proxied = self.inner.lock().await.settings.proxy.is_some();
        if !aims_at_this_computer(&req.url, proxied).await {
            ctx.local_destinations = LocalDestinations::Deny;
        }
    }
}

/// Whether `url`'s host is a name rather than an IP literal.
fn host_is_name(url: &str) -> bool {
    url.parse::<http::Uri>().ok().and_then(|u| u.host().map(|h| h.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().is_err())).unwrap_or(false)
}

/// This computer's run published the file the record names: it is the
/// record's own now, and Remove and Delete may delete it. A restored record
/// (another computer's backup) is not its destination's owner until then; a
/// watch's replaced version never is (SEC-01, audit run 3).
fn owns_its_file(job: &mut JobRecord) {
    if job.watch.is_none() {
        job.superseded = false;
    }
}

/// Whether `url`'s own host is this computer: `localhost`, a loopback or
/// link-local literal, or (when not `proxied`) a name that resolves to one.
pub(crate) async fn aims_at_this_computer(url: &str, proxied: bool) -> bool {
    let Ok(uri) = url.parse::<http::Uri>() else { return false };
    let Some(host) = uri.host() else { return false };
    if voltget_core::net::proxy::check_target(host, LocalDestinations::Deny).is_err() {
        return true;
    }
    if proxied {
        return false;
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let port = uri.port_u16().unwrap_or(80);
    let looked = tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((bare.as_str(), port))).await;
    match looked {
        Ok(Ok(addrs)) => all_here(&addrs.map(|a| a.ip()).collect::<Vec<_>>()),
        _ => false,
    }
}

/// Whether `url`'s host is another device in the user's own network: a
/// private or link-local address, or a name with no other. Not when `proxied`:
/// the proxy reaches it, not this computer.
async fn in_own_network(url: &str, proxied: bool) -> bool {
    use voltget_core::net::context::{is_local_address, is_private_address};
    let Ok(url) = url::Url::parse(url) else { return false };
    let Some(host) = url.host_str().filter(|_| !proxied) else { return false };
    let own = |a: std::net::IpAddr| !a.is_loopback() && (is_private_address(a) || is_local_address(a));
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(address) = bare.parse::<std::net::IpAddr>() {
        return own(address);
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let looked = tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((bare, port))).await;
    let Ok(Ok(addresses)) = looked else { return false };
    let addresses: Vec<_> = addresses.map(|a| a.ip()).collect();
    !addresses.is_empty() && addresses.into_iter().all(own)
}

/// Whether a name whose addresses are `addrs` is this computer: it has at
/// least one, and every one is here (SEC-04). A public name that also
/// answers `127.0.0.1` is not, and stays confined.
fn all_here(addrs: &[std::net::IpAddr]) -> bool {
    !addrs.is_empty() && addrs.iter().all(|a| voltget_core::net::context::is_local_address(*a))
}

#[cfg(test)]
mod typed_host_tests {
    use super::aims_at_this_computer;

    #[tokio::test]
    async fn this_computer_is_its_names_and_its_loopback_and_link_local_addresses() {
        for url in ["http://localhost:8080/a", "http://LOCALHOST/a", "http://svc.localhost/a", "http://127.0.0.1/a", "http://127.9.9.9:1/a", "http://[::1]:80/a", "http://169.254.169.254/latest", "http://0.0.0.0/a"] {
            assert!(aims_at_this_computer(url, true).await, "{url}");
        }
    }

    /// SEC-04: one local answer among public ones does not make a name this
    /// computer's.
    #[test]
    fn a_name_is_this_computer_only_when_every_address_is() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(super::all_here(&[ip("127.0.0.1"), ip("::1")]));
        assert!(!super::all_here(&[ip("203.0.113.7"), ip("127.0.0.1")]), "mixed answer");
        assert!(!super::all_here(&[ip("127.0.0.1"), ip("2001:db8::1")]));
        assert!(!super::all_here(&[]));
        assert!(!super::all_here(&[ip("192.168.1.4")]), "a LAN address is not this computer");
    }

    /// SEC-03: the Windows logon goes to an intranet-looking host only for an
    /// address the user gave, never for one a web page chose, unless listed.
    #[test]
    fn a_page_chosen_address_gets_the_windows_logon_only_at_a_listed_site() {
        use voltget_core::net::sspi::Identity;
        let policy = crate::dto::WindowsSignIn { intranet: true, sites: vec!["files.corp.example".into()] };
        let mut typed = crate::CreateDownloadRequest::new("http://fileserver/share/a.zip", "");
        let ctx = super::request_context(&typed, None, &policy).unwrap();
        assert!(matches!(ctx.integrated, Some(Identity::CurrentUser)), "typed: offered");
        typed.source = Some(serde_json::from_value(serde_json::json!({ "kind": "browser_add", "browser": null, "private": false })).unwrap());
        let ctx = super::request_context(&typed, None, &policy).unwrap();
        assert!(ctx.integrated.is_none(), "chosen by a page: not offered");
        let mut listed = crate::CreateDownloadRequest::new("http://files.corp.example/a.zip", "");
        listed.source = typed.source.clone();
        let ctx = super::request_context(&listed, None, &policy).unwrap();
        assert!(matches!(ctx.integrated, Some(Identity::CurrentUser)), "a site the user listed is");
    }

    /// Run-2 lead 1: a browser's link confirmed in Add Download (or Add
    /// Batch, or started by quick download) carries the browser as its
    /// source, and is asked for as a page's link: no Windows logon for a
    /// dotless host, never this computer. The request the windows used to
    /// build (the same, without a source) got both.
    #[test]
    fn a_browsers_link_confirmed_in_voltgets_window_keeps_a_pages_rules() {
        use voltget_core::net::context::LocalDestinations;
        let policy = crate::dto::WindowsSignIn::default();
        assert!(policy.intranet, "the default offers the logon to intranet sites");
        let mut req = crate::CreateDownloadRequest::new("http://fileserver/a", "");
        req.referer = Some("https://evil.example/p".into());
        req.cookie = Some("a=b".into());
        req.user_agent = Some("UA".into());
        let before = super::request_context(&req, None, &policy).unwrap();
        assert!(before.integrated.is_some() && before.local_destinations != LocalDestinations::Deny, "without a source it is a typed address");
        req.source = Some(crate::DownloadSource { kind: crate::DownloadSourceKind::BrowserAdd, browser: Some("Chrome".into()), private: false });
        req.started_by_user = true;
        let ctx = super::request_context(&req, None, &policy).unwrap();
        assert!(ctx.integrated.is_none(), "the Windows logon was offered to a page's dotless host");
        assert_eq!(ctx.local_destinations, LocalDestinations::Deny);
    }

    /// `started_by_user` is for the rules at creation only: never written
    /// down, and a stored request never claims it.
    #[test]
    fn the_users_own_start_is_never_stored() {
        let mut req = crate::CreateDownloadRequest::new("https://a.example/f", "");
        req.started_by_user = true;
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("started_by_user"), "{json}");
        let back: crate::CreateDownloadRequest = serde_json::from_str(&json).unwrap();
        assert!(!back.started_by_user);
        let forged = json.replacen('{', "{\"started_by_user\":true,", 1);
        assert!(!serde_json::from_str::<crate::CreateDownloadRequest>(&forged).unwrap().started_by_user);
    }

    #[tokio::test]
    async fn a_lan_address_or_a_public_name_is_not_this_computer() {
        for url in ["http://192.168.1.10/a", "http://10.0.0.5/a", "https://files.example.invalid/a", "not a url"] {
            assert!(!aims_at_this_computer(url, true).await, "{url}");
        }
    }
}

/// The schemeful origin of a page (`https://www.example.com`), as a
/// download's partition for partitioned cookies.
fn top_level_site(page: &str) -> Option<String> {
    let u: http::Uri = page.parse().ok()?;
    Some(format!("{}://{}", u.scheme_str()?, u.host()?.to_ascii_lowercase()))
}

fn request_context(
    req: &CreateDownloadRequest,
    site_login: Option<voltget_core::net::auth::Login>,
    sign_in: &crate::dto::WindowsSignIn,
) -> ApiResult<RequestContext> {
    let mut ctx = RequestContext::for_url(&req.url).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;
    ctx.cookie = req.cookie.clone();
    ctx.referer = req.referer.clone();
    // The download's own jar (ENG-039), partitioned cookies kept within the
    // site of the page it came from (ENG-040).
    ctx.jar = voltget_core::net::cookies::CookieJar::new(req.referer.as_deref().and_then(top_level_site));
    // The download's own login first, then one saved for its site. Either
    // is answered only to a challenge from this origin.
    ctx.login = req
        .login
        .as_ref()
        .map(|l| voltget_core::net::auth::Login { username: l.username.clone(), password: l.password.clone() })
        .or(site_login);
    // Windows sign-in (Negotiate, NTLM) with that login, or the Windows
    // logon where the policy offers it; answered only to this origin. An
    // address a web page (or a backup, the clipboard, a feed's browser
    // hand-off) chose gets the logon only at a site the user listed by name,
    // never for looking like an intranet one (SEC-03).
    let listed_only;
    let sign_in = if req.source.is_some() {
        listed_only = crate::dto::WindowsSignIn { intranet: false, sites: sign_in.sites.clone() };
        &listed_only
    } else {
        sign_in
    };
    ctx.integrated = crate::credentials::windows_identity(&req.url, ctx.login.as_ref(), sign_in);
    ctx.authorization = req.authorization.clone();
    if req.user_agent.as_deref().is_some_and(|u| !u.trim().is_empty()) {
        ctx.user_agent = req.user_agent.clone();
    }
    ctx.origin_headers = req.headers.clone();
    // No download is moved from HTTPS to plain HTTP behind the user's back:
    // a redirect that would do it is refused, whoever gave the address. A
    // plain-HTTP address the user gives is their choice, and is followed.
    ctx.insecure_redirects = InsecureRedirects::Refuse;
    // A URL from a web page may not reach this machine, whatever its host name
    // says or wherever it redirects. (A typed one is confined by where it
    // points: `confine_to_typed_host`.)
    if req.source.is_some() {
        ctx.local_destinations = LocalDestinations::Deny;
    }
    Ok(ctx)
}

/// Every folder a media download's segments may be in: its staged one and
/// an earlier build's beside the output.
fn media_dirs(state_dir: &Path, payload: Option<&Path>, destination: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![media_parts_dir(destination)];
    // Never in a recorded staging folder that fails its check (F15).
    if let Some(p) = payload.filter(|p| staging::may_remove_in(state_dir, p)) {
        dirs.push(staging::media_dir(p));
    }
    dirs
}

/// Where an earlier build kept a stream's finished segments: next to its
/// output. Still used by a download that has one, so its segments are kept.
fn media_parts_dir(destination: &Path) -> PathBuf {
    let stem = destination
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    destination
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join(format!(".{stem}.vgparts"))
}

/// A readable name for a stream: the manifest's file or folder name, unless
/// it is one of the generic names players use.
fn media_name_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let mut segments = path.rsplit('/').filter(|s| !s.is_empty() && !s.contains(':'));
    let generic = ["master", "index", "playlist", "manifest", "chunklist", "prog_index", "stream", "video", "main"];
    for seg in segments.by_ref().take(2) {
        let stem = seg.rsplit_once('.').map(|(s, _)| s).unwrap_or(seg);
        let stem = urlencoding::decode(stem).map(|c| c.into_owned()).unwrap_or_else(|_| stem.to_string());
        if !stem.is_empty() && !generic.iter().any(|g| stem.eq_ignore_ascii_case(g)) {
            return stem;
        }
    }
    "video".into()
}

/// The specific code for an engine failure. Every route's transfer failure
/// passes through here, so a download's error is as specific as the engine
/// knows how to be.
/// Every link failed: the one failure the links share, as the engine error
/// one link would have reported, so that the code, the kind and the retry
/// are the ones that failure has on one link.
fn every_link_as_one(e: &EngineError) -> EngineError {
    use voltget_core::LinkFailure as F;
    let EngineError::EveryLinkFailed { failure, status, resolve, detail } = e else {
        return EngineError::Other(e.to_string());
    };
    match (failure, status, resolve) {
        (F::SourceUnavailable, _, Some(why)) => EngineError::Unresolved(*why),
        (F::SourceUnavailable, _, None) => EngineError::Unresolved(voltget_core::source::ResolveError::NoLink),
        (F::SourceMismatch, _, _) => EngineError::ResourceChanged(detail.clone()),
        (F::Refused, Some(200), _) => EngineError::NotTheFile { status: 200, what: "a page" },
        (F::Refused | F::Unavailable, Some(s), _) => EngineError::Status { status: *s, context: detail.clone() },
        (F::Refused, None, _) => EngineError::Status { status: 403, context: detail.clone() },
        (F::Unavailable, None, _) => EngineError::Http(detail.clone()),
        (F::NoRanges, _, _) => EngineError::RangeIgnored,
        (F::ConnectionFailed, _, _) => EngineError::Io(std::io::Error::other(detail.clone())),
    }
}

fn engine_error_code(e: &EngineError) -> ErrorCode {
    use ErrorCode as C;
    match e {
        EngineError::EveryLinkFailed { .. } => engine_error_code(&every_link_as_one(e)),
        EngineError::RangeIgnored | EngineError::EncodedBody(_) => C::HttpProtocol,
        EngineError::NotTheFile { .. } => C::SourceUnresolved,
        EngineError::Cancelled => C::Cancelled,
        EngineError::ResourceChanged(_) => C::ResourceChanged,
        EngineError::Integrity(_) | EngineError::MirrorBytesDiscarded(_) => C::IntegrityMismatch,
        // Two versions of the file under one identity: the file changed on
        // the server, not a checksum that failed (none was compared), so the
        // journal never records a failed verification for it.
        EngineError::InconsistentSource(_) => C::ResourceChanged,
        EngineError::DiskWrite { .. } => C::StorageFailed,
        EngineError::NoUsableInterface(_) | EngineError::InterfaceLost(_) => C::NoAdapter,
        EngineError::InvalidUrl(_) => C::InvalidUrl,
        EngineError::UnsupportedScheme(_) => C::UnsupportedScheme,
        EngineError::Status { status, .. } => match *status {
            401 => C::HttpUnauthorized,
            403 => C::HttpForbidden,
            404 => C::HttpNotFound,
            410 => C::HttpGone,
            416 => C::HttpRangeNotSatisfiable,
            530 => C::FtpNotLoggedIn,
            s if (500..600).contains(&s) => C::HttpServerError,
            _ => C::HttpRejected,
        },
        EngineError::RangeNotSatisfiable => C::HttpRangeNotSatisfiable,
        EngineError::ThrottledTooLong { .. } => C::HttpThrottled,
        EngineError::Dns { .. } => C::DnsFailed,
        EngineError::InsecureRedirect(_) => C::InsecureRedirect,
        EngineError::BlockedDestination(_) => C::BlockedDestination,
        EngineError::Timeout(_) => C::Timeout,
        EngineError::Stalled(_) => C::Stalled,
        EngineError::Tls(_) | EngineError::Certificate(_) => C::TlsFailed,
        EngineError::Io(_) => C::ConnectionFailed,
        EngineError::Http(_) => C::HttpProtocol,
        EngineError::ProxyAuth => C::ProxyAuthRejected,
        EngineError::Proxy(_) | EngineError::ProxyRefused { .. } => C::ProxyFailed,
        EngineError::ResumeCorrupt(_) | EngineError::ResumeVersion { .. } => C::ResumeUnusable,
        EngineError::Unresolved(voltget_core::source::ResolveError::AuthRequired) => C::SourceSignInRequired,
        EngineError::Unresolved(voltget_core::source::ResolveError::Unsafe) => C::BlockedDestination,
        EngineError::Unresolved(voltget_core::source::ResolveError::Network) => C::ConnectionFailed,
        EngineError::Unresolved(voltget_core::source::ResolveError::TooManyRedirects) => C::HttpProtocol,
        // A script, a human check, a form or an expired link: the browser's
        // to get through (`voltget_core::source::contract`).
        EngineError::Unresolved(e) if e.needs_browser() => C::SourceNeedsBrowser,
        EngineError::Unresolved(_) => C::SourceUnresolved,
        _ => C::Internal,
    }
}

/// Whether `url` looks signed or expiring: a signature, an expiry or a token
/// in its query (`voltget_core::source::classify::looks_temporary`). Such a
/// link may be single-use or short-lived, so a window does not fetch it just
/// to describe it (owner decision, 2026-10-05); the download fetches it.
pub fn link_looks_temporary(url: &str) -> bool {
    voltget_core::source::classify::looks_temporary(url)
}

/// The media crate's report of a manifest, as the API says it.
fn stream_probe(r: voltget_media::probe::StreamReport) -> StreamProbe {
    use voltget_media::probe::{Format, KeySystem, Presentation, Protection, Verdict};
    fn once(items: impl Iterator<Item = String>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for i in items {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&i)) {
                out.push(i);
            }
        }
        out
    }
    let (protection, key_systems) = match &r.protection {
        Protection::Clear => (StreamProtection::Clear, Vec::new()),
        Protection::Aes128 => (StreamProtection::Aes128, Vec::new()),
        Protection::Drm { systems } => (
            StreamProtection::Drm,
            systems
                .iter()
                .map(|k| match k {
                    KeySystem::Widevine => StreamKeySystem::Widevine,
                    KeySystem::PlayReady => StreamKeySystem::PlayReady,
                    KeySystem::FairPlay => StreamKeySystem::FairPlay,
                    KeySystem::ClearKey => StreamKeySystem::ClearKey,
                    KeySystem::SampleAes => StreamKeySystem::SampleAes,
                    KeySystem::CommonEncryption => StreamKeySystem::CommonEncryption,
                    KeySystem::Other => StreamKeySystem::Other,
                })
                .collect(),
        ),
    };
    let mut heights: Vec<u32> = r.video.iter().filter_map(|v| v.height).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    let (downloadable, refused) = match r.verdict {
        Verdict::Downloadable | Verdict::NeedsMediaPlaylists => (true, None),
        Verdict::Refused(e) => (false, Some(map_media_failure(&media_job::MediaFailure::Media(e)))),
    };
    StreamProbe {
        format: match r.format {
            Format::HlsMaster => StreamFormat::HlsMaster,
            Format::HlsMedia => StreamFormat::HlsMedia,
            Format::Dash => StreamFormat::Dash,
        },
        presentation: match r.presentation {
            Presentation::Vod => StreamPresentation::Vod,
            Presentation::Event => StreamPresentation::Event,
            Presentation::Live => StreamPresentation::Live,
            Presentation::Unknown => StreamPresentation::Unknown,
        },
        protection,
        key_systems,
        heights,
        audio_languages: once(r.audio.into_iter().filter_map(|a| a.language)),
        subtitle_languages: once(r.subtitles.into_iter().filter_map(|s| s.language)),
        duration_secs: r.duration.map(|d| d.as_secs()),
        downloadable,
        refused,
    }
}

fn choice_gone() -> DownloadError {
    DownloadError::new(DownloadErrorKind::Rejected, "The quality you chose is no longer offered. Open the video's page and choose again.").code(ErrorCode::MediaChoiceGone)
}

fn map_media_failure(f: &media_job::MediaFailure) -> DownloadError {
    use media_job::MediaFailure as F;
    use DownloadErrorKind as K;
    use ErrorCode as C;
    match f {
        F::Engine(e) => map_engine_error(e),
        F::Media(e @ voltget_media::MediaError::Unsupported(what)) if e.is_drm() => {
            DownloadError::new(K::Unsupported, format!("This stream is protected ({what}), so only a licensed player can play it")).code(C::MediaDrmProtected)
        }
        F::Media(voltget_media::MediaError::Unsupported(what)) => {
            DownloadError::new(K::Unsupported, format!("VoltGet can't download this stream: {what}")).code(C::MediaUnsupported)
        }
        F::Media(voltget_media::MediaError::ChoiceGone) => choice_gone(),
        F::Extraction(voltget_helpers::ytdlp::YtDlpError::NoFormat(w)) if w.ends_with("no longer offered") => choice_gone(),
        F::Media(voltget_media::MediaError::NoAudioOnlyTrack) => {
            DownloadError::new(K::Unsupported, "This stream has no separate audio track to download").code(C::MediaNoAudioTrack)
        }
        F::Media(voltget_media::MediaError::UnsafeUrl { origin, reason }) => {
            DownloadError::new(K::Rejected, format!("The stream points somewhere VoltGet won't fetch ({origin}: {reason})"))
                .code(C::MediaUnsafeUrl)
                .security(SecurityLevel::Warning)
        }
        F::Media(e) => DownloadError::new(K::Rejected, format!("The stream's manifest can't be used: {e}")).code(C::MediaManifestInvalid),
        F::HelperRequired { helper, why } => {
            DownloadError::new(K::NeedsHelper, format!("{helper} is needed: {why}")).code(C::MediaHelperMissing)
        }
        F::HelperRejected(e) => DownloadError::new(K::NeedsHelper, e.to_string()).code(C::MediaHelperRejected),
        // The same input fails the same way: not retried automatically.
        F::Helper(w) => DownloadError::new(K::Integrity, format!("The media helper failed: {w}")).code(C::MediaHelperFailed),
        F::LinkRefused(e) => map_engine_error(e),
        F::Extraction(e) => DownloadError::new(K::Rejected, e.to_string()).code(C::MediaExtractionFailed),
        F::ContainerUnfit(w) => DownloadError::new(K::Rejected, w.clone()).code(C::MediaNotPlayable),
        F::NotPlayable(w) => {
            DownloadError::new(K::Integrity, format!("The finished file did not pass the playback check: {w}")).code(C::MediaNotPlayable)
        }
        F::MixedContent { host } => DownloadError::new(
            K::Rejected,
            format!("This secure stream loads parts over plain HTTP from {host}, so VoltGet stopped it"),
        )
        .code(C::MediaMixedContent)
        .security(SecurityLevel::Warning),
        F::NotAStream => DownloadError::new(K::Rejected, "That address is not an HLS playlist or DASH manifest").code(C::MediaNotAStream),
        F::NothingCaptured => DownloadError::new(K::Rejected, "The live stream ended or stopped answering before VoltGet could keep any of it").code(C::MediaLiveNothingCaptured),
        F::Storage(e) => DownloadError::new(K::Storage, e.to_string()).code(C::StorageFailed),
        F::Cancelled => DownloadError::new(K::Cancelled, "cancelled").code(C::Cancelled),
    }
}

/// A user-facing limit, validated.
/// A torrent job's category rules: the ones it took, or (the first time,
/// or once its category changed) its category's now, which it then keeps.
/// Seeding, or waiting to (for a slot or its route): another run of it must
/// not start beside that one.
fn seeding_busy(inner: &Inner, id: DownloadId) -> bool {
    inner.seeding.contains_key(&id) || inner.seeding_waiting.contains(&id) || inner.seeding_route_held.contains(&id)
}

/// A finished torrent whose choice of files (`now`, `next`) wants more than it
/// holds: in all, or a file it was not to have and nothing says it has, whole.
fn wants_more(state: DownloadState, downloaded: u64, now: &torrent_job::TorrentJob, next: &torrent_job::TorrentJob, owned: &[owned::OwnedFile]) -> bool {
    let has = |i| next.made_here || now.wants(i) || owned.iter().any(|o| o.index == Some(i) && !o.file.growing && o.file.sample.is_none());
    state == DownloadState::Completed && (next.selected_bytes().is_some_and(|s| s > downloaded) || next.wants_other_than(has))
}

pub(crate) fn category_policy_of(inner: &mut Inner, id: DownloadId) -> Option<categories::TorrentCategoryPolicy> {
    let category = inner.jobs.get(&id)?.category.clone();
    let now = inner.categories.get(&category).and_then(|c| c.torrent);
    let t = inner.jobs.get_mut(&id)?.torrent.as_mut()?;
    match &t.category_policy {
        Some((c, p)) if *c == category => *p,
        _ => {
            t.category_policy = Some((category, now));
            now
        }
    }
}

fn checked_limit(bps: Option<u64>) -> ApiResult<Option<u64>> {
    voltget_core::limiter::validate_limit(bps).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The least either side is ever given while both run: never a stall.
const MIN_CAP_SHARE: u64 = 4 * 1024;

/// Split a global download limit between `http` transfers and `torrents`
/// running now: (the HTTP budget, the torrent engine's limit).
pub(crate) fn split_download_cap(cap: Option<u64>, http: usize, torrents: usize) -> (Option<u64>, Option<u64>) {
    let Some(cap) = cap else { return (None, None) };
    if http == 0 || torrents == 0 {
        return (Some(cap), Some(cap));
    }
    let total = (http + torrents) as u64;
    let torrent_share = (cap.saturating_mul(torrents as u64) / total).clamp(MIN_CAP_SHARE.min(cap), cap);
    let http_share = cap.saturating_sub(torrent_share).max(MIN_CAP_SHARE.min(cap));
    (Some(http_share), Some(torrent_share))
}
/// The engine a finished torrent run hands its live torrent back to.
fn run_engine_for_seeding(engine: &Arc<TorrentEngine>) -> Arc<TorrentEngine> {
    engine.clone()
}


/// A tracker list as the user gave it, checked: trimmed, blank lines and
/// repeats dropped, each an http, https or udp address, at most 50.
/// Each line that is an address as Properties showed it (a part hidden),
/// replaced by the address it was shown for: the first of `known`, not yet
/// used, that shows the same way. A hidden line that stands for none of them
/// (edited where it was hidden) is refused: it must be typed out whole.
fn unmask_trackers(given: Vec<String>, known: &[String]) -> ApiResult<Vec<String>> {
    const HIDDEN: char = '\u{2022}';
    let mut used = vec![false; known.len()];
    let mut out = Vec::with_capacity(given.len());
    for line in given {
        let line = line.trim().to_string();
        if !line.contains(HIDDEN) {
            out.push(line);
            continue;
        }
        let at = known.iter().enumerate().position(|(i, k)| !used[i] && voltget_torrent::share::masked(k) == line);
        let Some(i) = at else {
            return Err(CoreApiError::InvalidRequest(
                "a tracker address with a hidden part was changed: type the whole address again".into(),
            ));
        };
        used[i] = true;
        out.push(known[i].clone());
    }
    Ok(out)
}

fn clean_trackers(given: Vec<String>) -> ApiResult<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for t in given {
        let t = t.trim().to_string();
        if t.is_empty() || out.contains(&t) {
            continue;
        }
        let ok = url::Url::parse(&t).is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "udp") && u.host_str().is_some_and(|h| !h.is_empty()));
        if !ok {
            return Err(CoreApiError::InvalidRequest(format!("not a tracker address: {}", voltget_core::redact::urls(&t))));
        }
        out.push(t);
    }
    if out.len() > 50 {
        return Err(CoreApiError::InvalidRequest("at most 50 trackers".into()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MP3 P-35: every save clones every record and a start holds them all,
    /// so a record's inline size is paid once per download at every save.
    /// The Torrent program's `TorrentJob` (688 bytes inline) and a media
    /// output (232) sat in every HTTP download's record: 3,416 bytes, 7–10 %
    /// slower to build a 10,000-download library and +10 MiB to hold it.
    /// What few downloads have is boxed; this keeps the next such part out
    /// of line too, and says so when one needs to go.
    #[test]
    fn a_download_record_keeps_what_few_downloads_have_out_of_line() {
        let size = std::mem::size_of::<JobRecord>();
        assert!(size <= 2_600, "a download record is {size} bytes inline; box what most downloads never set");
    }

    #[test]
    fn an_engine_failure_carries_its_specific_code() {
        let status = |s: u16| map_engine_error(&EngineError::Status { status: s, context: "probing https://h.example/x?sig=S".into() });
        assert_eq!(status(401).code, ErrorCode::HttpUnauthorized);
        assert_eq!(status(403).code, ErrorCode::HttpForbidden);
        assert_eq!(status(404).code, ErrorCode::HttpNotFound);
        assert_eq!(status(410).code, ErrorCode::HttpGone);
        assert_eq!(status(503).code, ErrorCode::HttpServerError);
        assert_eq!(status(418).code, ErrorCode::HttpRejected);
        assert_eq!(status(530).code, ErrorCode::FtpNotLoggedIn);
        assert!(!status(404).message.contains("sig="), "and the detail is cut to the host");
        let redirect = map_engine_error(&EngineError::InsecureRedirect("h.example".into()));
        assert_eq!(redirect.code, ErrorCode::InsecureRedirect);
        assert_eq!(redirect.security, Some(SecurityLevel::Warning), "VoltGet protected the user");
        assert_eq!(map_engine_error(&EngineError::ProxyAuth).code, ErrorCode::ProxyAuthRejected);
        // A source that could not be resolved safely says why, never where,
        // and only a page that did not answer is worth trying again.
        use voltget_core::source::ResolveError as R;
        let guess = map_engine_error(&EngineError::Unresolved(R::LowConfidence));
        assert_eq!(guess.code, ErrorCode::SourceUnresolved);
        assert!(!guess.retryable && !guess.message.contains("http"), "{}", guess.message);
        let sign_in = map_engine_error(&EngineError::Unresolved(R::AuthRequired));
        assert_eq!((sign_in.code, sign_in.kind), (ErrorCode::SourceSignInRequired, DownloadErrorKind::AuthRequired));
        // The codes follow the resolver's frozen contract, and only the
        // browser can get past these: nothing VoltGet retries by itself.
        for e in [R::ScriptRequired, R::HumanCheck, R::PostOnly, R::Expired, R::AuthRequired, R::NoLink, R::LowConfidence] {
            let mapped = map_engine_error(&EngineError::Unresolved(e));
            let code = serde_json::to_value(mapped.code).unwrap();
            assert_eq!(code.as_str(), Some(voltget_core::source::contract::suggested_error_code(e)), "{e:?}");
            if e.needs_browser() {
                assert!(!mapped.retryable, "{e:?}");
            }
        }
        assert!(map_engine_error(&EngineError::Unresolved(R::PageUnavailable(Some(503)))).retryable);
        assert_eq!(map_engine_error(&EngineError::Unresolved(R::Unsafe)).code, ErrorCode::BlockedDestination);
        assert_eq!(map_engine_error(&EngineError::Cancelled).code, ErrorCode::Cancelled);
        // A window does not fetch a signed or expiring address just to
        // describe it (the Add window's stream facts).
        for signed in ["https://cdn.example/v/master.m3u8?X-Amz-Signature=ab&X-Amz-Expires=600", "https://cdn.example/m.mpd?token=t", "https://cdn.example/m.mpd?Expires=4000000000"] {
            assert!(link_looks_temporary(signed), "{signed}");
        }
        assert!(!link_looks_temporary("https://cdn.example/v/master.m3u8") && !link_looks_temporary("https://cdn.example/v/master.m3u8?lang=de"));
        // DRM has its own code, never retried; anything else unsupported
        // keeps the general one.
        let media = |what: &str| map_media_failure(&media_job::MediaFailure::Media(voltget_media::MediaError::Unsupported(what.into())));
        for drm in ["DRM-protected", "SAMPLE-AES", "KEYFORMAT com.widevine", "FairPlay DRM key (skd:)"] {
            assert_eq!((media(drm).code, media(drm).retryable), (ErrorCode::MediaDrmProtected, false), "{drm}");
        }
        assert_eq!(media("live stream").code, ErrorCode::MediaUnsupported);
        assert_eq!(map_engine_error(&EngineError::Timeout(std::time::Duration::from_secs(3))).code, ErrorCode::Timeout);
        assert_eq!(status(404).security, None, "an ordinary failure is not a security event");
    }

    #[test]
    fn a_torrent_failure_carries_its_specific_code() {
        use voltget_torrent::TorrentError;
        assert_eq!(torrent_job::map_failure(&TorrentError::MetadataTimeout).code, ErrorCode::TorrentNoPeers);
        assert_eq!(torrent_job::map_failure(&TorrentError::AlreadyAdded).code, ErrorCode::TorrentAlreadyAdded);
        let unsafe_path = torrent_job::map_failure(&TorrentError::UnsafePath("..\\x".into()));
        assert_eq!(unsafe_path.code, ErrorCode::TorrentUnsafePath);
        assert_eq!(unsafe_path.security, Some(SecurityLevel::Warning));
        // A setting stands in the way: each says which, and neither is a
        // network failure worth retrying.
        let proxy = torrent_job::map_failure(&TorrentError::NoSafeDiscovery("udp only".into()));
        assert_eq!((proxy.code, proxy.retryable), (ErrorCode::TorrentProxyNoDiscovery, false));
        let mw = torrent_job::map_failure(&TorrentError::NoMultiWanDiscovery("no tracker".into()));
        assert_eq!((mw.code, mw.retryable), (ErrorCode::TorrentMultiWanNoDiscovery, false));
    }
    use super::split_download_cap;

    #[test]
    fn one_download_limit_is_shared_by_http_and_torrents() {
        assert_eq!(split_download_cap(None, 3, 2), (None, None), "no limit, nothing to share");
        // One side idle: the other has all of it.
        assert_eq!(split_download_cap(Some(1_000_000), 2, 0), (Some(1_000_000), Some(1_000_000)));
        assert_eq!(split_download_cap(Some(1_000_000), 0, 1), (Some(1_000_000), Some(1_000_000)));
        // Both: in proportion, and never more than the limit together.
        let (h, t) = split_download_cap(Some(900_000), 2, 1);
        assert_eq!((h, t), (Some(600_000), Some(300_000)));
        let (h, t) = split_download_cap(Some(10_000), 1, 9);
        assert!(h.unwrap() + t.unwrap() <= 10_000 + 4096, "{h:?} {t:?}");
        assert!(h.unwrap() >= 4096, "neither side is starved");
    }
    #[test]
    fn a_download_is_retrying_only_after_a_quiet_spell_with_new_errors() {
        let t0 = std::time::Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = RetryWatch::default();
        assert!(!w.observe(100, 0, at(0)));
        // Errors, but bytes still arriving: not retrying.
        assert!(!w.observe(200, 3, at(1000)));
        // Quiet for under the notice time, with new errors: not yet.
        assert!(!w.observe(200, 5, at(3500)));
        // Quiet long enough, with errors since the last byte: retrying.
        assert!(w.observe(200, 6, at(4100)));
        // One committed byte clears it immediately.
        assert!(!w.observe(201, 6, at(4200)));
        // Quiet but no errors (a slow server): not retrying.
        assert!(!w.observe(201, 6, at(9000)));
    }

    #[test]
    fn engine_errors_map_to_actionable_categories() {
        let changed = map_engine_error(&EngineError::ResourceChanged("etag".into()));
        assert_eq!(changed.kind, DownloadErrorKind::ResourceChanged);
        assert!(!changed.retryable, "retrying a changed file is pointless");
        assert!(!retry::two_versions(&changed));

        // Two versions under one identity: the one ResourceChanged retried,
        // and the one the retry planner bounds (`MAX_TWO_VERSION_RETRIES`).
        let mixed = map_engine_error(&EngineError::InconsistentSource("two requests received different bytes at offset 16384".into()));
        assert_eq!((mixed.kind, mixed.code, mixed.retryable), (DownloadErrorKind::ResourceChanged, ErrorCode::ResourceChanged, true));
        assert!(retry::two_versions(&mixed));
        assert!(!mixed.message.contains("one stream"), "the ladder, not the message, decides the next attempt: {}", mixed.message);

        let auth = map_engine_error(&EngineError::Status {
            status: 403,
            context: "probing".into(),
        });
        assert_eq!(auth.kind, DownloadErrorKind::AuthRequired);

        let net = map_engine_error(&EngineError::Timeout(Duration::from_secs(15)));
        assert_eq!(net.kind, DownloadErrorKind::Network);
        assert!(net.retryable);

        let disk = map_engine_error(&EngineError::DiskWrite {
            offset: 42,
            source: std::io::Error::other("no space"),
        });
        assert_eq!(disk.kind, DownloadErrorKind::Storage);
    }

    #[test]
    fn core_event_json_is_tagged_for_the_frontend() {
        let e = CoreEvent::DownloadStateChanged {
            id: DownloadId(1),
            state: DownloadState::Paused,
            reason: Some("paused by user".into()),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"event\":\"download_state_changed\""), "{json}");
        let back: CoreEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }
}

/// ENG-006: no production or app path runs the engine's earlier transfer
/// loop. The Core's session settings are the engine's default, which runs
/// continuous streams, and no source that ships (the engine, this crate, the
/// CLI, the desktop shell) turns them off.
#[cfg(test)]
mod engine_path_tests {
    use super::*;

    #[test]
    fn the_core_runs_continuous_streams() {
        let cfg = CoreConfig::new(std::env::temp_dir().join("state"), std::env::temp_dir().join("downloads"));
        assert!(cfg.session.continuous_streams);
    }

    #[test]
    fn no_shipped_source_turns_continuous_streams_off() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let mut files = Vec::new();
        let mut dirs: Vec<PathBuf> = ["crates/voltget-core/src", "crates/voltget-app-api/src", "crates/voltget-cli/src", "apps/desktop/src-tauri/src"]
            .iter()
            .map(|d| root.join(d))
            .collect();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())).flatten() {
                let p = entry.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    files.push(p);
                }
            }
        }
        assert!(files.len() > 50, "the sources were found: {}", files.len());
        // Put together here, so this file's own text is not a match.
        let field = "continuous_streams";
        let (set, assign) = (format!("{field}:false"), format!("{field}=false"));
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            let squeezed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            assert!(
                !squeezed.contains(&set) && !squeezed.contains(&assign),
                "{} turns continuous streams off",
                f.display()
            );
        }
    }
}

/// ENG-066: every save keeps the one before it, a store that no longer reads
/// comes back from it (whole, or a download at a time), and a save's temp
/// file a crash left is swept at start.
#[cfg(all(test, windows))]
mod store_backup_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("voltget-eng066-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        dir
    }

    async fn add(core: &VoltGetCore, name: &str) -> DownloadId {
        let mut req = CreateDownloadRequest::new(format!("https://example.invalid/{name}"), "");
        req.file_name = Some(name.into());
        req.start_immediately = false;
        core.create_download(req).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_store_that_no_longer_reads_comes_back_from_its_previous_save() {
        let dir = scratch("whole");
        let start = || {
            let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
            cfg.schedule_ticks = false;
            cfg.network_probe = Some(Arc::new(|| true));
            VoltGetCore::start(cfg)
        };
        let store = dir.join("state").join(STATE_FILE);
        let core = start().await.unwrap();
        let a = add(&core, "a.bin").await;
        core.shutdown().await.unwrap();
        let core = start().await.unwrap();
        add(&core, "b.bin").await;
        core.shutdown().await.unwrap();
        assert!(state_backup(&dir.join("state")).exists(), "a save keeps the one before it");

        // Torn on disk while VoltGet was closed.
        let torn = b"{\"contract_version\": 3, \"jobs\": [{\"id\"".to_vec();
        std::fs::write(&store, &torn).unwrap();
        let core = start().await.unwrap();
        let recovery = core.store_recovery().expect("a recovery to report");
        assert!(recovery.restored_from_previous_save && !recovery.unreadable_store, "{recovery:?}");
        assert_eq!(core.get_download(a).await.unwrap().summary.file_name, "a.bin");
        // The torn store itself is kept, byte for byte.
        let kept = recovery.backup.expect("a copy of the store as it was");
        assert_eq!(std::fs::read(kept).unwrap(), torn);
        core.shutdown().await.unwrap();

        // Neither the store nor its previous save reads: an empty start, as before.
        std::fs::write(&store, &torn).unwrap();
        std::fs::write(state_backup(&dir.join("state")), &torn).unwrap();
        let core = start().await.unwrap();
        let recovery = core.store_recovery().expect("a recovery to report");
        assert!(recovery.unreadable_store && !recovery.restored_from_previous_save, "{recovery:?}");
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_download_that_no_longer_reads_comes_back_from_the_previous_save() {
        let dir = scratch("one");
        let start = || {
            let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
            cfg.schedule_ticks = false;
            cfg.network_probe = Some(Arc::new(|| true));
            VoltGetCore::start(cfg)
        };
        let store = dir.join("state").join(STATE_FILE);
        let core = start().await.unwrap();
        let a = add(&core, "a.bin").await;
        let b = add(&core, "b.bin").await;
        core.shutdown().await.unwrap();
        // The store reads, but one download in it does not.
        let previous = std::fs::read(&store).unwrap();
        std::fs::write(state_backup(&dir.join("state")), &previous).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&previous).unwrap();
        for job in v["jobs"].as_array_mut().unwrap() {
            if job["id"] == serde_json::json!(a.0) {
                *job = serde_json::json!({ "id": a.0, "state": 7 });
            }
        }
        std::fs::write(&store, serde_json::to_vec(&v).unwrap()).unwrap();
        let core = start().await.unwrap();
        let recovery = core.store_recovery().expect("a recovery to report");
        assert!(recovery.restored_from_previous_save, "{recovery:?}");
        assert_eq!(recovery.unreadable_downloads, 0, "{recovery:?}");
        assert_eq!(core.get_download(a).await.unwrap().summary.file_name, "a.bin");
        assert_eq!(core.get_download(b).await.unwrap().summary.file_name, "b.bin");
        core.shutdown().await.unwrap();

        // Without a previous save to take it from, it is set aside as before.
        let _ = std::fs::remove_file(state_backup(&dir.join("state")));
        std::fs::write(&store, serde_json::to_vec(&v).unwrap()).unwrap();
        let core = start().await.unwrap();
        let recovery = core.store_recovery().expect("a recovery to report");
        assert!(!recovery.restored_from_previous_save && recovery.unreadable_downloads == 1, "{recovery:?}");
        assert!(core.get_download(a).await.is_none());
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_crashed_save_s_old_temp_file_is_swept() {
        let dir = scratch("sweep");
        let now = std::time::SystemTime::now();
        let file = |name: &str, age: u64| {
            let p = dir.join(name);
            std::fs::write(&p, b"x").unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - Duration::from_secs(age)).unwrap();
            p
        };
        let stale = file(&format!("{STATE_FILE}.4242.7.tmp"), 120);
        let fresh = file(&format!("{STATE_FILE}.4243.0.tmp"), 1);
        let unrelated = [
            file(&format!("{STATE_FILE}.unreadable-1700000000.bak"), 120),
            file(&format!("{STATE_FILE}.bak"), 120),
            file(&format!("{STATE_FILE}.4242.x.tmp"), 120),
            file(&format!("{STATE_FILE}.4242.tmp"), 120),
            file("other.json.4242.0.tmp", 120),
            file(STATE_FILE, 120),
        ];
        sweep_stale_temps(&dir, now);
        assert!(!stale.exists(), "a crash's temp file is swept");
        assert!(fresh.exists(), "a save that may be in progress is not");
        for p in unrelated {
            assert!(p.exists(), "{} is not a save's temp file", p.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, windows))]
mod secret_migration_tests {
    use super::*;

    /// LEAK-D5: a store whose proxy password and site login were sealed
    /// before V1.0 (one protection for every purpose) still works, and comes
    /// back sealed for each one's own purpose — in the store as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn secrets_sealed_before_v1_are_sealed_again_for_their_purpose_at_start() {
        let dir = std::env::temp_dir().join(format!("voltget-leak-d5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let start = || {
            let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
            cfg.schedule_ticks = false;
            cfg.network_probe = Some(Arc::new(|| true));
            VoltGetCore::start(cfg)
        };
        let core = start().await.unwrap();
        core.set_proxy(Some(crate::ProxyInput { kind: crate::ProxyKind::Http, host: "127.0.0.1".into(), port: 9, username: Some("u".into()), password: Some("proxy-pw".into()), windows_sign_in: false, plain_http_via_get: false }))
            .await
            .unwrap();
        core.set_site_login("https://files.example/a", "me", "site-pw").await.unwrap();
        core.shutdown().await.unwrap();

        // As VoltGet 0.x left them.
        let store = dir.join("state").join("voltget-jobs.json");
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        v["proxy_secret"] = hex::encode(secret::seal_legacy(b"proxy-pw")).into();
        v["site_logins"][0]["sealed_password"] = hex::encode(secret::seal_legacy(b"site-pw")).into();
        std::fs::write(&store, serde_json::to_vec(&v).unwrap()).unwrap();

        let core = start().await.unwrap();
        let mark = hex::encode(b"VG2\0");
        let (proxy, login) = {
            let inner = core.state.inner.lock().await;
            (inner.proxy_secret.clone().unwrap(), inner.site_logins[0].sealed_password.clone())
        };
        assert!(proxy.starts_with(&mark) && login.starts_with(&mark), "sealed again for their purpose");
        assert_eq!(secret::open(secret::Purpose::ProxyPassword, &hex::decode(&proxy).unwrap()).unwrap(), b"proxy-pw");
        assert!(secret::open(secret::Purpose::SiteLogin, &hex::decode(&proxy).unwrap()).is_err(), "and for that purpose only");
        assert_eq!(core.state.site_login_for("https://files.example/b").await.map(|l| l.password).as_deref(), Some("site-pw"));
        core.shutdown().await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        assert_eq!(v["proxy_secret"].as_str(), Some(proxy.as_str()), "written back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn copies(dir: &Path, prefix: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(prefix)).collect();
        v.sort();
        v
    }

    /// MIG-1: the first start of this build on what VoltGet 0.x left keeps the
    /// store and the cloud credentials as they were, byte for byte, before it
    /// seals them again; putting the copies back gives the older build its
    /// own secrets. Once: the next start makes no second copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_store_and_cloud_credentials_sealed_before_v1_are_kept_before_they_are_sealed_again() {
        let dir = std::env::temp_dir().join(format!("voltget-mig1-seal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let state = dir.join("state");
        let start = || {
            let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
            cfg.schedule_ticks = false;
            cfg.network_probe = Some(Arc::new(|| true));
            VoltGetCore::start(cfg)
        };
        let core = start().await.unwrap();
        core.set_proxy(Some(crate::ProxyInput { kind: crate::ProxyKind::Http, host: "127.0.0.1".into(), port: 9, username: Some("u".into()), password: Some("proxy-pw".into()), windows_sign_in: false, plain_http_via_get: false }))
            .await
            .unwrap();
        core.shutdown().await.unwrap();

        // As VoltGet 0.x left them.
        let store = state.join(STATE_FILE);
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        let legacy = hex::encode(secret::seal_legacy(b"proxy-pw"));
        v["proxy_secret"] = legacy.clone().into();
        let old_store = serde_json::to_vec(&v).unwrap();
        std::fs::write(&store, &old_store).unwrap();
        let cloud_file = cloud::secrets_path(&state);
        let legacy_cloud = hex::encode(secret::seal_legacy(br#"{"key":"cloud-secret"}"#));
        let old_cloud = serde_json::to_vec(&serde_json::json!({ "1": legacy_cloud })).unwrap();
        std::fs::write(&cloud_file, &old_cloud).unwrap();

        let core = start().await.unwrap();
        assert!(core.store_recovery().is_none(), "an upgrade, not a repair: no notice");
        core.shutdown().await.unwrap();
        let kept = copies(&state, &format!("{STATE_FILE}.before-migration-sealed-before-1.0-"));
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read(&kept[0]).unwrap(), old_store, "the store as 0.x left it");
        let kept_cloud = copies(&state, "cloud-secrets.json.before-migration-sealed-before-1.0-");
        assert_eq!(kept_cloud.len(), 1, "{kept_cloud:?}");
        assert_eq!(std::fs::read(&kept_cloud[0]).unwrap(), old_cloud, "the cloud credentials as 0.x left them");
        // Migrated on disk: sealed for their purpose, not the old way.
        let now: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        assert_ne!(now["proxy_secret"].as_str(), Some(legacy.as_str()));
        let now_cloud: serde_json::Value = serde_json::from_slice(&std::fs::read(&cloud_file).unwrap()).unwrap();
        assert_ne!(now_cloud["1"].as_str(), Some(legacy_cloud.as_str()));
        // Going back: the copy holds what the older build can open.
        let back: serde_json::Value = serde_json::from_slice(&std::fs::read(&kept[0]).unwrap()).unwrap();
        assert_eq!(secret::open_legacy(&hex::decode(back["proxy_secret"].as_str().unwrap()).unwrap()).unwrap(), b"proxy-pw");

        // The next start: nothing older is left to keep.
        let core = start().await.unwrap();
        core.shutdown().await.unwrap();
        assert_eq!(copies(&state, &format!("{STATE_FILE}.before-migration-")).len(), 1);
        assert_eq!(copies(&state, "cloud-secrets.json.before-migration-").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// MIG-1: a store an older contract wrote is copied aside, as it was,
    /// before this build writes it at its own contract, and written at once,
    /// so the copy is made one time. An interrupted earlier start (the copy
    /// made, the store not yet written, a save's temp file left) changes
    /// nothing: the store loads, the earlier copy is the one kept. A store
    /// both older and damaged gets the repair's copy only.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_store_from_an_older_contract_is_kept_once_before_it_is_migrated() {
        let dir = std::env::temp_dir().join(format!("voltget-mig1-contract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let state = dir.join("state");
        let start = || {
            let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
            cfg.schedule_ticks = false;
            cfg.network_probe = Some(Arc::new(|| true));
            VoltGetCore::start(cfg)
        };
        let core = start().await.unwrap();
        let mut req = CreateDownloadRequest::new("https://example.invalid/old.bin", "");
        req.file_name = Some("old.bin".into());
        req.start_immediately = false;
        let id = core.create_download(req).await.unwrap();
        core.shutdown().await.unwrap();
        let store = state.join(STATE_FILE);
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        v["contract_version"] = 2.into();
        let old_store = serde_json::to_vec(&v).unwrap();
        std::fs::write(&store, &old_store).unwrap();

        let core = start().await.unwrap();
        assert!(core.store_recovery().is_none(), "an upgrade, not a repair: no notice");
        assert_eq!(core.get_download(id).await.unwrap().summary.file_name, "old.bin");
        // Written at this build's contract at start, before any change.
        let now: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        assert_eq!(now["contract_version"], CONTRACT_VERSION);
        core.shutdown().await.unwrap();
        let kept = copies(&state, &format!("{STATE_FILE}.before-migration-contract-2-"));
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read(&kept[0]).unwrap(), old_store, "byte for byte");

        // Interrupted: the old store is back (a start that copied it and was
        // killed before writing), with a save's torn temp file beside it.
        std::fs::write(&store, &old_store).unwrap();
        std::fs::write(state.join(format!("{STATE_FILE}.4242.0.tmp")), b"{\"contract_version\": 3, \"jobs\": [{\"id\"").unwrap();
        let core = start().await.unwrap();
        assert!(core.store_recovery().is_none());
        assert_eq!(core.get_download(id).await.unwrap().summary.file_name, "old.bin", "the store, not the torn temp file");
        core.shutdown().await.unwrap();
        assert_eq!(copies(&state, &format!("{STATE_FILE}.before-migration-")), kept, "the first copy is the one kept");

        // Older and damaged: the repair's copy is the copy.
        let mut v: serde_json::Value = serde_json::from_slice(&old_store).unwrap();
        v["contract_version"] = 1.into();
        v["jobs"].as_array_mut().unwrap().push(serde_json::json!({ "id": 99, "state": 7 }));
        std::fs::write(&store, serde_json::to_vec(&v).unwrap()).unwrap();
        let core = start().await.unwrap();
        let recovery = core.store_recovery().expect("a download set aside");
        assert!(recovery.backup.is_some());
        assert_eq!(core.get_download(id).await.unwrap().summary.file_name, "old.bin");
        core.shutdown().await.unwrap();
        assert_eq!(copies(&state, &format!("{STATE_FILE}.before-migration-")), kept, "no second copy beside the repair's");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Program 06: which session a torrent runs on, for every way a user can
/// choose adapters. The defect: with Ethernet holding Windows' default route
/// and only Wi-Fi allowed, the torrent waited for ever.
#[cfg(test)]
mod torrent_adapter_binding_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use voltget_core::interfaces::{DefaultRoutes, InterfaceId, InterfaceKind, MeteredHint, OperState};

    const ETH: u32 = 3;
    const WIFI: u32 = 12;
    const PHONE: u32 = 20;

    fn adapter(index: u32, name: &str, kind: InterfaceKind, last: u8) -> NetInterface {
        NetInterface {
            id: InterfaceId::new(index),
            ipv6_if_index: index,
            name: name.into(),
            description: format!("{name} (test)"),
            kind,
            oper_state: OperState::Up,
            ipv4: vec![Ipv4Addr::new(10, 0, 0, last)],
            ipv6: vec![],
            has_gateway: true,
            link_speed_bps: Some(100_000_000),
            mtu: Some(1500),
            metered_hint: MeteredHint::Unmetered,
        }
    }
    fn eth() -> NetInterface {
        adapter(ETH, "Ethernet", InterfaceKind::Ethernet, 3)
    }
    fn wifi() -> NetInterface {
        adapter(WIFI, "Wi-Fi", InterfaceKind::WiFi, 12)
    }
    fn addr(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
    }
    /// Windows routes over Ethernet, as on the owner's machine.
    const ROUTE_ETH: DefaultRoutes = DefaultRoutes { v4: Some(ETH), v6: None };

    fn settings(multi_wan: bool, excluded: &[u32]) -> GlobalSettings {
        GlobalSettings {
            torrent_multi_wan: multi_wan,
            default_interfaces: InterfacePolicy { excluded: excluded.to_vec(), ..Default::default() },
            ..Default::default()
        }
    }
    fn bound(s: &GlobalSettings, listed: Vec<NetInterface>, policy: &DownloadPolicy, routes: DefaultRoutes) -> Option<Vec<IpAddr>> {
        multi_wan_adapters(s, listed, &Default::default(), policy, routes)
    }
    fn pinned(index: u32) -> DownloadPolicy {
        DownloadPolicy { interfaces: InterfacePolicy { pinned: Some(index), ..Default::default() }, ..Default::default() }
    }

    /// SEC-06: under a VPN that holds the default route, a download uses the
    /// VPN alone; with no VPN, nothing changes.
    #[test]
    fn a_vpn_holding_the_default_route_carries_the_download() {
        const WG: u32 = 40;
        let mut wg = adapter(WG, "WireGuard Tunnel", InterfaceKind::Vpn, 40);
        wg.has_gateway = false;
        let none = InterfacePolicy::default();
        let any = DownloadPolicy::default();
        let via_wg = DefaultRoutes { v4: Some(WG), v6: None };
        let got = route_through_tunnel(&[eth(), wifi(), wg.clone()], &none, &any, via_wg).expect("the tunnel");
        assert_eq!(got.id.if_index, WG);
        // An IPv6-only tunnel (Teredo, 6to4) holding only IPv6's route does
        // not take IPv4 downloads.
        let mut teredo = adapter(50, "Teredo", InterfaceKind::Tunnel, 50);
        teredo.ipv4 = vec![];
        teredo.ipv6 = vec!["2001::1".parse().unwrap()];
        assert!(route_through_tunnel(&[eth(), teredo], &none, &any, DefaultRoutes { v4: Some(ETH), v6: Some(50) }).is_none());
        // No VPN route: the selection is untouched.
        assert!(route_through_tunnel(&[eth(), wifi(), wg.clone()], &none, &any, ROUTE_ETH).is_none());
        assert!(route_through_tunnel(&[eth(), wifi()], &none, &any, DefaultRoutes::default()).is_none());
        // The user's own choice wins: pinned, chosen, or the VPN excluded.
        assert!(route_through_tunnel(&[eth(), wg.clone()], &none, &pinned(ETH), via_wg).is_none());
        let chosen = DownloadPolicy { interfaces: InterfacePolicy { allowed: vec![ETH], ..Default::default() }, ..Default::default() };
        assert!(route_through_tunnel(&[eth(), wg.clone()], &none, &chosen, via_wg).is_none());
        let no_vpn = InterfacePolicy { excluded: vec![WG], ..Default::default() };
        assert!(route_through_tunnel(&[eth(), wg.clone()], &no_vpn, &any, via_wg).is_none());
        // A tunnel that is down is not used.
        let mut down = wg;
        down.oper_state = OperState::Down;
        assert!(route_through_tunnel(&[eth(), down], &none, &any, via_wg).is_none());
    }

    /// A-01: a tunnel that holds the route without an address of its own (it
    /// borrows another's), or with an IPv6 one alone, is still the way out.
    /// A connection over it is then refused (`bound_socket`), and nothing is
    /// sent past it: not a download, not a torrent, not the DHT.
    #[test]
    fn a_tunnel_without_an_ipv4_address_is_never_gone_round() {
        const TUN: u32 = 41;
        let via = DefaultRoutes { v4: Some(TUN), v6: None };
        for v6 in [vec![], vec!["2001:db8::2".parse().unwrap()]] {
            let mut tun = adapter(TUN, "tun0", InterfaceKind::Vpn, 41);
            tun.ipv4 = vec![];
            tun.ipv6 = v6;
            tun.has_gateway = false;
            let listed = vec![eth(), wifi(), tun];
            let got = route_through_tunnel(&listed, &InterfacePolicy::default(), &DownloadPolicy::default(), via);
            assert_eq!(got.map(|i| i.id.if_index), Some(TUN));
            assert_eq!(bound(&settings(true, &[]), listed.clone(), &DownloadPolicy::default(), via), None, "a torrent bound to the cards");
            let listen = torrent_listen_only(&listed, &InterfacePolicy::default(), &Default::default(), via).expect("only the tunnel");
            assert!(!listen.contains(&addr(3)) && !listen.contains(&addr(12)), "{listen:?}");
        }
    }

    /// A-01: a VPN that carries IPv4 alone while a network card has IPv6: a
    /// torrent's IPv6 peers, trackers and web seeds would be reached by the
    /// card. All of IPv6 is blocked for torrents then, and only then.
    #[test]
    fn ipv6_is_blocked_only_while_the_vpn_on_the_way_out_carries_none() {
        const WG: u32 = 40;
        let mut wg = adapter(WG, "WireGuard Tunnel", InterfaceKind::Vpn, 40);
        wg.has_gateway = false;
        let none = InterfacePolicy::default();
        let listed = [eth(), wifi(), wg];
        let blocked = |rules: &InterfacePolicy, v4: Option<u32>, v6: Option<u32>| ipv6_outside_the_tunnel(&listed, rules, DefaultRoutes { v4, v6 });
        assert!(blocked(&none, Some(WG), Some(ETH)), "IPv6 leaves by the card");
        assert!(blocked(&none, Some(WG), None), "no IPv6 now: nothing is lost, and a card may get it at any moment");
        assert!(!blocked(&none, Some(WG), Some(WG)), "the VPN carries both");
        assert!(!blocked(&none, Some(ETH), Some(ETH)), "no VPN");
        assert!(!blocked(&none, Some(ETH), Some(WIFI)), "no VPN, one card for each");
        assert!(!blocked(&none, None, None), "no network");
        let no_vpn = InterfacePolicy { excluded: vec![WG], ..Default::default() };
        assert!(!blocked(&no_vpn, Some(WG), Some(ETH)), "a VPN the user excluded is not what torrents go through");
    }

    /// A-01: on a network with IPv6 alone, a translation device (464XLAT's
    /// `clat`, DS-Lite) carries IPv4, with an address of the block set aside
    /// for that (RFC 7335). It is no VPN: the network card's IPv6 is what the
    /// network has.
    #[test]
    fn ipv6_is_not_blocked_beside_a_translation_device() {
        const CLAT: u32 = 41;
        for (last, blocked) in [(1, false), (7, false), (8, true)] {
            let mut clat = adapter(CLAT, "clat", InterfaceKind::Vpn, 41);
            clat.ipv4 = vec![Ipv4Addr::new(192, 0, 0, last)];
            let listed = [wifi(), clat];
            let got = ipv6_outside_the_tunnel(&listed, &InterfacePolicy::default(), DefaultRoutes { v4: Some(CLAT), v6: Some(WIFI) });
            assert_eq!(got, blocked, "192.0.0.{last}");
        }
    }

    /// A-01: the user excluded Ethernet and an IPv4-only VPN is the way out:
    /// Ethernet still has the IPv6 route, over which no torrent goes while
    /// all of IPv6 is blocked for them. It is no reason to wait then.
    #[test]
    fn an_excluded_cards_ipv6_route_holds_no_torrent_while_ipv6_is_blocked() {
        const WG: u32 = 40;
        let mut wg = adapter(WG, "WireGuard Tunnel", InterfaceKind::Vpn, 40);
        wg.has_gateway = false;
        let listed = [eth(), wifi(), wg];
        let any = DownloadPolicy::default();
        let used_up = std::collections::BTreeSet::from([eth().name.to_lowercase()]);
        let mut s = settings(false, &[ETH]);
        let vpn = DefaultRoutes { v4: Some(WG), v6: Some(ETH) };
        assert_eq!(torrent_route_ruled_out(&listed, &s, &any, vpn), None);
        assert_eq!(torrent_route_spent(&listed, &s, &used_up, vpn), None);
        // With no VPN its IPv6 is used, and the rule holds.
        let cards = DefaultRoutes { v4: Some(WIFI), v6: Some(ETH) };
        assert!(torrent_route_ruled_out(&listed, &s, &any, cards).is_some());
        assert!(torrent_route_spent(&listed, &s, &used_up, cards).is_some());
        // Through a SOCKS5 proxy IPv6 is not blocked, and the proxy itself
        // may be reached over it.
        s.proxy = Some(ProxySettings { kind: ProxyKind::Socks5, host: "proxy.example".into(), port: 1080, username: None, has_password: false, bypass: vec![], windows_sign_in: false, plain_http_via_get: false });
        assert!(torrent_route_ruled_out(&listed, &s, &any, vpn).is_some());
        assert!(torrent_route_spent(&listed, &s, &used_up, vpn).is_some());
    }

    /// A-01: a VPN that carries everything leaves the user's own network to
    /// the network card. A transfer from there is not outside the VPN, and
    /// through the VPN it would not arrive: it stays.
    #[tokio::test]
    async fn a_transfer_from_the_own_network_stays_on_its_card() {
        for near in ["ftp://192.168.1.10/big.bin", "ftp://ann@10.0.0.5:2121/a/b", "https://172.20.0.1/live.m3u8", "ftp://[fd00::5]/x", "http://169.254.3.4/x"] {
            assert!(in_own_network(near, false).await, "{near}");
        }
        // This computer is reached without any adapter; the rest is far away
        // or, through a proxy, not reached from here.
        for far in ["ftp://127.0.0.1/x", "ftp://[::1]/x", "ftp://localhost/x", "ftp://8.8.8.8/x", "https://[2606:4700::1111]/x", "not an address"] {
            assert!(!in_own_network(far, false).await, "{far}");
        }
        assert!(!in_own_network("http://192.168.1.10/x", true).await);

        let mut wg = adapter(40, "WireGuard Tunnel", InterfaceKind::Vpn, 40);
        wg.has_gateway = false;
        let leaves = |movable: bool, near: bool, on: NetInterface| Fixed::new(&[Arc::new(on)], Arc::new(AtomicBool::new(movable)), near).leaves_for(&wg);
        assert!(leaves(true, false, eth()));
        assert!(!leaves(true, true, eth()), "from the own network");
        assert!(!leaves(false, false, eth()), "it would lose what it has");
        assert!(!leaves(true, false, wg.clone()), "it is on the VPN");
    }

    /// A-01: the engine follows it: at its start, from the next torrent that
    /// starts, and on every check, back again included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_torrent_engine_blocks_ipv6_with_the_vpn_that_carries_none() {
        use std::sync::atomic::AtomicU32;
        const WG: u32 = 40;
        let dir = std::env::temp_dir().join(format!("voltget-a01-ipv6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.schedule_ticks = false;
        // The check runs when the test asks for it, not by itself.
        cfg.retry_timing.tick = Duration::from_secs(3600);
        cfg.torrent.dht = false;
        cfg.torrent.local_discovery = false;
        cfg.torrent.disable_trackers = true;
        let mut wg = adapter(WG, "WireGuard Tunnel", InterfaceKind::Vpn, 40);
        wg.has_gateway = false;
        // The engine listens there: an address this machine has.
        wg.ipv4 = vec![Ipv4Addr::LOCALHOST];
        cfg.interfaces = InterfaceSource::Fixed(vec![eth(), wg]);
        let v4 = Arc::new(AtomicU32::new(WG));
        let asked = v4.clone();
        cfg.route_probe = Some(Arc::new(move || DefaultRoutes { v4: Some(asked.load(Ordering::Relaxed)), v6: Some(ETH) }));
        let core = VoltGetCore::start(cfg).await.unwrap();

        let engine = core.torrent_engine().await.unwrap();
        assert!(engine.ipv6_blocked(), "from its start");
        v4.store(ETH, Ordering::Relaxed);
        core.torrent_route_tick().await;
        assert!(!engine.ipv6_blocked(), "the VPN is gone");
        v4.store(WG, Ordering::Relaxed);
        core.torrent_engine().await.unwrap();
        assert!(engine.ipv6_blocked(), "a torrent that starts now does not wait for the check");
        v4.store(ETH, Ordering::Relaxed);
        core.torrent_route_tick().await;
        v4.store(WG, Ordering::Relaxed);
        core.torrent_route_tick().await;
        assert!(engine.ipv6_blocked(), "the check alone");
        drop(engine);
        core.shutdown().await.unwrap();
        drop(core);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A-01: what is stopped for a VPN that connects goes on with what it
    /// has, or is not stopped.
    #[test]
    fn a_download_is_moved_only_when_it_keeps_its_bytes() {
        use voltget_core::probe::{RangeSupport, ResourceIdentity, Validator};
        let file = |validator, range_capable| ResourceIdentity { final_url: String::new(), size: 1 << 20, validator, content_type: None, range_capable };
        let strong = || Validator::Strong("\"v1\"".into());
        assert!(resumes_with_its_bytes(RangeSupport::Supported, &file(strong(), true)));
        // Resumed on weak evidence alone, it starts over.
        assert!(!resumes_with_its_bytes(RangeSupport::Supported, &file(Validator::Weak("v1".into()), true)));
        assert!(!resumes_with_its_bytes(RangeSupport::Supported, &file(Validator::LastModified("Tue, 22 Dec 2026 10:00:00 GMT".into()), true)));
        assert!(!resumes_with_its_bytes(RangeSupport::Supported, &file(Validator::None, true)));
        // One stream from its first byte to its last.
        assert!(!resumes_with_its_bytes(RangeSupport::IgnoresRange, &file(strong(), false)));
        assert!(!resumes_with_its_bytes(RangeSupport::UnknownLength, &file(strong(), true)));
        // FTP: whether its server takes REST.
        assert!(resumes_with_its_bytes(RangeSupport::OneConnection, &file(Validator::None, true)));
        assert!(!resumes_with_its_bytes(RangeSupport::OneConnection, &file(Validator::None, false)));
    }

    /// A core on this machine's own adapters, their list kept for an hour,
    /// with the way out `routes` says.
    async fn core_on_this_machine(tag: &str, routes: impl Fn() -> DefaultRoutes + Send + Sync + 'static) -> (VoltGetCore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("voltget-a01-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.schedule_ticks = false;
        cfg.network_probe = Some(Arc::new(|| true));
        cfg.interfaces = InterfaceSource::System { refresh: Duration::from_secs(3600) };
        cfg.route_probe = Some(Arc::new(routes));
        (VoltGetCore::start(cfg).await.unwrap(), dir)
    }

    /// A-01: the list of adapters is some seconds old at times, the route is
    /// asked now. A VPN that has just connected is in the route and not in
    /// the list; judged by the old list, a download went out by the card.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_route_over_an_adapter_the_list_does_not_know_reads_the_list_again() {
        // No adapter has this number.
        let (core, dir) = core_on_this_machine("new", || DefaultRoutes { v4: Some(u32::MAX), v6: None }).await;
        let Adapters::System(manager) = &core.adapters else { panic!("this machine's adapters") };
        let before = manager.snapshot().taken_at;
        core.select_interfaces(&DownloadPolicy::default(), false).await;
        assert!(manager.snapshot().taken_at > before, "a download chosen from the old list");
        let before = manager.snapshot().taken_at;
        core.routes_and_adapters();
        assert!(manager.snapshot().taken_at > before, "a torrent chosen from the old list");
        core.shutdown().await.unwrap();
        drop(core);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A-01: so does the check of running torrents. It asked the route now
    /// and judged it by the old list, in which the VPN was missing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_torrent_check_reads_the_list_again_for_a_route_it_does_not_know() {
        let (core, dir) = core_on_this_machine("check", || DefaultRoutes { v4: Some(u32::MAX), v6: None }).await;
        // Something to look after: with nothing, the check looks at nothing.
        core.inner.lock().await.seeding_route_held.insert(DownloadId(1));
        let Adapters::System(manager) = &core.adapters else { panic!("this machine's adapters") };
        let before = manager.snapshot().taken_at;
        core.torrent_route_tick().await;
        assert!(manager.snapshot().taken_at > before, "running torrents judged by the old list");
        core.shutdown().await.unwrap();
        drop(core);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same list serves while the route is over an adapter it knows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_route_over_a_known_adapter_does_not_read_the_list_again() {
        let known = voltget_core::interfaces::enumerate().unwrap().into_iter().find(|i| i.oper_state.is_up() && !i.ipv4.is_empty()).expect("loopback, if nothing else");
        let index = known.id.if_index;
        let (core, dir) = core_on_this_machine("known", move || DefaultRoutes { v4: Some(index), v6: None }).await;
        let Adapters::System(manager) = &core.adapters else { panic!("this machine's adapters") };
        let before = manager.snapshot().taken_at;
        core.select_interfaces(&DownloadPolicy::default(), false).await;
        assert_eq!(manager.snapshot().taken_at, before);
        core.shutdown().await.unwrap();
        drop(core);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wi_fi_alone_is_bound_while_ethernet_holds_the_default_route() {
        // Ethernet excluded for every download, Torrent Multi-WAN off or on.
        for mw in [false, true] {
            let s = settings(mw, &[ETH]);
            assert_eq!(bound(&s, vec![eth(), wifi()], &DownloadPolicy::default(), ROUTE_ETH), Some(vec![addr(12)]), "multi-WAN {mw}");
        }
        // Wi-Fi pinned for this download.
        assert_eq!(bound(&settings(false, &[]), vec![eth(), wifi()], &pinned(WIFI), ROUTE_ETH), Some(vec![addr(12)]));
        // Only Wi-Fi allowed by an explicit selection.
        let only = DownloadPolicy { interfaces: InterfacePolicy { allowed: vec![WIFI], ..Default::default() }, ..Default::default() };
        assert_eq!(bound(&settings(false, &[]), vec![eth(), wifi()], &only, ROUTE_ETH), Some(vec![addr(12)]));
    }

    #[test]
    fn ethernet_alone_on_its_own_route_runs_as_it_always_did() {
        // Wi-Fi excluded, or Ethernet pinned: Windows' route is allowed, so
        // the standard session (DHT and all) carries it.
        assert_eq!(bound(&settings(false, &[WIFI]), vec![eth(), wifi()], &DownloadPolicy::default(), ROUTE_ETH), None);
        assert_eq!(bound(&settings(false, &[]), vec![eth(), wifi()], &pinned(ETH), ROUTE_ETH), None);
        // Nothing excluded, Multi-WAN off: the usual way.
        assert_eq!(bound(&settings(false, &[]), vec![eth(), wifi()], &DownloadPolicy::default(), ROUTE_ETH), None);
    }

    #[test]
    fn dual_wan_is_unchanged() {
        assert_eq!(bound(&settings(true, &[]), vec![eth(), wifi()], &DownloadPolicy::default(), ROUTE_ETH), Some(vec![addr(3), addr(12)]));
        // Multi-WAN with Wi-Fi excluded and the route allowed: the standard session, as before.
        assert_eq!(bound(&settings(true, &[WIFI]), vec![eth(), wifi()], &DownloadPolicy::default(), ROUTE_ETH), None);
    }

    #[test]
    fn an_excluded_adapter_is_never_in_what_a_torrent_is_bound_to() {
        let phone = adapter(PHONE, "Phone", InterfaceKind::Mobile, 20);
        for mw in [false, true] {
            for excluded in [vec![ETH], vec![WIFI], vec![PHONE], vec![ETH, WIFI], vec![ETH, PHONE], vec![WIFI, PHONE]] {
                for route in [ETH, WIFI, PHONE] {
                    let s = settings(mw, &excluded);
                    let got = bound(&s, vec![eth(), wifi(), phone.clone()], &DownloadPolicy::default(), DefaultRoutes { v4: Some(route), v6: None });
                    for x in &excluded {
                        let a = addr(*x as u8);
                        assert!(!got.as_ref().is_some_and(|g| g.contains(&a)), "mw {mw} excluded {excluded:?} route {route}: bound to {got:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn without_multi_wan_a_rerouted_torrent_is_bound_to_one_adapter_only() {
        // Three adapters, the route's one excluded: one link, not an
        // aggregate the user never turned on.
        let phone = adapter(PHONE, "Phone", InterfaceKind::Mobile, 20);
        let got = bound(&settings(false, &[ETH]), vec![eth(), wifi(), phone], &DownloadPolicy::default(), ROUTE_ETH).unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
    }

    #[test]
    fn no_allowed_adapter_means_it_waits_for_its_route() {
        let s = settings(false, &[ETH, WIFI]);
        assert_eq!(bound(&s, vec![eth(), wifi()], &DownloadPolicy::default(), ROUTE_ETH), None);
        assert!(torrent_route_ruled_out(&[eth(), wifi()], &s, &DownloadPolicy::default(), ROUTE_ETH).is_some(), "held: WaitReason::ExcludedRoute");
        // Wi-Fi allowed but gone (down): nothing to bind to either.
        let mut down = wifi();
        down.oper_state = OperState::Down;
        assert_eq!(bound(&settings(false, &[ETH]), vec![eth(), down], &DownloadPolicy::default(), ROUTE_ETH), None);
    }

    #[test]
    fn through_a_socks5_proxy_a_torrent_is_never_bound() {
        // The proxy is the one path, reached over Windows' route: the rule for
        // that route (wait while it is ruled out) is unchanged.
        let mut s = settings(true, &[ETH]);
        s.proxy = Some(ProxySettings { kind: ProxyKind::Socks5, host: "127.0.0.1".into(), port: 1080, username: None, has_password: false, bypass: vec![], windows_sign_in: false, plain_http_via_get: false });
        assert_eq!(bound(&s, vec![eth(), wifi()], &DownloadPolicy::default(), ROUTE_ETH), None);
    }

    // Audit run 3 (RC2 c374b0d0), lead
    // voltget-app-api:lib.rs:multi_wan_adapters-binds-physical-under-vpn-route.
    // SEC-06 for torrents: with Torrent Multi-WAN on and a full-tunnel VPN
    // holding the route, the bound session must not be pinned to the physical
    // cards. Written to fail on RC2 and pass once route_through_tunnel applies.
    #[test]
    fn multi_wan_never_binds_the_physical_cards_while_a_vpn_holds_the_route() {
        if !TorrentEngine::multi_wan_available() {
            eprintln!("SKIPPED: this build has no Multi-WAN engine");
            return;
        }
        const WG: u32 = 40;
        let mut wg = adapter(WG, "WireGuard Tunnel", InterfaceKind::Vpn, 40);
        wg.has_gateway = false;
        let via_wg = DefaultRoutes { v4: Some(WG), v6: None };
        let got = bound(&settings(true, &[]), vec![eth(), wifi(), wg], &DownloadPolicy::default(), via_wg);
        let physical: Vec<IpAddr> = got.clone().unwrap_or_default().into_iter().filter(|a| *a == addr(3) || *a == addr(12)).collect();
        assert!(physical.is_empty(), "torrent connections pinned to the physical cards outside the tunnel: {got:?}");
    }
}

/// RC2 issue 04: a download's peak speed, the bytes moved in the time it
/// transferred, and the run going on now, as the record keeps them.
#[cfg(test)]
mod transfer_record_tests {
    use super::*;

    /// RC2 issue 10 (review): a snapshot whose transport the engine did not
    /// read (a single stream, FTP) says nothing about sockets; one it read
    /// says what it read, 0 included.
    #[test]
    fn socket_counts_are_sent_only_once_the_engine_measured_them() {
        use voltget_core::telemetry::TransportSnapshot;
        assert_eq!(transport_counts(&TransportSnapshot::default()), None, "not measured: no count, never 0");
        assert_eq!(transport_counts(&TransportSnapshot { opened: 2, requests: 5, ..Default::default() }), Some(VoltBoostTransport { open: 0, warm: 0 }), "measured, every socket closed now");
        assert_eq!(transport_counts(&TransportSnapshot { open: 3, warm: 1, opened: 3, requests: 9, ..Default::default() }), Some(VoltBoostTransport { open: 3, warm: 1 }));
    }

    /// RC2 issue 10: the engine's rows reach the contract as they are, the
    /// protocol by name, nothing added.
    #[test]
    fn request_rows_are_carried_as_the_engine_made_them() {
        use voltget_core::telemetry::RequestTelemetry;
        assert!(request_rows_of(&[]).is_empty());
        let r = RequestTelemetry { interface_id: 7, range_start: 1024, range_end: 4096, received_bytes: 100, bps: Some(5000), http: Some("h2"), age_ms: 1500, idle_ms: 20 };
        let rows = request_rows_of(&[r.clone(), RequestTelemetry { http: None, bps: None, ..r }]);
        assert_eq!(rows[0], VoltBoostRequest { interface_id: 7, range_start: 1024, range_end: 4096, received_bytes: 100, speed_bps: Some(5000), http: Some("h2".into()), age_ms: 1500, idle_ms: 20 });
        assert_eq!((rows[1].http.as_deref(), rows[1].speed_bps), (None, None));
    }

    /// RC2 issue 10: a window switches a download's rows on and off; on is
    /// only for a download there is, off never fails.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_rows_are_switched_on_and_off_per_download() {
        let (core, id, dir) = one_download("rows").await;
        assert!(!core.request_rows(id).await, "off by default");
        core.set_request_rows(id, true).await.unwrap();
        assert!(core.request_rows(id).await);
        let other = DownloadId(id.0 + 1000);
        assert!(matches!(core.set_request_rows(other, true).await, Err(CoreApiError::UnknownDownload(x)) if x == other));
        assert!(!core.request_rows(other).await);
        core.set_request_rows(id, false).await.unwrap();
        assert!(!core.request_rows(id).await, "cleared");
        core.set_request_rows(other, false).await.expect("clearing never fails");
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn one_download(tag: &str) -> (VoltGetCore, DownloadId, PathBuf) {
        let dir = std::env::temp_dir().join(format!("voltget-rc2-04-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.schedule_ticks = false;
        cfg.network_probe = Some(Arc::new(|| true));
        let core = VoltGetCore::start(cfg).await.unwrap();
        let mut req = CreateDownloadRequest::new("https://example.invalid/a.bin", "");
        req.file_name = Some("a.bin".into());
        req.start_immediately = false;
        let id = core.create_download(req).await.unwrap();
        (core, id, dir)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_is_timed_counted_and_peaked_live_and_once_it_ends() {
        let (core, id, dir) = one_download("run").await;
        let mut job = core.inner.lock().await.jobs.get(&id).cloned().expect("the record");
        // Never run: nothing measured, nothing claimed.
        let d = job.details();
        assert_eq!((d.transfer_millis, d.transfer_bytes, d.run_started_unix_ms, d.peak_bps), (None, None, None, None));
        assert!(d.throughput.is_empty());

        // A run begins: it is live at once, before it has ended.
        job.begin_run(true);
        let started = job.live_run.expect("live").started_unix_ms;
        job.per_interface = vec![InterfaceContribution { interface_id: 3, interface_name: "Ethernet".into(), bytes: 0, speed_bps: 900, received_bytes: 0 }];
        job.note_speed(900);
        job.run_moved(300);
        job.note_speed(400);
        job.run_moved(250); // a late sample never takes bytes back
        let d = job.details();
        assert_eq!(d.run_started_unix_ms, Some(started));
        assert!(d.transfer_millis.is_some(), "the first run's time shows while it runs");
        assert_eq!(d.transfer_bytes, Some(300));
        assert_eq!(d.peak_bps, Some(900), "the highest speed, not the latest");
        assert_eq!(d.summary.speed_bps, 400);
        assert_eq!(d.throughput.len(), 1, "a point a second");
        assert_eq!(d.throughput[0].speed_bps, 900);

        // It ends after 2 s: its time and bytes are kept, nothing is live.
        job.run_moved(500);
        job.end_run(std::time::Duration::from_millis(2_000));
        let d = job.details();
        assert_eq!((d.transfer_millis, d.transfer_bytes, d.run_started_unix_ms), (Some(2_000), Some(500), None));

        // Kept across a restart; the live run never is.
        job.begin_run(true);
        let back: JobRecord = serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        assert_eq!((back.peak_bps, back.active_bytes, back.active_millis, back.live_run), (900, Some(500), 2_000, None));

        // A torrent's run adds what it fetched, delta by delta.
        job.run_moved_more(100);
        job.run_moved_more(50);
        job.end_run(std::time::Duration::from_millis(1_000));
        assert_eq!((job.active_millis, job.active_bytes), (3_000, Some(650)));

        // A run that cannot tell its bytes: its time counts, the average is
        // no longer claimed.
        job.begin_run(false);
        job.run_moved(10_000);
        job.end_run(std::time::Duration::from_millis(1_000));
        let d = job.details();
        assert_eq!((d.transfer_millis, d.transfer_bytes, d.peak_bps), (Some(4_000), None, Some(900)));
        // No run's finishing was seen: unknown, never 0 (RC2 issue 11).
        assert_eq!((d.finishing_millis, d.finishing_since_unix_ms), (None, None));
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_runs_finishing_is_shown_and_timed_apart_from_its_transfer() {
        // RC2 issue 11: from its last byte a run is finishing (the final save
        // to disk, the checks, the publish): Verifying, with no speed, and
        // its time is not its transfer's.
        let (core, id, dir) = one_download("finishing").await;
        let mut job = core.inner.lock().await.jobs.get(&id).cloned().expect("the record");
        job.state = DownloadState::Downloading;
        job.begin_run(true);
        let started = job.live_run.expect("live").started_unix_ms;
        job.per_interface = vec![InterfaceContribution { interface_id: 3, interface_name: "Ethernet".into(), bytes: 4096, speed_bps: 900, received_bytes: 0 }];
        job.note_speed(900);
        job.retrying = true;
        job.multi_link_active = true;
        job.run_moved(4096);

        // The last byte, 2 s in.
        job.begin_finishing(started + 2_000);
        assert_eq!(job.state, DownloadState::Verifying);
        assert_eq!((job.speed_bps, job.retrying, job.multi_link_active), (0, false, false), "no speed, frozen or otherwise");
        assert!(job.volt_boost.is_none());
        assert_eq!(job.per_interface[0].speed_bps, 0);
        assert_eq!(job.per_interface[0].bytes, 4096, "what each network carried stays");
        assert_eq!(job.peak_bps, 900, "the peak stays");
        // A later sighting never moves its start.
        job.begin_finishing(started + 5_000);
        let d = job.details();
        assert_eq!(d.finishing_since_unix_ms, Some(started + 2_000));
        assert_eq!(d.summary.state, DownloadState::Verifying);

        // It ends 11 s in: 2 s of transfer, 9 s of finishing.
        job.end_run_at(std::time::Duration::from_millis(11_000), started + 11_000);
        assert_eq!((job.active_millis, job.finishing_millis), (2_000, Some(9_000)));
        let d = job.details();
        assert_eq!((d.transfer_millis, d.transfer_bytes, d.finishing_millis, d.finishing_since_unix_ms), (Some(2_000), Some(4096), Some(9_000), None));
        // Kept across a restart.
        let back: JobRecord = serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        assert_eq!((back.active_millis, back.finishing_millis), (2_000, Some(9_000)));

        // A run that transfers again after its finishing began (a damaged
        // block fetched again): its time is transfer again.
        job.state = DownloadState::Downloading;
        job.begin_run(true);
        let s2 = job.live_run.unwrap().started_unix_ms;
        job.begin_finishing(s2 + 500);
        job.state = DownloadState::Downloading;
        job.transfer_resumed();
        job.end_run_at(std::time::Duration::from_millis(3_000), s2 + 3_000);
        assert_eq!((job.active_millis, job.finishing_millis), (5_000, Some(9_000)));

        // A run whose last byte was not seen live: the Core's own measure,
        // nothing else changed; its finishing adds to the earlier runs'.
        job.state = DownloadState::Downloading;
        job.begin_run(true);
        let s3 = job.live_run.unwrap().started_unix_ms;
        job.finishing_since(s3 + 2_500);
        assert_eq!(job.state, DownloadState::Downloading);
        job.end_run_at(std::time::Duration::from_millis(4_000), s3 + 4_000);
        assert_eq!((job.active_millis, job.finishing_millis), (7_500, Some(10_500)));

        // An Add window's run held at its gate (review D3): last byte 1 s in,
        // Download Now 6 s in, done 7 s in: 1 s of transfer, 1 s of
        // finishing, the 5 s wait in neither.
        job.state = DownloadState::Downloading;
        job.begin_run(true);
        let s4 = job.live_run.unwrap().started_unix_ms;
        job.begin_finishing(s4 + 1_000);
        job.live_run.as_mut().unwrap().gate_opened(s4 + 6_000);
        job.end_run_at(std::time::Duration::from_millis(7_000), s4 + 7_000);
        assert_eq!((job.active_millis, job.finishing_millis), (8_500, Some(11_500)));

        // Not a transfer that runs (paused, ended): left as it is.
        job.state = DownloadState::Paused;
        job.speed_bps = 5;
        job.begin_finishing(s3 + 9_000);
        assert_eq!((job.state, job.speed_bps), (DownloadState::Paused, 5));

        // The last report taken in late, the Core busy when it came (review
        // D4): its bytes, network bytes and networks are the record's, and it
        // is finishing. Not for a job that ended meanwhile.
        let net = |bytes| vec![InterfaceContribution { interface_id: 3, interface_name: "Ethernet".into(), bytes, speed_bps: 700, received_bytes: bytes }];
        let before = job.downloaded_bytes;
        job.last_byte_in(8_192, 9_000, net(8_192), 8_192, s3 + 9_500);
        assert_eq!((job.state, job.downloaded_bytes, job.speed_bps), (DownloadState::Paused, before, 5), "ended: left as it is");
        for from in [DownloadState::Probing, DownloadState::Downloading] {
            job.state = from;
            job.downloaded_bytes = 7_000;
            job.begin_run(true);
            let s5 = job.live_run.unwrap().started_unix_ms;
            job.last_byte_in(8_192, 9_000, net(8_192), 8_192, s5 + 1_000);
            assert_eq!((job.state, job.downloaded_bytes, job.network_bytes), (DownloadState::Verifying, 8_192, Some(9_000)), "{from:?}");
            assert_eq!((job.per_interface[0].bytes, job.per_interface[0].speed_bps, job.speed_bps), (8_192, 0, 0));
            assert_eq!(job.details().finishing_since_unix_ms, Some(s5 + 1_000));
        }
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_last_byte_ends_the_transfer_and_the_event_says_finishing() {
        // Every byte of a file of known length: finishing. Not before, not a
        // file of unknown length, not an empty one.
        assert!(transfer_complete(true, 1_000, 1_000));
        assert!(!transfer_complete(true, 1_000, 999));
        assert!(!transfer_complete(false, 0, 1_000));
        assert!(!transfer_complete(true, 0, 0));
        let mut p: DownloadProgress = serde_json::from_value(serde_json::json!({
            "id": 7, "state": "downloading", "downloaded_bytes": 1000, "total_bytes": 1000, "speed_bps": 4096,
            "eta_seconds": 0, "multi_link_active": true, "retrying": true,
            "per_interface": [{ "interface_id": 3, "interface_name": "Ethernet", "bytes": 1000, "speed_bps": 4096 }]
        }))
        .unwrap();
        as_finishing(&mut p);
        assert_eq!((p.state, p.speed_bps, p.eta_seconds, p.retrying, p.multi_link_active), (DownloadState::Verifying, 0, None, false, false));
        assert!(p.volt_boost.is_none());
        assert_eq!((p.per_interface[0].speed_bps, p.per_interface[0].bytes, p.downloaded_bytes), (0, 1000, 1000), "what arrived stays");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_from_before_the_peak_and_the_bytes_reads_them_as_unknown() {
        let (core, id, dir) = one_download("old").await;
        let job = core.inner.lock().await.jobs.get(&id).cloned().expect("the record");
        let mut v = serde_json::to_value(&job).unwrap();
        let o = v.as_object_mut().unwrap();
        assert!(o.contains_key("peak_bps") && o.contains_key("active_bytes"), "both are written: {:?}", o.keys().collect::<Vec<_>>());
        assert!(!o.contains_key("live_run"), "the live run is never written");
        o.remove("peak_bps");
        o.remove("active_bytes");
        // Never run: reads as never measured.
        let old: JobRecord = serde_json::from_value(v.clone()).unwrap();
        assert_eq!((old.peak_bps, old.active_bytes, old.live_run), (0, None, None));
        let d = old.details();
        assert_eq!((d.transfer_millis, d.transfer_bytes, d.peak_bps), (None, None, None));
        // Ran before the bytes were kept: its time is known, its bytes and
        // peak are not, and a 0 is never made up for them.
        v["active_millis"] = serde_json::json!(8_000);
        let mut old: JobRecord = serde_json::from_value(v).unwrap();
        let d = old.details();
        assert_eq!((d.transfer_millis, d.transfer_bytes, d.peak_bps), (Some(8_000), None, None));
        old.begin_run(true);
        old.run_moved(64);
        old.end_run(std::time::Duration::from_millis(1_000));
        assert_eq!((old.active_millis, old.details().transfer_bytes), (9_000, None), "an average over part of the time is not the download's");
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// L4: a sealed secret that cannot be opened because no key is available
/// now (a locked keyring) is kept and written back unchanged, never dropped;
/// one that does not open is dropped as before; a new value that cannot be
/// sealed is never written in clear. The secret store is stood in for by a
/// test opener, so this runs the same on every system.
#[cfg(test)]
mod kept_secrets_tests {
    use super::*;

    /// A stand-in for the secret store's sealing: the purpose, then the value.
    fn fake_seal(purpose: secret::Purpose, plain: &[u8]) -> String {
        let mut out = format!("{purpose:?}|").into_bytes();
        out.extend_from_slice(plain);
        hex::encode(out)
    }

    fn unlocked(purpose: secret::Purpose, sealed: &[u8]) -> std::io::Result<Vec<u8>> {
        let mark = format!("{purpose:?}|");
        sealed.strip_prefix(mark.as_bytes()).map(<[u8]>::to_vec).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "the secret does not open"))
    }

    fn locked(_purpose: secret::Purpose, _sealed: &[u8]) -> std::io::Result<Vec<u8>> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no key now"))
    }

    fn another_key(_purpose: secret::Purpose, _sealed: &[u8]) -> std::io::Result<Vec<u8>> {
        Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the secret does not open"))
    }

    const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Ftracker.example%2FPASSKEY123%2Fannounce";

    async fn record(tag: &str) -> (VoltGetCore, JobRecord, PathBuf) {
        let dir = std::env::temp_dir().join(format!("voltget-l4-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.schedule_ticks = false;
        cfg.network_probe = Some(Arc::new(|| true));
        let core = VoltGetCore::start(cfg).await.unwrap();
        let mut req = CreateDownloadRequest::new("https://example.invalid/a.bin", "");
        req.file_name = Some("a.bin".into());
        req.start_immediately = false;
        let id = core.create_download(req).await.unwrap();
        let mut job = core.inner.lock().await.jobs.get(&id).cloned().expect("the record");
        job.request.cookie = None;
        job.request.authorization = None;
        job.sealed_cookie = Some(fake_seal(secret::Purpose::JobCookie, b"sid=abc"));
        job.sealed_secrets = Some(fake_seal(secret::Purpose::JobLogin, br#"{"authorization":"Bearer t0ken"}"#));
        job.sealed_torrent = Some(fake_seal(secret::Purpose::TorrentAddresses, format!(r#"{{"url":"{MAGNET}"}}"#).as_bytes()));
        (core, job, dir)
    }

    fn opened_with(job: &JobRecord, open: &dyn Fn(secret::Purpose, &[u8]) -> std::io::Result<Vec<u8>>) -> OpenedSecrets {
        open_job_secrets(job.sealed_cookie.as_deref(), job.sealed_secrets.as_deref(), job.sealed_torrent.as_deref(), open)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn secrets_that_cannot_be_opened_now_are_kept_and_written_back_unchanged() {
        let (core, mut job, dir) = record("kept").await;
        let blobs = (job.sealed_cookie.clone(), job.sealed_secrets.clone(), job.sealed_torrent.clone());

        // Read with the keyring locked: nothing opened, nothing dropped, and
        // the torrent is not marked as needing its link.
        let opened = opened_with(&job, &locked);
        let lost = apply_job_secrets(&mut job, opened);
        assert!(!lost, "a locked keyring is not a lost secret");
        assert_eq!((job.sealed_cookie.clone(), job.sealed_secrets.clone(), job.sealed_torrent.clone()), blobs, "kept in memory");
        assert_eq!((job.request.cookie.as_deref(), job.request.authorization.as_deref()), (None, None));

        // Saved: written back byte for byte, through the store's own form.
        let disk = seal_for_disk(job.clone());
        let text = serde_json::to_string(&disk).unwrap();
        assert!(!text.contains("sid=abc") && !text.contains("t0ken") && !text.contains("PASSKEY123"), "nothing in clear: {text}");
        let back: JobRecord = serde_json::from_str(&text).unwrap();
        assert_eq!((back.sealed_cookie.clone(), back.sealed_secrets.clone(), back.sealed_torrent.clone()), blobs, "written back unchanged");
        assert!(!back.torrent_secrets_not_kept);

        // Read again with the keyring open: every secret is back.
        let mut again = back;
        let opened = opened_with(&again, &unlocked);
        let lost = apply_job_secrets(&mut again, opened);
        assert!(!lost);
        assert_eq!(again.request.cookie.as_deref(), Some("sid=abc"));
        assert_eq!(again.request.authorization.as_deref(), Some("Bearer t0ken"));
        assert_eq!(again.request.url, MAGNET);
        assert_eq!((again.sealed_cookie, again.sealed_secrets, again.sealed_torrent), (None, None, None), "opened: no blob kept in memory");

        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_secret_that_does_not_open_is_still_dropped() {
        let (core, mut job, dir) = record("dropped").await;
        let opened = opened_with(&job, &another_key);
        let lost = apply_job_secrets(&mut job, opened);
        assert!(lost, "a torrent's addresses that do not open: it asks for its link again");
        assert_eq!((job.sealed_cookie.clone(), job.sealed_secrets.clone(), job.sealed_torrent.clone()), (None, None, None));
        assert_eq!(job.request.cookie, None);
        // A blob that is not even hexadecimal is dropped too.
        job.sealed_cookie = Some("not hex".into());
        let opened = opened_with(&job, &unlocked);
        let _ = apply_job_secrets(&mut job, opened);
        assert_eq!(job.sealed_cookie, None);
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new value given while an old one is kept sealed: the new one is
    /// sealed and replaces it, or, when it cannot be sealed, neither it nor
    /// the old blob is written. Never in clear.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_value_replaces_a_kept_blob_and_is_never_written_in_clear() {
        let (core, mut job, dir) = record("new").await;
        let old = job.sealed_cookie.clone();
        let opened = opened_with(&job, &locked);
        let _ = apply_job_secrets(&mut job, opened);
        job.request.cookie = Some("sid=fresh-cookie".into());
        let disk = seal_for_disk(job.clone());
        assert_ne!(disk.sealed_cookie, old, "the old cookie is not written back over the new one");
        assert_eq!(disk.request.cookie, None);
        let text = serde_json::to_string(&disk).unwrap();
        assert!(!text.contains("fresh-cookie"), "never in clear: {text}");
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Downloads started together to which the origin gives one name. None has a file on the disk yet when the others ask
/// whether the name is free, so the Core's own list has to say whose it is (Android, 2026-12-14: three files, one path).
#[cfg(test)]
mod one_name_for_all_tests {
    use super::*;
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, OperState};
    use voltget_testserver::{scratch, Behaviour, TestOrigin};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_name_the_origin_gives_to_several_goes_to_one_of_them() {
        let dir = std::env::temp_dir().join(format!("voltget-one-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![NetInterface {
            id: InterfaceId::new(921),
            ipv6_if_index: 921,
            name: "Ethernet".into(),
            description: "synthetic loopback adapter".into(),
            kind: InterfaceKind::Ethernet,
            oper_state: OperState::Up,
            ipv4: vec!["127.0.0.1".parse().unwrap()],
            ipv6: vec![],
            has_gateway: true,
            link_speed_bps: Some(1_000_000_000),
            mtu: Some(1500),
            metered_hint: MeteredHint::Unmetered,
        }]);
        let core = VoltGetCore::start(cfg).await.unwrap();
        let (mut origins, mut adding) = (vec![], vec![]);
        for _ in 0..4 {
            let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
            b.throttle_bps = Some(64 * 1024);
            b.content_disposition = Some("attachment; filename=\"data.bin\"".into());
            b.response_delay = Some(Duration::from_millis(800));
            let origin = TestOrigin::start(b).await.unwrap();
            let (core, req) = (core.state.clone(), CreateDownloadRequest::new(origin.file_url(), ""));
            adding.push(tokio::spawn(async move { core.create_download(req).await.unwrap() }));
            origins.push(origin);
        }
        // All of them are asking now. The answers come while the list cannot be read, so they stand in line for it.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let list = core.state.inner.lock().await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        drop(list);
        let mut ids = vec![];
        for id in adding {
            ids.push(id.await.unwrap());
        }
        // Adding waits for no server (RC4): the names are taken when the answers are read.
        let began = std::time::Instant::now();
        loop {
            let all = core.list_downloads().await;
            if all.iter().all(|d| d.state == DownloadState::Downloading) {
                break;
            }
            assert!(began.elapsed() < Duration::from_secs(10), "not all started: {all:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(ids.len(), 4);
        // Most keep unfinished bytes in a folder of their own, so a shared name shows only here. Where no such folder
        // can be made (Android's shared storage, some drives) they would all write into one part file.
        let all = core.list_downloads().await;
        assert!(all.iter().all(|d| !d.state.is_terminal()), "still under way: {all:?}");
        let names: std::collections::BTreeSet<_> = all.into_iter().map(|d| d.destination).collect();
        assert!(names.len() == 4 && names.iter().any(|n| n.ends_with("data.bin")), "{names:?}");
        core.shutdown().await.unwrap();
        scratch::remove_dir(&dir);
    }
}

/// A Pause that lands while a start is being registered writes Paused at once,
/// and the session is stopped a moment later (`honour_late_stop`). A Resume
/// before that session had ended was dropped without a word: it still counted
/// as running.
#[cfg(test)]
mod resume_while_ending_tests {
    use super::*;
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, OperState};
    use voltget_testserver::{scratch, Behaviour, TestOrigin};

    /// When the Resume comes.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum At {
        /// Before `honour_late_stop` has looked: nothing stops the session yet.
        NotStopped,
        /// Once it is stopped, before the session has read why.
        Stopped,
        /// After the session has read why, before it takes itself off the list.
        Ending,
    }

    /// The list's lock serves in turn: who waits for it first gets it first.
    async fn resumed(at: At) {
        let dir = std::env::temp_dir().join(format!("voltget-resume-{at:?}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![NetInterface {
            id: InterfaceId::new(921),
            ipv6_if_index: 921,
            name: "Ethernet".into(),
            description: "synthetic loopback adapter".into(),
            kind: InterfaceKind::Ethernet,
            oper_state: OperState::Up,
            ipv4: vec!["127.0.0.1".parse().unwrap()],
            ipv6: vec![],
            has_gateway: true,
            link_speed_bps: Some(1_000_000_000),
            mtu: Some(1500),
            metered_hint: MeteredHint::Unmetered,
        }]);
        let core = VoltGetCore::start(cfg).await.unwrap();
        let body = Behaviour::pseudo_random(512 * 1024);
        let mut b = Behaviour::serving(body.clone());
        b.throttle_bps = Some(64 * 1024);
        let origin = TestOrigin::start(b).await.unwrap();
        let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !core.state.inner.lock().await.running.contains_key(&id) {
            assert!(std::time::Instant::now() < deadline, "it never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut inner = core.state.inner.lock().await;
        let job = inner.jobs.get_mut(&id).unwrap();
        (job.wanted, job.state) = (false, DownloadState::Paused);
        if at != At::NotStopped {
            inner.running.get_mut(&id).unwrap().intent = StopIntent::Pause;
        }
        if at == At::Ending {
            inner.running[&id].handle.cancel();
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let state = core.state.clone();
        // `resume` ends in this; by itself it takes the lock once, so its turn is known.
        let resume = tokio::spawn(async move { state.start_download(id).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        if at == At::Stopped {
            inner.running[&id].handle.cancel();
        }
        drop(inner);
        resume.await.unwrap().unwrap();
        if at == At::NotStopped {
            core.state.honour_late_stop(id).await;
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let done = loop {
            let s = core.get_download(id).await.unwrap().summary;
            if s.state == DownloadState::Completed {
                break s;
            }
            assert!(std::time::Instant::now() < deadline, "{at:?}: the Resume was dropped, it is {:?}", s.state);
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(std::fs::read(&done.destination).unwrap() == body[..], "{at:?}: the file is whole");
        core.shutdown().await.unwrap();
        scratch::remove_dir(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_resume_before_the_session_is_stopped_is_kept() {
        resumed(At::NotStopped).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_resume_before_the_session_knows_why_it_ends_is_kept() {
        resumed(At::Stopped).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_resume_after_the_session_read_why_it_ends_is_kept() {
        resumed(At::Ending).await;
    }
}
