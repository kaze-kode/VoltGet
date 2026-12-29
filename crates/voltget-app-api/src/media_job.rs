// SPDX-License-Identifier: AGPL-3.0-only
//! Streamed and site media downloads.
//!
//! ```text
//!  stream URL ─► manifest ─► voltget-media plan ─┐
//!  page URL ─► yt-dlp (extraction only) ─► streams ─┤
//!                                                   ▼
//!      every track downloaded by VoltGet's Core (segments natively; direct files
//!      by the segmented engine) into the job's parts folder
//!                                                   ▼
//!      finalise: one track → the output; separate video + audio → FFmpeg stream
//!      copy; MP3 → FFmpeg encode — into a private temporary file
//!                                                   ▼
//!      validate (ffprobe streams + duration + a decode of the opening seconds)
//!                                                   ▼
//!      renamed to a new name (never over an existing file) ─► Complete
//! ```
//!
//! Every network request goes through the Core's client with the download's
//! context: credentials only to their own origin, no local addresses and no
//! HTTPS → HTTP redirects for browser-sourced work, bounded bodies. yt-dlp's
//! own requests go through a per-job proxy enforcing the same destination
//! policy. Helpers run only as approved builds, with argument arrays, and are
//! cancelled with the job.
//!
//! A job is `Complete` only after the output exists under its final name and
//! validation passed. Until then the parts folder holds the finished tracks,
//! so a failed finalisation can be retried without downloading again; a
//! temporary output from a failed FFmpeg run is deleted, never exposed.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::Uri;
use voltget_core::interfaces::NetInterface;
use voltget_core::net::context::{is_local_address, LocalDestinations, RequestContext};
use voltget_core::limiter::RateLimits;
use voltget_core::net::fetch::{fetch, fetch_to_file_observed, FetchLimits};
use voltget_core::net::proxy::{check_target, Proxy as EngineProxy};
use voltget_core::net::traffic::{Meter, Socket};
use voltget_core::net::InterfaceClient;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::{Error as EngineError, Retryability};
use voltget_helpers::ffmpeg::{self, Container, FfmpegError};
use voltget_helpers::proxy::{PolicyProxy, Upstream, UpstreamConnect};
use voltget_helpers::ytdlp::{self, Delivery, Selection, Want, YtDlpError};
use voltget_helpers::{HelperBinary, HelperError, HelperKind, Helpers, RunOptions};
use voltget_media::hls::{self, Playlist};
use voltget_media::{dash, plan, ContainerHint, Encryption, Limits, MediaError, Quality, Resource, StreamPlan, TrackKind, TrackPlan};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::dto::{CaptureSummary, MediaContainer, MediaOperation, MediaOutput};
use crate::media_pace::SegmentPace;
use url::Url;

mod by_system;
mod finish;
mod live;
mod site;

pub(crate) use site::{extract_for_analysis, list_for_analysis};

/// Resource policy. See docs/MEDIA-HELPERS.md, "Media size and resources".
///
/// * A track that is one whole file (a single-file DASH representation, a
///   one-segment playlist) is downloaded by the Core's segmented engine, as
///   any file is: streamed to disk, resumable, accelerated, no size cap
///   beyond the disk.
/// * An unencrypted segment is streamed to its own file. The cap bounds disk
///   use by one hostile "segment", not memory.
/// * An AES-128 segment is decrypted whole, so it is held in memory; the cap
///   is what bounds memory, times the segment concurrency.
const MAX_STREAMED_SEGMENT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ENCRYPTED_SEGMENT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_KEY_BYTES: u64 = 64;
const IDLE: Duration = Duration::from_secs(30);
/// Tries per manifest, key or segment before the job gives up (and the
/// Core's own retry policy decides what happens next).
const ATTEMPTS: u32 = 6;
/// The first wait before another try; it doubles each time, up to the cap.
const BACKOFF_START: Duration = Duration::from_millis(500);
const BACKOFF_CAP: Duration = Duration::from_secs(8);
/// How many times a job fetches the manifest again when the server refuses
/// its segments (401, 403, 410: typically signed links that expired).
const MAX_REFRESHES: u32 = 2;
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(180);
const FINALISE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Most memory one helper run, and everything it starts, may commit: ample
/// for a whole-file check of a 4K video, a bound on a runaway one.
const HELPER_MEMORY_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
/// The longest an MMS recording may run before it is stopped.
const MMS_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long the user's proxy has to open a tunnel for a helper's request.
const HELPER_TUNNEL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// An HLS playlist or DASH manifest URL.
    Stream,
    /// A video site's page, resolved by yt-dlp.
    Page,
    /// A Windows Media (MMS) stream, recorded by FFmpeg.
    Mms,
    /// A media file at a plain address, post-processed (original audio or MP3).
    File,
}

pub(crate) struct MediaJob {
    /// Which download this is, in the receipt it leaves ([`Published::of`]).
    pub receipt_of: String,
    pub url: Uri,
    pub ctx: RequestContext,
    pub quality: Quality,
    /// The file it becomes (`MediaContainer`).
    pub container: MediaContainer,
    /// The audio language preferred among a stream's tracks
    /// (`MediaRequest::audio_language`).
    pub audio_language: Option<String>,
    pub source: Source,
    pub dest_dir: PathBuf,
    /// Where finished segments wait for assembly: the download's staging
    /// folder (`<id>.media`, on the output's volume), or the folder an
    /// earlier build made beside the output, while that one still exists.
    pub parts_dir: PathBuf,
    /// Output name without extension, already sanitised.
    pub name_stem: String,
    /// The user named the file; a page title does not replace it.
    pub name_from_user: bool,
    pub iface: NetInterface,
    pub interfaces: Vec<Arc<NetInterface>>,
    pub session_cfg: SessionConfig,
    /// The most segments at once; [`SegmentPace`] decides how many below it.
    pub concurrency: usize,
    pub helpers: Option<Arc<Helpers>>,
    /// The system's own muxer, used while there are no `helpers`.
    pub track_tool: Option<Arc<dyn crate::track_tool::TrackTool>>,
    /// Started in a private window: its cookies never touch the disk, even
    /// briefly, so yt-dlp gets none.
    pub private: bool,
    /// The user stopped a live capture and keeps what it captured: set, the
    /// capture ends and what is whole on disk becomes the file. Means
    /// nothing to a download that has an end. See [`live`].
    pub finish: Arc<AtomicBool>,
    /// A live capture's record, kept current as it changes; read by the
    /// caller after the run however it ended, so a paused capture shows
    /// exactly what it kept.
    pub capture: Arc<std::sync::Mutex<Option<CaptureSummary>>>,
    /// Set by the job while stopping it loses nothing: started again, it goes
    /// on with what it has ([`Movable`]). Never during a live capture.
    pub movable: Arc<AtomicBool>,
    /// Exactly which site formats (Video Intelligence V1).
    pub selection: Option<crate::dto::MediaSelection>,
    /// Exactly which stream variant (Video Intelligence V1).
    pub video_pick: Option<plan::VideoPick>,
    /// MP3 preset, for the MP3 quality.
    pub mp3_preset: Option<voltget_media::choices::Mp3Preset>,
    /// Subtitle languages to take, as the source keys them.
    pub subtitles: Vec<String>,
    pub subtitle_mode: crate::dto::SubtitleMode,
    /// The title the person saw, for an MP3's tag.
    pub title_hint: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MediaProgress {
    /// A live capture: what it has kept. Its `bytes` are kept bytes and it
    /// has no total.
    pub capture: Option<CaptureSummary>,
    pub bytes: u64,
    pub segments_done: u64,
    pub segments_total: u64,
    /// A segment is waiting to be tried again and none has finished for a
    /// while. See `DownloadSummary::retrying`.
    pub retrying: bool,
    /// Smoothed over the last seconds; bytes count as each segment lands.
    pub speed_bps: u64,
    /// While finishing (converting to MP3): how far, 0..1, when measurable.
    pub processing: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Finishing has begun: nothing is downloading any more.
    Finalising,
    /// Copying separate video and audio into one file.
    Merging,
    /// Encoding the MP3.
    Converting,
    /// Checking the finished file.
    Verifying,
}

#[derive(Debug)]
pub(crate) struct MediaOutcome {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub output: MediaOutput,
    /// What a live capture kept, and why it ended.
    pub capture: Option<CaptureSummary>,
}

#[derive(Debug)]
pub(crate) enum MediaFailure {
    Engine(EngineError),
    Media(MediaError),
    /// Producing the requested output needs a helper that is not available.
    HelperRequired { helper: &'static str, why: &'static str },
    /// A helper is present but is not an approved build.
    HelperRejected(HelperError),
    Helper(String),
    Extraction(YtDlpError),
    /// An HTTPS stream whose segments or keys are plain HTTP.
    MixedContent { host: String },
    /// The server refused a segment or key (401, 403, 410): usually a signed
    /// link that expired. The job fetches the manifest again and carries on
    /// with fresh links; after [`MAX_REFRESHES`] it fails with the refusal.
    LinkRefused(EngineError),
    NotAStream,
    /// A live stream ended (or could not be read any more) before anything
    /// of it was kept.
    NothingCaptured,
    NotPlayable(String),
    /// The chosen container cannot hold the streams without re-encoding.
    ContainerUnfit(String),
    Storage(std::io::Error),
    Cancelled,
}

impl From<EngineError> for MediaFailure {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::Cancelled => MediaFailure::Cancelled,
            e => MediaFailure::Engine(e),
        }
    }
}
impl From<MediaError> for MediaFailure {
    fn from(e: MediaError) -> Self {
        MediaFailure::Media(e)
    }
}
impl From<std::io::Error> for MediaFailure {
    fn from(e: std::io::Error) -> Self {
        MediaFailure::Storage(e)
    }
}
impl From<FfmpegError> for MediaFailure {
    fn from(e: FfmpegError) -> Self {
        match e {
            FfmpegError::Run(voltget_helpers::RunError::Cancelled) => MediaFailure::Cancelled,
            FfmpegError::NotPlayable(w) => MediaFailure::NotPlayable(w),
            other => MediaFailure::Helper(other.to_string()),
        }
    }
}
impl From<YtDlpError> for MediaFailure {
    fn from(e: YtDlpError) -> Self {
        match e {
            YtDlpError::Run(voltget_helpers::RunError::Cancelled) => MediaFailure::Cancelled,
            other => MediaFailure::Extraction(other),
        }
    }
}

/// One downloaded track waiting in the parts folder.
struct TrackFile {
    path: PathBuf,
    kind: TrackKind,
}

/// Whether a stream is waiting on retries, for the "retrying" notice.
struct RetryState {
    base: std::time::Instant,
    /// Segments currently backing off before another attempt.
    waiting: AtomicU64,
    /// Milliseconds after `base` when a segment last finished.
    last_finish_ms: AtomicU64,
}

impl RetryState {
    fn new() -> Self {
        Self {
            base: std::time::Instant::now(),
            waiting: AtomicU64::new(0),
            last_finish_ms: AtomicU64::new(0),
        }
    }

    fn finished_one(&self) {
        self.last_finish_ms.store(self.base.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn retrying(&self) -> bool {
        let quiet = self.base.elapsed().as_millis() as u64 - self.last_finish_ms.load(Ordering::Relaxed);
        self.waiting.load(Ordering::Relaxed) > 0 && quiet >= crate::dto::RETRY_NOTICE_AFTER.as_millis() as u64
    }

    /// Mark a resource as being retried until the returned guard is dropped,
    /// which is when it finally succeeds or fails.
    fn retrying_one(&self) -> RetryGuard<'_> {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        RetryGuard(self)
    }
}

struct RetryGuard<'a>(&'a RetryState);

impl Drop for RetryGuard<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Says whether the job can be stopped without loss ([`MediaJob::movable`])
/// for as long as it lives; after it, it cannot.
struct Movable<'a>(&'a AtomicBool);

impl<'a> Movable<'a> {
    fn now(flag: &'a AtomicBool, movable: bool) -> Self {
        flag.store(movable, Ordering::Relaxed);
        Self(flag)
    }
}

impl Drop for Movable<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Whether the job's next attempt asks for `file` by the same address, which
/// is what its resume record goes by: the user's own address does not change,
/// and a file beside a stream's manifest is where the manifest is. One that
/// is signed, elsewhere or given by a site may be new each time.
fn asked_for_again(source: Source, stream: &Uri, file: &str) -> bool {
    match source {
        Source::File => true,
        Source::Stream => {
            let manifest = stream.to_string();
            let manifest = manifest.split(['?', '#']).next().unwrap_or_default();
            let folder = manifest.rfind('/').map_or("", |i| &manifest[..=i]);
            !folder.is_empty() && !file.contains('?') && file.starts_with(folder)
        }
        Source::Page | Source::Mms => false,
    }
}

struct Run<'a> {
    job: &'a MediaJob,
    retry: Arc<RetryState>,
    client: Arc<InterfaceClient>,
    ctx: Arc<RequestContext>,
    cancel: Arc<AtomicBool>,
    parts: PathBuf,
    progress: Arc<dyn Fn(MediaProgress) + Send + Sync>,
    bytes: Arc<AtomicU64>,
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    speed: Arc<AtomicU64>,
    /// Bytes of a whole-file track committed so far, before it finishes.
    inflight: Arc<AtomicU64>,
    /// Bytes received from the network in this run, never reset: what the
    /// speed is measured from. `bytes` is progress, and also takes work found
    /// on disk from an earlier attempt, a replan's recount and an engine
    /// download's restored part; none of those was transferred now, so none
    /// of it may read as speed (or as a peak, which is kept).
    moved: Arc<AtomicU64>,
    pace: Arc<std::sync::Mutex<SegmentPace>>,
    /// Combining or checking: progress no longer reports downloading.
    finalising: Arc<AtomicBool>,
    /// A live capture's record so far, for progress.
    capture: Arc<std::sync::Mutex<Option<CaptureSummary>>>,
    /// How long the source plays, when it said (for verification).
    expected: std::sync::Mutex<Option<f64>>,
    /// Subtitle files kept for finishing.
    subtitle_files: std::sync::Mutex<Vec<finish::SubtitleFile>>,
    /// A stream's subtitle tracks, planned with its manifest.
    subtitle_plans: std::sync::Mutex<Vec<(String, voltget_media::plan::SubtitlePlan)>>,
    /// The site's title, when an extractor gave one.
    title: std::sync::Mutex<Option<String>>,
    /// The language the manifest declares for the audio track planned:
    /// what the output's audio is, and what it is tagged with.
    track_language: std::sync::Mutex<Option<String>>,
}

/// How long the media speed is measured over, as the HTTP engine measures
/// its useful bytes over three seconds.
const SPEED_WINDOW: Duration = Duration::from_secs(3);

