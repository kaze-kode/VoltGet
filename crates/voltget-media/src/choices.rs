// SPDX-License-Identifier: AGPL-3.0-only
//! Quality intelligence: from the formats a source really has to the choices
//! a person is offered.
//!
//! Input is what the source declares — a native manifest's variants and
//! renditions, or a site extractor's formats — as [`SourceFormat`]s. Output is
//! a short, ordered list of [`Choice`]s, each of which produces a complete
//! file:
//!
//! * a format with picture and sound is offered as it is;
//! * a picture-only format is offered only together with an audio track, as
//!   a merge (FFmpeg copies both into one file) — never on its own as if it
//!   had sound, and not at all when merging is impossible;
//! * true duplicates (same height, frame rate, dynamic range, codec family,
//!   container and audio language) collapse into the better one; real
//!   differences stay;
//! * one choice is marked recommended;
//! * audio: the original track per language (copied, no quality lost), then
//!   MP3 presets (a genuine encode) when the approved FFmpeg can run.
//!
//! Sizes carry how much they can be trusted ([`Size`]). Nothing here invents a
//! format, a language or a size.

use serde::Serialize;

/// How far a size can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(tag = "exactness", content = "bytes", rename_all = "snake_case")]
pub enum Size {
    /// The source states this byte count for this output.
    Exact(u64),
    /// Computed (bitrate × duration, or a source's own estimate).
    Estimated(u64),
    /// No basis.
    #[default]
    Unknown,
}

impl Size {
    /// The bytes, whatever the exactness.
    pub fn bytes(self) -> Option<u64> {
        match self {
            Size::Exact(b) | Size::Estimated(b) => Some(b),
            Size::Unknown => None,
        }
    }

    /// The sum of two parts: exact only when both are.
    pub fn plus(self, other: Size) -> Size {
        match (self, other) {
            (Size::Exact(a), Size::Exact(b)) => Size::Exact(a.saturating_add(b)),
            (Size::Unknown, _) | (_, Size::Unknown) => Size::Unknown,
            (a, b) => Size::Estimated(a.bytes().unwrap_or(0).saturating_add(b.bytes().unwrap_or(0))),
        }
    }
}

/// Video codec family, as people know them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    /// H.264 / AVC — plays everywhere.
    H264,
    /// H.265 / HEVC.
    Hevc,
    /// VP9.
    Vp9,
    /// AV1.
    Av1,
    /// VP8.
    Vp8,
    /// MPEG-4 Part 2 and older.
    Mpeg4,
    /// Anything else.
    Other,
}

impl VideoCodec {
    /// From a codec string (`avc1.64001f`, `vp09.00…`, `av01…`, `hvc1…`, `h264`).
    pub fn from_codec(s: &str) -> VideoCodec {
        let s = s.trim().to_ascii_lowercase();
        if s.starts_with("avc") || s == "h264" {
            VideoCodec::H264
        } else if s.starts_with("hvc") || s.starts_with("hev") || s == "h265" {
            VideoCodec::Hevc
        } else if s.starts_with("vp09") || s.starts_with("vp9") {
            VideoCodec::Vp9
        } else if s.starts_with("av01") || s == "av1" {
            VideoCodec::Av1
        } else if s.starts_with("vp8") {
            VideoCodec::Vp8
        } else if s.starts_with("mp4v") || s == "mpeg4" {
            VideoCodec::Mpeg4
        } else {
            VideoCodec::Other
        }
    }

    /// The name shown.
    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Vp9 => "VP9",
            VideoCodec::Av1 => "AV1",
            VideoCodec::Vp8 => "VP8",
            VideoCodec::Mpeg4 => "MPEG-4",
            VideoCodec::Other => "Video",
        }
    }

    /// How widely a file plays on Windows without extra codecs (higher is better).
    fn compatibility(self) -> u8 {
        match self {
            VideoCodec::H264 => 5,
            VideoCodec::Vp9 => 3,
            VideoCodec::Av1 => 3,
            VideoCodec::Vp8 => 2,
            VideoCodec::Mpeg4 => 2,
            VideoCodec::Hevc => 1,
            VideoCodec::Other => 0,
        }
    }
}

/// Audio codec family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    /// AAC (LC, HE).
    Aac,
    /// Opus.
    Opus,
    /// Vorbis.
    Vorbis,
    /// MP3.
    Mp3,
    /// AC-3.
    Ac3,
    /// E-AC-3.
    Eac3,
    /// FLAC.
    Flac,
    /// Anything else.
    Other,
}

impl AudioCodec {
    /// From a codec string (`mp4a.40.2`, `opus`, `ac-3`, `ec-3`, `mp3`).
    pub fn from_codec(s: &str) -> AudioCodec {
        let s = s.trim().to_ascii_lowercase();
        if s.starts_with("mp4a.40.34") || s == "mp3" || s.starts_with("mp4a.6b") || s.starts_with("mp4a.69") {
            AudioCodec::Mp3
        } else if s.starts_with("mp4a") || s == "aac" {
            AudioCodec::Aac
        } else if s == "opus" {
            AudioCodec::Opus
        } else if s == "vorbis" {
            AudioCodec::Vorbis
        } else if s == "ac-3" || s == "ac3" {
            AudioCodec::Ac3
        } else if s == "ec-3" || s == "eac3" {
            AudioCodec::Eac3
        } else if s == "flac" || s == "fLaC" {
            AudioCodec::Flac
        } else {
            AudioCodec::Other
        }
    }

    /// The name shown.
    pub fn label(self) -> &'static str {
        match self {
            AudioCodec::Aac => "AAC",
            AudioCodec::Opus => "Opus",
            AudioCodec::Vorbis => "Vorbis",
            AudioCodec::Mp3 => "MP3",
            AudioCodec::Ac3 => "AC-3",
            AudioCodec::Eac3 => "E-AC-3",
            AudioCodec::Flac => "FLAC",
            AudioCodec::Other => "Audio",
        }
    }

    /// The file an original track of this codec is saved as, copied.
    pub fn original_extension(self) -> &'static str {
        match self {
            AudioCodec::Aac => "m4a",
            AudioCodec::Opus => "opus",
            AudioCodec::Vorbis => "ogg",
            AudioCodec::Mp3 => "mp3",
            AudioCodec::Flac => "flac",
            AudioCodec::Ac3 | AudioCodec::Eac3 | AudioCodec::Other => "mka",
        }
    }
}

