// SPDX-License-Identifier: AGPL-3.0-only
//! Live HLS and DASH capture (MP3 Phase J, item 3).
//!
//! A live stream has no end to download to. The job follows its manifest
//! with the media crate's trackers ([`voltget_media::live`]), one per track,
//! and keeps each new segment until the stream ends, a limit or a stall
//! ends it, or the user stops it and keeps what was captured
//! ([`MediaJob::finish`]). What it promises:
//!
//! * Only kept bytes count. A segment counts once it is whole on disk under
//!   its own name and recorded in the capture's state; one interrupted
//!   half-way counts for nothing. No total is claimed while capturing: the
//!   progress has no percentage to reach.
//! * A reload that fails is tried again on the tracker's own backoff, and
//!   only persistent failure ends the capture (`live.rs` in the media
//!   crate). A segment that cannot be fetched is recorded as failed, never
//!   invented, and the capture goes on.
//! * Stop and keep finalises exactly what was kept. Cancel discards it.
//! * Paused, closed or crashed, the kept segments stay in the parts folder.
//!   Started again, the capture continues after the last segment kept, by
//!   sequence number or media time, as a new stretch: what the stream no
//!   longer offers is recorded as missed. This is not a byte-identical
//!   resume, and the record counts each such restart of the capture.
//! * The capture's state on disk holds counts, sequence numbers and media
//!   times only. Segment addresses, which may be signed, live in memory.
//! * DRM is refused when planning and when it appears mid-capture; an HTTPS
//!   stream may not fetch anything over HTTP. Either ends the capture, and
//!   what was kept before stays kept.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use voltget_media::live::{CaptureEnd, DashLiveTracker, DashPosition, HlsLiveTracker, HlsPosition, StartAt};
use voltget_media::plan::{hls_live_fetch, LiveDashTrack};

use super::*;
use crate::dto::{CaptureEndReason, CaptureSummary};

/// The capture's folder inside the parts folder.
const DIR: &str = "live";
/// Its state, written whole and renamed into place after every change.
const STATE: &str = "capture.json";
const STATE_VERSION: u32 = 1;
/// Segments in a row that could not be fetched before the capture gives up:
/// the stream is being offered but cannot be read.
const FAILED_IN_A_ROW: u32 = 6;
/// How often a wait between reloads looks for a stop.
const STOP_POLL: Duration = Duration::from_millis(100);
/// A live capture stops before the volume it writes to has less than this
/// free, beyond room to join what it kept: a stream has no size of its own,
/// and a server that never ends one could otherwise fill the disk.
const LIVE_DISK_RESERVE: u64 = 1024 * 1024 * 1024;

/// Whether the free space measured where a capture writes is too low to go
/// on: below [`LIVE_DISK_RESERVE`] plus twice `kept` (finishing joins every
/// kept segment into one file per stretch and track, then joins those, so it
/// can briefly hold two copies). Unknown (`None`) is not low: refusing work
/// over a failed probe is worse than trying (`disk::free_space`).
fn disk_low(free: Option<u64>, kept: u64) -> bool {
    free.is_some_and(|f| f < LIVE_DISK_RESERVE.saturating_add(kept.saturating_mul(2)))
}

/// Whether `now` has reached a capture's wall-clock `deadline`.
fn past(deadline: Instant, now: Instant) -> bool {
    now >= deadline
}

/// What to follow, chosen from the manifest as an on-demand download chooses.
pub(super) struct LivePlan {
    tracks: Vec<Follow>,
    needs_transcode: bool,
    container_hint: ContainerHint,
}

enum Follow {
    /// An HLS media playlist, reloaded at its own address.
    Hls { url: Url, kind: TrackKind, start: StartAt },
    /// One representation of a live MPD, read at the manifest's address.
    Dash { url: Url, track: LiveDashTrack },
}

impl Follow {
    fn kind(&self) -> TrackKind {
        match self {
            Follow::Hls { kind, .. } => *kind,
            Follow::Dash { track, .. } => track.kind,
        }
    }
}

/// One track's capture on disk: `{n:08}.seg` for every `n` below `count`,
/// `{n:08}.init` for every `n` in `inits`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TrackState {
    count: u64,
    bytes: u64,
    secs: f64,
    /// Segments that start a new stretch: timestamps that do not follow on
    /// (a discontinuity, a gap, a restart), a new initialization section, or
    /// the first segment of a later run.
    breaks: Vec<u64>,
    /// Segments with an initialization section saved in front of them.
    inits: Vec<u64>,
    missed_segments: u64,
    missed_secs: f64,
    failed: u64,
    restarts: u32,
    /// HLS: the next media sequence number.
    hls_next: Option<u64>,
    /// DASH: the end of the last kept segment, its timescale, and the
    /// availability start then (seconds and nanoseconds after 1970).
    dash_next: Option<u64>,
    dash_timescale: Option<u64>,
    dash_start: Option<(u64, u32)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CaptureState {
    version: u32,
    tracks: Vec<TrackState>,
    resumes: u32,
    /// Set once the capture has ended: a later run finalises what is kept
    /// instead of following the stream again.
    end: Option<CaptureEndReason>,
    /// What the kept segments are, as the first run planned it: enough to
    /// finish them into a file without the manifest, which a stream that
    /// has gone no longer serves.
    #[serde(default)]
    shape: Option<Shape>,
}