/// A media job's speed: the bytes that arrived over the last
/// [`SPEED_WINDOW`], divided by at least that window. A single tick's bytes
/// never stand for the speed on their own, so a burst (encrypted segments
/// whole at once, the first second of a run) cannot read as a rate the link
/// never had, nor be kept as the peak (RC2 issue 04, review).
struct SpeedWindow {
    /// (when, bytes arrived so far): the oldest is the newest sample at least
    /// a window old, or the run's start.
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedWindow {
    fn new(start: Instant, arrived: u64) -> Self {
        Self { samples: VecDeque::from([(start, arrived)]) }
    }

    fn rate(&mut self, now: Instant, arrived: u64) -> u64 {
        self.samples.push_back((now, arrived));
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= SPEED_WINDOW {
            self.samples.pop_front();
        }
        let (at, base) = self.samples[0];
        let span = now.duration_since(at).max(SPEED_WINDOW).as_secs_f64();
        (arrived.saturating_sub(base) as f64 / span) as u64
    }
}

pub(crate) async fn run(
    job: MediaJob,
    cancel: Arc<AtomicBool>,
    on_progress: impl Fn(MediaProgress) + Send + Sync + 'static,
    on_phase: impl Fn(Phase) + Send + Sync + 'static,
) -> Result<MediaOutcome, MediaFailure> {
    let tls = voltget_core::net::tls::client_config()?;
    // The session's own client options, not the defaults: manifests and
    // segments must go through the configured proxy like everything else.
    let client = Arc::new(InterfaceClient::new(
        Arc::new(job.iface.clone()),
        tls,
        job.session_cfg.client.clone(),
        Arc::new(AtomicU64::new(0)),
    ));
    tokio::fs::create_dir_all(&job.dest_dir).await?;
    let parts = job.parts_dir.clone();
    // Finished and published by an attempt that ended before the download's
    // record said so: that file is the answer, not a second one beside it.
    if let Some(done) = published_before(&parts, &job.receipt_of).await {
        return Ok(done);
    }
    let r = Run {
        job: &job,
        retry: Arc::new(RetryState::new()),
        client,
        ctx: Arc::new(job.ctx.clone()),
        cancel,
        parts,
        progress: Arc::new(on_progress),
        bytes: Arc::new(AtomicU64::new(0)),
        done: Arc::new(AtomicU64::new(0)),
        total: Arc::new(AtomicU64::new(0)),
        speed: Arc::new(AtomicU64::new(0)),
        inflight: Arc::new(AtomicU64::new(0)),
        moved: Arc::new(AtomicU64::new(0)),
        pace: Arc::new(std::sync::Mutex::new(SegmentPace::new(job.concurrency, Instant::now()))),
        finalising: Arc::new(AtomicBool::new(false)),
        capture: job.capture.clone(),
        expected: std::sync::Mutex::new(None),
        subtitle_files: std::sync::Mutex::new(Vec::new()),
        subtitle_plans: std::sync::Mutex::new(Vec::new()),
        title: std::sync::Mutex::new(None),
        track_language: std::sync::Mutex::new(None),
    };
    let finalising = r.finalising.clone();
    let on_phase = move |phase: Phase| {
        finalising.store(true, Ordering::Relaxed);
        on_phase(phase)
    };

    // Progress arrives when a segment finishes, which never happens while
    // every attempt is failing; a steady tick keeps "retrying" truthful and
    // measures the speed. It falls silent once the output is being finished,
    // so it cannot report "downloading" over "verifying".
    let ticker = {
        let capture = r.capture.clone();
        let (retry, progress, bytes, done, total, speed, finalising, inflight, moved) = (
            r.retry.clone(),
            r.progress.clone(),
            r.bytes.clone(),
            r.done.clone(),
            r.total.clone(),
            r.speed.clone(),
            r.finalising.clone(),
            r.inflight.clone(),
            r.moved.clone(),
        );
        tokio::spawn(async move {
            // The speed counts what arrived, not what progress found: a
            // resume's segments on disk are not a second's transfer.
            let mut window = SpeedWindow::new(Instant::now(), moved.load(Ordering::Relaxed));
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if finalising.load(Ordering::Relaxed) {
                    continue;
                }
                let now = bytes.load(Ordering::Relaxed) + inflight.load(Ordering::Relaxed);
                let next = window.rate(Instant::now(), moved.load(Ordering::Relaxed));
                speed.store(next, Ordering::Relaxed);
                progress(MediaProgress {
                    capture: *capture.lock().unwrap(),
                    bytes: now,
                    segments_done: done.load(Ordering::Relaxed),
                    segments_total: total.load(Ordering::Relaxed),
                    retrying: retry.retrying(),
                    speed_bps: next,
                    processing: None,
                });
            }
        })
    };
    let result = match job.source {
        Source::Stream => async {
            // A capture under way goes on as one, whatever the manifest says
            // now: its kept segments are never replanned away.
            // Boxed: a capture's state is large, and a download that has an
            // end must not carry it on its stack.
            if live::under_way(&r.parts).await {
                return Box::pin(r.capture_live(&on_phase)).await;
            }
            let mut refreshes = 0;
            loop {
                let plan = match r.plan_stream(&job.url, job.quality).await {
                    Ok(plan) => plan,
                    // Live: no end to download to, so it is captured.
                    Err(MediaFailure::Media(e)) if e.is_live() => break Box::pin(r.capture_live(&on_phase)).await,
                    Err(e) => break Err(e),
                };
                match r.download_plan(&plan).await {
                    Ok(tracks) => {
                        // Subtitles after the video: their timing follows its first timestamp.
                        let video = tracks.iter().find(|t| t.kind != TrackKind::Audio).map(|t| t.path.clone());
                        if let Err(e) = r.fetch_stream_subtitles(video.as_deref()).await {
                            break Err(e);
                        }
                        break r.finalise(tracks, plan.needs_transcode, &job.name_stem, &on_phase).await;
                    }
                    // Fresh links from a fresh manifest; finished segments
                    // are kept (the plan's fingerprint ignores query tokens).
                    Err(MediaFailure::LinkRefused(e)) if refreshes < MAX_REFRESHES => {
                        refreshes += 1;
                        tracing::info!(refreshes, error = %e, "a segment was refused; fetching the manifest again");
                    }
                    Err(MediaFailure::LinkRefused(e)) => break Err(MediaFailure::Engine(e)),
                    Err(e) => break Err(e),
                }
            }
        }
        .await,
        Source::Page => r.page(&on_phase).await,
        Source::Mms => r.mms(&on_phase).await,
        Source::File => r.file(&on_phase).await,
    };
    ticker.abort();
    result
}