/// How a format reaches VoltGet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// A file over HTTP(S): the Core's segmented engine.
    #[default]
    Direct,
    /// HLS: VoltGet's native HLS path.
    Hls,
    /// DASH: VoltGet's native DASH path.
    Dash,
    /// Anything else: only a site extractor's own downloader can fetch it.
    Extractor,
}

impl Delivery {
    fn rank(self) -> u8 {
        match self {
            Delivery::Direct => 4,
            Delivery::Hls => 3,
            Delivery::Dash => 2,
            Delivery::Extractor => 1,
        }
    }
}

/// One format the source has.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SourceFormat {
    /// Stable within one analysis (a site's format id, or `v3` / `a1` for a
    /// manifest's variant or rendition).
    pub id: String,
    /// Carries pictures.
    pub has_video: bool,
    /// Carries sound.
    pub has_audio: bool,
    /// Picture height.
    pub height: Option<u32>,
    /// Picture width.
    pub width: Option<u32>,
    /// Frames per second.
    pub fps: Option<f64>,
    /// Video codec, when known.
    pub vcodec: Option<VideoCodec>,
    /// Audio codec, when known.
    pub acodec: Option<AudioCodec>,
    /// High dynamic range.
    pub hdr: bool,
    /// The container it arrives in (`mp4`, `webm`, `ts`, `m4a`…).
    pub container: Option<String>,
    /// Total bits per second, when known.
    pub bitrate: Option<u64>,
    /// Audio bits per second, when known (audio formats).
    pub audio_bitrate: Option<u64>,
    /// Audio language tag.
    pub language: Option<String>,
    /// The source marks this audio as the default/original.
    pub default_audio: bool,
    /// Byte size.
    pub size: Size,
    /// How it is delivered.
    pub delivery: Delivery,
}

/// MP3 encoding presets (LAME through FFmpeg).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mp3Preset {
    /// VBR V0, about 245 kbit/s.
    High,
    /// VBR V2, about 190 kbit/s — the default.
    Standard,
    /// CBR 128 kbit/s.
    Compact,
}

impl Mp3Preset {
    /// All presets, best first.
    pub const ALL: [Mp3Preset; 3] = [Mp3Preset::High, Mp3Preset::Standard, Mp3Preset::Compact];

    /// The bitrate a size estimate uses, in bits per second (VBR: LAME's
    /// typical mean for stereo music at that quality).
    pub fn typical_bitrate(self) -> u64 {
        match self {
            Mp3Preset::High => 245_000,
            Mp3Preset::Standard => 190_000,
            Mp3Preset::Compact => 128_000,
        }
    }

    /// The name shown.
    pub fn label(self) -> &'static str {
        match self {
            Mp3Preset::High => "MP3 · High (~245 kbps)",
            Mp3Preset::Standard => "MP3 · Standard (~190 kbps)",
            Mp3Preset::Compact => "MP3 · Compact (128 kbps)",
        }
    }

    /// The exact LAME settings FFmpeg is given.
    pub fn ffmpeg_args(self) -> &'static [&'static str] {
        match self {
            Mp3Preset::High => &["-c:a", "libmp3lame", "-q:a", "0"],
            Mp3Preset::Standard => &["-c:a", "libmp3lame", "-q:a", "2"],
            Mp3Preset::Compact => &["-c:a", "libmp3lame", "-b:a", "128k"],
        }
    }
}

/// What a choice needs done after the transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Processing {
    /// Saved as delivered.
    None,
    /// Picture and sound arrive apart and are copied into one file.
    Merge,
    /// Copied into another container, nothing re-encoded.
    Remux,
    /// Re-encoded (MP3 only).
    Convert,
}

/// What kind of file a choice makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "preset")]
pub enum ChoiceKind {
    /// A video with sound.
    Video,
    /// The original audio track, copied.
    AudioOriginal,
    /// MP3, encoded.
    AudioMp3(Mp3Preset),
}

/// One thing the person can choose.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Choice {
    /// Stable id within the analysis.
    pub id: String,
    /// What it makes.
    #[serde(flatten)]
    pub kind: ChoiceKind,
    /// The label shown ("1080p60 · H.264 · AAC").
    pub label: String,
    /// The video format used.
    pub video_format: Option<String>,
    /// The audio format used (the video format itself when it carries sound).
    pub audio_format: Option<String>,
    /// Picture height.
    pub height: Option<u32>,
    /// Frames per second, rounded.
    pub fps: Option<u32>,
    /// Video codec.
    pub vcodec: Option<VideoCodec>,
    /// Audio codec of the output.
    pub acodec: Option<AudioCodec>,
    /// High dynamic range.
    pub hdr: bool,
    /// The output file's extension.
    pub container: String,
    /// Always true for a video choice: there is sound.
    pub has_audio: bool,
    /// Audio language.
    pub language: Option<String>,
    /// Size of the output.
    pub size: Size,
    /// Disk space it needs at its peak (F18): what is downloaded, plus what
    /// processing writes beside it before the downloaded parts are cleared.
    /// The output's size when nothing is processed.
    pub disk: Size,
    /// What happens after the transfer.
    pub processing: Processing,
    /// Needs the approved FFmpeg.
    pub needs_ffmpeg: bool,
    /// The one VoltGet suggests.
    pub recommended: bool,
}

/// What the system's own muxer writes, where no FFmpeg can run (Android's
/// `MediaMuxer`). It copies tracks and never encodes, so there is no MP3.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copier {
    /// Pictures it puts into MP4, with AAC beside them or alone.
    pub mp4_video: Vec<VideoCodec>,
    /// VP8 and VP9 into WebM, with Vorbis.
    pub webm: bool,
    /// Opus into WebM and Ogg.
    pub opus: bool,
}