/// What a capture's tracks are, for finishing them without a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Shape {
    kinds: Vec<KindTag>,
    hint: HintTag,
    needs_transcode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KindTag {
    Video,
    Audio,
    Muxed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HintTag {
    Ts,
    Fmp4,
    Webm,
}

impl Shape {
    fn of(plan: &LivePlan) -> Self {
        Shape {
            kinds: plan
                .tracks
                .iter()
                .map(|f| match f.kind() {
                    TrackKind::Video => KindTag::Video,
                    TrackKind::Audio => KindTag::Audio,
                    TrackKind::Muxed => KindTag::Muxed,
                })
                .collect(),
            hint: match plan.container_hint {
                ContainerHint::Ts => HintTag::Ts,
                ContainerHint::Fmp4 => HintTag::Fmp4,
                ContainerHint::Webm => HintTag::Webm,
            },
            needs_transcode: plan.needs_transcode,
        }
    }

    fn kinds(&self) -> Vec<TrackKind> {
        self.kinds
            .iter()
            .map(|k| match k {
                KindTag::Video => TrackKind::Video,
                KindTag::Audio => TrackKind::Audio,
                KindTag::Muxed => TrackKind::Muxed,
            })
            .collect()
    }

    fn hint(&self) -> ContainerHint {
        match self.hint {
            HintTag::Ts => ContainerHint::Ts,
            HintTag::Fmp4 => ContainerHint::Fmp4,
            HintTag::Webm => ContainerHint::Webm,
        }
    }
}

impl CaptureState {
    fn summary(&self) -> CaptureSummary {
        let first = self.tracks.first().cloned().unwrap_or_default();
        CaptureSummary {
            captured_secs: first.secs,
            segments: first.count,
            missed_segments: self.tracks.iter().map(|t| t.missed_segments).max().unwrap_or(0),
            missed_secs: self.tracks.iter().map(|t| t.missed_secs).fold(0.0, f64::max),
            failed_segments: self.tracks.iter().map(|t| t.failed).sum(),
            restarts: self.tracks.iter().map(|t| t.restarts).max().unwrap_or(0),
            resumes: self.resumes,
            end: self.end,
        }
    }

    fn kept(&self) -> bool {
        self.tracks.iter().any(|t| t.count > 0)
    }
}

fn reason(end: CaptureEnd) -> CaptureEndReason {
    match end {
        CaptureEnd::EndList => CaptureEndReason::Ended,
        CaptureEnd::Stopped => CaptureEndReason::Stopped,
        CaptureEnd::Stalled => CaptureEndReason::Stalled,
        CaptureEnd::LimitReached => CaptureEndReason::LimitReached,
        CaptureEnd::Failed => CaptureEndReason::Failed,
    }
}

/// A capture of this job is already under way (or finished and not yet
/// published): it continues as one, whatever the manifest says now.
pub(super) async fn under_way(parts: &Path) -> bool {
    tokio::fs::try_exists(parts.join(DIR).join(STATE)).await.unwrap_or(false)
}

/// What one track's follower keeps between reloads.
enum Tracker {
    Hls(HlsLiveTracker),
    Dash(DashLiveTracker),
}

/// One new segment, as the job fetches it.
struct Piece {
    segment: (Resource, Encryption),
    /// The initialization section to save in front of it.
    init: Option<(Resource, Encryption)>,
    secs: f64,
    breaks: bool,
}

/// The shared side of a capture: its state and how it is being stopped.
struct Capture {
    dir: PathBuf,
    state: std::sync::Mutex<CaptureState>,
    /// Orders state writes, so the newest state is the one left on disk.
    write: Mutex<()>,
    /// The tracks are to end: the user asked to keep what was captured, or
    /// one track ended and the others end with it.
    ending: AtomicBool,
    /// In-flight requests are to stop: `ending`, or the job's own cancel.
    abort: Arc<AtomicBool>,
    /// Why it ended, from the first track to end.
    end: std::sync::Mutex<Option<CaptureEnd>>,
    /// What ended it, when that was a refusal (DRM appearing, plain HTTP in
    /// a secure stream): the failure reported if nothing was kept.
    refusal: std::sync::Mutex<Option<MediaFailure>>,
    /// The manifest came over HTTPS: nothing may be fetched over HTTP.
    secure: bool,
    /// What the job shows while capturing.
    shown: Arc<std::sync::Mutex<Option<CaptureSummary>>>,
}

impl Capture {
    fn end_all(&self, end: CaptureEnd) {
        self.end.lock().unwrap().get_or_insert(end);
        self.ending.store(true, Ordering::Relaxed);
        self.abort.store(true, Ordering::Relaxed);
    }

    fn refuse(&self, failure: MediaFailure) {
        self.refusal.lock().unwrap().get_or_insert(failure);
        self.end_all(CaptureEnd::Failed);
    }

    fn publish_summary(&self) {
        *self.shown.lock().unwrap() = Some(self.state.lock().unwrap().summary());
    }

    /// Write the state whole and rename it into place: a crash leaves the
    /// old state or the new one, never half of one.
    async fn save(&self) -> std::io::Result<()> {
        let _order = self.write.lock().await;
        let text = serde_json::to_vec(&*self.state.lock().unwrap()).map_err(std::io::Error::other)?;
        let tmp = self.dir.join(format!("{STATE}.tmp"));
        tokio::fs::write(&tmp, &text).await?;
        tokio::fs::rename(&tmp, self.dir.join(STATE)).await?;
        self.publish_summary();
        Ok(())
    }

    fn track_dir(&self, i: usize) -> PathBuf {
        self.dir.join(format!("track{i}"))
    }

    fn mixed(&self, url: &Url) -> Option<MediaFailure> {
        (self.secure && url.scheme() == "http").then(|| MediaFailure::MixedContent {
            host: url.host_str().unwrap_or("").to_string(),
        })
    }
}

fn seg_name(n: u64) -> String {
    format!("{n:08}.seg")
}

fn init_name(n: u64) -> String {
    format!("{n:08}.init")
}

impl Run<'_> {
    /// Choose what to follow, as [`Run::plan_stream`] chooses for a stream
    /// that has an end, from a manifest fetched now.
    async fn plan_live(&self) -> Result<LivePlan, MediaFailure> {
        let limits = Limits::default();
        let manifest = self.fetch_manifest(&self.job.url, limits.max_manifest_bytes as u64).await?;
        let base = base_url(&manifest.final_url)?;
        let text = std::str::from_utf8(&manifest.body).map_err(|_| MediaFailure::NotAStream)?;
        let prefs = plan::TrackPreferences { audio_language: self.job.audio_language.clone(), subtitle_language: None, video: self.job.video_pick.clone() };
        // Reloaded at the address the user gave, as a player reloads it.
        let own = Url::parse(&self.job.url.to_string()).map_err(|_| MediaFailure::NotAStream)?;
        let quality = self.job.quality;
        let plan = if looks_like_hls(text) {
            match hls::parse_playlist(&base, text, &limits)? {
                Playlist::Media(media) => {
                    if quality.is_audio_only() {
                        return Err(MediaError::NoAudioOnlyTrack.into());
                    }
                    let start = start_for(&media);
                    let hint = if media.segments.iter().any(|s| s.map.is_some()) { ContainerHint::Fmp4 } else { ContainerHint::Ts };
                    LivePlan { tracks: vec![Follow::Hls { url: own, kind: TrackKind::Muxed, start }], needs_transcode: false, container_hint: hint }
                }
                Playlist::Master(master) => {
                    let selection = plan::select_hls_with(&master, quality, &prefs)?;
                    let primary = self.fetch_playlist(&selection.primary, &limits).await?;
                    let start = start_for(&primary);
                    let hint = if primary.segments.iter().any(|s| s.map.is_some()) { ContainerHint::Fmp4 } else { ContainerHint::Ts };
                    let mut tracks = vec![Follow::Hls { url: selection.primary.clone(), kind: selection.primary_kind, start }];
                    if let Some(audio) = &selection.audio {
                        tracks.push(Follow::Hls { url: audio.clone(), kind: TrackKind::Audio, start });
                    }
                    LivePlan { tracks, needs_transcode: selection.needs_transcode, container_hint: hint }
                }
            }
        } else if looks_like_mpd(text) {
            let live = dash::parse_mpd_live(&base, text, SystemTime::now(), &limits)?;
            let planned = plan::plan_dash_live(&live, quality, &prefs)?;
            LivePlan {
                tracks: planned.tracks.into_iter().map(|track| Follow::Dash { url: own.clone(), track }).collect(),
                needs_transcode: planned.needs_transcode,
                container_hint: planned.container_hint,
            }
        } else {
            return Err(MediaFailure::NotAStream);
        };
        if (plan.tracks.len() > 1 && self.system_tool().is_none()) || plan.needs_transcode {
            self.require_ffmpeg(if plan.tracks.len() > 1 {
                "this stream keeps video and audio in separate tracks, and combining them needs FFmpeg"
            } else {
                "converting the audio to MP3 needs FFmpeg"
            })
            .await?;
        }
        Ok(plan)
    }

    /// Capture a live stream, or go on with a capture an earlier run began.
    pub(super) async fn capture_live(&self, on_phase: &(impl Fn(Phase) + Send + Sync)) -> Result<MediaOutcome, MediaFailure> {
        let dir = self.parts.join(DIR);
        tokio::fs::create_dir_all(&dir).await?;
        let mut state: CaptureState = match tokio::fs::read(dir.join(STATE)).await {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| MediaFailure::Storage(std::io::Error::other(e)))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => CaptureState { version: STATE_VERSION, ..CaptureState::default() },
            Err(e) => return Err(e.into()),
        };
        if state.version != STATE_VERSION {
            // Written by another build: not guessed at, and not deleted.
            return Err(MediaFailure::Storage(std::io::Error::other(format!("the capture was recorded by a different version of VoltGet ({})", state.version))));
        }
        // A capture that ended is finished from what it kept, without the
        // stream. One that was under way asks the stream again; if that
        // cannot be read any more (it ended and went, or its address
        // expired), what was kept is finished rather than stranded.
        let plan = if state.end.is_some() && state.shape.is_some() {
            None
        } else {
            match self.plan_live().await {
                Ok(plan) => Some(plan),
                Err(e @ (MediaFailure::Cancelled | MediaFailure::HelperRequired { .. } | MediaFailure::HelperRejected(_))) => return Err(e),
                Err(e) if state.kept() && state.shape.is_some() => {
                    tracing::info!(error = %voltget_core::redact::urls(&e_text(&e)), "the live stream cannot be read again; finishing what was captured");
                    state.end = Some(CaptureEndReason::Failed);
                    None
                }
                Err(e) => return Err(e),
            }
        };
        if let Some(plan) = &plan {
            if !state.tracks.is_empty() && state.tracks.len() != plan.tracks.len() {
                return Err(MediaFailure::Storage(std::io::Error::other("the stream's tracks changed since the capture began")));
            }
            if state.tracks.is_empty() {
                state.tracks = vec![TrackState::default(); plan.tracks.len()];
            }
            state.shape.get_or_insert_with(|| Shape::of(plan));
        }
        let shape = state.shape.clone().expect("a shape: planned now, or saved by the run that planned it");
        let resumed = state.kept();
        if resumed && state.end.is_none() {
            state.resumes = state.resumes.saturating_add(1);
        }
        let ended = state.end;
        self.bytes.store(state.tracks.iter().map(|t| t.bytes).sum(), Ordering::Relaxed);
        self.done.store(state.tracks.iter().map(|t| t.count).sum(), Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        let cap = Arc::new(Capture {
            dir,
            state: std::sync::Mutex::new(state),
            write: Mutex::new(()),
            ending: AtomicBool::new(false),
            abort: Arc::new(AtomicBool::new(false)),
            end: std::sync::Mutex::new(None),
            refusal: std::sync::Mutex::new(None),
            secure: self.job.url.scheme_str() == Some("https"),
            shown: self.capture.clone(),
        });
        cap.publish_summary();
        let kinds = shape.kinds();
        for i in 0..kinds.len() {
            tokio::fs::create_dir_all(cap.track_dir(i)).await?;
        }

        if let (None, Some(plan)) = (ended, &plan) {
            cap.save().await?;
            self.follow_all(&cap, plan).await?;
            if self.cancelled() {
                return Err(MediaFailure::Cancelled);
            }
            let end = cap.end.lock().unwrap().unwrap_or(CaptureEnd::Stopped);
            let kept = {
                let mut s = cap.state.lock().unwrap();
                s.end = Some(reason(end));
                s.kept()
            };
            cap.publish_summary();
            if !kept {
                // Nothing to keep: the capture is over, and so is the job's
                // parts folder, which holds nothing else of a live stream.
                let refusal = cap.refusal.lock().unwrap().take();
                let _ = tokio::fs::remove_dir_all(&self.parts).await;
                return Err(refusal.unwrap_or(MediaFailure::NothingCaptured));
            }
            cap.save().await?;
        }
        if ended.is_some() {
            // The end (and why) is on disk before anything is joined: a
            // finish that fails is tried again from here, not by capturing.
            cap.save().await?;
        }
        if self.cancelled() {
            return Err(MediaFailure::Cancelled);
        }
        let summary = cap.state.lock().unwrap().summary();
        let state = cap.state.lock().unwrap().clone();
        let mut files = Vec::with_capacity(kinds.len());
        for (i, kind) in kinds.iter().copied().enumerate() {
            let Some(t) = state.tracks.get(i) else { break };
            if t.count == 0 {
                // A track that kept nothing (the audio of a capture that
                // ended at once) is left out rather than invented.
                continue;
            }
            let ext = segment_extension(shape.hint(), kind);
            let out = self.parts.join(format!("track{i}.{ext}"));
            self.join_track(&cap.track_dir(i), t, &out, ext).await?;
            files.push(TrackFile { path: out, kind });
        }
        if files.len() == 1 && kinds.len() > 1 {
            files[0].kind = TrackKind::Muxed;
        }
        let mut outcome = self.finalise(files, shape.needs_transcode, &self.job.name_stem, on_phase).await?;
        outcome.capture = Some(summary);
        Ok(outcome)
    }

    /// Follow every track until the capture ends, is stopped, or the job is
    /// cancelled. Ends with the state saved.
    async fn follow_all(&self, cap: &Arc<Capture>, plan: &LivePlan) -> Result<(), MediaFailure> {
        // The job's cancel and the user's "keep what was captured" both stop
        // what is in flight; only the second finalises.
        let watch = {
            let (cancel, finish, cap) = (self.cancel.clone(), self.job.finish.clone(), cap.clone());
            tokio::spawn(async move {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        cap.abort.store(true, Ordering::Relaxed);
                        cap.ending.store(true, Ordering::Relaxed);
                        return;
                    }
                    if finish.load(Ordering::Relaxed) {
                        cap.end_all(CaptureEnd::Stopped);
                        return;
                    }
                    if cap.ending.load(Ordering::Relaxed) {
                        return;
                    }
                    tokio::time::sleep(STOP_POLL).await;
                }
            })
        };
        let resumed: Vec<TrackState> = cap.state.lock().unwrap().tracks.clone();
        // One track, or video and audio side by side (the planners choose no more).
        let results = match plan.tracks.as_slice() {
            [a] => vec![self.follow(cap, 0, a, &resumed[0]).await],
            [a, b] => {
                let (x, y) = tokio::join!(self.follow(cap, 0, a, &resumed[0]), self.follow(cap, 1, b, &resumed[1]));
                vec![x, y]
            }
            _ => vec![Err(MediaFailure::Media(MediaError::NoTrack))],
        };
        watch.abort();
        cap.save().await?;
        for r in results {
            match r {
                Ok(()) | Err(MediaFailure::Cancelled) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Follow one track: reload, fetch what is new, wait, until it ends.
    async fn follow(&self, cap: &Capture, i: usize, follow: &Follow, before: &TrackState) -> Result<(), MediaFailure> {
        let defaults = Limits::default();
        // The 24-hour bound is the capture's, across every run of it.
        let limits = Limits {
            max_total_duration: defaults.max_total_duration.saturating_sub(Duration::from_secs_f64(before.secs.max(0.0))),
            max_segments_per_track: defaults.max_segments_per_track.saturating_sub(before.count),
            ..defaults.clone()
        };
        let mut tracker = match follow {
            Follow::Hls { start, .. } => Tracker::Hls(match before.hls_next {
                Some(next_sequence) => HlsLiveTracker::resume(HlsPosition { next_sequence }, &limits),
                None => HlsLiveTracker::new(*start, &limits),
            }),
            Follow::Dash { track, .. } => Tracker::Dash(match (before.dash_next, before.dash_timescale) {
                (Some(next_time), Some(timescale)) => DashLiveTracker::resume(
                    &track.representation_id,
                    DashPosition {
                        next_time,
                        timescale,
                        availability_start: before.dash_start.map(|(s, n)| std::time::UNIX_EPOCH + Duration::new(s, n)),
                    },
                    &limits,
                ),
                _ => DashLiveTracker::new(&track.representation_id, StartAt::LiveEdge, &limits),
            }),
        };
        let keys: Mutex<HashMap<Url, [u8; 16]>> = Mutex::new(HashMap::new());
        let mut first_of_run = true;
        let mut failed_in_a_row = 0u32;
        // Real time counts toward the 24-hour bound too: segments that claim
        // `EXTINF:0` add nothing to the playlist's own clock.
        let deadline = Instant::now() + limits.max_total_duration;
        loop {
            if cap.ending.load(Ordering::Relaxed) {
                break;
            }
            if past(deadline, Instant::now()) {
                tracing::info!(track = i, "a live capture reached its time limit");
                cap.end_all(CaptureEnd::LimitReached);
                break;
            }
            // A capture has no size of its own: it stops before it fills the
            // disk it writes to, as a write that found it full would. Checked
            // before a reload, so the stop never falls between pieces already
            // kept and the record of how far the playlist was read (a resume
            // would fetch them again).
            let kept: u64 = cap.state.lock().unwrap().tracks.iter().map(|t| t.bytes).sum();
            if disk_low(voltget_core::disk::free_space(&cap.track_dir(i)), kept) {
                tracing::warn!(track = i, "a live capture stopped: too little free space where it writes");
                cap.end_all(CaptureEnd::Failed);
                return Err(MediaFailure::Storage(std::io::Error::new(std::io::ErrorKind::StorageFull, "not enough free space to go on capturing and finish what was kept")));
            }
            let began = Instant::now();
            let (pieces, finished, wait) = self.reload(cap, follow, &mut tracker).await?;
            for piece in pieces {
                if cap.ending.load(Ordering::Relaxed) {
                    break;
                }
                match self.keep(cap, i, &piece, first_of_run, &keys).await {
                    Ok(()) => {
                        first_of_run = false;
                        failed_in_a_row = 0;
                    }
                    Err(MediaFailure::Cancelled) => break,
                    Err(e @ MediaFailure::MixedContent { .. }) => {
                        cap.refuse(e);
                        break;
                    }
                    Err(MediaFailure::Storage(e)) => {
                        cap.end_all(CaptureEnd::Failed);
                        return Err(MediaFailure::Storage(e));
                    }
                    Err(e) => {
                        tracing::info!(track = i, error = %voltget_core::redact::urls(&e_text(&e)), "a live segment could not be fetched; it is recorded as missing");
                        cap.state.lock().unwrap().tracks[i].failed += 1;
                        // What follows no longer continues what was kept.
                        first_of_run = true;
                        failed_in_a_row += 1;
                        if failed_in_a_row >= FAILED_IN_A_ROW {
                            cap.end_all(CaptureEnd::Failed);
                            break;
                        }
                    }
                }
            }
            self.note_record(cap, i, &tracker, before);
            cap.save().await?;
            if finished {
                if let Some(end) = tracker_end(&tracker) {
                    cap.end_all(end);
                }
                break;
            }
            // Wait for the next reload, looking for a stop meanwhile.
            let until = began + wait;
            while Instant::now() < until {
                if cap.ending.load(Ordering::Relaxed) {
                    break;
                }
                tokio::time::sleep(STOP_POLL.min(until.saturating_duration_since(Instant::now()))).await;
            }
        }
        if self.cancelled() {
            return Err(MediaFailure::Cancelled);
        }
        match &mut tracker {
            Tracker::Hls(t) => {
                t.stop();
            }
            Tracker::Dash(t) => {
                t.stop();
            }
        }
        self.note_record(cap, i, &tracker, before);
        Ok(())
    }

    /// One reload: what is new, whether the track has ended, and how long
    /// to wait before the next one.
    async fn reload(&self, cap: &Capture, follow: &Follow, tracker: &mut Tracker) -> Result<(Vec<Piece>, bool, Duration), MediaFailure> {
        let limits = Limits::default();
        let url = match follow {
            Follow::Hls { url, .. } | Follow::Dash { url, .. } => url,
        };
        // One request, no retries of its own: the tracker decides when to
        // ask again, and when failing has gone on too long.
        let fetched = guarded(&cap.abort, fetch(&self.client, &self.ctx, &to_uri(url)?, None, fetch_limits(limits.max_manifest_bytes as u64))).await;
        let fetched = match fetched {
            Ok(f) => Some(f),
            Err(MediaFailure::Cancelled) => return Ok((Vec::new(), false, Duration::ZERO)),
            Err(_) => None,
        };
        match (tracker, follow) {
            (Tracker::Hls(t), Follow::Hls { .. }) => {
                let read = fetched.and_then(|f| {
                    let base = base_url(&f.final_url).ok()?;
                    let text = std::str::from_utf8(&f.body).ok()?.to_owned();
                    Some(hls::parse_playlist(&base, &text, &limits))
                });
                let step = match read {
                    Some(Ok(Playlist::Media(media))) => t.observe(&media),
                    Some(Err(e)) if e.is_drm() => {
                        t.fail();
                        cap.refuse(e.into());
                        return Ok((Vec::new(), true, Duration::ZERO));
                    }
                    // Unreachable, refused, unreadable, or a multivariant
                    // playlist where a media playlist was: tried again.
                    _ => t.reload_failed(),
                };
                let mut pieces = Vec::with_capacity(step.segments.len());
                for s in &step.segments {
                    let fetch = hls_live_fetch(&s.segment)?;
                    pieces.push(Piece {
                        segment: fetch.segment,
                        init: if s.new_init { fetch.init } else { None },
                        secs: s.segment.duration,
                        breaks: s.discontinuity || s.new_init,
                    });
                }
                Ok((pieces, step.finished, step.reload_after))
            }
            (Tracker::Dash(t), Follow::Dash { .. }) => {
                let read = fetched.and_then(|f| {
                    let base = base_url(&f.final_url).ok()?;
                    let text = std::str::from_utf8(&f.body).ok()?.to_owned();
                    Some(dash::parse_mpd_live(&base, &text, SystemTime::now(), &limits))
                });
                let step = match read {
                    Some(Ok(live)) => match t.observe(&live) {
                        Ok(step) => step,
                        Err(e) => {
                            // DRM appeared, or the window broke a bound: the
                            // tracker has ended, and nothing more is fetched.
                            cap.refuse(e.into());
                            return Ok((Vec::new(), true, Duration::ZERO));
                        }
                    },
                    Some(Err(e)) if e.is_drm() => {
                        t.fail();
                        cap.refuse(e.into());
                        return Ok((Vec::new(), true, Duration::ZERO));
                    }
                    _ => t.refresh_failed(),
                };
                let ts = t.record().timescale.max(1) as f64;
                let pieces = step
                    .segments
                    .iter()
                    .map(|s| Piece {
                        segment: (s.resource.clone(), Encryption::None),
                        init: if s.new_init { s.init.clone().map(|r| (r, Encryption::None)) } else { None },
                        secs: s.duration as f64 / ts,
                        breaks: s.discontinuity || s.new_init,
                    })
                    .collect();
                Ok((pieces, step.finished, step.reload_after))
            }
            _ => unreachable!("a follower's tracker matches it"),
        }
    }

    /// Fetch one segment (and the initialization section in front of it),
    /// and record it once it is whole on disk.
    async fn keep(&self, cap: &Capture, i: usize, piece: &Piece, first_of_run: bool, keys: &Mutex<HashMap<Url, [u8; 16]>>) -> Result<(), MediaFailure> {
        let dir = cap.track_dir(i);
        let n = cap.state.lock().unwrap().tracks[i].count;
        for (r, e) in piece.init.iter().chain(std::iter::once(&piece.segment)) {
            if let Some(refused) = cap.mixed(&r.url) {
                return Err(refused);
            }
            if let Encryption::Aes128 { key_uri, .. } = e {
                if let Some(refused) = cap.mixed(key_uri) {
                    return Err(refused);
                }
            }
        }
        // A segment is a connection like any other while it runs.
        let _connection = self.job.session_cfg.permits.acquire_connection().await.ok_or(MediaFailure::Cancelled)?;
        let mut written = 0;
        if let Some((r, e)) = &piece.init {
            written += self.fetch_into(cap, r, e, &dir.join(init_name(n)), keys).await?;
        }
        let started = Instant::now();
        let seg = self.fetch_into(cap, &piece.segment.0, &piece.segment.1, &dir.join(seg_name(n)), keys).await?;
        self.pace.lock().unwrap().on_segment(seg, started, Instant::now());
        written += seg;
        {
            let mut s = cap.state.lock().unwrap();
            let t = &mut s.tracks[i];
            if n > 0 && (piece.breaks || first_of_run) {
                t.breaks.push(n);
            }
            if piece.init.is_some() {
                t.inits.push(n);
            }
            t.count = n + 1;
            t.bytes += written;
            t.secs += piece.secs;
        }
        self.bytes.fetch_add(written, Ordering::Relaxed);
        self.moved.fetch_add(written, Ordering::Relaxed);
        self.done.fetch_add(1, Ordering::Relaxed);
        self.retry.finished_one();
        cap.save().await?;
        self.report();
        Ok(())
    }

    /// Fetch one resource to `path`, decrypting it if it must be: written
    /// under a temporary name and renamed, so `path` exists only whole.
    async fn fetch_into(&self, cap: &Capture, r: &Resource, e: &Encryption, path: &Path, keys: &Mutex<HashMap<Url, [u8; 16]>>) -> Result<u64, MediaFailure> {
        let pace = self.pace.clone();
        let on_throttle = move || pace.lock().unwrap().on_throttle(Instant::now());
        let tmp = path.with_extension("tmp");
        let rate = &self.job.session_cfg.rate;
        let written = match e {
            // a piece counts when it is whole, as a segment does
            Encryption::None => stream_resource(&self.client, &self.ctx, &cap.abort, r, &tmp, rate, &self.retry, &on_throttle, &|_| {}).await?,
            Encryption::Aes128 { key_uri, iv } => {
                let data = fetch_resource(&self.client, &self.ctx, &cap.abort, r, &self.retry, &on_throttle).await?;
                rate.acquire(data.len() as u64).await;
                let key = key_for(&self.client, &self.ctx, &cap.abort, keys, key_uri, &self.retry, &on_throttle).await?;
                let plain = hls::decrypt_aes128(&key, iv, &data)?;
                tokio::fs::write(&tmp, &plain).await?;
                plain.len() as u64
            }
        };
        tokio::fs::rename(&tmp, path).await?;
        Ok(written)
    }

    /// Copy the tracker's record of this run into the capture's state, on
    /// top of what earlier runs recorded (`before`).
    fn note_record(&self, cap: &Capture, i: usize, tracker: &Tracker, before: &TrackState) {
        let mut s = cap.state.lock().unwrap();
        let t = &mut s.tracks[i];
        match tracker {
            Tracker::Hls(h) => {
                if let Some(p) = h.position() {
                    t.hls_next = Some(p.next_sequence);
                }
                t.missed_segments = before.missed_segments + h.record().missed_segments;
                t.restarts = before.restarts + h.record().restarts;
            }
            Tracker::Dash(d) => {
                if let Some(p) = d.position() {
                    t.dash_next = Some(p.next_time);
                    t.dash_timescale = Some(p.timescale);
                    t.dash_start = p
                        .availability_start
                        .and_then(|a| a.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| (d.as_secs(), d.subsec_nanos()));
                }
                t.missed_secs = before.missed_secs + d.record().missed_secs;
                t.restarts = before.restarts + d.record().restarts;
            }
        }
    }

    /// Join one track's kept segments into `out`: each stretch is its
    /// initialization section and its segments, byte for byte. Stretches
    /// of a transport stream join byte for byte too (FFmpeg corrects its
    /// clock when it is remuxed); fragmented MP4 stretches are joined by
    /// FFmpeg so each one's timestamps follow the last. Without FFmpeg they
    /// are joined byte for byte, the kept media whole, and the log says so.
    async fn join_track(&self, dir: &Path, t: &TrackState, out: &Path, ext: &str) -> Result<(), MediaFailure> {
        let stretches = stretches(t);
        let files_of = |(from, to): (u64, u64)| -> Vec<PathBuf> {
            let init = t.inits.iter().copied().filter(|&n| n <= from).max();
            init.map(|n| dir.join(init_name(n))).into_iter().chain((from..to).map(|n| dir.join(seg_name(n)))).collect()
        };
        let _ = tokio::fs::remove_file(out).await;
        if stretches.len() > 1 && ext != "ts" {
            match self.helper(HelperKind::Ffmpeg, "joining a live capture's stretches needs FFmpeg").await {
                Ok(ffmpeg) => {
                    let mut parts = Vec::with_capacity(stretches.len());
                    for (k, s) in stretches.iter().enumerate() {
                        let part = dir.join(format!("stretch{k:04}.{ext}"));
                        let (files, p2) = (files_of(*s), part.clone());
                        tokio::task::spawn_blocking(move || join_files(&files, &p2))
                            .await
                            .map_err(|e| MediaFailure::Storage(std::io::Error::other(e.to_string())))??;
                        parts.push(part);
                    }
                    let format = if ext == "webm" { "webm" } else { "mp4" };
                    ffmpeg::concat_copy(&ffmpeg, &parts, &dir.join("stretches.ffconcat"), out, format, &self.helper_opts(FINALISE_TIMEOUT)).await?;
                    for p in parts {
                        let _ = tokio::fs::remove_file(p).await;
                    }
                    return Ok(());
                }
                Err(MediaFailure::HelperRequired { .. }) => {
                    tracing::warn!(stretches = stretches.len(), "no FFmpeg to join a live capture's stretches; kept byte for byte");
                }
                Err(e) => return Err(e),
            }
        }
        let files: Vec<PathBuf> = if ext == "ts" || stretches.len() == 1 {
            // One initialization section in front, then every segment.
            files_of((0, t.count))
        } else {
            stretches.iter().flat_map(|s| files_of(*s)).collect()
        };
        let out2 = out.to_path_buf();
        tokio::task::spawn_blocking(move || join_files(&files, &out2))
            .await
            .map_err(|e| MediaFailure::Storage(std::io::Error::other(e.to_string())))?
    }
}

fn tracker_end(t: &Tracker) -> Option<CaptureEnd> {
    match t {
        Tracker::Hls(h) => h.record().end,
        Tracker::Dash(d) => d.record().end,
    }
}

/// Where an HLS capture starts: an EVENT playlist from its beginning (the
/// whole event so far), a sliding live window at its live edge.
fn start_for(media: &hls::MediaPlaylist) -> StartAt {
    if media.playlist_type == Some(hls::PlaylistType::Event) {
        StartAt::Earliest
    } else {
        StartAt::LiveEdge
    }
}

/// A track's stretches as `[from, to)` segment ranges.
fn stretches(t: &TrackState) -> Vec<(u64, u64)> {
    let mut starts: Vec<u64> = std::iter::once(0).chain(t.breaks.iter().copied().filter(|&b| b > 0 && b < t.count)).collect();
    starts.sort_unstable();
    starts.dedup();
    starts.iter().enumerate().map(|(k, &from)| (from, starts.get(k + 1).copied().unwrap_or(t.count))).collect()
}

/// A failure's text for the log: the caller strips any address from it.
fn e_text(e: &MediaFailure) -> String {
    match e {
        MediaFailure::Engine(e) | MediaFailure::LinkRefused(e) => e.to_string(),
        MediaFailure::Media(e) => e.to_string(),
        _ => "segment failed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(count: u64, breaks: &[u64], inits: &[u64]) -> TrackState {
        TrackState { count, breaks: breaks.to_vec(), inits: inits.to_vec(), ..TrackState::default() }
    }

    #[test]
    fn stretches_split_at_every_break_and_nowhere_else() {
        assert_eq!(stretches(&track(5, &[], &[])), [(0, 5)]);
        assert_eq!(stretches(&track(5, &[2, 4], &[])), [(0, 2), (2, 4), (4, 5)]);
        // A break at 0 or past the end, or twice, is no extra stretch.
        assert_eq!(stretches(&track(5, &[0, 3, 3, 9], &[])), [(0, 3), (3, 5)]);
    }

    #[test]
    fn a_capture_stops_before_the_disk_fills_and_at_its_wall_clock_limit() {
        assert!(disk_low(Some(0), 0));
        assert!(disk_low(Some(LIVE_DISK_RESERVE - 1), 0));
        assert!(!disk_low(Some(LIVE_DISK_RESERVE), 0));
        // room to finish what was kept: 40 GB kept needs 80 GB more free
        let kept = 40 * 1024 * 1024 * 1024;
        assert!(disk_low(Some(LIVE_DISK_RESERVE + 2 * kept - 1), kept));
        assert!(!disk_low(Some(LIVE_DISK_RESERVE + 2 * kept), kept));
        assert!(disk_low(Some(u64::MAX - 1), u64::MAX / 2), "no overflow");
        assert!(!disk_low(None, kept), "an unanswered probe does not stop a capture");
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(10);
        assert!(!past(deadline, t0));
        assert!(past(deadline, deadline));
        assert!(past(deadline, deadline + Duration::from_millis(1)));
    }

    #[test]
    fn the_state_on_disk_holds_no_address() {
        let s = CaptureState {
            version: STATE_VERSION,
            tracks: vec![TrackState { count: 3, hls_next: Some(42), dash_start: Some((1, 2)), ..TrackState::default() }],
            resumes: 1,
            end: Some(CaptureEndReason::Stopped),
            shape: None,
        };
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("://") && !text.contains("http"), "{text}");
        let back: CaptureState = serde_json::from_str(&text).unwrap();
        assert_eq!(back.summary().segments, 3);
        assert_eq!(back.summary().end, Some(CaptureEndReason::Stopped));
    }
}