impl Run<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn report(&self) {
        (self.progress)(MediaProgress {
            capture: *self.capture.lock().unwrap(),
            bytes: self.bytes.load(Ordering::Relaxed),
            segments_done: self.done.load(Ordering::Relaxed),
            segments_total: self.total.load(Ordering::Relaxed),
            retrying: self.retry.retrying(),
            speed_bps: self.speed.load(Ordering::Relaxed),
            processing: None,
        });
    }

    /// Fetch a manifest or playlist, with the same retries as a segment. A
    /// refusal here is final: there is nothing fresher to fetch.
    async fn fetch_manifest(&self, uri: &Uri, max_bytes: u64) -> Result<voltget_core::net::fetch::Fetched, MediaFailure> {
        let pace = self.pace.clone();
        let on_throttle = move || pace.lock().unwrap().on_throttle(Instant::now());
        retrying(&self.cancel, &self.retry, &on_throttle, || guarded(&self.cancel, fetch(&self.client, &self.ctx, uri, None, fetch_limits(max_bytes))))
            .await
            .map_err(|e| match e {
                MediaFailure::LinkRefused(e) => MediaFailure::Engine(e),
                other => other,
            })
    }

    // ── plans ───────────────────────────────────────────────────────────

    async fn plan_stream(&self, url: &Uri, quality: Quality) -> Result<StreamPlan, MediaFailure> {
        let limits = Limits::default();
        let manifest = self.fetch_manifest(url, limits.max_manifest_bytes as u64).await?;
        let base = base_url(&manifest.final_url)?;
        let text = std::str::from_utf8(&manifest.body).map_err(|_| MediaFailure::NotAStream)?;
        // Subtitles are not downloaded yet, so none is asked for.
        let prefs = plan::TrackPreferences { audio_language: self.job.audio_language.clone(), subtitle_language: None, video: self.job.video_pick.clone() };
        let mut subtitle_plans = Vec::new();
        let plan = if looks_like_hls(text) {
            match hls::parse_playlist(&base, text, &limits)? {
                Playlist::Media(media) => {
                    *self.expected.lock().unwrap() = media.end_list.then(|| media.segments.iter().map(|s| s.duration).sum());
                    plan::plan_hls(&media, quality)?
                }
                Playlist::Master(master) => {
                    let selection = plan::select_hls_with(&master, quality, &prefs)?;
                    *self.track_language.lock().unwrap() = selection.audio_language.clone();
                    let primary = self.fetch_playlist(&selection.primary, &limits).await?;
                    *self.expected.lock().unwrap() = primary.end_list.then(|| primary.segments.iter().map(|s| s.duration).sum());
                    let audio = match &selection.audio {
                        Some(u) => Some(self.fetch_playlist(u, &limits).await?),
                        None => None,
                    };
                    // Each subtitle language asked for: its media playlist, planned.
                    for lang in &self.job.subtitles {
                        let want = plan::TrackPreferences { subtitle_language: Some(lang.clone()), ..prefs.clone() };
                        if let Ok(sel) = plan::select_hls_with(&master, quality, &want) {
                            if let Some(url) = sel.subtitles {
                                if let Ok(list) = self.fetch_playlist(&url, &limits).await {
                                    if let Ok(sp) = plan::plan_hls_subtitles(&list, Some(lang)) {
                                        subtitle_plans.push((lang.clone(), sp));
                                    }
                                }
                            }
                        }
                    }
                    plan::plan_hls_selected(&selection, &primary, audio.as_ref())?
                }
            }
        } else if looks_like_mpd(text) {
            match dash::parse_mpd_periods(&base, text, &limits) {
                Ok(periods) if periods.len() > 1 => {
                    // Several periods (ad breaks, chapters): each is planned
                    // with the same choice and joined as its own sequence.
                    // Subtitles are not offered for these (probe), so none
                    // is planned.
                    *self.expected.lock().unwrap() = periods.iter().map(|p| p.duration.map(|d| d.as_secs_f64())).sum::<Option<f64>>();
                    *self.track_language.lock().unwrap() = plan::dash_audio_language(&periods[0].mpd, quality, &prefs);
                    plan::plan_dash_periods(&periods, quality, &prefs)?.joined()
                }
                _ => {
                    let mpd = dash::parse_mpd(&base, text, &limits)?;
                    *self.expected.lock().unwrap() = mpd.media_presentation_duration.map(|d| d.as_secs_f64());
                    for lang in &self.job.subtitles {
                        if let Ok(Some(sp)) = plan::plan_dash_subtitles(&mpd, lang) {
                            subtitle_plans.push((lang.clone(), sp));
                        }
                    }
                    *self.track_language.lock().unwrap() = plan::dash_audio_language(&mpd, quality, &prefs);
                    plan::plan_dash_with(&mpd, quality, &prefs)?
                }
            }
        } else {
            return Err(MediaFailure::NotAStream);
        };
        // An audio language asked for that the stream does not have is
        // refused before anything is fetched: the planner's fallback track
        // is another language, and it must never be labelled as the one
        // chosen.
        if let (Some(want), Some(have)) = (self.job.audio_language.as_deref(), self.track_language.lock().unwrap().as_deref()) {
            if !plan::language_matches(have, want) {
                return Err(MediaFailure::Media(voltget_media::MediaError::Unsupported(format!(
                    "this stream has no \"{want}\" audio; its audio is \"{have}\""
                ))));
            }
        }
        // Refuse output that needs FFmpeg before fetching anything for it.
        if (plan.needs_mux && self.system_tool().is_none()) || plan.needs_transcode {
            self.require_ffmpeg(if plan.needs_mux {
                "this stream keeps video and audio in separate tracks, and combining them needs FFmpeg"
            } else {
                "converting the audio to MP3 needs FFmpeg"
            })
            .await?;
        }
        // Judged from where the manifest actually came from, after redirects.
        check_mixed_content(&manifest.final_url, &plan)?;
        *self.subtitle_plans.lock().unwrap() = subtitle_plans;
        Ok(plan)
    }

    async fn fetch_playlist(&self, url: &Url, limits: &Limits) -> Result<hls::MediaPlaylist, MediaFailure> {
        let got = self.fetch_manifest(&to_uri(url)?, limits.max_manifest_bytes as u64).await?;
        let base = base_url(&got.final_url)?;
        let text = std::str::from_utf8(&got.body).map_err(|_| MediaFailure::NotAStream)?;
        match hls::parse_playlist(&base, text, limits)? {
            Playlist::Media(m) => Ok(m),
            Playlist::Master(_) => Err(MediaFailure::Media(MediaError::Malformed(
                "a variant pointed at another multivariant playlist".into(),
            ))),
        }
    }

    // ── helpers ─────────────────────────────────────────────────────────

    async fn helper(&self, kind: HelperKind, why: &'static str) -> Result<HelperBinary, MediaFailure> {
        let Some(helpers) = &self.job.helpers else {
            return Err(MediaFailure::HelperRequired {
                helper: kind.display_name(),
                why,
            });
        };
        match helpers.resolve(kind).await {
            Ok(b) => Ok(b),
            Err(HelperError::Missing(_)) => Err(MediaFailure::HelperRequired {
                helper: kind.display_name(),
                why,
            }),
            Err(e) => Err(MediaFailure::HelperRejected(e)),
        }
    }

    async fn require_ffmpeg(&self, why: &'static str) -> Result<(HelperBinary, HelperBinary), MediaFailure> {
        Ok((self.helper(HelperKind::Ffmpeg, why).await?, self.helper(HelperKind::Ffprobe, why).await?))
    }

    fn helper_opts(&self, timeout: Duration) -> RunOptions {
        RunOptions {
            priority: voltget_helpers::process::Priority::BelowNormal,
            memory_limit: Some(HELPER_MEMORY_LIMIT),
            ..RunOptions::new(self.parts.join("helper-tmp"), timeout, self.cancel.clone())
        }
    }

    // ── downloading ─────────────────────────────────────────────────────

    /// Download every track of a plan into the parts folder.
    async fn download_plan(&self, plan: &StreamPlan) -> Result<Vec<TrackFile>, MediaFailure> {
        let fp = fingerprint_plan(plan);
        prepare_parts(&self.parts, &fp).await?;
        let total: u64 = plan.tracks.iter().map(|t| t.segments.len() as u64 + u64::from(t.init.is_some())).sum();
        // Counted afresh on each plan (a refresh re-plans): finished work on
        // disk is added back as it is found.
        self.total.store(total, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
        let tracks: Vec<(&TrackPlan, String, &str)> =
            plan.tracks.iter().enumerate().map(|(i, t)| (t, format!("track{i}"), segment_extension(plan.container_hint, t.kind))).collect();
        // What is on disk is kept by the plan's addresses, and a site may
        // give its manifest and all it names new ones each time.
        self.download_tracks(&tracks, self.job.source == Source::Stream).await
    }

    async fn download_track(&self, track: &TrackPlan, name: &str, ext: &str) -> Result<TrackFile, MediaFailure> {
        // Kept by the site's own name for the video and its format.
        let mut files = self.download_tracks(&[(track, name.to_string(), ext)], true).await?;
        Ok(files.remove(0))
    }

    /// Download tracks into the parts folder, each as `<name>.<ext>`.
    ///
    /// A track that is one whole file goes to the Core's engine, one after
    /// another. Every segmented track's segments go through one queue,
    /// interleaved by their place in the presentation, so a stream's audio
    /// arrives beside its video instead of after it (round 93: the 160 audio
    /// segments of a 939 MB DASH video took 5 s once the video was done).
    /// A track joined byte for byte is joined as its segments arrive, in
    /// order (round 93: joining that video after its transfer took 7.4 s on a
    /// hard disk, with nothing downloading meanwhile).
    /// `kept`: the job's next attempt finds the segments this one leaves.
    async fn download_tracks(&self, tracks: &[(&TrackPlan, String, &str)], kept: bool) -> Result<Vec<TrackFile>, MediaFailure> {
        struct Work<'a> {
            slot: usize,
            track: &'a TrackPlan,
            ext: &'a str,
            dir: PathBuf,
            out: PathBuf,
            tmp: PathBuf,
            joiner: Option<Arc<Joiner>>,
        }
        let mut files: Vec<Option<TrackFile>> = tracks.iter().map(|_| None).collect();
        let mut work: Vec<Work<'_>> = Vec::new();
        // (place in the presentation, work index, segment index, resource)
        let mut items: Vec<(f64, usize, u64, Resource, Encryption)> = Vec::new();
        for (slot, (track, name, ext)) in tracks.iter().enumerate() {
            let out = self.parts.join(format!("{name}.{ext}"));
            let dir = self.parts.join(name);
            let mut resources: Vec<(Resource, Encryption)> = Vec::with_capacity(track.segments.len() + 1);
            if let Some(init) = &track.init {
                resources.push((init.clone(), track.init_encryption.clone()));
            }
            for (seg, enc) in track.segments.iter().zip(track.encryption.iter()) {
                resources.push((seg.clone(), enc.clone()));
            }
            let count = resources.len() as u64;
            if let [(whole, Encryption::None)] = resources.as_slice() {
                if whole.byte_range.is_none() {
                    // One file: the Core's engine fetches it like any download.
                    let _ = tokio::fs::remove_dir_all(&dir).await;
                    self.download_whole(whole, &out, name).await?;
                    files[slot] = Some(TrackFile { path: out, kind: track.kind });
                    continue;
                }
            }
            if tokio::fs::try_exists(&out).await.unwrap_or(false) {
                // Assembled by an earlier attempt.
                self.done.fetch_add(count, Ordering::Relaxed);
                if let Ok(m) = tokio::fs::metadata(&out).await {
                    self.bytes.fetch_add(m.len(), Ordering::Relaxed);
                }
                let _ = tokio::fs::remove_dir_all(&dir).await;
                self.report();
                files[slot] = Some(TrackFile { path: out, kind: track.kind });
                continue;
            }
            tokio::fs::create_dir_all(&dir).await?;
            let tmp = out.with_extension(format!("{ext}.tmp"));
            // A transport stream is joined byte for byte even across a
            // discontinuity: that is the stream a player is given, and
            // FFmpeg's MPEG-TS reader corrects the restarted clock when it is
            // remuxed (measured: 2 + 2 s across a reset remuxes to 4.0 s, all
            // 110 frames). Fragmented MP4 has no such correction: joined byte
            // for byte, 2 x 4 s across a reset claimed 4.0 s for its 200
            // frames; joined by sequence, 8.08 s (`join_sequences`).
            let joiner = if track.discontinuities.is_empty() || *ext == "ts" {
                let (d, t) = (dir.clone(), tmp.clone());
                let j = blocking(move || Joiner::open(d, t, count)).await?;
                let (n, len) = j.joined();
                self.done.fetch_add(n, Ordering::Relaxed);
                self.bytes.fetch_add(len, Ordering::Relaxed);
                Some(Arc::new(j))
            } else {
                None
            };
            let at = work.len();
            let skip = joiner.as_ref().map_or(0, |j| j.joined().0);
            for (index, (r, e)) in resources.into_iter().enumerate().skip(skip as usize) {
                items.push(((index as f64 + 0.5) / count as f64, at, index as u64, r, e));
            }
            work.push(Work { slot, track, ext, dir, out, tmp, joiner });
        }
        if !work.is_empty() {
            self.report();
            // Stable: at the same place, tracks keep their order.
            items.sort_by(|a, b| a.0.total_cmp(&b.0));
            let targets: Vec<(PathBuf, Option<Arc<Joiner>>)> = work.iter().map(|w| (w.dir.clone(), w.joiner.clone())).collect();
            let queue = items.into_iter().map(|(_, at, index, resource, encryption)| SegmentItem { at, index, resource, encryption }).collect();
            {
                let _movable = Movable::now(&self.job.movable, kept);
                self.fetch_segments(queue, &targets).await?;
            }
            for w in work {
                match &w.joiner {
                    Some(j) => {
                        let j = j.clone();
                        blocking(move || j.finish()).await?;
                    }
                    None => self.join_sequences(w.track, &w.dir, &w.tmp, w.ext).await?,
                }
                tokio::fs::rename(&w.tmp, &w.out).await?;
                let _ = tokio::fs::remove_dir_all(&w.dir).await;
                files[w.slot] = Some(TrackFile { path: w.out, kind: w.track.kind });
            }
        }
        Ok(files.into_iter().map(|f| f.expect("every track is downloaded or failed")).collect())
    }

    /// A fragmented-MP4 track with discontinuities (HLS `EXT-X-DISCONTINUITY`:
    /// an inserted clip whose clock restarts): each sequence is joined byte
    /// for byte, the initialization section first in each, and the sequences
    /// are joined by FFmpeg so each one's timestamps follow the last. Joined
    /// byte for byte as one, the clock jumps back at every boundary.
    async fn join_sequences(&self, track: &TrackPlan, dir: &Path, out: &Path, ext: &str) -> Result<(), MediaFailure> {
        let ffmpeg = match self.system_tool() {
            Some(_) => None,
            None => Some(self.helper(HelperKind::Ffmpeg, "joining a stream whose parts restart their timestamps needs FFmpeg").await?),
        };
        let first = usize::from(track.init.is_some());
        let mut starts = vec![0usize];
        starts.extend(track.discontinuities.iter().copied().filter(|i| *i > 0 && *i < track.segments.len()));
        starts.dedup();
        let mut parts = Vec::with_capacity(starts.len());
        for (n, start) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(track.segments.len());
            let mut files: Vec<PathBuf> = Vec::new();
            if first == 1 {
                files.push(dir.join(format!("{:06}.seg", 0)));
            }
            files.extend((*start..end).map(|i| dir.join(format!("{:06}.seg", i + first))));
            let part = dir.join(format!("sequence{n:04}.{ext}"));
            let p2 = part.clone();
            tokio::task::spawn_blocking(move || join_files(&files, &p2))
                .await
                .map_err(|e| MediaFailure::Storage(std::io::Error::other(e.to_string())))??;
            parts.push(part);
        }
        // WebM sequences (DASH periods) stay WebM.
        let format = if matches!(ext, "webm" | "weba") { "webm" } else { "mp4" };
        let opts = self.helper_opts(FINALISE_TIMEOUT);
        let _ = tokio::fs::remove_file(out).await;
        match &ffmpeg {
            Some(ffmpeg) => ffmpeg::concat_copy(ffmpeg, &parts, &dir.join("sequences.ffconcat"), out, format, &opts).await?,
            None => self.join_by_system(&parts, out, format).await?,
        }
        for p in parts {
            let _ = tokio::fs::remove_file(p).await;
        }
        Ok(())
    }

    /// Fetch `queue` in order, each segment to `<dir>/<index>.seg` of its
    /// target and, when the target has a joiner, on into its track file.
    async fn fetch_segments(&self, queue: Vec<SegmentItem>, targets: &[(PathBuf, Option<Arc<Joiner>>)]) -> Result<(), MediaFailure> {
        let keys: Arc<Mutex<HashMap<Url, [u8; 16]>>> = Arc::new(Mutex::new(HashMap::new()));
        let mut tasks = tokio::task::JoinSet::new();
        for SegmentItem { at, index, resource, encryption } in queue {
            let (dir, joiner) = &targets[at];
            let joiner = joiner.clone();
            let finished = dir.join(format!("{index:06}.seg"));
            if let Ok(meta) = tokio::fs::metadata(&finished).await {
                // Written whole and renamed into place by an earlier attempt.
                self.done.fetch_add(1, Ordering::Relaxed);
                self.bytes.fetch_add(meta.len(), Ordering::Relaxed);
                if let Some(j) = joiner {
                    blocking(move || j.offer(index)).await?;
                }
                continue;
            }
            // As many at once as the pace allows now; it changes as it learns.
            while tasks.len() >= self.pace.lock().unwrap().limit() {
                match tasks.join_next().await {
                    Some(r) => {
                        if let Err(e) = flatten(r) {
                            return Err(stop_all(tasks, e).await);
                        }
                    }
                    None => break,
                }
            }
            if self.cancelled() {
                return Err(stop_all(tasks, MediaFailure::Cancelled).await);
            }
            let retry = self.retry.clone();
            let (client, ctx, cancel, keys, done, bytes, moved, total, progress, rate, permits, pace, speed) = (
                self.client.clone(),
                self.ctx.clone(),
                self.cancel.clone(),
                keys.clone(),
                self.done.clone(),
                self.bytes.clone(),
                self.moved.clone(),
                self.total.clone(),
                self.progress.clone(),
                self.job.session_cfg.rate.clone(),
                self.job.session_cfg.permits.clone(),
                self.pace.clone(),
                self.speed.clone(),
            );
            tasks.spawn(async move {
                // A segment is a connection like any other: it counts
                // against the global and per-host caps while it runs.
                let _connection = permits.acquire_connection().await.ok_or(MediaFailure::Cancelled)?;
                let started = Instant::now();
                let throttle_pace = pace.clone();
                let on_throttle = move || {
                    let mut p = throttle_pace.lock().unwrap();
                    let from = p.limit();
                    p.on_throttle(Instant::now());
                    tracing::debug!(target: "voltget_app_api::media_pace", from, to = p.limit(), "segment pace: push-back");
                };
                let tmp = finished.with_extension("tmp");
                let written = match &encryption {
                    // A plain segment's bytes count towards the speed as
                    // they arrive (`moved`), so segments running side by side
                    // and finishing in one tick never read as that tick's
                    // transfer; progress still takes a segment when whole.
                    Encryption::None => {
                        let last = AtomicU64::new(0);
                        let observe = |n: u64| {
                            let prev = last.swap(n, Ordering::Relaxed);
                            // a retry starts again from 0, and its bytes arrive again
                            moved.fetch_add(if n >= prev { n - prev } else { n }, Ordering::Relaxed);
                        };
                        stream_resource(&client, &ctx, &cancel, &resource, &tmp, &rate, &retry, &on_throttle, &observe).await?
                    }
                    // An encrypted segment is fetched whole into memory: it
                    // counts when it is whole, spread by the speed window.
                    Encryption::Aes128 { key_uri, iv } => {
                        let data = fetch_resource(&client, &ctx, &cancel, &resource, &retry, &on_throttle).await?;
                        moved.fetch_add(data.len() as u64, Ordering::Relaxed);
                        rate.acquire(data.len() as u64).await;
                        let key = key_for(&client, &ctx, &cancel, &keys, key_uri, &retry, &on_throttle).await?;
                        let plain = hls::decrypt_aes128(&key, iv, &data)?;
                        tokio::fs::write(&tmp, &plain).await?;
                        plain.len() as u64
                    }
                };
                tokio::fs::rename(&tmp, &finished).await?;
                {
                    let mut p = pace.lock().unwrap();
                    let from = p.limit();
                    p.on_segment(written, started, Instant::now());
                    if p.limit() != from {
                        tracing::debug!(target: "voltget_app_api::media_pace", from, to = p.limit(), "segment pace");
                    }
                }
                if let Some(j) = joiner {
                    blocking(move || j.offer(index)).await?;
                }
                bytes.fetch_add(written, Ordering::Relaxed);
                retry.finished_one();
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                progress(MediaProgress {
                    capture: None,
                    bytes: bytes.load(Ordering::Relaxed),
                    segments_done: n,
                    segments_total: total.load(Ordering::Relaxed),
                    retrying: retry.retrying(),
                    speed_bps: speed.load(Ordering::Relaxed),
                    processing: None,
                });
                Ok::<(), MediaFailure>(())
            });
            // Fail fast: a failed segment stops new ones from starting.
            let mut failed = None;
            while let Some(r) = tasks.try_join_next() {
                if let Err(e) = flatten(r) {
                    failed = Some(e);
                }
            }
            if failed.is_none() && self.cancelled() {
                failed = Some(MediaFailure::Cancelled);
            }
            if let Some(e) = failed {
                return Err(stop_all(tasks, e).await);
            }
        }
        while let Some(r) = tasks.join_next().await {
            if let Err(e) = flatten(r) {
                return Err(stop_all(tasks, e).await);
            }
        }
        if self.cancelled() {
            return Err(MediaFailure::Cancelled);
        }
        Ok(())
    }

    /// A track that is one whole resource, through the Core's segmented engine.
    async fn download_whole(&self, resource: &Resource, out: &Path, name: &str) -> Result<(), MediaFailure> {
        let done_marker = self.parts.join(format!("{name}.done"));
        if tokio::fs::try_exists(&done_marker).await.unwrap_or(false) && tokio::fs::try_exists(out).await.unwrap_or(false) {
            self.done.fetch_add(1, Ordering::Relaxed);
            if let Ok(m) = tokio::fs::metadata(out).await {
                self.bytes.fetch_add(m.len(), Ordering::Relaxed);
            }
            self.report();
            return Ok(());
        }
        let mut req = DownloadRequest::new(resource.url.as_str(), out)?;
        req.context = (*self.ctx).clone();
        req.allow_origin_file_name = false;
        if self.run_session(req).await?.is_none() {
            // A server that does not say how long the file is: the engine
            // cannot divide it, so it is streamed as a segment would be.
            self.stream_whole(resource, out).await?;
            self.done.fetch_add(1, Ordering::Relaxed);
            self.report();
        }
        tokio::fs::write(&done_marker, b"").await?;
        Ok(())
    }

    /// One whole file streamed without the engine (its server gives no
    /// length), counted as it arrives: the speed sees each chunk when it
    /// lands, never the whole file in the tick it finishes in, and progress
    /// moves with it (RC2 issue 04). Returns the bytes written.
    pub(super) async fn stream_whole(&self, resource: &Resource, out: &Path) -> Result<u64, MediaFailure> {
        let pace = self.pace.clone();
        let on_throttle = move || pace.lock().unwrap().on_throttle(Instant::now());
        let observe = self.arriving();
        let got = stream_resource(&self.client, &self.ctx, &self.cancel, resource, out, &self.job.session_cfg.rate, &self.retry, &on_throttle, &observe).await;
        self.inflight.store(0, Ordering::Relaxed);
        let written = got?;
        self.bytes.fetch_add(written, Ordering::Relaxed);
        Ok(written)
    }

    /// What a streamed attempt's running totals add: each chunk to the bytes
    /// that arrived (`moved`), the attempt's total as progress in flight. A
    /// retry starts again from 0, and its bytes arrive again.
    fn arriving(&self) -> impl Fn(u64) + Send + Sync {
        let (moved, inflight, last) = (self.moved.clone(), self.inflight.clone(), AtomicU64::new(0));
        move |n| {
            let prev = last.swap(n, Ordering::Relaxed);
            moved.fetch_add(if n >= prev { n - prev } else { n }, Ordering::Relaxed);
            inflight.store(n, Ordering::Relaxed);
        }
    }

    /// Run one engine download inside this job: its progress counts towards
    /// the job, and pausing or cancelling the job stops it. `None` when the
    /// server gives no length, which the engine cannot download.
    async fn run_session(&self, req: DownloadRequest) -> Result<Option<voltget_core::session::DownloadSummary>, MediaFailure> {
        let again = asked_for_again(self.job.source, &self.job.url, &req.url);
        let session = DownloadSession::prepare(req, self.job.session_cfg.clone(), self.job.interfaces.clone()).await?;
        if session.identity().size == 0 {
            return Ok(None);
        }
        let _movable = Movable::now(&self.job.movable, again && crate::resumes_with_its_bytes(session.range_support(), session.identity()));
        let handle = session.handle();
        let cancel = self.cancel.clone();
        let watcher = tokio::spawn(async move {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    handle.cancel();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let (bytes, progress, done, total, inflight, speed, moved) =
            (self.bytes.clone(), self.progress.clone(), self.done.clone(), self.total.clone(), self.inflight.clone(), self.speed.clone(), self.moved.clone());
        let base = bytes.load(Ordering::Relaxed);
        // What an earlier attempt left is progress at once, not transfer.
        let mut seen = session.restored_bytes();
        let result = session
            .run(move |snap| {
                // Counted as it arrives, so the tick sees a live speed.
                inflight.store(snap.committed_bytes, Ordering::Relaxed);
                moved.fetch_add(snap.committed_bytes.saturating_sub(seen), Ordering::Relaxed);
                seen = seen.max(snap.committed_bytes);
                progress(MediaProgress {
                    capture: None,
                    bytes: base + snap.committed_bytes,
                    segments_done: done.load(Ordering::Relaxed),
                    segments_total: total.load(Ordering::Relaxed),
                    retrying: false,
                    speed_bps: speed.load(Ordering::Relaxed),
                    processing: None,
                });
            })
            .await;
        watcher.abort();
        self.inflight.store(0, Ordering::Relaxed);
        let summary = match result {
            Err(EngineError::Cancelled) => return Err(MediaFailure::Cancelled),
            other => other?,
        };
        self.bytes.fetch_add(summary.total_bytes, Ordering::Relaxed);
        self.done.fetch_add(1, Ordering::Relaxed);
        self.report();
        Ok(Some(summary))
    }

    /// A plain media file named by an extractor, through the Core's segmented
    /// engine: ranges, resume and verification as for any download.
    async fn download_direct(&self, stream: &ytdlp::Stream, name: &str) -> Result<TrackFile, MediaFailure> {
        let ext = if stream.ext.is_empty() { "bin" } else { stream.ext.as_str() };
        let out = self.parts.join(format!("{name}.{ext}"));
        let kind = match (stream.has_video, stream.has_audio) {
            (true, true) => TrackKind::Muxed,
            (true, false) => TrackKind::Video,
            _ => TrackKind::Audio,
        };
        let done_marker = self.parts.join(format!("{name}.done"));
        if tokio::fs::try_exists(&done_marker).await.unwrap_or(false) && tokio::fs::try_exists(&out).await.unwrap_or(false) {
            return Ok(TrackFile { path: out, kind });
        }
        let mut req = DownloadRequest::new(stream.url.as_str(), &out)?;
        let mut ctx = (*self.ctx).clone();
        ctx.referer = ctx.referer.clone().or_else(|| stream.headers.iter().find(|(k, _)| k == "Referer").map(|(_, v)| v.clone()));
        if let Some((_, ua)) = stream.headers.iter().find(|(k, _)| k == "User-Agent") {
            ctx.user_agent = Some(ua.clone());
        }
        ctx.extra = stream
            .headers
            .iter()
            .filter(|(k, _)| k != "User-Agent" && k != "Referer")
            .cloned()
            .collect();
        req.context = ctx;
        req.allow_origin_file_name = false;
        self.total.fetch_add(1, Ordering::Relaxed);
        let Some(summary) = self.run_session(req).await? else {
            return Err(MediaFailure::Engine(EngineError::Other(
                "the video site's server did not say how large the file is".into(),
            )));
        };
        tokio::fs::write(&done_marker, b"").await?;
        Ok(TrackFile {
            path: summary.destination,
            kind,
        })
    }

    /// Counts what a helper's connections take, over this job's adapter,
    /// with the job's own.
    fn meter(&self) -> Arc<Meter> {
        let meter = Arc::<Meter>::default();
        if let Some(book) = &self.job.session_cfg.client.traffic.0 {
            book.open(&self.job.iface.name, &meter);
        }
        meter
    }

    // ── Windows Media (MMS) ─────────────────────────────────────────────

    /// Record an MMS stream with FFmpeg, which speaks MMS over HTTP (`mmsh`)
    /// and the MMS TCP protocol (`mmst`). `mms://` means "either", and is
    /// tried as MMSH first — what Windows Media Services answered on port 80
    /// — then as MMST.
    ///
    /// FFmpeg makes these connections itself, so VoltGet's adapter binding
    /// cannot apply inside it. The destination policy is checked before
    /// FFmpeg starts, and FFmpeg's HTTP (MMSH, every redirect included) goes
    /// through the job's policy proxy, which checks every destination after
    /// DNS (O-MED-D4); FFmpeg may open only the protocols MMS needs. MMST is
    /// plain TCP that no proxy carries: under Deny FFmpeg is given the
    /// checked addresses instead of the name, so it never looks the name up
    /// itself (F23, [`mms_inputs`]). A configured proxy refuses the download
    /// instead of letting it go around the proxy.
    async fn mms(&self, on_phase: &(impl Fn(Phase) + Send + Sync)) -> Result<MediaOutcome, MediaFailure> {
        if self.job.session_cfg.client.proxy.is_some() {
            return Err(MediaFailure::Helper(
                "an MMS stream cannot go through the configured proxy, and VoltGet does not send it around it".into(),
            ));
        }
        let ffmpeg = self
            .helper(HelperKind::Ffmpeg, "recording a Windows Media (MMS) stream needs FFmpeg")
            .await?;
        let host = self.job.url.host().unwrap_or_default().to_string();
        check_target(&host, self.ctx.local_destinations)?;
        // Under Deny the addresses the policy is judged on are the ones MMST
        // is given (`mms_inputs`): FFmpeg's own lookup of the name could
        // answer this computer a moment later (audit run 3, F23).
        let mut checked: Vec<IpAddr> = Vec::new();
        if self.ctx.local_destinations == LocalDestinations::Deny {
            let port = self.job.url.port_u16().unwrap_or(80);
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await.map_err(|e| EngineError::Dns { host: host.clone(), source: e })?;
            for a in addrs {
                if !checked.contains(&a.ip()) {
                    checked.push(a.ip());
                }
            }
            // Nothing checked would mean FFmpeg is given the name.
            if checked.is_empty() || checked.iter().any(|ip| is_local_address(*ip)) {
                return Err(EngineError::BlockedDestination(host).into());
            }
        }
        // Where FFmpeg's HTTP may go: the policy above, for every request
        // and redirect, after DNS (O-MED-D4).
        let deny_local = self.ctx.local_destinations == LocalDestinations::Deny;
        let meter = self.meter();
        let policy_proxy = PolicyProxy::start_with_upstream(
            Arc::new(move |ip: IpAddr| !(deny_local && is_local_address(ip))),
            Some(pinned_connect(self.job.iface.clone(), self.ctx.local_destinations, meter.clone())),
        )
        .await?;
        let candidates = mms_inputs(&self.job.url, &checked);
        let ext = match self.job.url.path().rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
            Some("wmv") => "wmv",
            Some("wma") => "wma",
            _ => "asf",
        };
        tokio::fs::create_dir_all(&self.parts).await?;
        let tmp = self.parts.join("mms.asf");
        let mut last = String::new();
        let mut recorded = false;
        for candidate in &candidates {
            if self.cancelled() {
                return Err(MediaFailure::Cancelled);
            }
            let _ = tokio::fs::remove_file(&tmp).await;
            // MMSH is HTTP over TCP; MMST is TCP. Nothing else, whatever a
            // server answers.
            let protocols = if candidate.starts_with("mmsh://") { "mmsh,http,tcp" } else { "mmst,tcp" };
            let args: Vec<std::ffi::OsString> = [
                "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
                // A stalled server ends the recording rather than hanging it.
                "-rw_timeout", "30000000",
                "-protocol_whitelist", protocols,
                "-i", candidate.as_str(),
                "-map", "0", "-c", "copy", "-f", "asf",
                "-progress", "pipe:1", "-stats_period", "1", "-nostats",
            ]
            .into_iter()
            .map(Into::into)
            .chain(std::iter::once(tmp.clone().into_os_string()))
            .collect();
            // MMST goes around the proxy that counts: what FFmpeg records of
            // it counts instead.
            let uncounted = candidate.starts_with("mmst://").then(|| meter.clone());
            let (bytes, moved, seen) = (self.bytes.clone(), self.moved.clone(), AtomicU64::new(0));
            let on_stdout = move |chunk: &[u8]| {
                for line in String::from_utf8_lossy(chunk).lines() {
                    if let Some(n) = line.strip_prefix("total_size=").and_then(|v| v.trim().parse::<u64>().ok()) {
                        bytes.store(n, Ordering::Relaxed);
                        // Each attempt records afresh, from 0.
                        let more = n.saturating_sub(seen.fetch_max(n, Ordering::Relaxed));
                        moved.fetch_add(more, Ordering::Relaxed);
                        if let Some(m) = &uncounted {
                            m.took(more);
                        }
                    }
                }
            };
            // A live stream records until the user stops it; the timeout is
            // a backstop, not a length.
            // FFmpeg's HTTP reads its proxy from the environment, for every
            // request it opens, a redirect's too. The value carries the
            // proxy's per-job credential, as yt-dlp's does.
            let mut opts = self.helper_opts(MMS_TIMEOUT);
            opts.env.push(("http_proxy".into(), policy_proxy.url()));
            let run = voltget_helpers::process::run_binary_streaming(&ffmpeg, &args, &opts, &on_stdout).await;
            match run {
                Err(voltget_helpers::RunError::Cancelled) => return Err(MediaFailure::Cancelled),
                Err(e) => last = e.to_string(),
                Ok(out) => {
                    let size = tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(0);
                    if out.success() && size > 0 {
                        recorded = true;
                        break;
                    }
                    // FFmpeg echoes the input, credentials and query included.
                    last = voltget_core::redact::urls(out.stderr_tail.lines().last().unwrap_or("FFmpeg could not read the stream"));
                }
            }
        }
        if !recorded {
            return Err(MediaFailure::Helper(format!("the MMS stream could not be recorded: {}", last.trim())));
        }
        on_phase(Phase::Finalising);
        let out = unique_path(&self.job.dest_dir, &self.job.name_stem, ext);
        self.publish(&tmp, &out, kept(ext, ext)).await
    }

    // ── pages ───────────────────────────────────────────────────────────

    async fn page(&self, on_phase: &(impl Fn(Phase) + Send + Sync)) -> Result<MediaOutcome, MediaFailure> {
        let ytdlp = self
            .helper(HelperKind::YtDlp, "downloading from a video site's page needs yt-dlp")
            .await?;
        let page = Url::parse(&self.job.url.to_string()).map_err(|_| MediaFailure::NotAStream)?;
        tokio::fs::create_dir_all(&self.parts).await?;
        // A cookie file left by an extraction interrupted by a crash.
        let _ = tokio::fs::remove_file(self.parts.join("cookies.txt")).await;

        // yt-dlp's own requests obey the job's destination policy, and go
        // through the user's proxy when there is one: extraction must not be
        // the one path that still reaches sites directly.
        let deny_local = self.ctx.local_destinations == LocalDestinations::Deny;
        let upstream = self
            .job
            .session_cfg
            .client
            .proxy
            .clone()
            .map(|p| upstream_connect(p, self.ctx.local_destinations, self.meter()))
            // Without one, over the download's own adapter (O-MED-D5).
            .or_else(|| Some(pinned_connect(self.job.iface.clone(), self.ctx.local_destinations, self.meter())));
        let proxy = PolicyProxy::start_with_upstream(
            Arc::new(move |ip: IpAddr| !(deny_local && is_local_address(ip))),
            upstream,
        )
        .await?;

        // Browser cookies for the page, in a private file removed right after.
        // Private-window cookies never touch the disk, so yt-dlp gets none.
        let cookie_file = match (&self.ctx.cookie, self.job.private) {
            (Some(c), false) => Some(write_cookie_file(&self.parts, &page, c)?),
            _ => None,
        };
        let js = self.js_runtime().await;
        // The page that embeds the player (or a Vimeo page read through its
        // player): the referer the analysis read it with.
        let referer = self.ctx.referer.as_deref().and_then(|r| Url::parse(r).ok());
        // The analysis this download was chosen from read the same page, with
        // the same credentials, a moment ago: its answer is used instead of starting the site reader again (round 93: about 2-3 s of
        // the click-to-first-byte time on a site page).
        let key = recent_key(&page, referer.as_ref(), self.ctx.cookie.as_deref(), self.ctx.user_agent.as_deref(), self.job.private);
        let proxy_url = proxy.url();
        let args = ytdlp::ExtractArgs {
            page: &page,
            proxy: &proxy_url,
            cookies_file: cookie_file.as_deref(),
            js_runtime: js.as_ref().map(|(n, p)| (*n, p.as_path())),
            referer: referer.as_ref(),
            user_agent: self.ctx.user_agent.as_deref(),
        };
        let kept = recent_extraction(&key);
        let reused = kept.is_some();
        let extracted = match kept {
            Some(x) => Ok(x),
            None => ytdlp::extract(&ytdlp, &args, &self.helper_opts(EXTRACT_TIMEOUT)).await,
        };
        let mut extraction = match extracted {
            Ok(x) => x,
            Err(e) => {
                if let Some(f) = &cookie_file {
                    let _ = std::fs::remove_file(f);
                }
                return Err(e.into());
            }
        };
        if extraction.live == ytdlp::LiveStatus::IsLive || extraction.live == ytdlp::LiveStatus::Upcoming {
            if let Some(f) = &cookie_file {
                let _ = std::fs::remove_file(f);
            }
            return Err(MediaFailure::Media(MediaError::Unsupported("a live broadcast on a video site".into())));
        }
        *self.expected.lock().unwrap() = extraction.duration_secs;
        *self.title.lock().unwrap() = Some(extraction.title.clone()).filter(|t| !t.trim().is_empty());
        let stem = if self.job.name_from_user || extraction.title.trim().is_empty() {
            self.job.name_stem.clone()
        } else {
            voltget_core::naming::sanitise_file_name(&extraction.title.chars().take(150).collect::<String>())
        };

        // Exactly the formats chosen from an earlier analysis.
        if let Some(selection) = &self.job.selection {
            let mut tracks = self.download_selected(&ytdlp, &extraction, selection, &page, &proxy_url, cookie_file.as_deref(), js.as_ref()).await;
            // The kept answer's addresses are refused: the page is read once
            // more, and the same formats taken from what it says now.
            if reused && tracks.as_ref().is_err_and(worth_reading_again) && !self.cancelled() {
                tracing::info!("the kept addresses are refused; reading the page again");
                forget_recent(&key);
                if let Ok(again) = ytdlp::extract(&ytdlp, &args, &self.helper_opts(EXTRACT_TIMEOUT)).await {
                    extraction = again;
                    self.total.store(0, Ordering::Relaxed);
                    self.done.store(0, Ordering::Relaxed);
                    self.bytes.store(0, Ordering::Relaxed);
                    tracks = self.download_selected(&ytdlp, &extraction, selection, &page, &proxy_url, cookie_file.as_deref(), js.as_ref()).await;
                }
            }
            if let Some(f) = &cookie_file {
                let _ = std::fs::remove_file(f);
            }
            drop(proxy);
            let tracks = tracks?;
            self.fetch_site_subtitles(&extraction).await?;
            return self.finalise(tracks, self.job.quality == Quality::Mp3, &stem, on_phase).await;
        }
        if let Some(f) = &cookie_file {
            let _ = std::fs::remove_file(f);
        }
        drop(proxy);
        self.fetch_site_subtitles(&extraction).await?;

        let want = match self.job.quality {
            Quality::Audio | Quality::Mp3 => Want::Audio,
            q => Want::Video { max_height: q.max_height() },
        };
        let selection = ytdlp::select(&extraction, want)?;

        // A DASH manifest from the extractor is downloaded by the native DASH
        // path, which also chooses its tracks for the quality.
        let dash = match &selection {
            Selection::Single(s) if s.delivery == Delivery::Dash => Some(s.url.clone()),
            Selection::Separate { video, audio } if video.delivery == Delivery::Dash || audio.delivery == Delivery::Dash => {
                Some(if video.delivery == Delivery::Dash { video.url.clone() } else { audio.url.clone() })
            }
            _ => None,
        };
        if let Some(manifest) = dash {
            let plan = self.plan_stream(&to_uri(&manifest)?, self.job.quality).await?;
            let tracks = self.download_plan(&plan).await?;
            return self.finalise(tracks, plan.needs_transcode, &stem, on_phase).await;
        }

        let streams: Vec<(&ytdlp::Stream, &str)> = match &selection {
            Selection::Single(s) => vec![(s, "stream")],
            Selection::Separate { video, audio } => vec![(video, "video"), (audio, "audio")],
        };
        if streams.len() == 2 || self.job.quality == Quality::Mp3 {
            self.require_ffmpeg("combining the site's separate video and audio needs FFmpeg").await?;
        }
        prepare_parts(&self.parts, &format!("page:{}:{}", extraction.id, streams.iter().map(|(s, _)| s.format_id.as_str()).collect::<Vec<_>>().join(","))).await?;
        let mut tracks = Vec::new();
        for (s, name) in streams {
            let t = match s.delivery {
                Delivery::Direct => self.download_direct(s, name).await?,
                Delivery::Hls => {
                    let media = self.fetch_playlist(&s.url, &Limits::default()).await?;
                    let plan = plan::plan_hls(&media, Quality::Best)?;
                    check_mixed_content(&to_uri(&s.url)?, &plan)?;
                    let track = plan.tracks.first().ok_or(MediaFailure::Media(MediaError::NoTrack))?;
                    self.total.fetch_add(track.segments.len() as u64 + u64::from(track.init.is_some()), Ordering::Relaxed);
                    let mut t = self.download_track(track, name, segment_extension(plan.container_hint, track.kind)).await?;
                    t.kind = match (s.has_video, s.has_audio) {
                        (true, false) => TrackKind::Video,
                        (false, true) => TrackKind::Audio,
                        _ => t.kind,
                    };
                    t
                }
                Delivery::Dash => unreachable!("handled above"),
            };
            tracks.push(t);
        }
        self.finalise(tracks, self.job.quality == Quality::Mp3, &stem, on_phase).await
    }

    // ── finalising: see `finish.rs` ───────────────────────────────────

    /// Move a finished, validated file to its final name, and hash it. What
    /// it is and where it goes is written down first, among the job's working
    /// files, which the Core removes once the download's record is on disk
    /// (`receipts`): until then [`published_before`] finds it again.
    async fn publish(&self, from: &Path, to: &Path, output: MediaOutput) -> Result<MediaOutcome, MediaFailure> {
        if self.cancelled() {
            return Err(MediaFailure::Cancelled);
        }
        let from2 = from.to_path_buf();
        let (sha256, bytes) = tokio::task::spawn_blocking(move || hash_file(&from2))
            .await
            .map_err(|e| MediaFailure::Storage(std::io::Error::other(e.to_string())))??;
        let receipt = Published { of: self.job.receipt_of.clone(), path: to.to_path_buf(), sha256: sha256.clone(), bytes, output: output.clone() };
        let at = self.parts.join(PUBLISHED);
        let kept = tokio::task::spawn_blocking(move || receipt.write(&at)).await.map_err(|e| std::io::Error::other(e.to_string())).and_then(|r| r);
        if let Err(e) = kept {
            tracing::warn!(error = %e, "what a finished stream is could not be written down before it was published; a crash now would download it again");
        }
        rename_new(from, to).await?;
        Ok(MediaOutcome {
            path: to.to_path_buf(),
            sha256,
            bytes,
            output,
            capture: None,
        })
    }
}

