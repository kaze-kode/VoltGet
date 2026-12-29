// SPDX-License-Identifier: AGPL-3.0-only
//! Finishing a media download (Video Intelligence V1): making the file the
//! person chose, checking it, and naming it.
//!
//! ```text
//!  tracks in the parts folder
//!    ├─ MP3 chosen ──────────► LAME encode (preset, title, progress)
//!    ├─ original audio ──────► the audio stream copied into its own file
//!    ├─ one video track ─────► kept, or copied into MP4/MKV
//!    └─ video + audio ───────► copied into one file, audio language tagged
//!                 │
//!        subtitles: sidecar files, and inside the video when asked
//!                 │
//!        verify: streams and codecs (ffprobe), every packet read (video) or
//!        every frame decoded (audio), duration against the source, the
//!        audio language, and for MP3 VoltGet's own frame reader
//!                 │
//!        publish under a new name, subtitles beside it ─► Complete
//! ```
//!
//! Nothing here re-encodes video. The only encode is the MP3 the person asked
//! for. A file that fails a check is never published.

use super::*;
use crate::dto::{MediaSelection, MediaVerification, SubtitleMode};
use voltget_helpers::ffmpeg::iso639_1;
use voltget_media::choices::Mp3Preset;

/// A subtitle file waiting in the parts folder.
#[derive(Debug, Clone)]
pub(crate) struct SubtitleFile {
    pub path: PathBuf,
    /// BCP 47 tag (the source's key, cleaned).
    pub language: String,
    /// `vtt` or `srt`.
    pub ext: String,
}

/// What the output must be.
pub(crate) struct FinalSpec {
    pub to_mp3: bool,
    /// Audio only was chosen (original or MP3).
    pub audio_only: bool,
    /// How long the source plays, when it said.
    pub expected_secs: Option<f64>,
    /// The language the planned audio track declares: written into a merged
    /// file and checked against it. `None` when the source declares none.
    pub language: Option<String>,
    pub subtitles: Vec<SubtitleFile>,
    /// For the MP3 title tag.
    pub title: Option<String>,
}

/// A duration check passes within 2 s or 2 % of the source, whichever is more.
pub(super) fn duration_ok(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() <= f64::max(2.0, expected * 0.02)
}

