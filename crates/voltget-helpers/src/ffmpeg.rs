// SPDX-License-Identifier: AGPL-3.0-only
//! FFmpeg and ffprobe, for finished local files only.
//!
//! Every file is passed as `file:<absolute path>` so no name can be read as an
//! option or as another protocol (`concat:`, `http:`, …), inputs are limited to
//! the `file` protocol so FFmpeg cannot reach the network, and an output that
//! already exists is refused before FFmpeg runs (its `-n` does not cover
//! `file:` URLs). Stream copy is used whenever the container allows it; the
//! only encode is the MP3 the user asked for.

use std::ffi::OsString;
use std::path::Path;

use serde::Deserialize;

use crate::process::{self, RunError, RunOptions};
use crate::resolve::HelperBinary;

#[derive(Debug, thiserror::Error)]
pub enum FfmpegError {
    #[error(transparent)]
    Run(#[from] RunError),
    #[error("FFmpeg failed (exit {code:?}): {detail}")]
    Failed { code: Option<i32>, detail: String },
    #[error("ffprobe output could not be read: {0}")]
    Probe(String),
    #[error("the result is not a playable file: {0}")]
    NotPlayable(String),
    #[error("{0}")]
    Input(String),
}

/// Codecs MP4 holds as they are.
const MP4_VIDEO: &[&str] = &["h264", "hevc", "av1", "mpeg4"];
const MP4_AUDIO: &[&str] = &["aac", "mp3", "ac3", "eac3", "alac", "opus", "flac"];

/// Output containers VoltGet writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    WebM,
    Matroska,
    M4a,
    Mp3,
    /// Ogg Opus (`.opus`): an Opus track copied out of WebM/MP4.
    Opus,
    /// Ogg Vorbis (`.ogg`).
    Ogg,
    /// FLAC.
    Flac,
    /// Matroska audio (`.mka`): any other audio codec, copied.
    Mka,
}

impl Container {
    pub fn extension(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::WebM => "webm",
            Container::Matroska => "mkv",
            Container::M4a => "m4a",
            Container::Mp3 => "mp3",
            Container::Opus => "opus",
            Container::Ogg => "ogg",
            Container::Flac => "flac",
            Container::Mka => "mka",
        }
    }

    fn muxer(self) -> &'static str {
        match self {
            Container::Mp4 | Container::M4a => "mp4",
            Container::WebM => "webm",
            Container::Matroska | Container::Mka => "matroska",
            Container::Mp3 => "mp3",
            Container::Opus => "opus",
            Container::Ogg => "ogg",
            Container::Flac => "flac",
        }
    }

    /// The file an audio track of this codec is copied into, unchanged.
    pub fn for_audio(codec: &str) -> Container {
        match codec {
            "aac" | "alac" => Container::M4a,
            "mp3" => Container::Mp3,
            "opus" => Container::Opus,
            "vorbis" => Container::Ogg,
            "flac" => Container::Flac,
            _ => Container::Mka,
        }
    }

    /// MP4 for video, M4A for audio alone, when these codecs go into it
    /// without re-encoding; `None` when they do not.
    pub fn mp4_for(video: Option<&str>, audio: Option<&str>) -> Option<Container> {
        match (video, audio) {
            (Some(v), a) if MP4_VIDEO.contains(&v) && a.is_none_or(|a| MP4_AUDIO.contains(&a)) => Some(Container::Mp4),
            (None, Some(a)) if MP4_AUDIO.contains(&a) => Some(Container::M4a),
            _ => None,
        }
    }

    /// The container that holds these codecs without re-encoding.
    pub fn for_codecs(video: Option<&str>, audio: Option<&str>) -> Container {
        const WEBM_VIDEO: &[&str] = &["vp8", "vp9", "av1"];
        const WEBM_AUDIO: &[&str] = &["opus", "vorbis"];
        match (video, audio) {
            (None, Some(a)) if a == "aac" || a == "alac" => Container::M4a,
            (None, Some("mp3")) => Container::Mp3,
            (None, Some(a)) if WEBM_AUDIO.contains(&a) => Container::WebM,
            (Some(v), a) if MP4_VIDEO.contains(&v) && a.is_none_or(|a| MP4_AUDIO.contains(&a)) => Container::Mp4,
            (Some(v), a) if WEBM_VIDEO.contains(&v) && a.is_none_or(|a| WEBM_AUDIO.contains(&a)) => Container::WebM,
            _ => Container::Matroska,
        }
    }
}