/// In a job's working folder: the file it published, or was about to.
const PUBLISHED: &str = "published.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Published {
    /// The download that did ([`MediaJob::receipt_of`]): the folder is named
    /// for the output, and another download's may be found there.
    of: String,
    path: PathBuf,
    sha256: String,
    bytes: u64,
    output: MediaOutput,
}

impl Published {
    fn write(&self, at: &Path) -> std::io::Result<()> {
        use std::io::Write;
        let tmp = at.with_extension("tmp");
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec(self).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, at)
    }
}

/// The file this job published in an earlier attempt, when its receipt says
/// so and the file there is that file, by its hash. A receipt for a file that
/// never got its name (or is not there now) says nothing, and is removed; so
/// is one another download left (`of` is this one).
async fn published_before(parts: &Path, of: &str) -> Option<MediaOutcome> {
    let (at, of) = (parts.join(PUBLISHED), of.to_string());
    tokio::task::spawn_blocking(move || {
        let receipt: Published = serde_json::from_slice(&std::fs::read(&at).ok()?).ok()?;
        let there = receipt.of == of && std::fs::symlink_metadata(&receipt.path).is_ok_and(|m| m.is_file() && m.len() == receipt.bytes);
        if there && hash_file(&receipt.path).is_ok_and(|(sha, _)| sha == receipt.sha256) {
            tracing::info!("a stream was finished before the last stop; its file is taken as it is");
            return Some(MediaOutcome { path: receipt.path, sha256: receipt.sha256, bytes: receipt.bytes, output: receipt.output, capture: None });
        }
        let _ = std::fs::remove_file(&at);
        None
    })
    .await
    .ok()
    .flatten()
}