impl Copier {
    /// `MediaMuxer` at an API level, from its reference's table.
    pub fn android(api: u32) -> Self {
        let mut mp4_video = vec![VideoCodec::H264, VideoCodec::Mpeg4];
        if api >= 24 {
            mp4_video.push(VideoCodec::Hevc);
        }
        if api >= 34 {
            mp4_video.push(VideoCodec::Av1);
        }
        Self { mp4_video, webm: api >= 24, opus: api >= 29 }
    }

    /// The file these go into unchanged, by its extension; `None` when it
    /// writes none that holds them. A codec the source does not name is
    /// taken for the usual one: what it is, is known before anything is
    /// written.
    pub fn container(&self, video: Option<Option<VideoCodec>>, audio: Option<Option<AudioCodec>>) -> Option<&'static str> {
        let aac = matches!(audio, None | Some(None) | Some(Some(AudioCodec::Aac)));
        let webm_audio = match audio {
            None | Some(None) | Some(Some(AudioCodec::Vorbis)) => true,
            Some(Some(AudioCodec::Opus)) => self.opus,
            _ => false,
        };
        match video {
            Some(v) if aac && v.is_none_or(|v| self.mp4_video.contains(&v)) => Some("mp4"),
            Some(Some(VideoCodec::Vp8 | VideoCodec::Vp9)) if self.webm && webm_audio => Some("webm"),
            Some(_) => None,
            None => match audio? {
                None | Some(AudioCodec::Aac) => Some("m4a"),
                Some(AudioCodec::Opus) if self.opus => Some("opus"),
                _ => None,
            },
        }
    }
}

/// What the choices are built for.
#[derive(Debug, Clone, Default)]
pub struct Context<'a> {
    /// The approved FFmpeg can run (merge, remux, MP3).
    pub ffmpeg: bool,
    /// Without FFmpeg: what the system copies tracks into.
    pub copier: Option<Copier>,
    /// Preferred audio language (BCP 47).
    pub language: Option<&'a str>,
    /// Duration in seconds, for size estimates.
    pub duration_secs: Option<f64>,
}

/// The whole offer.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Offer {
    /// Video choices, best first; one is recommended.
    pub video: Vec<Choice>,
    /// Audio choices: original per language, then MP3 presets.
    pub audio: Vec<Choice>,
    /// Audio languages that exist (tags as the source gives them).
    pub languages: Vec<String>,
    /// Formats that exist but cannot make a complete file here, with why
    /// (e.g. picture-only and no FFmpeg). Counted, never offered.
    pub withheld: usize,
}

fn estimate(bitrate: Option<u64>, duration: Option<f64>) -> Size {
    match (bitrate, duration) {
        (Some(b), Some(d)) if b > 0 && d.is_finite() && d > 0.0 => Size::Estimated((b as f64 / 8.0 * d) as u64),
        _ => Size::Unknown,
    }
}

/// Peak disk use: the transferred tracks and the output made beside them.
/// Never exact, since the output's size is known only once it is written.
fn peak(transferred: Size, output: Size) -> Size {
    match transferred.plus(output) {
        Size::Exact(b) | Size::Estimated(b) => Size::Estimated(b),
        Size::Unknown => Size::Unknown,
    }
}

fn size_of(f: &SourceFormat, duration: Option<f64>) -> Size {
    match f.size {
        Size::Unknown => estimate(f.bitrate.or(f.audio_bitrate), duration),
        s => s,
    }
}

/// The container a video and an audio codec are copied into.
fn merged_container(v: Option<VideoCodec>, a: Option<AudioCodec>) -> &'static str {
    use AudioCodec as A;
    use VideoCodec as V;
    let mp4_audio = matches!(a, Some(A::Aac) | Some(A::Mp3) | Some(A::Ac3) | Some(A::Eac3) | None);
    let webm_audio = matches!(a, Some(A::Opus) | Some(A::Vorbis) | None);
    match v {
        Some(V::H264) | Some(V::Hevc) | Some(V::Mpeg4) if mp4_audio => "mp4",
        Some(V::Av1) if mp4_audio => "mp4",
        Some(V::Vp9) | Some(V::Vp8) | Some(V::Av1) if webm_audio => "webm",
        _ => "mkv",
    }
}

/// The output extension of a format kept as it is.
fn kept_container(f: &SourceFormat, ctx: &Context<'_>) -> (String, Processing) {
    let c = f.container.clone().unwrap_or_else(|| "mp4".into());
    // A transport stream whose codecs fit MP4 becomes MP4 by copy.
    let fits = if ctx.ffmpeg {
        merged_container(f.vcodec, f.acodec) == "mp4"
    } else {
        ctx.copier.as_ref().is_some_and(|k| k.container(Some(f.vcodec), Some(f.acodec)) == Some("mp4"))
    };
    if c == "ts" && fits {
        return ("mp4".into(), Processing::Remux);
    }
    (c, Processing::None)
}

fn lang_matches(have: Option<&str>, want: &str) -> u8 {
    match have {
        Some(h) if h.eq_ignore_ascii_case(want) => 2,
        Some(h) if h.split('-').next().unwrap_or(h).eq_ignore_ascii_case(want.split('-').next().unwrap_or(want)) => 1,
        _ => 0,
    }
}