fn file_arg(p: &Path) -> Result<OsString, FfmpegError> {
    if !p.is_absolute() {
        return Err(FfmpegError::Input("helper paths must be absolute".into()));
    }
    let mut s = OsString::from("file:");
    s.push(p.as_os_str());
    Ok(s)
}

/// Refuse to write over anything. FFmpeg's own `-n` does not apply to
/// `file:` URLs, so this check is VoltGet's, not FFmpeg's.
fn ensure_new(out: &Path) -> Result<(), FfmpegError> {
    if std::fs::symlink_metadata(out).is_ok() {
        return Err(FfmpegError::Input("the output file already exists".into()));
    }
    Ok(())
}

fn base_args() -> Vec<OsString> {
    ["-nostdin", "-hide_banner", "-loglevel", "error", "-n"].iter().map(OsString::from).collect()
}

fn input(args: &mut Vec<OsString>, p: &Path) -> Result<(), FfmpegError> {
    for a in ["-protocol_whitelist", "file", "-i"] {
        args.push(a.into());
    }
    args.push(file_arg(p)?);
    Ok(())
}

async fn run_ffmpeg(ffmpeg: &HelperBinary, args: Vec<OsString>, opts: &RunOptions) -> Result<(), FfmpegError> {
    let out = process::run_binary(ffmpeg, &args, opts).await?;
    if !out.success() {
        return Err(FfmpegError::Failed {
            code: out.exit_code,
            // FFmpeg echoes its input, a signed URL included: never passed on.
            detail: crate::ytdlp::scrub_urls(out.stderr_tail.lines().last().unwrap_or("")).chars().take(300).collect(),
        });
    }
    Ok(())
}

/// Put a video track and an audio track in one file, copying both streams.
pub async fn mux_copy(
    ffmpeg: &HelperBinary,
    video: &Path,
    audio: &Path,
    out: &Path,
    container: Container,
    opts: &RunOptions,
) -> Result<(), FfmpegError> {
    mux_copy_tagged(ffmpeg, video, audio, out, container, None, opts).await
}

/// ISO 639-2 codes (terminology form first, then bibliographic) and their
/// ISO 639-1 equivalents, for the languages VoltGet is most likely to meet.
const ISO639: [(&str, &str); 44] = [
    ("eng", "en"), ("ara", "ar"), ("deu", "de"), ("ger", "de"), ("fra", "fr"), ("fre", "fr"), ("spa", "es"), ("ita", "it"),
    ("por", "pt"), ("rus", "ru"), ("jpn", "ja"), ("kor", "ko"), ("zho", "zh"), ("chi", "zh"), ("hin", "hi"), ("tur", "tr"),
    ("nld", "nl"), ("dut", "nl"), ("pol", "pl"), ("swe", "sv"), ("fas", "fa"), ("per", "fa"), ("heb", "he"), ("urd", "ur"),
    ("ind", "id"), ("vie", "vi"), ("tha", "th"), ("ukr", "uk"), ("ell", "el"), ("gre", "el"), ("ces", "cs"), ("cze", "cs"),
    ("ron", "ro"), ("rum", "ro"), ("dan", "da"), ("fin", "fi"), ("nor", "no"), ("hun", "hu"), ("bul", "bg"), ("ben", "bn"),
    ("msa", "ms"), ("may", "ms"), ("cat", "ca"), ("tam", "ta"),
];

fn primary_subtag(tag: &str) -> String {
    tag.split(['-', '_']).next().unwrap_or(tag).to_ascii_lowercase()
}

/// A language tag as ISO 639-1 where one is known (`eng`, `ger` and `en-GB`
/// are all `en`), so tags written by containers and by manifests compare.
pub fn iso639_1(tag: &str) -> String {
    let t = primary_subtag(tag);
    ISO639.iter().find(|(three, _)| *three == t).map(|(_, two)| two.to_string()).unwrap_or(t)
}