/// A file's extension, lower case (`bin` when it has none).
fn extension_of(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("bin").to_ascii_lowercase()
}

/// Published as delivered.
fn kept(source: &str, ext: &str) -> MediaOutput {
    MediaOutput::new(source, ext, MediaOperation::Kept)
}

/// MP4 was chosen and these codecs do not go into it without re-encoding.
fn mp4_unfit(video: Option<&str>, audio: Option<&str>) -> MediaFailure {
    let codecs = [video, audio].into_iter().flatten().collect::<Vec<_>>().join(" and ");
    MediaFailure::ContainerUnfit(format!("{codecs} cannot go into MP4 without re-encoding; choose MKV or Automatic"))
}

/// Move without replacing. `rename` on Windows replaces an existing file, so
/// a check-then-rename could overwrite a file created in between. Neither a
/// hard link nor the rename used where there are none does (`partial::place_new`).
async fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    // The same step as a direct download's finish: a hard link or a rename
    // that refuses to replace, and an output already published under both
    // names by an attempt that ended in between only loses the working name.
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    match tokio::task::spawn_blocking(move || voltget_core::partial::place_new(&from, &to)).await {
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "the output name was taken while finishing",
        )),
        Ok(r) => r,
        Err(e) => Err(std::io::Error::other(format!("finishing task panicked: {e}"))),
    }
}

fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.update(&buf[..n]);
    }
    Ok((hex::encode(h.finalize()), total))
}

/// What FFmpeg is given to open for an MMS address, in the order tried.
/// `mms://` means "either": MMSH first, then MMST. `checked` is the
/// addresses the destination policy was judged on (none when the download
/// may reach anything).
///
/// MMST is a TCP connection FFmpeg opens by its own lookup, outside the
/// job's policy proxy, so with addresses checked it is given one input per
/// address, the address in place of the name (an IPv6 one in brackets; the
/// account, port, path and query kept) and never the name: a name that
/// answered a public address to the check cannot answer this computer to
/// FFmpeg (audit run 3, F23). What changes for the server: FFmpeg's MMST
/// start-up packet carries the address where the name was (`Host:` in
/// libavformat's mmst.c). A server that chose content by that value would
/// answer differently; none is known to, but no live MMS server was tried.
/// MMST has no TLS, so there is no certificate name to keep. MMSH stays by
/// name: it is HTTP, and the policy proxy connects only to the addresses it
/// checks, every redirect included.
fn mms_inputs(url: &Uri, checked: &[IpAddr]) -> Vec<String> {
    let text = url.to_string();
    let scheme = url.scheme_str().unwrap_or("mms").to_ascii_lowercase();
    let rest = text.split_once("://").map(|(_, r)| r.to_string()).unwrap_or_default();
    let mmst = || -> Vec<String> {
        if checked.is_empty() {
            return vec![format!("mmst://{rest}")];
        }
        // `rest` is `[account@]host[:port][/path][?query]`.
        let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(cut);
        let account = authority.rsplit_once('@').map(|(a, _)| format!("{a}@")).unwrap_or_default();
        let port = url.port().map(|p| format!(":{}", p.as_str())).unwrap_or_default();
        checked
            .iter()
            .map(|ip| match ip {
                IpAddr::V4(v4) => format!("mmst://{account}{v4}{port}{tail}"),
                IpAddr::V6(v6) => format!("mmst://{account}[{v6}]{port}{tail}"),
            })
            .collect()
    };
    match scheme.as_str() {
        "mms" => std::iter::once(format!("mmsh://{rest}")).chain(mmst()).collect(),
        "mmst" => mmst(),
        _ => vec![text],
    }
}

/// How a helper's proxy reaches a destination when the job goes direct:
/// over the job's own adapter, pinned as the Core's downloads are, and only
/// to an address the destination policy allows, after DNS (O-MED-D5,
/// O-NET-D6). Without it the proxy connected on Windows' default route,
/// whatever adapters the download may use.
/// What the connections take counts in `meter`.
fn pinned_connect(iface: NetInterface, policy: LocalDestinations, meter: Arc<Meter>) -> UpstreamConnect {
    Arc::new(move |host: String, port: u16| {
        let (iface, meter) = (iface.clone(), meter.clone());
        Box::pin(async move {
            let denied = |e: String| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e);
            check_target(&host, policy).map_err(|e| denied(e.to_string()))?;
            let allowed: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await?
                .filter(|a| !(policy == LocalDestinations::Deny && is_local_address(a.ip())))
                .collect();
            if allowed.is_empty() {
                return Err(denied(format!("{host} resolves only to this computer")));
            }
            let mut last = String::from("no address");
            for a in allowed {
                let began = std::time::Instant::now();
                match voltget_core::net::bind::connect_pinned(&iface, a, Duration::from_secs(20)).await {
                    Ok((stream, _, _)) => return Ok(Box::new(Socket::new(stream, meter, began.elapsed())) as Upstream),
                    Err(e) => last = e.to_string(),
                }
            }
            Err(std::io::Error::other(last))
        })
    })
}

/// Lets the per-job helper proxy reach destinations through the user's proxy.
///
/// The destination is not resolved here: the proxy resolves it, exactly as
/// for a file download, and the policy is applied to the *name*
/// ([`check_target`]). The exception is the Core's: a job that may not reach
/// this computer, through a proxy on this computer, has the name resolved
/// here, judged on every address, and the proxy asked for those addresses
/// only, never the name ([`voltget_core::net::proxy::tunnel_addresses`],
/// audit run 3, F23). The helper's own TLS (yt-dlp's, inside the tunnel the
/// helper proxy relays) still names the host. A refusal is reported as
/// `PermissionDenied` so the helper proxy answers yt-dlp with 403 and counts
/// it as refused. What the connections take counts in `meter`.
fn upstream_connect(proxy: Arc<EngineProxy>, policy: LocalDestinations, meter: Arc<Meter>) -> UpstreamConnect {
    Arc::new(move |host: String, port: u16| {
        let (proxy, meter) = (proxy.clone(), meter.clone());
        Box::pin(async move {
            let denied = |e: String| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e);
            check_target(&host, policy).map_err(|e| denied(e.to_string()))?;
            let proxy_addrs: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((proxy.host.as_str(), proxy.port)).await?.collect();
            let proxy_ips: Vec<IpAddr> = proxy_addrs.iter().map(|a| a.ip()).collect();
            let targets: Vec<String> = match voltget_core::net::proxy::tunnel_addresses(&proxy, &proxy_ips, &host, port, policy).await {
                Ok(None) => vec![host.clone()],
                Ok(Some(checked)) => checked.iter().map(|ip| ip.to_string()).collect(),
                Err(EngineError::BlockedDestination(_)) => return Err(denied(format!("{host} points at this computer"))),
                Err(e) => return Err(std::io::Error::other(e)),
            };
            let mut last: Option<std::io::Error> = None;
            for addr in proxy_addrs {
                // Once this address of the proxy answered, its refusal of the
                // last destination stands (the proxy was reached).
                let mut refused: Option<std::io::Error> = None;
                for target in &targets {
                    // A proxy that asked how to be answered and closed the
                    // connection is answered on one fresh connection, as for
                    // a file download (SEC-15: nothing is sent before it asks).
                    let mut again = !voltget_core::net::proxy::has_asked(&proxy);
                    let mut unreachable = false;
                    loop {
                        let began = std::time::Instant::now();
                        match TcpStream::connect(addr).await {
                            Ok(stream) => {
                                let mut stream = Socket::new(stream, meter.clone(), began.elapsed());
                                let began = std::time::Instant::now();
                                match voltget_core::net::proxy::open_tunnel(&mut stream, &proxy, target, port, HELPER_TUNNEL_TIMEOUT).await {
                                    Ok(()) => {
                                        stream.relayed(began.elapsed());
                                        return Ok(Box::new(stream) as Upstream);
                                    }
                                    Err(e)
                                        if again
                                            && !matches!(e, voltget_core::Error::ProxyAuth | voltget_core::Error::ProxyRefused { .. })
                                            && voltget_core::net::proxy::has_asked(&proxy) =>
                                    {
                                        again = false;
                                    }
                                    Err(e @ voltget_core::Error::ProxyAuth) => return Err(std::io::Error::other(e)),
                                    // The next checked address, if any.
                                    Err(e) => {
                                        refused = Some(std::io::Error::other(e));
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                last = Some(e);
                                unreachable = true;
                                break;
                            }
                        }
                    }
                    if unreachable {
                        break;
                    }
                }
                if let Some(e) = refused {
                    return Err(e);
                }
            }
            Err(last.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "the proxy has no usable address")
            }))
        })
    })
}

/// A Netscape cookie file for the page's host, readable only by this job.
fn write_cookie_file(dir: &Path, page: &Url, cookie_header: &str) -> std::io::Result<PathBuf> {
    let host = page.host_str().unwrap_or("");
    let secure = if page.scheme() == "https" { "TRUE" } else { "FALSE" };
    let mut body = String::from("# Netscape HTTP Cookie File\n");
    for pair in cookie_header.split(';') {
        let Some((name, value)) = pair.trim().split_once('=') else { continue };
        if name.is_empty() || name.contains(['\t', '\n', '\r']) || value.contains(['\t', '\n', '\r']) {
            continue;
        }
        body.push_str(&format!("{host}\tFALSE\t/\t{secure}\t0\t{name}\t{value}\n"));
    }
    let path = dir.join("cookies.txt");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&path)?;
    f.write_all(body.as_bytes())?;
    Ok(path)
}

/// Stop after a failure or a pause/cancel, and wait until every segment task
/// has ended, so none can write into the parts directory after the job has
/// returned (and its caller has, say, deleted that directory for a cancel).
///
/// A failure lets segments already in flight finish: they are progress a
/// retry keeps. A pause or cancel aborts them.
async fn stop_all(mut tasks: tokio::task::JoinSet<Result<(), MediaFailure>>, first: MediaFailure) -> MediaFailure {
    if matches!(first, MediaFailure::Cancelled) {
        tasks.abort_all();
    }
    while tasks.join_next().await.is_some() {}
    first
}

fn flatten(r: Result<Result<(), MediaFailure>, tokio::task::JoinError>) -> Result<(), MediaFailure> {
    match r {
        Ok(inner) => inner,
        Err(e) if e.is_cancelled() => Err(MediaFailure::Cancelled),
        Err(e) => Err(MediaFailure::Storage(std::io::Error::other(e.to_string()))),
    }
}