/// The audio track a video-only format is merged with: the preferred
/// language (else the source's default), a codec that fits the video's own
/// container, then the highest bitrate.
fn pair_audio<'a>(v: &SourceFormat, audio: &[&'a SourceFormat], ctx: &Context<'_>) -> Option<&'a SourceFormat> {
    let fits = |a: &SourceFormat| match v.vcodec {
        Some(VideoCodec::Vp9) | Some(VideoCodec::Vp8) => matches!(a.acodec, Some(AudioCodec::Opus) | Some(AudioCodec::Vorbis)),
        Some(VideoCodec::H264) | Some(VideoCodec::Hevc) => matches!(a.acodec, Some(AudioCodec::Aac) | Some(AudioCodec::Mp3) | Some(AudioCodec::Ac3) | Some(AudioCodec::Eac3)),
        _ => true,
    };
    // Only what can be written into one file here.
    let holds = |a: &SourceFormat| ctx.ffmpeg || ctx.copier.as_ref().is_some_and(|k| k.container(Some(v.vcodec), Some(a.acodec)).is_some());
    // Ties go to the track the source lists first (its original, usually).
    audio.iter().copied().enumerate().filter(|(_, a)| holds(a)).max_by_key(|(i, a)| {
        (
            ctx.language.map(|l| lang_matches(a.language.as_deref(), l)).unwrap_or(0),
            a.default_audio,
            fits(a),
            a.audio_bitrate.or(a.bitrate).unwrap_or(0),
            a.delivery.rank(),
            std::cmp::Reverse(*i),
        )
    }).map(|(_, a)| a)
}

fn video_label(height: Option<u32>, fps: Option<u32>, hdr: bool, v: Option<VideoCodec>, a: Option<AudioCodec>) -> String {
    let mut parts = Vec::new();
    match (height, fps) {
        (Some(h), Some(f)) if f > 30 => parts.push(format!("{h}p{f}")),
        (Some(h), _) => parts.push(format!("{h}p")),
        _ => parts.push("Video".into()),
    }
    if let Some(v) = v {
        parts.push(v.label().into());
    }
    if let Some(a) = a {
        parts.push(a.label().into());
    }
    if hdr {
        parts.push("HDR".into());
    }
    parts.join(" · ")
}