/// The ISO 639-2 code a container's language field holds, for a BCP 47
/// tag: MP4 packs exactly three letters and stores nothing for `de`. A
/// three-letter primary subtag is kept; a two-letter one is mapped; `None`
/// when no code is known, so nothing is written rather than a wrong one.
pub fn container_language(tag: &str) -> Option<String> {
    let t = primary_subtag(tag);
    match t.len() {
        3 if t.bytes().all(|b| b.is_ascii_lowercase()) => Some(t),
        2 => ISO639.iter().find(|(_, two)| *two == t).map(|(three, _)| three.to_string()),
        _ => None,
    }
}

/// [`mux_copy`], tagging the audio track with its language (BCP 47, checked;
/// written as ISO 639-2, see [`container_language`]).
pub async fn mux_copy_tagged(
    ffmpeg: &HelperBinary,
    video: &Path,
    audio: &Path,
    out: &Path,
    container: Container,
    audio_language: Option<&str>,
    opts: &RunOptions,
) -> Result<(), FfmpegError> {
    ensure_new(out)?;
    let mut args = base_args();
    input(&mut args, video)?;
    input(&mut args, audio)?;
    for a in ["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"] {
        args.push(a.into());
    }
    if let Some(l) = audio_language {
        if l.is_empty() || l.len() > 35 || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(FfmpegError::Input("not a language tag".into()));
        }
        if let Some(code) = container_language(l) {
            args.push("-metadata:s:a:0".into());
            args.push(format!("language={code}").into());
        }
    }
    if matches!(container, Container::Mp4 | Container::M4a) {
        args.extend(["-movflags", "+faststart"].map(OsString::from));
    }
    args.extend(["-f", container.muxer()].map(OsString::from));
    args.push(file_arg(out)?);
    run_ffmpeg(ffmpeg, args, opts).await
}

/// Join `parts` in order into one `format` file (`mpegts`, `mp4`), copying
/// every stream, with FFmpeg's concat demuxer: each part's timestamps are
/// moved on to follow the part before, which a byte-for-byte join does not
/// do. For HLS discontinuity sequences, whose clocks restart. The part list
/// is written to `list` (removed afterwards); only `file` access is allowed,
/// as everywhere else.
pub async fn concat_copy(ffmpeg: &HelperBinary, parts: &[std::path::PathBuf], list: &Path, out: &Path, format: &str, opts: &RunOptions) -> Result<(), FfmpegError> {
    ensure_new(out)?;
    let mut text = String::from("ffconcat version 1.0\n");
    for p in parts {
        if !p.is_absolute() {
            return Err(FfmpegError::Input("helper paths must be absolute".into()));
        }
        let path = p.to_str().ok_or_else(|| FfmpegError::Input("a part's path is not text".into()))?;
        if path.contains(['\n', '\r']) {
            return Err(FfmpegError::Input("a part's path has a line break".into()));
        }
        // Quoted, a quote written as '\'' (the concat list's own escaping).
        text.push_str(&format!("file '{}'\n", path.replace('\'', "'\\''")));
    }
    std::fs::write(list, text).map_err(|e| FfmpegError::Input(format!("the part list could not be written: {e}")))?;
    let mut args = base_args();
    for a in ["-protocol_whitelist", "file", "-f", "concat", "-safe", "0", "-i"] {
        args.push(a.into());
    }
    args.push(file_arg(list)?);
    for a in ["-map", "0", "-c", "copy", "-f", format] {
        args.push(a.into());
    }
    args.push(file_arg(out)?);
    let ran = run_ffmpeg(ffmpeg, args, opts).await;
    let _ = std::fs::remove_file(list);
    ran
}

/// Change container without re-encoding (e.g. MPEG-TS to MP4).
pub async fn remux_copy(ffmpeg: &HelperBinary, input_path: &Path, out: &Path, container: Container, opts: &RunOptions) -> Result<(), FfmpegError> {
    ensure_new(out)?;
    let mut args = base_args();
    input(&mut args, input_path)?;
    for a in ["-map", "0:v?", "-map", "0:a?", "-c", "copy"] {
        args.push(a.into());
    }
    if matches!(container, Container::Mp4 | Container::M4a) {
        // ADTS AAC from a transport stream needs its headers rewritten for
        // MP4; the MP4 muxer inserts that filter itself, and only for AAC.
        // Naming it here would refuse MP3 or AC-3 audio.
        args.extend(["-movflags", "+faststart"].map(OsString::from));
    }
    args.extend(["-f", container.muxer()].map(OsString::from));
    args.push(file_arg(out)?);
    run_ffmpeg(ffmpeg, args, opts).await
}