/// Read the manifest at `url` and say what it is (MP3 Phase J request 1):
/// one request, through a client built as a stream download builds its own
/// (`run`), with the download's context; nothing is written. Not a stream
/// at all is [`MediaFailure::NotAStream`].
pub(crate) async fn probe_stream(
    url: &Uri,
    ctx: &RequestContext,
    iface: NetInterface,
    client_cfg: voltget_core::net::client::ClientConfigOpts,
) -> Result<voltget_media::probe::StreamReport, MediaFailure> {
    let tls = voltget_core::net::tls::recent_client_config()?;
    let client = InterfaceClient::new(Arc::new(iface), tls, client_cfg, Arc::new(AtomicU64::new(0)));
    let limits = Limits::default();
    let manifest = fetch(&client, ctx, url, None, fetch_limits(limits.max_manifest_bytes as u64)).await?;
    let base = base_url(&manifest.final_url)?;
    let text = std::str::from_utf8(&manifest.body).map_err(|_| MediaFailure::NotAStream)?;
    if !looks_like_hls(text) && !looks_like_mpd(text) {
        return Err(MediaFailure::NotAStream);
    }
    let mut report = voltget_media::probe::probe(&base, text, &limits)?;
    // An HLS master names no keys: they are in the media playlists. Round 93
    // (Vimeo's web player): a master that looks clear had SAMPLE-AES
    // (FairPlay) in every variant, so the analysis offered choices and the
    // download then failed. The variant VoltGet would choose and its audio
    // are read too (one GET each): protection is said before, not after,
    // and the variant's length gives the choices their size.
    if looks_like_hls(text) && !matches!(report.protection, voltget_media::probe::Protection::Drm { .. }) {
        if let Ok(voltget_media::hls::Playlist::Master(master)) = voltget_media::hls::parse_playlist(&base, text, &limits) {
            // Both at once: neither needs the other.
            let read = |list: Option<Url>| {
                let (client, limits) = (&client, &limits);
                async move {
                    let u = to_uri(&list?).ok()?;
                    let body = fetch(client, ctx, &u, None, fetch_limits(limits.max_manifest_bytes as u64)).await.ok()?;
                    let t = std::str::from_utf8(&body.body).ok()?;
                    voltget_media::probe::probe(&base_url(&body.final_url).ok()?, t, limits).ok()
                }
            };
            let mut lists = probe_lists(&master, &manifest.final_url).into_iter();
            let (first, second) = tokio::join!(read(lists.next()), read(lists.next()));
            for (i, r) in [first, second].into_iter().enumerate() {
                if let Some(r) = r {
                    // What the video's own segments are: the file kept as
                    // delivered is one of those.
                    report.features.fmp4 |= i == 0 && r.features.fmp4;
                    // A master states no length; its variant does, and the
                    // analysis sizes its choices by it (bandwidth x length).
                    if report.duration.is_none() {
                        report.duration = r.duration;
                    }
                    if matches!(r.protection, voltget_media::probe::Protection::Drm { .. }) {
                        report.protection = r.protection;
                        break;
                    }
                }
            }
        }
    }
    Ok(report)
}

/// The playlists a master's probe reads besides it: the variant VoltGet
/// would choose and its default audio. Never a plain-HTTP one under an HTTPS
/// master: the download refuses that mix (`check_mixed_content`), so the
/// probe has no reason to send the page's request for it in clear text
/// (audit run 5).
fn probe_lists(master: &voltget_media::hls::MasterPlaylist, manifest: &Uri) -> Vec<Url> {
    let secure = manifest.scheme_str() == Some("https");
    let best = master.variants.iter().filter(|v| !v.is_audio_only()).max_by_key(|v| v.bandwidth).or_else(|| master.variants.first());
    let audio = master.audio_renditions.iter().find(|a| a.default && a.uri.is_some()).or_else(|| master.audio_renditions.iter().find(|a| a.uri.is_some()));
    best.map(|v| v.uri.clone()).into_iter().chain(audio.and_then(|a| a.uri.clone())).filter(|u| !secure || u.scheme() == "https").collect()
}

fn fetch_limits(max_bytes: u64) -> FetchLimits {
    FetchLimits { max_bytes, idle: IDLE }
}

/// Run `fut`, but give up promptly once the job is paused or cancelled.
async fn guarded<T>(cancel: &AtomicBool, fut: impl std::future::Future<Output = Result<T, EngineError>>) -> Result<T, MediaFailure> {
    let watch = async {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        r = fut => r.map_err(MediaFailure::from),
        _ = watch => Err(MediaFailure::Cancelled),
    }
}

fn to_uri(url: &Url) -> Result<Uri, MediaFailure> {
    url.as_str()
        .parse()
        .map_err(|_| MediaFailure::Engine(EngineError::InvalidUrl(voltget_media::redact(url.as_str()))))
}

/// The base for resolving playlist references: the manifest's final URL
/// without a fragment (never sent to a server; refused by the media crate).
fn base_url(final_url: &Uri) -> Result<Url, MediaFailure> {
    let s = final_url.to_string();
    let s = s.split('#').next().unwrap_or(&s);
    Url::parse(s).map_err(|_| MediaFailure::NotAStream)
}

fn looks_like_hls(text: &str) -> bool {
    text.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U")
}

fn looks_like_mpd(text: &str) -> bool {
    let head: String = text.chars().take(4096).collect();
    head.contains("<MPD")
}

/// What to do after a failed request for part of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Try again after a wait; `throttle` when the server is pushing back.
    Retry { throttle: bool },
    /// Refused (401, 403, 410): a fresh manifest may have fresh links.
    Refused,
    /// Will not get better by asking again.
    Stop,
}

fn verdict(e: &EngineError) -> Verdict {
    match e {
        EngineError::Status { status: 401 | 403 | 410, .. } => Verdict::Refused,
        EngineError::Status { status: 408 | 425 | 429 | 503, .. } => Verdict::Retry { throttle: true },
        EngineError::Status { status, .. } if *status >= 500 => Verdict::Retry { throttle: false },
        EngineError::Status { .. } => Verdict::Stop,
        EngineError::Timeout(_) | EngineError::Stalled(_) => Verdict::Retry { throttle: true },
        e if e.retryability() == Retryability::Fatal => Verdict::Stop,
        _ => Verdict::Retry { throttle: false },
    }
}

/// The wait before try `attempt + 1`: doubling from [`BACKOFF_START`] up to
/// [`BACKOFF_CAP`], give or take a fifth so parallel segments do not retry in
/// step.
fn backoff(attempt: u32) -> Duration {
    let base = BACKOFF_START.saturating_mul(1u32 << attempt.saturating_sub(1).min(8)).min(BACKOFF_CAP);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let jitter = 0.8 + f64::from(nanos % 1000) / 1000.0 * 0.4;
    base.mul_f64(jitter)
}

/// Run `op` with retries: waits that grow, push-back reported to the pace,
/// refusals and permanent failures returned at once.
async fn retrying<T, F, Fut>(cancel: &AtomicBool, retry: &RetryState, on_throttle: &(dyn Fn() + Send + Sync), mut op: F) -> Result<T, MediaFailure>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, MediaFailure>>,
{
    let mut attempt = 0;
    let mut retried = None;
    loop {
        attempt += 1;
        match op().await {
            Ok(v) => return Ok(v),
            Err(MediaFailure::Engine(e)) => match verdict(&e) {
                Verdict::Refused => return Err(MediaFailure::LinkRefused(e)),
                Verdict::Retry { throttle } if attempt < ATTEMPTS => {
                    if throttle {
                        on_throttle();
                    }
                    retried.get_or_insert_with(|| retry.retrying_one());
                    tokio::time::sleep(backoff(attempt)).await;
                    if cancel.load(Ordering::Relaxed) {
                        return Err(MediaFailure::Cancelled);
                    }
                }
                _ => return Err(MediaFailure::Engine(e)),
            },
            Err(e) => return Err(e),
        }
    }
}

async fn fetch_resource(
    client: &InterfaceClient,
    ctx: &RequestContext,
    cancel: &AtomicBool,
    resource: &Resource,
    retry: &RetryState,
    on_throttle: &(dyn Fn() + Send + Sync),
) -> Result<Bytes, MediaFailure> {
    let uri = to_uri(&resource.url)?;
    let got = retrying(cancel, retry, on_throttle, || guarded(cancel, fetch(client, ctx, &uri, resource.byte_range, fetch_limits(MAX_ENCRYPTED_SEGMENT_BYTES)))).await?;
    // No valid segment or initialization section is empty; accepting one
    // would complete a stream with a hole in it.
    if got.body.is_empty() {
        return Err(MediaFailure::Engine(EngineError::Integrity(format!(
            "{} sent an empty stream segment",
            resource.url.host_str().unwrap_or("")
        ))));
    }
    Ok(got.body)
}

/// Stream one unencrypted resource to `path`, with the same retries as
/// [`fetch_resource`]. Returns the bytes written. `observe` is told the
/// attempt's running total after each chunk written (each attempt starts
/// again from 0; see [`Run::arriving`]).
#[allow(clippy::too_many_arguments)]
async fn stream_resource(
    client: &InterfaceClient,
    ctx: &RequestContext,
    cancel: &AtomicBool,
    resource: &Resource,
    path: &Path,
    rate: &RateLimits,
    retry: &RetryState,
    on_throttle: &(dyn Fn() + Send + Sync),
    observe: &(dyn Fn(u64) + Send + Sync),
) -> Result<u64, MediaFailure> {
    let uri = to_uri(&resource.url)?;
    let got = retrying(cancel, retry, on_throttle, || {
        guarded(cancel, fetch_to_file_observed(client, ctx, &uri, resource.byte_range, fetch_limits(MAX_STREAMED_SEGMENT_BYTES), path, rate, observe))
    })
    .await;
    match got {
        Ok(saved) if saved.bytes == 0 => {
            let _ = tokio::fs::remove_file(path).await;
            Err(MediaFailure::Engine(EngineError::Integrity(format!(
                "{} sent an empty stream segment",
                resource.url.host_str().unwrap_or("")
            ))))
        }
        Ok(saved) => Ok(saved.bytes),
        Err(e) => {
            let _ = tokio::fs::remove_file(path).await;
            Err(e)
        }
    }
}

async fn key_for(
    client: &InterfaceClient,
    ctx: &RequestContext,
    cancel: &AtomicBool,
    keys: &Mutex<HashMap<Url, [u8; 16]>>,
    key_uri: &Url,
    retry: &RetryState,
    on_throttle: &(dyn Fn() + Send + Sync),
) -> Result<[u8; 16], MediaFailure> {
    // Held across the fetch: segments decrypting in parallel wait for the
    // first fetch of a key instead of each asking the key server.
    let mut cache = keys.lock().await;
    if let Some(k) = cache.get(key_uri) {
        return Ok(*k);
    }
    let uri = to_uri(key_uri)?;
    let got = retrying(cancel, retry, on_throttle, || guarded(cancel, fetch(client, ctx, &uri, None, fetch_limits(MAX_KEY_BYTES)))).await?;
    let key = hls::key_from_bytes(&got.body)?;
    cache.insert(key_uri.clone(), key);
    Ok(key)
}

/// An HTTPS stream must not fetch any segment or key over plain HTTP: that
/// would quietly downgrade a download the user saw as secure.
fn check_mixed_content(manifest: &Uri, plan: &StreamPlan) -> Result<(), MediaFailure> {
    if manifest.scheme_str() != Some("https") {
        return Ok(());
    }
    for track in &plan.tracks {
        let urls = track
            .init
            .iter()
            .chain(track.segments.iter())
            .map(|r| &r.url)
            .chain(track.encryption.iter().chain(std::iter::once(&track.init_encryption)).filter_map(|e| match e {
                Encryption::Aes128 { key_uri, .. } => Some(key_uri),
                Encryption::None => None,
            }));
        for u in urls {
            if u.scheme() == "http" {
                return Err(MediaFailure::MixedContent {
                    host: u.host_str().unwrap_or("").to_string(),
                });
            }
        }
    }
    Ok(())
}

/// The extension a track's joined segments are written with.
fn segment_extension(container: ContainerHint, kind: TrackKind) -> &'static str {
    match (container, kind) {
        (ContainerHint::Ts, _) => "ts",
        (ContainerHint::Fmp4, TrackKind::Audio) => "m4a",
        (ContainerHint::Fmp4, _) => "mp4",
        (ContainerHint::Webm, TrackKind::Audio) => "weba",
        (ContainerHint::Webm, _) => "webm",
    }
}

/// Identifies a plan across attempts without query strings, which carry
/// tokens that change between sessions for the same stream.
fn fingerprint_plan(plan: &StreamPlan) -> String {
    let mut h = Sha256::new();
    for t in &plan.tracks {
        h.update(format!("track:{:?}|", t.kind).as_bytes());
        for (r, e) in t.init.iter().map(|r| (r, &t.init_encryption)).chain(t.segments.iter().zip(t.encryption.iter())) {
            let mut u = r.url.clone();
            u.set_query(None);
            h.update(u.as_str().as_bytes());
            h.update(format!("{:?}|{}", r.byte_range, matches!(e, Encryption::Aes128 { .. })).as_bytes());
        }
    }
    hex::encode(h.finalize())
}

/// Keep finished work from an earlier attempt only if it belongs to the same
/// stream.
async fn prepare_parts(parts: &Path, fp: &str) -> std::io::Result<()> {
    let marker = parts.join("plan.fp");
    if let Ok(existing) = tokio::fs::read_to_string(&marker).await {
        if existing == fp {
            return Ok(());
        }
    }
    let _ = tokio::fs::remove_dir_all(parts).await;
    tokio::fs::create_dir_all(parts).await?;
    tokio::fs::write(&marker, fp).await
}

/// One segment of [`Run::fetch_segments`]'s queue: `index` of the track at
/// `at` among its targets.
struct SegmentItem {
    at: usize,
    index: u64,
    resource: Resource,
    encryption: Encryption,
}

/// Blocking file work off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, MediaFailure> + Send + 'static) -> Result<T, MediaFailure> {
    tokio::task::spawn_blocking(f).await.map_err(|e| MediaFailure::Storage(std::io::Error::other(e.to_string())))?
}

/// Joins a track's segments into its file in order, as they arrive.
/// Streamed, never read whole: a segment may be gigabytes.
///
/// How far it got is kept in `joined` beside the segments (`<segments>
/// <bytes>`), rewritten after each segment is in the file and before that
/// segment's own file is deleted. An attempt that resumes cuts the file back
/// to the record; a record that the file cannot back (a shorter file, a
/// record from another plan) starts the join over, and whatever is then
/// neither joined nor on disk is fetched again.
struct Joiner {
    dir: PathBuf,
    count: u64,
    state: std::sync::Mutex<JoinState>,
}

struct JoinState {
    /// Segments `0..next` are in the file, `len` bytes.
    next: u64,
    len: u64,
    /// Finished, waiting for an earlier one.
    ready: std::collections::BTreeSet<u64>,
    file: Option<std::fs::File>,
    buf: Vec<u8>,
}

const JOIN_RECORD: &str = "joined";