/// Build the offer from what the source has.
pub fn build(formats: &[SourceFormat], ctx: &Context<'_>) -> Offer {
    let duration = ctx.duration_secs;
    let audio_only: Vec<&SourceFormat> = formats.iter().filter(|f| f.has_audio && !f.has_video).collect();
    let mut withheld = 0;
    let mut video: Vec<Choice> = Vec::new();

    for f in formats.iter().filter(|f| f.has_video) {
        let fps = f.fps.filter(|x| x.is_finite() && *x > 0.0).map(|x| x.round() as u32);
        if f.has_audio {
            let (container, processing) = kept_container(f, ctx);
            let size = size_of(f, duration);
            video.push(Choice {
                id: format!("v:{}", f.id),
                kind: ChoiceKind::Video,
                label: video_label(f.height, fps, f.hdr, f.vcodec, f.acodec),
                video_format: Some(f.id.clone()),
                audio_format: Some(f.id.clone()),
                height: f.height,
                fps,
                vcodec: f.vcodec,
                acodec: f.acodec,
                hdr: f.hdr,
                container,
                has_audio: true,
                language: f.language.clone(),
                size,
                disk: if processing == Processing::None { size } else { peak(size, size) },
                processing,
                needs_ffmpeg: processing != Processing::None,
                recommended: false,
            });
        } else if !ctx.ffmpeg && ctx.copier.is_none() {
            withheld += 1;
        } else if let Some(a) = pair_audio(f, &audio_only, ctx) {
            let size = size_of(f, duration).plus(size_of(a, duration));
            video.push(Choice {
                id: format!("v:{}+{}", f.id, a.id),
                kind: ChoiceKind::Video,
                label: video_label(f.height, fps, f.hdr, f.vcodec, a.acodec),
                video_format: Some(f.id.clone()),
                audio_format: Some(a.id.clone()),
                height: f.height,
                fps,
                vcodec: f.vcodec,
                acodec: a.acodec,
                hdr: f.hdr,
                container: match &ctx.copier {
                    Some(k) if !ctx.ffmpeg => k.container(Some(f.vcodec), Some(a.acodec)).unwrap_or("mp4"),
                    _ => merged_container(f.vcodec, a.acodec),
                }
                .into(),
                has_audio: true,
                language: a.language.clone(),
                size,
                disk: peak(size, size),
                processing: Processing::Merge,
                needs_ffmpeg: true,
                recommended: false,
            });
        } else {
            withheld += 1; // pictures with no sound anywhere: never offered as a video
        }
    }

    // Duplicates: the same visible key keeps the better delivery, then the
    // higher bitrate (the better picture), then a known size.
    let key = |c: &Choice| (c.height, c.fps, c.hdr, c.vcodec, c.container.clone(), c.language.clone());
    let quality = |c: &Choice, fs: &[SourceFormat]| {
        let f = c.video_format.as_ref().and_then(|id| fs.iter().find(|f| &f.id == id));
        (
            f.map(|f| f.delivery.rank()).unwrap_or(0),
            f.and_then(|f| f.bitrate).unwrap_or(0),
            c.size.bytes().is_some(),
        )
    };
    let mut kept: Vec<Choice> = Vec::new();
    for c in video {
        match kept.iter_mut().find(|k| key(k) == key(&c)) {
            Some(k) if quality(&c, formats) > quality(k, formats) => *k = c,
            Some(_) => {}
            None => kept.push(c),
        }
    }
    kept.sort_by(|a, b| {
        (b.height.unwrap_or(0), b.fps.unwrap_or(0), b.hdr, b.vcodec.map(VideoCodec::compatibility).unwrap_or(0))
            .cmp(&(a.height.unwrap_or(0), a.fps.unwrap_or(0), a.hdr, a.vcodec.map(VideoCodec::compatibility).unwrap_or(0)))
    });

    // Recommended: the top resolution and frame rate; at that level the most
    // compatible codec unless it costs over 30 % more than the most efficient,
    // then one whole file over a stream of segments (round 93: a site's
    // single 720p MP4 downloads with many connections at once, 1.44x the
    // speed of the same 720p as HLS).
    //
    // A site's single MP4 with picture and sound together is what a page
    // plays with a plain `<video src>`, in every browser: a site reader that
    // does not name its codec (Vimeo's progressive files) does not make it
    // less compatible than the named ones beside it.
    let single_file = |c: &Choice| {
        c.processing == Processing::None
            && c.video_format.is_some()
            && c.video_format == c.audio_format
            && c.video_format.as_ref().and_then(|id| formats.iter().find(|f| &f.id == id)).is_some_and(|f| f.delivery == Delivery::Direct)
    };
    if let Some(top) = kept.first().map(|c| (c.height, c.fps)) {
        let tier: Vec<usize> = (0..kept.len()).filter(|&i| (kept[i].height, kept[i].fps) == top && !kept[i].hdr).collect();
        let tier = if tier.is_empty() { (0..kept.len()).filter(|&i| (kept[i].height, kept[i].fps) == top).collect() } else { tier };
        let smallest = tier.iter().filter_map(|&i| kept[i].size.bytes()).min();
        let best_named = tier.iter().filter_map(|&i| kept[i].vcodec.map(VideoCodec::compatibility)).max().unwrap_or(0);
        let compatibility = |c: &Choice| match c.vcodec {
            Some(v) => v.compatibility(),
            None if c.container == "mp4" && single_file(c) => best_named,
            None => 0,
        };
        let pick = tier
            .iter()
            .copied()
            .max_by_key(|&i| {
                let c = &kept[i];
                let affordable = match (c.size.bytes(), smallest) {
                    (Some(s), Some(m)) => s <= m + m * 3 / 10,
                    _ => true,
                };
                (affordable, compatibility(c), single_file(c), std::cmp::Reverse(c.size.bytes().unwrap_or(u64::MAX)))
            });
        if let Some(i) = pick {
            kept[i].recommended = true;
        }
    }

    // Audio: one original per language (the best track of it), then MP3.
    let mut languages: Vec<String> = Vec::new();
    for a in &audio_only {
        if let Some(l) = &a.language {
            if !languages.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                languages.push(l.clone());
            }
        }
    }
    let mut audio: Vec<Choice> = Vec::new();
    let mut groups: Vec<Option<String>> = languages.iter().cloned().map(Some).collect();
    if groups.is_empty() {
        groups.push(None);
    }
    // When no audio-only track exists, a muxed format's sound is the source.
    let sources: Vec<&SourceFormat> = if audio_only.is_empty() { formats.iter().filter(|f| f.has_audio).collect() } else { audio_only.clone() };
    for lang in &groups {
        let in_lang: Vec<&SourceFormat> = sources
            .iter()
            .copied()
            .filter(|a| lang.as_ref().is_none_or(|l| a.language.as_ref().is_some_and(|x| x.eq_ignore_ascii_case(l))))
            .collect();
        let Some((_, best)) = in_lang
            .iter()
            .copied()
            .enumerate()
            .max_by_key(|(i, a)| (a.audio_bitrate.or(a.bitrate).unwrap_or(0), a.delivery.rank(), std::cmp::Reverse(*i)))
        else {
            continue;
        };
        let codec = best.acodec.unwrap_or(AudioCodec::Other);
        let from_muxed = best.has_video;
        let copies = |c: AudioCodec| ctx.copier.as_ref().is_some_and(|k| k.container(None, Some(Some(c))).is_some());
        let delivered = best.container.clone().unwrap_or_default();
        let (ext, processing) = if !from_muxed && delivered == codec.original_extension() {
            (delivered, Processing::None)
        } else if !from_muxed && !ctx.ffmpeg && !copies(codec) && !delivered.is_empty() {
            // No FFmpeg to copy it into its usual file: keep it as delivered.
            (delivered, Processing::None)
        } else {
            (codec.original_extension().to_string(), Processing::Remux)
        };
        let suffix = lang.as_ref().map(|l| format!(" · {l}")).unwrap_or_default();
        // What is fetched for it: the audio track, or the whole muxed format.
        let transferred = size_of(best, duration);
        if processing == Processing::None || ctx.ffmpeg || copies(codec) {
            let size = if from_muxed { estimate(best.audio_bitrate, duration) } else { size_of(best, duration) };
            audio.push(Choice {
                id: format!("a:{}", best.id),
                kind: ChoiceKind::AudioOriginal,
                label: format!("Original audio · {}{}{}", codec.label(), best.audio_bitrate.map(|b| format!(" {} kbps", b / 1000)).unwrap_or_default(), suffix),
                video_format: None,
                audio_format: Some(best.id.clone()),
                height: None,
                fps: None,
                vcodec: None,
                acodec: Some(codec),
                hdr: false,
                container: ext,
                has_audio: true,
                language: lang.clone(),
                size,
                disk: if processing == Processing::None { size } else { peak(transferred, size) },
                processing,
                needs_ffmpeg: processing != Processing::None,
                recommended: false,
            });
        }
        // MP3 of an MP3 is not offered: the original already is one.
        if ctx.ffmpeg && codec != AudioCodec::Mp3 {
            for preset in Mp3Preset::ALL {
                audio.push(Choice {
                    id: format!("m:{}:{}", best.id, preset_key(preset)),
                    kind: ChoiceKind::AudioMp3(preset),
                    label: format!("{}{}", preset.label(), suffix),
                    video_format: None,
                    audio_format: Some(best.id.clone()),
                    height: None,
                    fps: None,
                    vcodec: None,
                    acodec: Some(AudioCodec::Mp3),
                    hdr: false,
                    container: "mp3".into(),
                    has_audio: true,
                    language: lang.clone(),
                    size: estimate(Some(preset.typical_bitrate()), duration),
                    disk: peak(transferred, estimate(Some(preset.typical_bitrate()), duration)),
                    processing: Processing::Convert,
                    needs_ffmpeg: true,
                    recommended: false,
                });
            }
        }
    }

    if !ctx.ffmpeg {
        // What is left here is kept as it is or copied by the system.
        kept.iter_mut().chain(audio.iter_mut()).for_each(|c| c.needs_ffmpeg = false);
    }
    Offer { video: kept, audio, languages, withheld }
}