/// Encode the first audio stream to MP3 — the one conversion that is asked for.
pub async fn audio_to_mp3(ffmpeg: &HelperBinary, input_path: &Path, out: &Path, opts: &RunOptions) -> Result<(), FfmpegError> {
    let standard = ["-c:a", "libmp3lame", "-q:a", "2"];
    encode_mp3(ffmpeg, input_path, out, &Mp3Settings { encoder_args: &standard, title: None, channels: None }, opts, &|_| {}).await
}

/// How an MP3 is made.
pub struct Mp3Settings<'a> {
    /// The LAME settings (`voltget_media::choices::Mp3Preset::ffmpeg_args`):
    /// fixed strings, never from a page.
    pub encoder_args: &'a [&'a str],
    /// The ID3 title, when a verified title is known. Passed as its own
    /// argument; FFmpeg never reads it as an option.
    pub title: Option<&'a str>,
    /// The source's channel count, when probed: more than two are mixed down
    /// to stereo explicitly (LAME encodes mono or stereo only).
    pub channels: Option<u32>,
}

/// Encode the first audio stream to MP3 with the given settings, reporting
/// how many seconds of audio have been encoded as it goes.
pub async fn encode_mp3(
    ffmpeg: &HelperBinary,
    input_path: &Path,
    out: &Path,
    settings: &Mp3Settings<'_>,
    opts: &RunOptions,
    on_progress: &(dyn Fn(f64) + Send + Sync),
) -> Result<(), FfmpegError> {
    ensure_new(out)?;
    if !settings.encoder_args.first().is_some_and(|a| *a == "-c:a") || !settings.encoder_args.contains(&"libmp3lame") {
        return Err(FfmpegError::Input("MP3 settings must name the LAME encoder".into()));
    }
    let mut args = base_args();
    input(&mut args, input_path)?;
    // Nothing of the source's own tags (they can hold addresses), then the title.
    for a in ["-vn", "-map", "0:a:0", "-map_metadata", "-1"] {
        args.push(a.into());
    }
    if settings.channels.is_some_and(|c| c > 2) {
        args.extend(["-ac", "2"].map(OsString::from));
    }
    args.extend(settings.encoder_args.iter().map(OsString::from));
    if let Some(t) = settings.title.map(|t| t.chars().filter(|c| !c.is_control()).take(250).collect::<String>()).filter(|t| !t.trim().is_empty()) {
        args.push("-id3v2_version".into());
        args.push("3".into());
        args.push("-metadata".into());
        let mut v = OsString::from("title=");
        v.push(t);
        args.push(v);
    }
    for a in ["-progress", "pipe:1", "-nostats", "-f", "mp3"] {
        args.push(a.into());
    }
    args.push(file_arg(out)?);
    let on_stdout = |chunk: &[u8]| {
        for line in String::from_utf8_lossy(chunk).lines() {
            if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<i64>().ok()) {
                if us >= 0 {
                    on_progress(us as f64 / 1_000_000.0);
                }
            }
        }
    };
    let out_run = process::run_binary_streaming(ffmpeg, &args, opts, &on_stdout).await?;
    if !out_run.success() {
        return Err(FfmpegError::Failed {
            code: out_run.exit_code,
            detail: crate::ytdlp::scrub_urls(out_run.stderr_tail.lines().last().unwrap_or("")).chars().take(300).collect(),
        });
    }
    Ok(())
}

/// Copy the first audio stream, unchanged, into the file its codec belongs
/// in (original audio: nothing re-encoded, nothing lost).
pub async fn extract_audio(ffmpeg: &HelperBinary, input_path: &Path, out: &Path, container: Container, opts: &RunOptions) -> Result<(), FfmpegError> {
    ensure_new(out)?;
    let mut args = base_args();
    input(&mut args, input_path)?;
    for a in ["-vn", "-map", "0:a:0", "-map_metadata", "-1", "-c:a", "copy"] {
        args.push(a.into());
    }
    if container == Container::M4a {
        args.extend(["-movflags", "+faststart"].map(OsString::from));
    }
    args.extend(["-f", container.muxer()].map(OsString::from));
    args.push(file_arg(out)?);
    run_ffmpeg(ffmpeg, args, opts).await
}