impl Joiner {
    /// The join of `count` segments in `dir` into `tmp`, continued from its
    /// record when the file backs it.
    fn open(dir: PathBuf, tmp: PathBuf, count: u64) -> Result<Joiner, MediaFailure> {
        use std::io::{Seek, SeekFrom};
        let record = dir.join(JOIN_RECORD);
        let kept = std::fs::read_to_string(&record).ok().and_then(|s| {
            let (n, l) = s.trim().split_once(' ')?;
            Some((n.parse::<u64>().ok()?, l.parse::<u64>().ok()?))
        });
        let mut resumed = None;
        if let Some((next, len)) = kept.filter(|(n, _)| *n <= count) {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&tmp) {
                if f.metadata()?.len() >= len {
                    f.set_len(len)?;
                    resumed = Some((f, next, len));
                }
            }
        }
        let (mut file, next, len) = match resumed {
            Some(r) => r,
            None => {
                let _ = std::fs::remove_file(&record);
                (std::fs::File::create(&tmp)?, 0, 0)
            }
        };
        file.seek(SeekFrom::Start(len))?;
        // Joined, but their own files not yet deleted when the attempt ended.
        for i in 0..next {
            let _ = std::fs::remove_file(dir.join(format!("{i:06}.seg")));
        }
        Ok(Joiner {
            dir,
            count,
            state: std::sync::Mutex::new(JoinState { next, len, ready: Default::default(), file: Some(file), buf: Vec::new() }),
        })
    }

    /// Segments in the file, and their bytes.
    fn joined(&self) -> (u64, u64) {
        let s = self.state.lock().unwrap();
        (s.next, s.len)
    }

    /// Segment `index` is whole at `<dir>/<index>.seg`: join it and every
    /// one after it that is waiting.
    fn offer(&self, index: u64) -> Result<(), MediaFailure> {
        use std::io::Read;
        let mut s = self.state.lock().unwrap();
        if index < s.next {
            return Ok(());
        }
        s.ready.insert(index);
        loop {
            let n = s.next;
            if !s.ready.remove(&n) {
                return Ok(());
            }
            let seg = self.dir.join(format!("{n:06}.seg"));
            let mut src = std::fs::File::open(&seg)?;
            let JoinState { file, buf, .. } = &mut *s;
            let file = file.as_mut().ok_or_else(|| MediaFailure::Storage(std::io::Error::other("the join is closed")))?;
            buf.resize(1024 * 1024, 0);
            let mut copied = 0u64;
            loop {
                let got = src.read(buf)?;
                if got == 0 {
                    break;
                }
                file.write_all(&buf[..got])?;
                copied += got as u64;
            }
            drop(src);
            s.next = n + 1;
            s.len += copied;
            let note = self.dir.join(format!("{JOIN_RECORD}.tmp"));
            std::fs::write(&note, format!("{} {}", s.next, s.len))?;
            std::fs::rename(&note, self.dir.join(JOIN_RECORD))?;
            let _ = std::fs::remove_file(&seg);
        }
    }

    /// Every segment is in: the file is written through and closed.
    fn finish(&self) -> Result<(), MediaFailure> {
        let mut s = self.state.lock().unwrap();
        if s.next != self.count {
            return Err(MediaFailure::Storage(std::io::Error::other(format!(
                "{} of {} segments are joined; segment {} is missing",
                s.next, self.count, s.next
            ))));
        }
        if let Some(f) = s.file.take() {
            f.sync_all()?;
        }
        s.buf = Vec::new();
        Ok(())
    }
}

/// Join `files` in order into `out`, streamed.
fn join_files(files: &[PathBuf], out: &Path) -> Result<(), MediaFailure> {
    let mut file = std::io::BufWriter::with_capacity(1024 * 1024, std::fs::File::create(out)?);
    for f in files {
        std::io::copy(&mut std::fs::File::open(f)?, &mut file)?;
    }
    file.flush()?;
    file.into_inner().map_err(|e| MediaFailure::Storage(e.into_error()))?;
    Ok(())
}

/// `name.ext`, or `name (2).ext` and so on: never overwrite a file.
fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    (2..10_000)
        .map(|n| dir.join(format!("{stem} ({n}).{ext}")))
        .find(|p| !p.exists())
        .unwrap_or_else(|| dir.join(format!("{stem} ({}).{ext}", std::process::id())))
}


// ── the site reader's answer, from an analysis to its download ─────────────

/// How long an analysis's extraction is kept for the downloads chosen from
/// it, unless its addresses say they end sooner.
const RECENT_TTL: Duration = Duration::from_secs(10 * 60);
/// At most this many are kept (the oldest goes first).
const RECENT_MAX: usize = 16;

/// Extractions by [`recent_key`], each with when it was read and when it ends.
type Recent = HashMap<String, (Instant, Instant, ytdlp::Extraction)>;

fn recent() -> &'static std::sync::Mutex<Recent> {
    static R: std::sync::OnceLock<std::sync::Mutex<Recent>> = std::sync::OnceLock::new();
    R.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// When a signed address says it stops working, in seconds of Unix time.
pub(crate) fn address_ends(url: &str) -> Option<u64> {
    let u = Url::parse(url).ok()?;
    // Unix times from 2020 to 2100: anything else is not one.
    let time = |v: &str| v.parse::<u64>().ok().filter(|t| (1_577_836_800..4_102_444_800).contains(t));
    u.query_pairs().find_map(|(k, v)| match k.to_ascii_lowercase().as_str() {
        "expire" | "expires" | "exp" | "e" | "x-expires" | "validto" => time(&v),
        // Akamai's `hdnts=exp=1700000000~acl=...`.
        "hdnts" | "hdnea" | "hdntl" => v.split('~').find_map(|p| p.strip_prefix("exp=").and_then(time)),
        _ => None,
    })
}

/// How long what these addresses give may be kept: `most`, or until shortly
/// before the first of them ends.
pub(crate) fn keep_for<'a>(urls: impl Iterator<Item = &'a str>, most: Duration) -> Duration {
    let now = crate::unix_now();
    urls.filter_map(address_ends).map(|t| Duration::from_secs(t.saturating_sub(now + 30))).min().map_or(most, |d| d.min(most))
}

/// What makes two reads of a page the same read: the page, its referer,
/// the browser's User-Agent, whether it is private, and the cookie (as a
/// SHA-256, never itself). A download with other credentials never gets
/// another's answer.
pub(crate) fn recent_key(page: &Url, referer: Option<&Url>, cookie: Option<&str>, user_agent: Option<&str>, private: bool) -> String {
    let c = cookie.map(|c| hex::encode(Sha256::digest(c.as_bytes()))).unwrap_or_default();
    let u = user_agent.map(|u| hex::encode(Sha256::digest(u.as_bytes()))).unwrap_or_default();
    format!("{}\n{}\n{c}\n{u}\n{private}", page.as_str(), referer.map(Url::as_str).unwrap_or(""))
}

/// Keep an analysis's extraction for its download (memory only). One with
/// nothing to download (all protected, or no format at all) is not kept: the
/// next analysis asks the site again.
pub(crate) fn remember_recent(key: String, x: &ytdlp::Extraction) {
    if x.formats.iter().all(|f| f.drm) {
        return;
    }
    let mut m = recent().lock().unwrap();
    let now = Instant::now();
    m.retain(|_, (_, ends, _)| *ends > now);
    let kept = keep_for(x.streams.iter().map(|s| s.url.as_str()), RECENT_TTL);
    if kept.is_zero() {
        return;
    }
    if m.len() >= RECENT_MAX {
        if let Some(oldest) = m.iter().min_by_key(|(_, (at, ..))| *at).map(|(k, _)| k.clone()) {
            m.remove(&oldest);
        }
    }
    m.insert(key, (now, now + kept, x.clone()));
}

/// The extraction kept for `key`, while it is good: a second quality of the
/// same video does not start the site reader again.
pub(crate) fn recent_extraction(key: &str) -> Option<ytdlp::Extraction> {
    let mut m = recent().lock().unwrap();
    let now = Instant::now();
    m.retain(|_, (_, ends, _)| *ends > now);
    m.get(key).map(|(.., x)| x.clone())
}

/// Its addresses were refused: it is not used again.
pub(crate) fn forget_recent(key: &str) {
    recent().lock().unwrap().remove(key);
}

/// Whether a download from a kept extraction failed in a way a fresh one may
/// mend: its addresses were refused, or are gone.
fn worth_reading_again(f: &MediaFailure) -> bool {
    matches!(f, MediaFailure::LinkRefused(_) | MediaFailure::Engine(EngineError::Status { status: 401 | 403 | 404 | 410, .. }))
}

#[cfg(test)]
mod tests {

    /// Audit run 5: the probe of an HTTPS master read the variant it names
    /// even over plain HTTP, sending the page's request in clear text for a
    /// stream the download then refuses as mixed content.
    #[test]
    fn a_probe_never_reads_a_plain_http_playlist_an_https_master_names() {
        let base = Url::parse("https://cdn.example/v/master.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"https://cdn.example/v/audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,AUDIO=\"a\"\nhttp://cdn.example/v/1080.m3u8\n";
        let Ok(voltget_media::hls::Playlist::Master(master)) = voltget_media::hls::parse_playlist(&base, text, &voltget_media::Limits::default()) else { panic!("a master") };
        let https: Uri = "https://cdn.example/v/master.m3u8".parse().unwrap();
        let lists: Vec<String> = super::probe_lists(&master, &https).iter().map(|u| u.to_string()).collect();
        assert_eq!(lists, vec!["https://cdn.example/v/audio.m3u8".to_string()], "the http variant is not read");
        let plain: Uri = "http://cdn.example/v/master.m3u8".parse().unwrap();
        assert_eq!(super::probe_lists(&master, &plain).len(), 2, "under a plain-HTTP master both are");
    }
    use super::*;

    /// Round 93: an analysis's extraction is handed to its downloads while
    /// its addresses are good, only with the same page, referer, cookie, agent and window kind.
    #[test]
    fn an_analysis_extraction_is_reused_only_with_the_same_credentials() {
        let x = ytdlp::parse(br#"{"id":"r93","title":"t","formats":[{"format_id":"hls-720","protocol":"m3u8_native","url":"https://cdn.example/v.m3u8","height":720,"vcodec":"avc1","acodec":"mp4a"}]}"#).unwrap();
        let page = Url::parse("https://player.example/video/93").unwrap();
        let referer = Url::parse("https://blog.example/").unwrap();
        let key = |cookie: Option<&str>, private| recent_key(&page, Some(&referer), cookie, Some("UA"), private);
        remember_recent(key(Some("sid=a"), false), &x);
        assert!(recent_extraction(&key(Some("sid=b"), false)).is_none(), "another cookie");
        assert!(recent_extraction(&key(None, false)).is_none(), "no cookie");
        assert!(recent_extraction(&key(Some("sid=a"), true)).is_none(), "a private window");
        assert!(recent_extraction(&recent_key(&page, None, Some("sid=a"), Some("UA"), false)).is_none(), "another referer");
        assert_eq!(recent_extraction(&key(Some("sid=a"), false)).map(|e| e.id), Some("r93".to_string()));
        assert!(recent_extraction(&key(Some("sid=a"), false)).is_some(), "a second quality of the same video");
        forget_recent(&key(Some("sid=a"), false));
        assert!(recent_extraction(&key(Some("sid=a"), false)).is_none(), "refused addresses are not used again");
        // Addresses that have ended, or are about to, are never kept.
        let mut signed = x.clone();
        signed.streams[0].url = Url::parse(&format!("https://cdn.example/v.m3u8?expire={}", crate::unix_now() + 5)).unwrap();
        remember_recent(key(None, false), &signed);
        assert!(recent_extraction(&key(None, false)).is_none());
        // Nor is an answer with nothing to download.
        let mut protected = x.clone();
        protected.formats.iter_mut().for_each(|f| f.drm = true);
        remember_recent(key(None, false), &protected);
        assert!(recent_extraction(&key(None, false)).is_none(), "protected: asked again next time");
        assert_eq!(address_ends("https://c.example/a.m3u8?hdnts=exp=1900000000~acl=*~hmac=0"), Some(1_900_000_000));
        assert_eq!(address_ends("https://c.example/a.m3u8?e=12"), None, "an episode, not a time");
        assert!(!key(Some("sid=a"), false).contains("sid=a"), "the key never holds the cookie itself");
    }

    /// RC2 issue 04 (review, batch 2): the speed is the bytes over the last
    /// three seconds. A burst in one tick (two segments whole together, or
    /// the first second of a run) is spread over the window and never reads
    /// as that second's rate.
    #[test]
    fn the_media_speed_is_measured_over_three_seconds_never_one_tick() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut w = SpeedWindow::new(t0, 0);
        // 4 MB in the first tick: over the window, not 4 MB/s
        assert_eq!(w.rate(s(1), 4_000_000), 4_000_000 / 3);
        assert_eq!(w.rate(s(2), 4_000_000), 4_000_000 / 3);
        assert_eq!(w.rate(s(3), 4_000_000), 4_000_000 / 3);
        // the burst leaves the window: nothing arrived since
        assert_eq!(w.rate(s(4), 4_000_000), 0);
        // a steady 1 MB/s reads 1 MB/s once the window is full of it
        let mut w = SpeedWindow::new(t0, 0);
        for i in 1..=10u64 {
            let r = w.rate(s(i), i * 1_000_000);
            assert!(r <= 1_000_000, "tick {i}: {r} B/s on a 1 MB/s link");
            if i >= 3 {
                assert_eq!(r, 1_000_000, "tick {i}");
            }
        }
        // a late tick widens the span, it never shortens it below the window
        let mut w = SpeedWindow::new(t0, 0);
        w.rate(s(1), 1_000_000);
        w.rate(s(2), 2_000_000);
        w.rate(s(3), 3_000_000);
        assert_eq!(w.rate(t0 + Duration::from_millis(4_500), 4_500_000), 1_000_000);
        // a resume starts from what had arrived, not from 0
        let mut w = SpeedWindow::new(t0, 9_000_000);
        assert_eq!(w.rate(s(3), 9_300_000), 100_000);
    }

    /// yt-dlp's own requests: through the per-job helper proxy, which must in
    /// turn go through the user's proxy rather than straight out.
    mod helper_proxy {
        use super::*;
        use voltget_core::net::proxy::ProxyKind as EngineProxyKind;
        use voltget_helpers::proxy::PolicyProxy;
        use voltget_testserver::{Behaviour, TestOrigin, TestProxy, TestProxyKind};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        fn b64(input: &[u8]) -> String {
            const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in input.chunks(3) {
                let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
                let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
                out.push(T[(n >> 18) as usize & 63] as char);
                out.push(T[(n >> 12) as usize & 63] as char);
                out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
                out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
            }
            out
        }

        /// One request through the helper proxy, the way yt-dlp makes it.
        async fn request_through(helper: &PolicyProxy, target: &str) -> String {
            // `http://voltget:TOKEN@127.0.0.1:PORT`
            let url = helper.url();
            let rest = url.trim_start_matches("http://");
            let (credential, addr) = rest.split_once('@').expect("a credential and an address");
            let mut s = TcpStream::connect(addr).await.unwrap();
            let request = format!(
                "GET {target} HTTP/1.1\r\nHost: h\r\nProxy-Authorization: Basic {}\r\nConnection: close\r\n\r\n",
                b64(credential.as_bytes())
            );
            s.write_all(request.as_bytes()).await.unwrap();
            let mut body = Vec::new();
            s.read_to_end(&mut body).await.unwrap();
            String::from_utf8_lossy(&body).into_owned()
        }

        #[tokio::test]
        async fn helper_requests_are_tunnelled_through_the_configured_proxy() {
            let origin = TestOrigin::start(Behaviour::serving(vec![9u8; 256])).await.unwrap();
            let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "pw"))).await.unwrap();
            let engine = Arc::new(
                EngineProxy::new(EngineProxyKind::Http, "127.0.0.1", proxy.port()).with_credentials("alice", "pw"),
            );
            let helper = PolicyProxy::start_with_upstream(
                Arc::new(|_| true),
                Some(upstream_connect(engine, LocalDestinations::Allow, Arc::default())),
            )
            .await
            .unwrap();