fn preset_key(p: Mp3Preset) -> &'static str {
    match p {
        Mp3Preset::High => "high",
        Mp3Preset::Standard => "standard",
        Mp3Preset::Compact => "compact",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A site names these sizes; their sum is never a small one.
    #[test]
    fn sizes_a_site_made_up_do_not_wrap() {
        assert_eq!(Size::Exact(u64::MAX).plus(Size::Exact(2)), Size::Exact(u64::MAX));
        assert_eq!(Size::Estimated(u64::MAX).plus(Size::Exact(2)), Size::Estimated(u64::MAX));
    }

    /// F18: what a choice needs on disk at its peak, before it starts.
    #[test]
    fn every_choice_says_the_disk_space_it_needs_at_its_peak() {
        let muxed = SourceFormat {
            id: "m".into(),
            has_video: true,
            has_audio: true,
            height: Some(720),
            vcodec: Some(VideoCodec::H264),
            acodec: Some(AudioCodec::Aac),
            container: Some("mp4".into()),
            size: Size::Exact(100_000_000),
            audio_bitrate: Some(128_000),
            ..Default::default()
        };
        let pic = SourceFormat { id: "v".into(), has_audio: false, acodec: None, height: Some(1080), size: Size::Exact(300_000_000), ..muxed.clone() };
        let snd = SourceFormat { id: "a".into(), has_video: false, vcodec: None, height: None, container: Some("m4a".into()), size: Size::Exact(20_000_000), ..muxed.clone() };
        let ctx = Context { ffmpeg: true, copier: None, language: None, duration_secs: Some(600.0) };
        let o = build(&[muxed, pic, snd], &ctx);
        let find = |id: &str| o.video.iter().chain(o.audio.iter()).find(|c| c.id == id).unwrap_or_else(|| panic!("{id} in {o:#?}"));
        // Kept as it is: the file itself, exactly.
        assert_eq!(find("v:m").disk, Size::Exact(100_000_000));
        // Merged: both tracks, then the output beside them.
        assert_eq!(find("v:v+a").size, Size::Exact(320_000_000));
        assert_eq!(find("v:v+a").disk, Size::Estimated(640_000_000));
        // Original audio kept as delivered.
        assert_eq!(find("a:a").disk, Size::Exact(20_000_000));
        // MP3: the source audio, then the MP3 beside it.
        let mp3 = o.audio.iter().find(|c| matches!(c.kind, ChoiceKind::AudioMp3(_))).unwrap();
        assert_eq!(mp3.disk, Size::Estimated(20_000_000 + mp3.size.bytes().unwrap()));
        // Unknown in, unknown out: never a made-up number.
        let blind = SourceFormat { size: Size::Unknown, bitrate: None, audio_bitrate: None, ..find_fmt() };
        let o = build(&[blind], &Context { ffmpeg: true, copier: None, language: None, duration_secs: None });
        assert!(o.video.iter().chain(o.audio.iter()).all(|c| c.disk == Size::Unknown), "{o:#?}");
    }

    fn find_fmt() -> SourceFormat {
        SourceFormat { id: "x".into(), has_video: true, has_audio: true, container: Some("ts".into()), vcodec: Some(VideoCodec::H264), acodec: Some(AudioCodec::Aac), ..Default::default() }
    }

    fn v(id: &str, h: u32, fps: f64, codec: VideoCodec, container: &str, bytes: u64) -> SourceFormat {
        SourceFormat {
            id: id.into(),
            has_video: true,
            height: Some(h),
            fps: Some(fps),
            vcodec: Some(codec),
            container: Some(container.into()),
            bitrate: Some(bytes * 8 / 100),
            size: Size::Exact(bytes),
            delivery: Delivery::Direct,
            ..Default::default()
        }
    }

    fn a(id: &str, codec: AudioCodec, kbps: u64, lang: Option<&str>, container: &str) -> SourceFormat {
        SourceFormat {
            id: id.into(),
            has_audio: true,
            acodec: Some(codec),
            audio_bitrate: Some(kbps * 1000),
            language: lang.map(String::from),
            container: Some(container.into()),
            size: Size::Exact(kbps * 1000 / 8 * 100),
            delivery: Delivery::Direct,
            ..Default::default()
        }
    }

    /// A YouTube-like ladder: separate tracks, H.264 and VP9 at each height.
    fn ladder() -> Vec<SourceFormat> {
        vec![
            v("137", 1080, 30.0, VideoCodec::H264, "mp4", 50_000_000),
            v("248", 1080, 30.0, VideoCodec::Vp9, "webm", 42_000_000),
            v("136", 720, 30.0, VideoCodec::H264, "mp4", 25_000_000),
            v("247", 720, 30.0, VideoCodec::Vp9, "webm", 20_000_000),
            v("299", 1080, 60.0, VideoCodec::H264, "mp4", 80_000_000),
            a("140", AudioCodec::Aac, 128, Some("en"), "m4a"),
            a("251", AudioCodec::Opus, 160, Some("en"), "webm"),
            a("251-de", AudioCodec::Opus, 160, Some("de"), "webm"),
        ]
    }

    fn ctx() -> Context<'static> {
        Context { ffmpeg: true, copier: None, language: None, duration_secs: Some(100.0) }
    }

    #[test]
    fn picture_only_formats_are_offered_merged_with_sound_and_never_alone() {
        let o = build(&ladder(), &ctx());
        assert!(o.video.iter().all(|c| c.has_audio && c.audio_format.is_some()));
        let h264_1080 = o.video.iter().find(|c| c.video_format.as_deref() == Some("137")).unwrap();
        assert_eq!(h264_1080.audio_format.as_deref(), Some("140"), "H.264 pairs with AAC into MP4");
        assert_eq!((h264_1080.container.as_str(), h264_1080.processing), ("mp4", Processing::Merge));
        let vp9 = o.video.iter().find(|c| c.video_format.as_deref() == Some("248")).unwrap();
        assert_eq!(vp9.container, "webm");
        assert_eq!(vp9.size, Size::Exact(42_000_000 + 2_000_000), "exact plus exact is exact");

        // No FFmpeg: nothing can be merged, so nothing picture-only is offered.
        let o = build(&ladder(), &Context { ffmpeg: false, ..ctx() });
        assert!(o.video.is_empty());
        assert_eq!(o.withheld, 5);
        assert!(o.audio.iter().all(|c| c.kind == ChoiceKind::AudioOriginal && !c.needs_ffmpeg), "{:?}", o.audio);
        assert_eq!(o.audio.len(), 2, "each language's original, as delivered");
        assert_eq!(o.audio[0].container, "webm");
    }

    /// Where the system copies tracks and no FFmpeg runs: what it can write
    /// is offered, what it cannot is not, and there is never an MP3.
    #[test]
    fn a_system_copier_offers_exactly_what_it_can_write() {
        let with = |api| build(&ladder(), &Context { ffmpeg: false, copier: Some(Copier::android(api)), ..ctx() });
        let o = with(34);
        let of = |id: &str| o.video.iter().find(|c| c.video_format.as_deref() == Some(id)).unwrap();
        assert_eq!((of("137").audio_format.as_deref(), of("137").container.as_str()), (Some("140"), "mp4"));
        assert_eq!((of("248").audio_format.as_deref(), of("248").container.as_str()), (Some("251"), "webm"));
        assert!(o.video.iter().all(|c| !c.needs_ffmpeg && c.processing == Processing::Merge));
        assert!(o.audio.iter().all(|c| c.kind == ChoiceKind::AudioOriginal), "no MP3: {:?}", o.audio);
        assert_eq!(o.audio[0].container, "opus", "copied into its usual file");

        // Android 8: no Opus, so no VP9 with the only sound that fits it.
        let o = with(26);
        assert!(o.video.iter().all(|c| c.vcodec == Some(VideoCodec::H264)), "{:?}", o.video);
        assert_eq!(o.withheld, 2);
        assert_eq!(o.audio[0].container, "webm", "kept as delivered");
    }

    #[test]
    fn the_android_copier_follows_the_systems_own_table() {
        let k = |api, v, a| Copier::android(api).container(v, a);
        let (h264, av1, vp9) = (Some(Some(VideoCodec::H264)), Some(Some(VideoCodec::Av1)), Some(Some(VideoCodec::Vp9)));
        let (aac, opus, mp3) = (Some(Some(AudioCodec::Aac)), Some(Some(AudioCodec::Opus)), Some(Some(AudioCodec::Mp3)));
        assert_eq!(k(26, h264, aac), Some("mp4"));
        assert_eq!(k(26, h264, None), Some("mp4"));
        assert_eq!(k(26, h264, opus), None, "no Opus in its MP4");
        assert_eq!(k(26, h264, mp3), None);
        assert_eq!((k(33, av1, aac), k(34, av1, aac)), (None, Some("mp4")));
        assert_eq!((k(28, vp9, opus), k(29, vp9, opus)), (None, Some("webm")));
        assert_eq!((k(29, None, aac), k(29, None, opus), k(28, None, opus)), (Some("m4a"), Some("opus"), None));
        // Not named: the usual ones are tried.
        assert_eq!((k(26, Some(None), Some(None)), k(26, None, Some(None))), (Some("mp4"), Some("m4a")));
        assert_eq!(k(26, None, None), None);
    }

    #[test]
    fn the_recommendation_is_the_best_picture_that_plays_everywhere_when_affordable() {
        let o = build(&ladder(), &ctx());
        let rec: Vec<&Choice> = o.video.iter().filter(|c| c.recommended).collect();
        assert_eq!(rec.len(), 1);
        assert_eq!((rec[0].height, rec[0].fps, rec[0].vcodec), (Some(1080), Some(60), Some(VideoCodec::H264)));
        assert_eq!(o.video[0].label, "1080p60 · H.264 · AAC");

        // H.264 more than 30 % larger than VP9 at the top level: VP9 is recommended.
        let mut f = ladder();
        f.retain(|x| x.id != "299");
        f[0].size = Size::Exact(70_000_000);
        let o = build(&f, &ctx());
        let rec = o.video.iter().find(|c| c.recommended).unwrap();
        assert_eq!(rec.vcodec, Some(VideoCodec::Vp9));
    }

    /// Round 93 speed gap: Vimeo's player offers each height as HLS (picture
    /// and sound apart, codecs named) and as one progressive MP4 (codecs not
    /// named, no size). At the top height the one file is recommended; below
    /// it, or when it is not an MP4 with sound, nothing changes.
    #[test]
    fn one_whole_file_is_recommended_over_a_stream_of_the_same_picture() {
        let hls = |id: &str, h: u32, codec: VideoCodec| SourceFormat { delivery: Delivery::Hls, container: Some("mp4".into()), ..v(id, h, 24.0, codec, "mp4", 180_000_000) };
        let audio = SourceFormat { delivery: Delivery::Hls, container: Some("mp4".into()), ..a("hls-audio-high", AudioCodec::Aac, 128, None, "mp4") };
        let progressive = |id: &str, h: u32| SourceFormat {
            id: id.into(),
            has_video: true,
            has_audio: true,
            height: Some(h),
            fps: Some(24.0),
            container: Some("mp4".into()),
            delivery: Delivery::Direct,
            ..Default::default()
        };
        let vimeo = vec![
            hls("hls-361", 272, VideoCodec::H264),
            progressive("http-240p", 272),
            hls("hls-2638", 720, VideoCodec::H264),
            progressive("http-720p", 720),
            audio.clone(),
        ];
        let o = build(&vimeo, &ctx());
        let rec = o.video.iter().find(|c| c.recommended).unwrap();
        assert_eq!(rec.video_format.as_deref(), Some("http-720p"));
        assert_eq!(rec.processing, Processing::None);
        assert!(o.video.iter().any(|c| c.video_format.as_deref() == Some("hls-2638")), "the stream is still offered");

        // Only the stream at the top height: it stays recommended.
        let o = build(&vimeo[..3].iter().cloned().chain([audio.clone()]).collect::<Vec<_>>(), &ctx());
        assert_eq!(o.video.iter().find(|c| c.recommended).unwrap().video_format.as_deref(), Some("hls-2638"));

        // A single file without sound is not one whole file.
        let mut silent = vimeo.clone();
        silent[3].has_audio = false;
        let o = build(&silent, &ctx());
        assert_eq!(o.video.iter().find(|c| c.recommended).unwrap().video_format.as_deref(), Some("hls-2638"));

        // A named, less compatible codec still loses to H.264.
        let mut hevc = vimeo.clone();
        hevc[3].vcodec = Some(VideoCodec::Hevc);
        let o = build(&hevc, &ctx());
        assert_eq!(o.video.iter().find(|c| c.recommended).unwrap().video_format.as_deref(), Some("hls-2638"));
    }

    #[test]
    fn duplicates_collapse_but_real_differences_stay() {
        let mut f = ladder();
        // The same 720p H.264 also offered over HLS: one entry, the direct file.
        let mut dup = v("hls-720", 720, 30.0, VideoCodec::H264, "mp4", 26_000_000);
        dup.delivery = Delivery::Hls;
        f.push(dup);
        let o = build(&f, &ctx());
        let at720: Vec<&Choice> = o.video.iter().filter(|c| c.height == Some(720)).collect();
        assert_eq!(at720.len(), 2, "H.264 and VP9 stay: a real difference");
        assert!(at720.iter().any(|c| c.video_format.as_deref() == Some("136")));
        // 1080p30 and 1080p60 are different choices.
        assert_eq!(o.video.iter().filter(|c| c.height == Some(1080)).count(), 3);
    }

    #[test]
    fn audio_is_the_original_per_language_then_mp3_presets() {
        let o = build(&ladder(), &ctx());
        assert_eq!(o.languages, vec!["en".to_string(), "de".to_string()]);
        let originals: Vec<&Choice> = o.audio.iter().filter(|c| c.kind == ChoiceKind::AudioOriginal).collect();
        assert_eq!(originals.len(), 2);
        assert_eq!(originals[0].audio_format.as_deref(), Some("251"), "the best English track (Opus 160)");
        assert_eq!(originals[0].container, "opus");
        assert_eq!(originals[0].processing, Processing::Remux);
        let mp3: Vec<&Choice> = o.audio.iter().filter(|c| matches!(c.kind, ChoiceKind::AudioMp3(_))).collect();
        assert_eq!(mp3.len(), 6, "three presets per language");
        assert!(mp3.iter().all(|c| c.processing == Processing::Convert && c.container == "mp3" && matches!(c.size, Size::Estimated(_))));
        let std = mp3.iter().find(|c| c.kind == ChoiceKind::AudioMp3(Mp3Preset::Standard) && c.language.as_deref() == Some("en")).unwrap();
        assert_eq!(std.size, Size::Estimated(190_000 / 8 * 100));

        // German preferred: merges use the German track.
        let o = build(&ladder(), &Context { language: Some("de"), ..ctx() });
        assert!(o.video.iter().filter(|c| c.vcodec == Some(VideoCodec::Vp9)).all(|c| c.language.as_deref() == Some("de")));
    }

    #[test]
    fn an_mp3_original_is_not_encoded_again_and_muxed_sources_still_give_audio() {
        let f = vec![a("mp3", AudioCodec::Mp3, 320, None, "mp3")];
        let o = build(&f, &ctx());
        assert_eq!(o.audio.len(), 1);
        assert_eq!((o.audio[0].kind, o.audio[0].processing, o.audio[0].container.as_str()), (ChoiceKind::AudioOriginal, Processing::None, "mp3"));

        // A single muxed MP4: audio comes from it, by copy.
        let mut muxed = v("18", 360, 25.0, VideoCodec::H264, "mp4", 10_000_000);
        muxed.has_audio = true;
        muxed.acodec = Some(AudioCodec::Aac);
        muxed.audio_bitrate = Some(96_000);
        let o = build(&[muxed], &ctx());
        assert_eq!(o.video.len(), 1);
        assert!(o.video[0].recommended && o.video[0].processing == Processing::None);
        assert_eq!(o.audio[0].processing, Processing::Remux);
        assert_eq!(o.audio[0].size, Size::Estimated(96_000 / 8 * 100));
    }

    #[test]
    fn sizes_say_how_far_they_can_be_trusted() {
        assert_eq!(Size::Exact(1).plus(Size::Estimated(2)), Size::Estimated(3));
        assert_eq!(Size::Exact(1).plus(Size::Unknown), Size::Unknown);
        let mut f = v("x", 480, 30.0, VideoCodec::H264, "ts", 0);
        f.has_audio = true;
        f.acodec = Some(AudioCodec::Aac);
        f.size = Size::Unknown;
        f.bitrate = Some(800_000);
        let o = build(&[f.clone()], &ctx());
        assert_eq!(o.video[0].size, Size::Estimated(10_000_000));
        assert_eq!((o.video[0].container.as_str(), o.video[0].processing), ("mp4", Processing::Remux), "TS with MP4 codecs is copied into MP4");
        f.bitrate = None;
        assert_eq!(build(&[f], &ctx()).video[0].size, Size::Unknown);
    }

    #[test]
    fn codec_strings_map_to_families() {
        assert_eq!(VideoCodec::from_codec("avc1.64001F"), VideoCodec::H264);
        assert_eq!(VideoCodec::from_codec("vp09.00.40.08"), VideoCodec::Vp9);
        assert_eq!(VideoCodec::from_codec("av01.0.08M.08"), VideoCodec::Av1);
        assert_eq!(VideoCodec::from_codec("hvc1.1.6.L93.B0"), VideoCodec::Hevc);
        assert_eq!(AudioCodec::from_codec("mp4a.40.2"), AudioCodec::Aac);
        assert_eq!(AudioCodec::from_codec("mp4a.40.34"), AudioCodec::Mp3);
        assert_eq!(AudioCodec::from_codec("opus"), AudioCodec::Opus);
        assert_eq!(AudioCodec::from_codec("ec-3"), AudioCodec::Eac3);
    }
}