/// A subtitle file to put inside a video, with its language tag.
pub struct SubtitleInput<'a> {
    pub path: &'a Path,
    /// BCP 47 language tag, validated by the caller.
    pub language: &'a str,
}

/// Copy a video's streams and add subtitle tracks: timed text for MP4,
/// WebVTT for Matroska and WebM. Each subtitle track is tagged with its
/// language.
pub async fn mux_subtitles(ffmpeg: &HelperBinary, video: &Path, subs: &[SubtitleInput<'_>], out: &Path, container: Container, opts: &RunOptions) -> Result<(), FfmpegError> {
    ensure_new(out)?;
    let codec = match container {
        Container::Mp4 => "mov_text",
        Container::Matroska | Container::WebM => "webvtt",
        _ => return Err(FfmpegError::Input("subtitles go inside MP4, MKV or WebM only".into())),
    };
    let mut args = base_args();
    input(&mut args, video)?;
    for s in subs {
        input(&mut args, s.path)?;
    }
    args.extend(["-map", "0:v?", "-map", "0:a?"].map(OsString::from));
    for i in 0..subs.len() {
        args.push("-map".into());
        args.push(format!("{}:0", i + 1).into());
    }
    args.extend(["-c:v", "copy", "-c:a", "copy", "-c:s", codec].map(OsString::from));
    for (i, s) in subs.iter().enumerate() {
        if !s.language.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || s.language.len() > 35 {
            return Err(FfmpegError::Input("a subtitle language is not a language tag".into()));
        }
        if let Some(code) = container_language(s.language) {
            args.push(format!("-metadata:s:s:{i}").into());
            args.push(format!("language={code}").into());
        }
    }
    if container == Container::Mp4 {
        args.extend(["-movflags", "+faststart"].map(OsString::from));
    }
    args.extend(["-f", container.muxer()].map(OsString::from));
    args.push(file_arg(out)?);
    run_ffmpeg(ffmpeg, args, opts).await
}

/// WebVTT to SubRip, timings kept.
pub async fn vtt_to_srt(ffmpeg: &HelperBinary, vtt: &Path, out: &Path, opts: &RunOptions) -> Result<(), FfmpegError> {
    ensure_new(out)?;
    let mut args = base_args();
    input(&mut args, vtt)?;
    args.extend(["-map", "0:s:0", "-c:s", "srt", "-f", "srt"].map(OsString::from));
    args.push(file_arg(out)?);
    run_ffmpeg(ffmpeg, args, opts).await
}

/// Read every packet of every stream to the end, decoding nothing: a cut,
/// truncated or damaged container is found anywhere in the file, quickly.
pub async fn check_whole_file(ffmpeg: &HelperBinary, file: &Path, opts: &RunOptions) -> Result<(), FfmpegError> {
    let mut args: Vec<OsString> = ["-nostdin", "-hide_banner", "-v", "error"].iter().map(OsString::from).collect();
    input(&mut args, file)?;
    args.extend(["-map", "0", "-c", "copy", "-f", "null", "-"].map(OsString::from));
    let out = process::run_binary(ffmpeg, &args, opts).await?;
    match decode_problem(out.exit_code, &out.stderr_tail) {
        Some(p) => Err(FfmpegError::NotPlayable(format!("damaged: {p}"))),
        None => Ok(()),
    }
}

/// Decode every frame of every stream to the end (audio outputs: quick).
pub async fn decode_completely(ffmpeg: &HelperBinary, file: &Path, opts: &RunOptions) -> Result<(), FfmpegError> {
    let mut args: Vec<OsString> = ["-nostdin", "-hide_banner", "-v", "error"].iter().map(OsString::from).collect();
    input(&mut args, file)?;
    args.extend(["-map", "0", "-f", "null", "-"].map(OsString::from));
    let out = process::run_binary(ffmpeg, &args, opts).await?;
    match decode_problem(out.exit_code, &out.stderr_tail) {
        Some(p) => Err(FfmpegError::NotPlayable(format!("does not decode: {p}"))),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProbeStream {
    pub codec_type: Option<String>,
    pub codec_name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u32>,
    #[serde(default)]
    pub tags: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProbeFormat {
    pub format_name: Option<String>,
    pub duration: Option<String>,
    pub start_time: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProbeInfo {
    #[serde(default)]
    pub streams: Vec<ProbeStream>,
    pub format: Option<ProbeFormat>,
}

impl ProbeInfo {
    pub fn codec(&self, kind: &str) -> Option<&str> {
        self.streams
            .iter()
            .find(|s| s.codec_type.as_deref() == Some(kind))
            .and_then(|s| s.codec_name.as_deref())
    }

    /// The first audio stream's language tag, when the file has one.
    pub fn audio_language(&self) -> Option<&str> {
        self.streams
            .iter()
            .find(|s| s.codec_type.as_deref() == Some("audio"))
            .and_then(|s| s.tags.iter().find(|(k, _)| k.eq_ignore_ascii_case("language")).map(|(_, v)| v.as_str()))
    }

    /// The first audio stream's channel count.
    pub fn audio_channels(&self) -> Option<u32> {
        self.streams.iter().find(|s| s.codec_type.as_deref() == Some("audio")).and_then(|s| s.channels)
    }

    /// How many streams of a kind (`subtitle`).
    pub fn count(&self, kind: &str) -> usize {
        self.streams.iter().filter(|s| s.codec_type.as_deref() == Some(kind)).count()
    }

    pub fn video_height(&self) -> Option<u32> {
        self.streams.iter().find(|s| s.codec_type.as_deref() == Some("video")).and_then(|s| s.height)
    }

    pub fn duration_secs(&self) -> Option<f64> {
        self.format.as_ref()?.duration.as_deref()?.parse().ok()
    }
}

pub async fn probe(ffprobe: &HelperBinary, file: &Path, opts: &RunOptions) -> Result<ProbeInfo, FfmpegError> {
    let mut args: Vec<OsString> = ["-v", "error", "-protocol_whitelist", "file", "-print_format", "json", "-show_format", "-show_streams"]
        .iter()
        .map(OsString::from)
        .collect();
    args.push(file_arg(file)?);
    let out = process::run_binary(ffprobe, &args, opts).await?;
    if !out.success() {
        return Err(FfmpegError::NotPlayable(out.stderr_tail.lines().last().unwrap_or("unreadable").chars().take(300).collect()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| FfmpegError::Probe(e.to_string()))
}

/// A file is accepted as finished only if ffprobe reads the streams it must
/// have, its duration is positive, and FFmpeg decodes its opening seconds
/// without error.
pub async fn validate_playable(
    ffmpeg: &HelperBinary,
    ffprobe: &HelperBinary,
    file: &Path,
    want_video: bool,
    want_audio: bool,
    opts: &RunOptions,
) -> Result<ProbeInfo, FfmpegError> {
    let info = probe(ffprobe, file, opts).await?;
    if want_video && info.codec("video").is_none() {
        return Err(FfmpegError::NotPlayable("no video stream".into()));
    }
    if want_audio && info.codec("audio").is_none() {
        return Err(FfmpegError::NotPlayable("no audio stream".into()));
    }
    if !info.duration_secs().is_some_and(|d| d > 0.0) {
        return Err(FfmpegError::NotPlayable("no duration".into()));
    }
    // Decode the opening seconds and the closing seconds: a file cut short
    // at the end has a healthy beginning. Errors are read from what the
    // demuxer and decoders report, not from `-xerror`, which also stops on a
    // legitimate HLS discontinuity; complaints from the null output about
    // timestamps are not errors in the file.
    let duration = info.duration_secs().unwrap_or(0.0);
    let windows: Vec<Vec<&str>> = if duration > 6.0 { vec![vec![], vec!["-sseof", "-3"]] } else { vec![vec![]] };
    for window in windows {
        let mut args: Vec<OsString> = ["-nostdin", "-hide_banner", "-v", "error"].iter().map(OsString::from).collect();
        args.extend(window.iter().map(OsString::from));
        input(&mut args, file)?;
        args.extend(["-t", "3", "-f", "null", "-"].map(OsString::from));
        let out = process::run_binary(ffmpeg, &args, opts).await?;
        if let Some(problem) = decode_problem(out.exit_code, &out.stderr_tail) {
            return Err(FfmpegError::NotPlayable(format!("does not decode: {problem}")));
        }
    }
    Ok(info)
}

/// The first real error in a decode run's output, if any.
fn decode_problem(exit_code: Option<i32>, stderr: &str) -> Option<String> {
    let real = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find(|l| !(l.starts_with("[null @") || l.contains("non monotonically increasing dts")));
    match (exit_code, real) {
        (_, Some(line)) => Some(line.chars().take(300).collect()),
        (Some(0), None) => None,
        (code, None) => Some(format!("FFmpeg exited with {code:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MP4 stores exactly three letters: `de` must be written `deu`.
    #[test]
    fn languages_are_written_as_iso_639_2_and_compared_as_639_1() {
        assert_eq!(container_language("de").as_deref(), Some("deu"));
        assert_eq!(container_language("pt-BR").as_deref(), Some("por"));
        assert_eq!(container_language("EN").as_deref(), Some("eng"));
        assert_eq!(container_language("ger").as_deref(), Some("ger"));
        assert_eq!(container_language("zh-Hant").as_deref(), Some("zho"));
        assert_eq!(container_language("xx"), None, "an unknown code is not written");
        assert_eq!(container_language("x-private"), None);
        assert_eq!(container_language(""), None);
        assert_eq!(iso639_1("ger"), "de");
        assert_eq!(iso639_1("deu"), "de");
        assert_eq!(iso639_1("en-GB"), "en");
        for (three, two) in ISO639 {
            assert_eq!(iso639_1(three), two);
            assert_eq!(iso639_1(&container_language(two).unwrap()), two, "{two} round-trips");
        }
    }

    #[test]
    fn decode_output_is_classified_by_what_went_wrong() {
        assert_eq!(decode_problem(Some(0), ""), None);
        let muxer_noise = "[null @ 000001] Application provided invalid, non monotonically increasing dts to muxer in stream 1: 89088 >= 87612\n";
        assert_eq!(decode_problem(Some(0), muxer_noise), None);
        let truncated = "[h264 @ 0001] Error splitting the input into NAL units.\n[vist#0:0/h264 @ 0002] Decoding error: Invalid data found\n";
        assert!(decode_problem(Some(0), truncated).unwrap().contains("Error splitting"));
        assert!(decode_problem(Some(1), "").is_some());
    }

    #[test]
    fn containers_are_chosen_so_streams_can_be_copied() {
        assert_eq!(Container::for_codecs(Some("h264"), Some("aac")), Container::Mp4);
        assert_eq!(Container::for_codecs(Some("vp9"), Some("opus")), Container::WebM);
        assert_eq!(Container::for_codecs(Some("vp9"), Some("aac")), Container::Matroska);
        assert_eq!(Container::for_codecs(None, Some("aac")), Container::M4a);
        assert_eq!(Container::for_codecs(None, Some("opus")), Container::WebM);
        assert_eq!(Container::for_codecs(Some("theora"), Some("vorbis")), Container::Matroska);
    }

    #[test]
    fn mp4_is_offered_only_for_codecs_it_holds_as_they_are() {
        assert_eq!(Container::mp4_for(Some("h264"), Some("aac")), Some(Container::Mp4));
        assert_eq!(Container::mp4_for(Some("hevc"), Some("ac3")), Some(Container::Mp4));
        assert_eq!(Container::mp4_for(Some("h264"), None), Some(Container::Mp4));
        assert_eq!(Container::mp4_for(None, Some("aac")), Some(Container::M4a));
        assert_eq!(Container::mp4_for(None, Some("mp3")), Some(Container::M4a));
        assert_eq!(Container::mp4_for(Some("mpeg2video"), Some("mp2")), None);
        assert_eq!(Container::mp4_for(Some("h264"), Some("mp2")), None);
        assert_eq!(Container::mp4_for(Some("vp8"), Some("vorbis")), None);
        assert_eq!(Container::mp4_for(None, None), None);
    }

    #[test]
    fn paths_are_never_options_or_other_protocols() {
        let p = std::env::temp_dir().join("-i evil.mp4");
        let a = file_arg(&p).unwrap();
        assert!(a.to_string_lossy().starts_with("file:"));
        assert!(file_arg(Path::new("concat:a|b")).is_err());
        assert!(file_arg(Path::new("-y")).is_err());
    }
}