            let answer = request_through(&helper, &format!("http://127.0.0.1:{}/file", origin.addr().port())).await;
            assert!(answer.contains("200 OK"), "{answer}");
            assert_eq!(proxy.stats.tunnels.load(Ordering::Relaxed), 1, "the helper went direct");
            // SEC-15: the proxy is asked first (no password before it asks),
            // once; the tunnel then signs in.
            assert!(proxy.stats.auth_failures.load(Ordering::Relaxed) <= 1);
            assert_eq!(
                origin.stats().sources().values().sum::<u64>(),
                1,
                "the origin saw a request that did not come through the proxy"
            );
        }

        #[tokio::test]
        async fn a_destination_the_job_may_not_reach_is_refused_before_the_proxy_is_asked() {
            let origin = TestOrigin::start(Behaviour::serving(vec![1u8; 16])).await.unwrap();
            let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
            let engine = Arc::new(EngineProxy::new(EngineProxyKind::Http, "127.0.0.1", proxy.port()));
            // A browser-sourced job: this computer is out of bounds, proxy or no proxy.
            let helper = PolicyProxy::start_with_upstream(
                Arc::new(|_| true),
                Some(upstream_connect(engine, LocalDestinations::Deny, Arc::default())),
            )
            .await
            .unwrap();

            let answer = request_through(&helper, &format!("http://localhost:{}/file", origin.addr().port())).await;
            assert!(answer.contains("403"), "{answer}");
            assert_eq!(helper.refused(), 1);
            assert_eq!(proxy.stats.tunnels.load(Ordering::Relaxed), 0, "the proxy was asked for a forbidden host");
            assert!(origin.stats().sources().is_empty());
        }

        /// Audit run 3, F23: a name that answers a public address to the
        /// check and this computer to the proxy's own lookup. The user's
        /// proxy, running on this computer, is asked for the checked address
        /// and never for the name.
        #[tokio::test]
        async fn a_local_proxy_is_asked_for_the_address_a_helpers_destination_was_checked_on() {
            use voltget_core::net::client::test_dns;
            for (i, (kind, engine_kind)) in
                [(TestProxyKind::Http, EngineProxyKind::Http), (TestProxyKind::Socks5, EngineProxyKind::Socks5)].into_iter().enumerate()
            {
                let public = TestOrigin::start(Behaviour::serving(vec![7u8; 64])).await.unwrap();
                let here = TestOrigin::start(Behaviour::serving(vec![9u8; 64])).await.unwrap();
                let proxy = TestProxy::start(kind, None).await.unwrap();
                let name = format!("rebind-helper-{i}.f23.test");
                let port = public.addr().port();
                test_dns::answer_for(&name, vec!["203.0.113.20".parse().unwrap()], Duration::from_secs(60));
                // The proxy's own lookup of the name: this computer. The
                // public address (never contacted) is a second listener here.
                proxy.stats.names.lock().unwrap().insert(name.clone(), here.addr());
                proxy.stats.names.lock().unwrap().insert("203.0.113.20".into(), public.addr());
                let engine = Arc::new(EngineProxy::new(engine_kind, "127.0.0.1", proxy.port()));
                let helper = PolicyProxy::start_with_upstream(Arc::new(|_| true), Some(upstream_connect(engine, LocalDestinations::Deny, Arc::default())))
                    .await
                    .unwrap();

                let answer = request_through(&helper, &format!("http://{name}:{port}/file")).await;
                assert!(here.stats().sources().is_empty(), "{kind:?}: a helper's request reached a service on this computer: {answer}");
                assert_eq!(proxy.stats.targets.lock().unwrap().clone(), [format!("203.0.113.20:{port}")], "{kind:?}");
                assert!(answer.contains("200 OK"), "{kind:?}: {answer}");
                assert_eq!(public.stats().sources().values().sum::<u64>(), 1, "{kind:?}");
            }
        }

        /// Control: the user's own job still hands the proxy the name.
        #[tokio::test]
        async fn a_job_that_may_reach_this_computer_still_hands_the_proxy_the_name() {
            let origin = TestOrigin::start(Behaviour::serving(vec![7u8; 64])).await.unwrap();
            let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
            let name = "own-helper.f23.test";
            let port = origin.addr().port();
            proxy.stats.names.lock().unwrap().insert(name.into(), origin.addr());
            let engine = Arc::new(EngineProxy::new(EngineProxyKind::Http, "127.0.0.1", proxy.port()));
            let helper = PolicyProxy::start_with_upstream(Arc::new(|_| true), Some(upstream_connect(engine, LocalDestinations::Allow, Arc::default())))
                .await
                .unwrap();
            let answer = request_through(&helper, &format!("http://{name}:{port}/file")).await;
            assert!(answer.contains("200 OK"), "{answer}");
            assert_eq!(proxy.stats.targets.lock().unwrap().clone(), [format!("{name}:{port}")]);
        }

        #[tokio::test]
        async fn an_unreachable_proxy_stops_helper_requests_instead_of_letting_them_out() {
            let origin = TestOrigin::start(Behaviour::serving(vec![1u8; 16])).await.unwrap();
            let dead = {
                let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let p = l.local_addr().unwrap().port();
                drop(l);
                p
            };
            let engine = Arc::new(EngineProxy::new(EngineProxyKind::Http, "127.0.0.1", dead));
            let helper = PolicyProxy::start_with_upstream(
                Arc::new(|_| true),
                Some(upstream_connect(engine, LocalDestinations::Allow, Arc::default())),
            )
            .await
            .unwrap();

            let answer = request_through(&helper, &format!("http://127.0.0.1:{}/file", origin.addr().port())).await;
            assert!(answer.contains("403"), "{answer}");
            assert!(origin.stats().sources().is_empty(), "the helper reached the origin directly");
        }
    }

    /// Audit run 3, F23: FFmpeg opens MMST itself, by its own lookup. A
    /// download that may not reach this computer gives it the addresses the
    /// policy was judged on, never the name.
    #[test]
    fn ffmpeg_is_given_the_checked_address_for_mmst_and_never_the_name() {
        let checked: Vec<IpAddr> = vec!["203.0.113.30".parse().unwrap(), "2001:db8::30".parse().unwrap()];
        let inputs = |url: &str, checked: &[IpAddr]| mms_inputs(&url.parse::<Uri>().unwrap(), checked);

        // `mms://`: MMSH by name (FFmpeg's HTTP goes through the job's policy
        // proxy, which connects to what it checked), then MMST by address.
        assert_eq!(
            inputs("mms://media.example:1755/live/a.asf?x=1", &checked),
            [
                "mmsh://media.example:1755/live/a.asf?x=1",
                "mmst://203.0.113.30:1755/live/a.asf?x=1",
                "mmst://[2001:db8::30]:1755/live/a.asf?x=1",
            ]
        );
        // `mmst://` itself, with an account and without a port.
        assert_eq!(
            inputs("mmst://user:pw@media.example/a.wmv", &checked),
            ["mmst://user:pw@203.0.113.30/a.wmv", "mmst://user:pw@[2001:db8::30]/a.wmv"]
        );
        for url in ["mms://media.example/a.asf", "mmst://media.example:1755/a.asf", "mmst://u:p@media.example/a"] {
            for input in inputs(url, &checked).iter().filter(|i| i.starts_with("mmst://")) {
                assert!(!input.contains("media.example"), "FFmpeg would look {url} up again: {input}");
            }
        }
        // MMSH alone stays as it is: HTTP, through the policy proxy.
        assert_eq!(inputs("mmsh://media.example/a.asf", &checked), ["mmsh://media.example/a.asf"]);

        // Control: a download that may reach anything (nothing checked) is
        // given the address as the user wrote it.
        assert_eq!(inputs("mms://media.example/a.asf", &[]), ["mmsh://media.example/a.asf", "mmst://media.example/a.asf"]);
        assert_eq!(inputs("mmst://media.example:1755/a.asf", &[]), ["mmst://media.example:1755/a.asf"]);
    }

    #[test]
    fn manifests_are_recognised_by_content() {
        assert!(looks_like_hls("\u{feff}#EXTM3U\n"));
        assert!(looks_like_hls("  \r\n#EXTM3U"));
        assert!(!looks_like_hls("<html>#EXTM3U"));
        assert!(looks_like_mpd("<?xml version=\"1.0\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\">"));
        assert!(!looks_like_mpd("<html><body>MPD</body></html>"));
    }

    fn one_track(urls: &[&str]) -> StreamPlan {
        StreamPlan {
            tracks: vec![TrackPlan {
                kind: TrackKind::Muxed,
                init: None,
                init_encryption: Encryption::None,
                segments: urls.iter().map(|u| Resource { url: Url::parse(u).unwrap(), byte_range: None }).collect(),
                encryption: urls.iter().map(|_| Encryption::None).collect(),
                discontinuities: Vec::new(),
            }],
            needs_mux: false,
            needs_transcode: false,
            container_hint: ContainerHint::Ts,
        }
    }

    #[test]
    fn the_fingerprint_ignores_rotating_tokens_but_not_the_stream() {
        let a = fingerprint_plan(&one_track(&["https://cdn.example/s/1.ts?token=aaa", "https://cdn.example/s/2.ts?token=aaa"]));
        let b = fingerprint_plan(&one_track(&["https://cdn.example/s/1.ts?token=bbb", "https://cdn.example/s/2.ts?token=bbb"]));
        let c = fingerprint_plan(&one_track(&["https://cdn.example/s/1.ts", "https://cdn.example/s/3.ts"]));
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    /// A-01: a whole file inside a media job is stopped for a VPN only when
    /// the next attempt asks for the same address: under another one, what is
    /// on disk is not its own and it starts over.
    #[test]
    fn a_whole_file_is_moved_only_when_it_is_asked_for_again_by_the_same_address() {
        let mpd: Uri = "https://cdn.example/v/a.mpd?token=1".parse().unwrap();
        let again = |file: &str| asked_for_again(Source::Stream, &mpd, file);
        assert!(again("https://cdn.example/v/audio.m4a"), "beside its manifest");
        assert!(again("https://cdn.example/v/hd/video.mp4"));
        assert!(!again("https://cdn.example/v/audio.m4a?sig=abc"), "signed for this attempt");
        assert!(!again("https://cdn.example/exp=17/v/audio.m4a"), "elsewhere: its path may be signed");
        assert!(!again("https://other.example/v/audio.m4a"));
        // The user's own address, which stays what it is.
        let file: Uri = "https://cdn.example/song.flac?sig=abc".parse().unwrap();
        assert!(asked_for_again(Source::File, &file, "https://cdn.example/song.flac?sig=abc"));
        // A site gives its page's files new addresses each time.
        let page: Uri = "https://video.example/watch".parse().unwrap();
        assert!(!asked_for_again(Source::Page, &page, "https://video.example/file.mp4"));
    }

    #[test]
    fn a_secure_stream_may_not_load_parts_or_keys_over_http() {
        let track = |seg: &str, key: Option<&str>| TrackPlan {
            kind: TrackKind::Muxed,
            init: None,
            init_encryption: Encryption::None,
            segments: vec![Resource { url: Url::parse(seg).unwrap(), byte_range: None }],
            encryption: vec![match key {
                Some(k) => Encryption::Aes128 { key_uri: Url::parse(k).unwrap(), iv: [0; 16] },
                None => Encryption::None,
            }],
            discontinuities: Vec::new(),
        };
        let plan = |t| StreamPlan { tracks: vec![t], needs_mux: false, needs_transcode: false, container_hint: ContainerHint::Ts };
        let https: Uri = "https://video.example/master.m3u8".parse().unwrap();
        let http: Uri = "http://video.example/master.m3u8".parse().unwrap();

        assert!(check_mixed_content(&https, &plan(track("https://cdn.example/1.ts", Some("https://keys.example/k")))).is_ok());
        let seg = check_mixed_content(&https, &plan(track("http://cdn.example/1.ts", None))).unwrap_err();
        assert!(matches!(seg, MediaFailure::MixedContent { ref host } if host == "cdn.example"));
        let key = check_mixed_content(&https, &plan(track("https://cdn.example/1.ts", Some("http://keys.example/k")))).unwrap_err();
        assert!(matches!(key, MediaFailure::MixedContent { ref host } if host == "keys.example"));
        assert!(check_mixed_content(&http, &plan(track("http://cdn.example/1.ts", None))).is_ok());
    }

    #[test]
    fn cookie_files_hold_only_well_formed_pairs_for_the_page_host() {
        let dir = std::env::temp_dir().join(format!("voltget-cookiefile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let page = Url::parse("https://video.example/watch/1").unwrap();
        let path = write_cookie_file(&dir, &page, "sid=abc; broken; x\tevil=1; ok=2").unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("video.example\tFALSE\t/\tTRUE\t0\tsid\tabc\n"));
        assert!(body.contains("\tok\t2\n"));
        assert!(!body.contains("evil"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn publishing_never_replaces_an_existing_file() {
        let dir = std::env::temp_dir().join(format!("voltget-rename-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("final.mp4"), dir.join("clip.mp4"));
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"the user's file").unwrap();
        let e = rename_new(&from, &to).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to).unwrap(), b"the user's file");
        std::fs::remove_file(&to).unwrap();
        rename_new(&from, &to).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_names_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("voltget-media-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = unique_path(&dir, "clip", "mp4");
        assert_eq!(first, dir.join("clip.mp4"));
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(unique_path(&dir, "clip", "mp4"), dir.join("clip (2).mp4"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn put_segment(dir: &Path, i: u64) {
        std::fs::write(dir.join(format!("{i:06}.seg")), format!("<{i}>")).unwrap();
    }

    fn whole(n: u64) -> String {
        (0..n).map(|i| format!("<{i}>")).collect()
    }

    /// Round 93 speed gap: segments are joined in order as they arrive, out
    /// of order too; each one's file goes once it is in the track.
    #[test]
    fn segments_join_in_order_as_they_arrive() {
        let dir = std::env::temp_dir().join(format!("voltget-join-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("track0.m4v.tmp");
        let j = Joiner::open(dir.clone(), tmp.clone(), 5).unwrap();
        for i in [2, 0, 4] {
            put_segment(&dir, i);
            j.offer(i).unwrap();
        }
        assert_eq!(j.joined().0, 1, "only 0 can go in before 1 arrives");
        assert!(!dir.join("000000.seg").exists() && dir.join("000002.seg").exists());
        assert!(j.finish().is_err(), "a join with segments missing does not finish");
        put_segment(&dir, 1);
        j.offer(1).unwrap();
        assert_eq!(j.joined().0, 3);
        put_segment(&dir, 3);
        j.offer(3).unwrap();
        j.offer(3).unwrap(); // a repeat changes nothing
        j.finish().unwrap();
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), whole(5));
        assert!((0..5).all(|i| !dir.join(format!("{i:06}.seg")).exists()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An interrupted join resumes from its record, with the file cut back to
    /// it; a record the file cannot back starts over.
    #[test]
    fn an_interrupted_join_resumes_from_its_record() {
        let dir = std::env::temp_dir().join(format!("voltget-join-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("track0.ts.tmp");
        {
            let j = Joiner::open(dir.clone(), tmp.clone(), 4).unwrap();
            for i in 0..2 {
                put_segment(&dir, i);
                j.offer(i).unwrap();
            }
        }
        // Bytes written after the record (a segment cut off mid-copy), and
        // a joined segment whose own file was not yet deleted.
        std::fs::OpenOptions::new().append(true).open(&tmp).unwrap().write_all(b"<2").unwrap();
        put_segment(&dir, 1);
        let j = Joiner::open(dir.clone(), tmp.clone(), 4).unwrap();
        assert_eq!(j.joined(), (2, whole(2).len() as u64));
        assert!(!dir.join("000001.seg").exists());
        for i in 2..4 {
            put_segment(&dir, i);
            j.offer(i).unwrap();
        }
        j.finish().unwrap();
        drop(j);
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), whole(4));

        // A record ahead of its file (the file lost its end): over from the start.
        std::fs::write(dir.join(JOIN_RECORD), "3 9999").unwrap();
        let j = Joiner::open(dir.clone(), tmp.clone(), 4).unwrap();
        assert_eq!(j.joined(), (0, 0));
        assert_eq!(std::fs::metadata(&tmp).unwrap().len(), 0);
        drop(j);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