impl Run<'_> {
    /// The spec for this job, from what the job asked for and what the run learned.
    pub(super) fn spec(&self, to_mp3: bool) -> FinalSpec {
        FinalSpec {
            to_mp3,
            audio_only: self.job.quality.is_audio_only(),
            expected_secs: *self.expected.lock().unwrap(),
            // What the manifest says the planned audio is; never only what
            // was asked for (plan_stream refused a mismatch).
            language: self.track_language.lock().unwrap().clone(),
            subtitles: std::mem::take(&mut *self.subtitle_files.lock().unwrap()),
            title: self.title.lock().unwrap().clone().or_else(|| self.job.title_hint.clone()),
        }
    }

    fn mp3_preset(&self) -> Mp3Preset {
        self.job.mp3_preset.unwrap_or(Mp3Preset::Standard)
    }

    /// Report how far finishing has got (0..1), when it can be measured.
    fn processing(&self, fraction: f32) {
        (self.progress)(MediaProgress {
            capture: *self.capture.lock().unwrap(),
            bytes: self.bytes.load(Ordering::Relaxed),
            segments_done: self.done.load(Ordering::Relaxed),
            segments_total: self.total.load(Ordering::Relaxed),
            retrying: false,
            speed_bps: 0,
            processing: Some(fraction.clamp(0.0, 1.0)),
        });
    }

    pub(super) async fn finalise(
        &self,
        tracks: Vec<TrackFile>,
        to_mp3: bool,
        stem: &str,
        on_phase: &(impl Fn(Phase) + Send + Sync),
    ) -> Result<MediaOutcome, MediaFailure> {
        let spec = self.spec(to_mp3);
        self.finalise_with(tracks, spec, stem, on_phase).await
    }

    pub(super) async fn finalise_with(
        &self,
        tracks: Vec<TrackFile>,
        spec: FinalSpec,
        stem: &str,
        on_phase: &(impl Fn(Phase) + Send + Sync),
    ) -> Result<MediaOutcome, MediaFailure> {
        if self.cancelled() {
            return Err(MediaFailure::Cancelled);
        }
        on_phase(Phase::Finalising);
        if let Some(tool) = self.system_tool() {
            return self.finalise_by_system(tool, tracks, spec, stem, on_phase).await;
        }
        let opts = self.helper_opts(FINALISE_TIMEOUT);
        let wanted = self.job.container;
        // FFmpeg when it is set up; refused or missing only matters where it is needed.
        let bins = match self.require_ffmpeg("").await {
            Ok(b) => Some(b),
            Err(MediaFailure::HelperRequired { .. }) if self.job.helpers.is_none() || !self.needs_ffmpeg(&tracks, &spec) => None,
            Err(MediaFailure::HelperRequired { .. }) => {
                return Err(MediaFailure::HelperRequired { helper: "FFmpeg", why: self.why_ffmpeg(&tracks, &spec) });
            }
            Err(e) => return Err(e),
        };
        if bins.is_some() {
            self.room_to_finish(&tracks, &spec)?;
        }

        // ── 1. the output, in the parts folder ──────────────────────────
        let (ready, ext, mut output, want_video, want_audio, is_mp3) = match (tracks.as_slice(), spec.to_mp3) {
            ([one], true) => {
                let (ffmpeg_bin, ffprobe_bin) = bins.clone().ok_or(MediaFailure::HelperRequired { helper: "FFmpeg", why: "converting to MP3 needs FFmpeg" })?;
                on_phase(Phase::Converting);
                let input = ffmpeg::probe(&ffprobe_bin, &one.path, &opts).await?;
                if input.codec("audio").is_none() {
                    return Err(MediaFailure::NotPlayable("the source has no sound to convert".into()));
                }
                let total = spec.expected_secs.or_else(|| input.duration_secs()).filter(|d| *d > 0.0);
                let temp = self.parts.join("final.mp3");
                let _ = tokio::fs::remove_file(&temp).await;
                let preset = self.mp3_preset();
                let settings = ffmpeg::Mp3Settings { encoder_args: preset.ffmpeg_args(), title: spec.title.as_deref(), channels: input.audio_channels() };
                let on_progress = |secs: f64| {
                    if let Some(t) = total {
                        self.processing((secs / t) as f32);
                    }
                };
                let _turn = self.heavy_turn().await?;
                if let Err(e) = ffmpeg::encode_mp3(&ffmpeg_bin, &one.path, &temp, &settings, &opts, &on_progress).await {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(e.into());
                }
                let output = MediaOutput::new(extension_of(&one.path), "mp3", MediaOperation::Encoded);
                (temp, "mp3".to_string(), output, false, true, true)
            }
            ([one], false) if spec.audio_only || one.kind == TrackKind::Audio => {
                // Original audio: copied into the file its codec belongs in.
                let ext = extension_of(&one.path);
                match &bins {
                    Some((ffmpeg_bin, ffprobe_bin)) => {
                        let info = ffmpeg::probe(ffprobe_bin, &one.path, &opts).await?;
                        let codec = info.codec("audio").ok_or_else(|| MediaFailure::NotPlayable("the source has no sound".into()))?.to_string();
                        let target = Container::for_audio(&codec);
                        if one.kind == TrackKind::Audio && target.extension() == ext {
                            (one.path.clone(), ext.clone(), kept(&ext, &ext), false, true, false)
                        } else {
                            let temp = self.parts.join(format!("final.{}", target.extension()));
                            let _ = tokio::fs::remove_file(&temp).await;
                            if let Err(e) = ffmpeg::extract_audio(ffmpeg_bin, &one.path, &temp, target, &opts).await {
                                let _ = tokio::fs::remove_file(&temp).await;
                                return Err(e.into());
                            }
                            (temp, target.extension().to_string(), MediaOutput::new(ext, target.extension(), MediaOperation::Remuxed), false, true, false)
                        }
                    }
                    // No FFmpeg: an audio track as delivered; anything else
                    // was refused before it was downloaded.
                    None if one.kind == TrackKind::Audio => (one.path.clone(), ext.clone(), kept(&ext, &ext), false, true, false),
                    None => return Err(MediaFailure::HelperRequired { helper: "FFmpeg", why: "taking the audio out of a video needs FFmpeg" }),
                }
            }
            ([one], false) => {
                let ext = extension_of(&one.path);
                let (want_video, want_audio) = (one.kind != TrackKind::Audio, one.kind != TrackKind::Video);
                let Some((ffmpeg_bin, ffprobe_bin)) = &bins else {
                    if matches!(wanted, MediaContainer::Mp4 | MediaContainer::Mkv) {
                        return Err(MediaFailure::HelperRequired { helper: "FFmpeg", why: "choosing the file type needs FFmpeg" });
                    }
                    // Not set up: published as delivered, unverified beyond
                    // its structure as it arrived.
                    let final_path = unique_path(&self.job.dest_dir, stem, &ext);
                    return self.publish(&one.path, &final_path, kept(&ext, &ext)).await;
                };
                let target = match wanted {
                    MediaContainer::Original => None,
                    MediaContainer::Mkv => Some(Container::Matroska),
                    MediaContainer::Mp4 => {
                        let probe = ffmpeg::probe(ffprobe_bin, &one.path, &opts).await?;
                        let (video, audio) = (probe.codec("video"), probe.codec("audio"));
                        Some(Container::mp4_for(video, audio).ok_or_else(|| mp4_unfit(video, audio))?)
                    }
                    MediaContainer::Auto if ext == "ts" => {
                        let probe = ffmpeg::probe(ffprobe_bin, &one.path, &opts).await?;
                        Container::mp4_for(probe.codec("video"), probe.codec("audio"))
                    }
                    MediaContainer::Auto => None,
                };
                let mut made = None;
                if let Some(container) = target.filter(|c| c.extension() != ext) {
                    let temp = self.parts.join(format!("final.{}", container.extension()));
                    let _ = tokio::fs::remove_file(&temp).await;
                    match ffmpeg::remux_copy(ffmpeg_bin, &one.path, &temp, container, &opts).await {
                        Ok(()) => made = Some((temp, container)),
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&temp).await;
                            // Automatic only tries; a chosen container is not optional.
                            if wanted != MediaContainer::Auto {
                                return Err(e.into());
                            }
                            tracing::warn!(error = %e, "could not remux the stream; keeping it as delivered");
                        }
                    }
                }
                match made {
                    Some((temp, c)) => (temp, c.extension().to_string(), MediaOutput::new(ext, c.extension(), MediaOperation::Remuxed), want_video, want_audio, false),
                    None => (one.path.clone(), ext.clone(), kept(&ext, &ext), want_video, want_audio, false),
                }
            }
            ([a, b], _) => {
                let (video, audio) = if a.kind == TrackKind::Audio { (b, a) } else { (a, b) };
                let (ffmpeg_bin, ffprobe_bin) = bins.clone().ok_or(MediaFailure::HelperRequired { helper: "FFmpeg", why: "combining the video and audio needs FFmpeg" })?;
                on_phase(Phase::Merging);
                let v = ffmpeg::probe(&ffprobe_bin, &video.path, &opts).await?;
                let au = ffmpeg::probe(&ffprobe_bin, &audio.path, &opts).await?;
                let (vc, ac) = (v.codec("video"), au.codec("audio"));
                if vc.is_none() || ac.is_none() {
                    return Err(MediaFailure::NotPlayable("a downloaded track has no usable stream".into()));
                }
                let container = match wanted {
                    MediaContainer::Mkv => Container::Matroska,
                    MediaContainer::Mp4 => Container::mp4_for(vc, ac).ok_or_else(|| mp4_unfit(vc, ac))?,
                    MediaContainer::Auto | MediaContainer::Original => Container::for_codecs(vc, ac),
                };
                let temp = self.parts.join(format!("final.{}", container.extension()));
                let _ = tokio::fs::remove_file(&temp).await;
                let language = spec.language.as_deref().filter(|l| crate::dto::MediaRequest::is_language_tag(l));
                if let Err(e) = ffmpeg::mux_copy_tagged(&ffmpeg_bin, &video.path, &audio.path, &temp, container, language, &opts).await {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(e.into());
                }
                let output = MediaOutput::new(format!("{}+{}", extension_of(&video.path), extension_of(&audio.path)), container.extension(), MediaOperation::Muxed);
                (temp, container.extension().to_string(), output, true, true, false)
            }
            _ => return Err(MediaFailure::Media(MediaError::NoTrack)),
        };

        // ── 2. subtitles inside, when asked and the container holds them ─
        let mut ready = ready;
        if want_video && self.job.subtitle_mode == SubtitleMode::Embed && !spec.subtitles.is_empty() {
            if let Some((ffmpeg_bin, _)) = &bins {
                let container = match ext.as_str() {
                    "mp4" => Some(Container::Mp4),
                    "mkv" => Some(Container::Matroska),
                    "webm" => Some(Container::WebM),
                    _ => None,
                };
                if let Some(container) = container {
                    let inputs: Vec<ffmpeg::SubtitleInput<'_>> = spec.subtitles.iter().map(|s| ffmpeg::SubtitleInput { path: &s.path, language: &s.language }).collect();
                    let temp = self.parts.join(format!("final-subs.{ext}"));
                    let _ = tokio::fs::remove_file(&temp).await;
                    match ffmpeg::mux_subtitles(ffmpeg_bin, &ready, &inputs, &temp, container, &opts).await {
                        Ok(()) => {
                            if ready.starts_with(&self.parts) && ready.file_name().is_some_and(|n| n.to_string_lossy().starts_with("final.")) {
                                let _ = tokio::fs::remove_file(&ready).await;
                            }
                            ready = temp;
                        }
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&temp).await;
                            tracing::warn!(error = %e, "subtitles could not be put inside the video; they are kept beside it");
                        }
                    }
                }
            }
        }

        // ── 3. verify ────────────────────────────────────────────────────
        if let Some((ffmpeg_bin, ffprobe_bin)) = &bins {
            on_phase(Phase::Verifying);
            match self.verify(ffmpeg_bin, ffprobe_bin, &ready, want_video, want_audio, is_mp3, &ext, &spec).await {
                Ok(v) => output.verified = Some(v),
                Err(e) => {
                    if ready.starts_with(&self.parts) && ready.file_name().is_some_and(|n| n.to_string_lossy().starts_with("final")) {
                        let _ = tokio::fs::remove_file(&ready).await;
                    }
                    return Err(e);
                }
            }
        }

        self.publish_beside(&ready, stem, &ext, output, &spec).await
    }

    /// Publish the finished file, its subtitles beside it.
    pub(super) async fn publish_beside(&self, ready: &Path, stem: &str, ext: &str, mut output: MediaOutput, spec: &FinalSpec) -> Result<MediaOutcome, MediaFailure> {
        let final_path = unique_path(&self.job.dest_dir, stem, ext);
        let mut sidecars = Vec::new();
        let final_stem = final_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| stem.to_string());
        for s in &spec.subtitles {
            let to = unique_path(&self.job.dest_dir, &format!("{final_stem}.{}", s.language), &s.ext);
            match rename_new(&s.path, &to).await {
                Ok(()) => sidecars.push(to),
                Err(e) => tracing::warn!(error = %e, "a subtitle file could not be saved"),
            }
        }
        output.subtitles = sidecars.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        let published = self.publish(ready, &final_path, output).await;
        if published.is_err() {
            for p in sidecars {
                let _ = tokio::fs::remove_file(p).await;
            }
        }
        published
    }

    fn needs_ffmpeg(&self, tracks: &[TrackFile], spec: &FinalSpec) -> bool {
        spec.to_mp3
            || tracks.len() > 1
            || matches!(self.job.container, MediaContainer::Mp4 | MediaContainer::Mkv)
            || (spec.audio_only && tracks.iter().any(|t| t.kind != TrackKind::Audio))
    }

    fn why_ffmpeg(&self, tracks: &[TrackFile], spec: &FinalSpec) -> &'static str {
        if spec.to_mp3 {
            "converting to MP3 needs FFmpeg"
        } else if tracks.len() > 1 {
            "combining the video and audio needs FFmpeg"
        } else if spec.audio_only {
            "taking the audio out of a video needs FFmpeg"
        } else {
            "choosing the file type needs FFmpeg"
        }
    }

    /// One CPU-heavy FFmpeg step (an MP3 encode, a whole-file check) at a
    /// time across every download, so several finishing together share the
    /// machine instead of each taking all of it. Waiting ends on cancel.
    pub(super) async fn heavy_turn(&self) -> Result<tokio::sync::SemaphorePermit<'static>, MediaFailure> {
        static HEAVY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let cancelled = async {
            while !self.cancelled() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            permit = HEAVY.acquire() => permit.map_err(|_| MediaFailure::Cancelled),
            _ = cancelled => Err(MediaFailure::Cancelled),
        }
    }

    /// Before FFmpeg writes anything: room in the parts folder for the
    /// output it makes beside the tracks (an MP3 is far smaller than its
    /// source; a copy is about their size), and room where it is published
    /// when that is another drive. Unknown free space is not a refusal.
    pub(super) fn room_to_finish(&self, tracks: &[TrackFile], spec: &FinalSpec) -> Result<(), MediaFailure> {
        const MARGIN: u64 = 64 * 1024 * 1024;
        let input: u64 = tracks.iter().filter_map(|t| std::fs::metadata(&t.path).ok()).map(|m| m.len()).sum();
        let output = if spec.to_mp3 { input / 4 } else { input };
        let need = output.saturating_add(MARGIN);
        let short = |dir: &Path| voltget_core::disk::free_space(dir).filter(|free| *free < need);
        let drive = |p: &Path| p.components().next().map(|c| c.as_os_str().to_ascii_lowercase());
        let dest = &self.job.dest_dir;
        let tight = short(&self.parts).map(|free| (free, &self.parts)).or_else(|| (drive(dest) != drive(&self.parts)).then(|| short(dest).map(|free| (free, dest))).flatten());
        match tight {
            Some((free, dir)) => Err(MediaFailure::Storage(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                format!(
                    "not enough free space to finish: about {} MB needed in {}, {} MB free",
                    need / 1_000_000,
                    dir.display(),
                    free / 1_000_000
                ),
            ))),
            None => Ok(()),
        }
    }

    /// The final checks. Every one must pass for the file to be published.
    #[allow(clippy::too_many_arguments)]
    async fn verify(
        &self,
        ffmpeg_bin: &HelperBinary,
        ffprobe_bin: &HelperBinary,
        file: &Path,
        want_video: bool,
        want_audio: bool,
        is_mp3: bool,
        ext: &str,
        spec: &FinalSpec,
    ) -> Result<MediaVerification, MediaFailure> {
        let opts = self.helper_opts(FINALISE_TIMEOUT);
        let info = ffmpeg::validate_playable(ffmpeg_bin, ffprobe_bin, file, want_video, want_audio, &opts).await?;
        // Every packet of a video; every frame of audio (quick).
        {
            let _turn = self.heavy_turn().await?;
            if want_video {
                ffmpeg::check_whole_file(ffmpeg_bin, file, &opts).await?;
            } else {
                ffmpeg::decode_completely(ffmpeg_bin, file, &opts).await?;
            }
        }
        let duration = info.duration_secs().unwrap_or(0.0);
        // A transport stream across a discontinuity restarts its clock, so
        // its reported duration says little; everything else must match.
        if let Some(expected) = spec.expected_secs.filter(|_| ext != "ts") {
            if !duration_ok(duration, expected) {
                return Err(MediaFailure::NotPlayable(format!("the file plays {duration:.1} s, but the source is {expected:.1} s")));
            }
        }
        let mut mp3_frames = None;
        if is_mp3 {
            let path = file.to_path_buf();
            let scan = tokio::task::spawn_blocking(move || std::fs::File::open(&path).map_err(|e| e.to_string()).and_then(|f| voltget_media::mp3::scan(std::io::BufReader::new(f)).map_err(|e| e.to_string())))
                .await
                .map_err(|e| MediaFailure::Storage(std::io::Error::other(e.to_string())))?
                .map_err(|e| MediaFailure::NotPlayable(format!("not a valid MP3: {e}")))?;
            if (scan.duration_secs - duration).abs() > 0.5 {
                return Err(MediaFailure::NotPlayable(format!("the MP3's frames hold {:.1} s, the file claims {duration:.1} s", scan.duration_secs)));
            }
            mp3_frames = Some(scan.frames);
        }
        let file_language = info.audio_language().filter(|l| !l.eq_ignore_ascii_case("und")).map(str::to_string);
        if let (Some(want), Some(have)) = (spec.language.as_deref(), file_language.as_deref()) {
            if iso639_1(want) != iso639_1(have) {
                return Err(MediaFailure::NotPlayable(format!("the audio in the file is \"{have}\", not the \"{want}\" chosen")));
            }
        }
        Ok(MediaVerification {
            format: info.format.as_ref().and_then(|f| f.format_name.clone()).unwrap_or_default(),
            video_codec: info.codec("video").map(str::to_string),
            audio_codec: info.codec("audio").map(str::to_string),
            height: info.video_height(),
            duration_ms: (duration * 1000.0) as u64,
            expected_ms: spec.expected_secs.map(|s| (s * 1000.0) as u64),
            audio_language: file_language,
            mp3_frames,
            decoded: true,
        })
    }

    // ── subtitles ───────────────────────────────────────────────────────

    /// Save one subtitle body (WebVTT or SRT) to the parts folder, checked.
    async fn keep_subtitle(&self, language: &str, body: &[u8], video_start: f64) -> Result<Option<SubtitleFile>, MediaFailure> {
        let Ok(text) = std::str::from_utf8(body) else { return Ok(None) };
        let language: String = language.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(35).collect();
        if language.is_empty() {
            return Ok(None);
        }
        let (content, ext) = if voltget_media::webvtt::is_webvtt(text) {
            match voltget_media::webvtt::join(&[text.to_string()], video_start) {
                Ok((joined, n)) if n > 0 => (joined, "vtt"),
                _ => return Ok(None),
            }
        } else if text.trim_start_matches('\u{feff}').trim_start().starts_with('1') && text.contains("-->") {
            (text.to_string(), "srt")
        } else {
            return Ok(None);
        };
        let path = self.parts.join(format!("subtitle.{language}.{ext}"));
        tokio::fs::write(&path, content.as_bytes()).await?;
        Ok(Some(SubtitleFile { path, language, ext: ext.to_string() }))
    }

    /// A stream's subtitle tracks (planned from its manifest): fetched, joined
    /// on the video's timeline, kept for finishing.
    pub(super) async fn fetch_stream_subtitles(&self, video: Option<&Path>) -> Result<(), MediaFailure> {
        let sources: Vec<(String, voltget_media::plan::SubtitlePlan)> = std::mem::take(&mut *self.subtitle_plans.lock().unwrap());
        if sources.is_empty() {
            return Ok(());
        }
        // The video's first timestamp, for the timestamp maps.
        let mut start = 0.0;
        if let (Some(v), Ok((_, ffprobe))) = (video, self.require_ffmpeg("").await) {
            if let Ok(info) = ffmpeg::probe(&ffprobe, v, &self.helper_opts(Duration::from_secs(60))).await {
                start = info.format.as_ref().and_then(|f| f.start_time.as_deref()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            }
        } else if let Some(v) = video {
            start = super::by_system::ts_start(v).await.unwrap_or(0.0);
        }
        for (language, plan) in sources {
            if plan.format != voltget_media::plan::SubtitleFormat::WebVtt {
                tracing::info!(language, "subtitle track is not plain WebVTT; not taken");
                continue;
            }
            let mut texts = Vec::with_capacity(plan.segments.len());
            let mut total = 0usize;
            for seg in &plan.segments {
                let got = self.fetch_manifest(&to_uri(&seg.url)?, 4 * 1024 * 1024).await?;
                total += got.body.len();
                if total > voltget_media::webvtt::MAX_BYTES {
                    break;
                }
                texts.push(String::from_utf8_lossy(&got.body).into_owned());
            }
            match voltget_media::webvtt::join(&texts, start) {
                Ok((joined, n)) if n > 0 => {
                    let clean: String = language.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(35).collect();
                    let path = self.parts.join(format!("subtitle.{clean}.vtt"));
                    tokio::fs::write(&path, joined.as_bytes()).await?;
                    self.subtitle_files.lock().unwrap().push(SubtitleFile { path, language: clean, ext: "vtt".into() });
                }
                Ok(_) => tracing::info!(language, "subtitle track had no cues"),
                Err(e) => tracing::warn!(language, error = %e, "subtitle track could not be read"),
            }
        }
        Ok(())
    }

    /// A site's subtitle tracks (from the extractor): WebVTT or SRT files.
    pub(super) async fn fetch_site_subtitles(&self, extraction: &ytdlp::Extraction) -> Result<(), MediaFailure> {
        for key in &self.job.subtitles {
            let Some(track) = extraction.subtitles.iter().find(|t| &t.key == key) else {
                tracing::info!(key, "subtitle language no longer offered");
                continue;
            };
            let pick = track.formats.iter().find(|(e, _)| e == "vtt").or_else(|| track.formats.iter().find(|(e, _)| e == "srt"));
            let Some((_, url)) = pick else { continue };
            let got = self.fetch_manifest(&to_uri(url)?, 8 * 1024 * 1024).await?;
            let language = key.strip_suffix("-orig").unwrap_or(key);
            if let Some(file) = self.keep_subtitle(language, &got.body, 0.0).await? {
                self.subtitle_files.lock().unwrap().push(file);
            }
        }
        Ok(())
    }

    // ── a direct media file, post-processed ─────────────────────────────

    pub(super) async fn file(&self, on_phase: &(impl Fn(Phase) + Send + Sync)) -> Result<MediaOutcome, MediaFailure> {
        let url = self.job.url.to_string();
        let identity = url.split(['?', '#']).next().unwrap_or(&url).to_string();
        prepare_parts(&self.parts, &format!("file:{identity}:{:?}", self.job.quality)).await?;
        let ext: String = self
            .job
            .url
            .path()
            .rsplit('/')
            .next()
            .and_then(|n| n.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()))
            .filter(|e| e.len() <= 5 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "bin".into());
        let out = self.parts.join(format!("source.{ext}"));
        let done = self.parts.join("source.done");
        if !(tokio::fs::try_exists(&done).await.unwrap_or(false) && tokio::fs::try_exists(&out).await.unwrap_or(false)) {
            let mut req = DownloadRequest::new(url.as_str(), &out)?;
            req.context = (*self.ctx).clone();
            req.allow_origin_file_name = false;
            self.total.store(1, Ordering::Relaxed);
            if self.run_session(req).await?.is_none() {
                let resource = Resource { url: Url::parse(&url).map_err(|_| MediaFailure::NotAStream)?, byte_range: None };
                // counted as it arrives (`stream_whole`), never as one lump at the end
                self.stream_whole(&resource, &out).await?;
                self.done.fetch_add(1, Ordering::Relaxed);
            }
            tokio::fs::write(&done, b"").await?;
        }
        // A file is one track whatever it holds; MP3 and audio-only take its sound.
        let kind = TrackKind::Muxed;
        let spec = self.spec(self.job.quality == Quality::Mp3);
        self.finalise_with(vec![TrackFile { path: out, kind }], spec, &self.job.name_stem, on_phase).await
    }

    // ── site media with exact formats ───────────────────────────────────

    /// The JavaScript runtime yt-dlp may use: the approved QuickJS, else
    /// Deno, else none (then sites that need one say so in their error).
    pub(super) async fn js_runtime(&self) -> Option<(&'static str, PathBuf)> {
        let helpers = self.job.helpers.as_ref()?;
        if let Ok(b) = helpers.resolve(HelperKind::QuickJs).await {
            return Some(("quickjs", b.path));
        }
        if let Ok(b) = helpers.resolve(HelperKind::Deno).await {
            return Some(("deno", b.path));
        }
        None
    }

    /// Download a format only yt-dlp's own downloader can fetch (a fragment
    /// list without a manifest, a site-specific protocol), into the parts
    /// folder. Its requests go through the same policy proxy; it never runs
    /// FFmpeg (none is on its `PATH`) and never fixes anything up itself.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn download_with_extractor(
        &self,
        ytdlp_bin: &HelperBinary,
        page: &Url,
        format_id: &str,
        name: &str,
        proxy: &str,
        cookies: Option<&Path>,
        js: Option<&(&'static str, PathBuf)>,
        has_video: bool,
        has_audio: bool,
    ) -> Result<TrackFile, MediaFailure> {
        if !format_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b)) || format_id.is_empty() || format_id.len() > 128 {
            return Err(MediaFailure::Extraction(YtDlpError::Invalid("format id".into())));
        }
        let template = self.parts.join(format!("{name}.%(ext)s"));
        let mut args: Vec<std::ffi::OsString> = [
            "--ignore-config", "--no-plugin-dirs", "--no-remote-components", "--no-update", "--no-cache-dir", "--no-color",
            "--no-playlist", "--socket-timeout", "30", "--fixup", "never", "--no-mtime", "--no-part", "--newline",
            "--progress-template", "download:VGPROG %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s",
        ]
        .iter()
        .map(Into::into)
        .collect();
        match js {
            Some((n, p)) => {
                args.push("--no-js-runtimes".into());
                args.push("--js-runtimes".into());
                let mut v = std::ffi::OsString::from(format!("{n}:"));
                v.push(p.as_os_str());
                args.push(v);
            }
            None => args.push("--no-js-runtimes".into()),
        }
        if let Some(c) = cookies {
            args.push("--cookies".into());
            args.push(c.as_os_str().into());
        }
        args.push("-f".into());
        args.push(format_id.into());
        args.push("-o".into());
        args.push(template.as_os_str().into());
        args.push("--".into());
        args.push(page.as_str().into());
        let (bytes, moved) = (self.bytes.clone(), self.moved.clone());
        let base = bytes.load(Ordering::Relaxed);
        // yt-dlp counts a file's resumed part in its first reading, and starts
        // again at each file it fetches: the first reading of each is where
        // the transfer starts from, not a transfer (no reading yet: MAX).
        let seen = AtomicU64::new(u64::MAX);
        let on_stdout = move |chunk: &[u8]| {
            for line in String::from_utf8_lossy(chunk).lines() {
                if let Some(rest) = line.trim().strip_prefix("VGPROG ") {
                    if let Some(n) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                        let n = n as u64;
                        let prev = seen.swap(n, Ordering::Relaxed);
                        if prev != u64::MAX && n >= prev {
                            moved.fetch_add(n - prev, Ordering::Relaxed);
                        }
                        bytes.store(base + n, Ordering::Relaxed);
                    }
                }
            }
        };
        self.total.fetch_add(1, Ordering::Relaxed);
        let mut opts = self.helper_opts(MMS_TIMEOUT);
        opts.env.extend(voltget_helpers::proxy::environment(proxy));
        let out = voltget_helpers::process::run_binary_streaming(ytdlp_bin, &args, &opts, &on_stdout).await;
        let out = match out {
            Err(voltget_helpers::RunError::Cancelled) => return Err(MediaFailure::Cancelled),
            Err(e) => return Err(MediaFailure::Helper(e.to_string())),
            Ok(o) => o,
        };
        if !out.success() {
            let line = out.stderr_tail.lines().rev().find(|l| l.starts_with("ERROR:")).unwrap_or("yt-dlp could not download the format").trim_start_matches("ERROR:").trim().to_string();
            return Err(MediaFailure::Extraction(YtDlpError::ExtractorFailed(voltget_core::redact::urls(&line).chars().take(300).collect())));
        }
        // The one file it wrote for this format.
        let mut found = None;
        let mut rd = tokio::fs::read_dir(&self.parts).await?;
        while let Some(e) = rd.next_entry().await? {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with(&format!("{name}.")) && !n.ends_with(".done") && e.file_type().await.map(|t| t.is_file()).unwrap_or(false) {
                found = Some(e.path());
            }
        }
        let path = found.ok_or_else(|| MediaFailure::Helper("yt-dlp reported success but wrote no file".into()))?;
        self.done.fetch_add(1, Ordering::Relaxed);
        self.report();
        let kind = match (has_video, has_audio) {
            (true, true) => TrackKind::Muxed,
            (true, false) => TrackKind::Video,
            _ => TrackKind::Audio,
        };
        Ok(TrackFile { path, kind })
    }

    /// Download exactly the chosen formats of an extraction: natively where
    /// VoltGet speaks the delivery, through yt-dlp's downloader otherwise.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn download_selected(
        &self,
        ytdlp_bin: &HelperBinary,
        extraction: &ytdlp::Extraction,
        selection: &MediaSelection,
        page: &Url,
        proxy: &str,
        cookies: Option<&Path>,
        js: Option<&(&'static str, PathBuf)>,
    ) -> Result<Vec<TrackFile>, MediaFailure> {
        let mut ids: Vec<&str> = Vec::new();
        if let Some(v) = selection.video_format.as_deref() {
            ids.push(v);
        }
        if let Some(a) = selection.audio_format.as_deref() {
            if !ids.contains(&a) {
                ids.push(a);
            }
        }
        if ids.is_empty() {
            return Err(MediaFailure::Extraction(YtDlpError::NoFormat("nothing chosen".into())));
        }
        // The language the site gives for the format that carries the audio.
        let audio_id = selection.audio_format.as_deref().or(selection.video_format.as_deref());
        *self.track_language.lock().unwrap() = audio_id.and_then(|id| extraction.formats.iter().find(|f| f.format_id == id)).and_then(|f| f.language.clone());
        prepare_parts(&self.parts, &format!("page:{}:{}", extraction.id, ids.join(","))).await?;
        let mut tracks = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            let name = if i == 0 { "first" } else { "second" };
            let info = extraction
                .formats
                .iter()
                .find(|f| f.format_id == *id)
                .ok_or_else(|| MediaFailure::Extraction(YtDlpError::NoFormat(format!("format {id} is no longer offered"))))?;
            if info.drm {
                return Err(MediaFailure::Media(MediaError::Unsupported("DRM-protected".into())));
            }
            let native = extraction.streams.iter().find(|s| s.format_id == *id);
            let t = match (native, info.delivery) {
                (Some(s), Some(Delivery::Direct)) => self.download_direct(s, name).await?,
                (Some(s), Some(Delivery::Hls)) => {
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
                // DASH-delivered or not native at all: yt-dlp's downloader.
                _ => self.download_with_extractor(ytdlp_bin, page, id, name, proxy, cookies, js, info.has_video, info.has_audio).await?,
            };
            tracks.push(t);
        }
        Ok(tracks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_languages_compare_sensibly() {
        assert!(duration_ok(212.0, 212.4));
        assert!(duration_ok(3600.0, 3640.0), "2 % of an hour");
        assert!(!duration_ok(100.0, 106.0));
        assert!(!duration_ok(10.0, 13.0));
        assert_eq!(iso639_1("eng"), "en");
        assert_eq!(iso639_1("ara"), "ar");
        assert_eq!(iso639_1("pt-BR"), "pt");
        assert_eq!(iso639_1("de"), "de");
    }
}
