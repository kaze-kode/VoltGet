// SPDX-License-Identifier: AGPL-3.0-only
//! Classifying a manifest before anything is planned.
//!
//! [`probe`] reads an HLS playlist or a DASH MPD and says, without fetching
//! anything: what it is, whether it is on demand or live, whether it is
//! encrypted and by what, which video, audio and subtitle tracks it offers,
//! and whether VoltGet can download it *today* ([`Verdict`]). The verdict is
//! not a second opinion: it is exactly what the parser and planner answer,
//! so what the user is shown and what a download does cannot disagree.
//!
//! Protection is read separately, by a lenient scan, because the parser
//! refuses a DRM playlist at its first key tag and a refusal names one
//! method, not the key systems involved. Nothing here decrypts or bypasses
//! anything: DRM and sample-level encryption are detected so they can be
//! refused clearly. Whole-segment AES-128 with an ordinary `http(s)` key URI
//! is plain HLS (RFC 8216 4.3.2.4) and is reported as such.
//!
//! The scan obeys the same [`Limits`] as the parser (size, line count) and
//! never echoes manifest text: key systems are an enum, names and languages
//! come from attributes the parser itself accepted.

use std::time::Duration;

use url::Url;

use crate::dash;
use crate::error::{malformed, MediaError};
use crate::hls::{self, Attrs, Playlist};
use crate::iso8601::parse_duration_ns;
use crate::limits::Limits;
use crate::plan::{self, Quality};
use crate::xml::{self, Node};

/// What kind of manifest it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// An HLS multivariant ("master") playlist.
    HlsMaster,
    /// An HLS media playlist.
    HlsMedia,
    /// A DASH MPD.
    Dash,
}

/// Whether the presentation is finished or still growing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presentation {
    /// Complete: HLS `EXT-X-ENDLIST` (or `PLAYLIST-TYPE:VOD`), DASH
    /// `type="static"`.
    Vod,
    /// HLS `PLAYLIST-TYPE:EVENT` without `EXT-X-ENDLIST`: segments are only
    /// appended, the beginning stays.
    Event,
    /// A sliding live window: HLS without `EXT-X-ENDLIST`, DASH
    /// `type="dynamic"`.
    Live,
    /// An HLS multivariant playlist does not say; its media playlists do.
    Unknown,
}

/// A content-protection or key system named by a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeySystem {
    /// Google Widevine.
    Widevine,
    /// Microsoft PlayReady.
    PlayReady,
    /// Apple FairPlay Streaming (`com.apple.streamingkeydelivery`, `skd:`).
    FairPlay,
    /// W3C Clear Key: keys from a license server, applied per sample.
    ClearKey,
    /// HLS `SAMPLE-AES` / `SAMPLE-AES-CTR` with no named key system.
    SampleAes,
    /// MPEG Common Encryption (`urn:mpeg:dash:mp4protection:2011`) with no
    /// key system named next to it.
    CommonEncryption,
    /// A key system this list does not name.
    Other,
}

/// How the media is protected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protection {
    /// Not encrypted.
    Clear,
    /// Whole-segment AES-128 with keys at `http(s)` URIs: ordinary HLS, which
    /// VoltGet decrypts with the key the playlist itself points to.
    Aes128,
    /// DRM or sample-level encryption. Refused, never bypassed. The systems
    /// are sorted and unique. For DASH this is reported when *any* track is
    /// protected; [`StreamReport::verdict`] says whether the tracks VoltGet
    /// would choose are.
    Drm {
        /// The key systems named.
        systems: Vec<KeySystem>,
    },
}

/// What VoltGet's planner answers for this manifest at [`Quality::Best`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// It can be planned and downloaded now.
    Downloadable,
    /// A multivariant playlist whose tracks can be chosen; the segments come
    /// with the media playlists, which are fetched next.
    NeedsMediaPlaylists,
    /// Refused, with exactly the error a download would fail with.
    Refused(MediaError),
}

/// Structural features worth knowing about, for diagnostics and the test
/// matrix. None of them is a refusal by itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Features {
    /// HLS `EXT-X-BYTERANGE`, DASH `SegmentList` media ranges.
    pub byte_ranges: bool,
    /// Fragmented MP4: HLS `EXT-X-MAP`, DASH `mp4` mime types.
    pub fmp4: bool,
    /// HLS `EXT-X-DISCONTINUITY` tags.
    pub discontinuities: u64,
    /// HLS `EXT-X-PROGRAM-DATE-TIME` (wall-clock anchors).
    pub program_date_time: bool,
    /// HLS `EXT-X-GAP` or a `GAP=YES` part (segments marked as missing;
    /// never fetched).
    pub gaps: bool,
    /// Low-latency HLS parts (`EXT-X-PART`, `EXT-X-PRELOAD-HINT`).
    pub low_latency_parts: bool,
    /// HLS `EXT-X-I-FRAME-STREAM-INF` (trick-play playlists).
    pub i_frame_playlists: bool,
    /// HLS `EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS` (carried inside the video).
    pub closed_captions: bool,
    /// HLS `EXT-X-DATERANGE` (often ad or programme markers).
    pub date_ranges: bool,
    /// DASH `Period` count (1 for HLS).
    pub periods: u32,
    /// DASH `SegmentTemplate` with `$Number$`/duration addressing.
    pub segment_template: bool,
    /// DASH `SegmentTimeline`.
    pub segment_timeline: bool,
    /// DASH `SegmentList`.
    pub segment_list: bool,
    /// DASH `SegmentBase` or a bare `BaseURL` file.
    pub segment_base: bool,
}

/// Timing of a live presentation, as declared.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveTiming {
    /// HLS `EXT-X-TARGETDURATION`.
    pub target_duration: Option<Duration>,
    /// DASH `minimumUpdatePeriod`: how often the MPD should be fetched again.
    pub minimum_update_period: Option<Duration>,
    /// DASH `timeShiftBufferDepth`: how far back the window reaches.
    pub time_shift_buffer_depth: Option<Duration>,
    /// DASH `availabilityStartTime` is present.
    pub has_availability_start_time: bool,
}

/// One video choice.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoOption {
    /// Picture height, when declared.
    pub height: Option<u32>,
    /// Picture width, when declared.
    pub width: Option<u32>,
    /// Peak bits per second.
    pub bandwidth: u64,
    /// Codec strings, comma-separated, when declared.
    pub codecs: Option<String>,
    /// Frames per second, when declared (HLS `FRAME-RATE`, DASH `frameRate`).
    pub fps: Option<f64>,
    /// DASH `Representation@id` (stable across fetches); HLS has none.
    pub id: Option<String>,
    /// HLS: [`plan::variant_mark`], to tell apart variants that declare the
    /// same height, bandwidth and codecs.
    pub mark: Option<String>,
}

/// One audio choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOption {
    /// Language tag, when declared.
    pub language: Option<String>,
    /// HLS `NAME`; DASH has none.
    pub name: Option<String>,
    /// HLS `DEFAULT=YES`.
    pub default: bool,
}

/// One subtitle choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleOption {
    /// Language tag, when declared.
    pub language: Option<String>,
    /// HLS `NAME`; DASH has none.
    pub name: Option<String>,
    /// HLS `FORCED=YES`.
    pub forced: bool,
}

/// Everything [`probe`] found.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamReport {
    /// What kind of manifest.
    pub format: Format,
    /// On demand, event or live.
    pub presentation: Presentation,
    /// Encryption.
    pub protection: Protection,
    /// Structural features.
    pub features: Features,
    /// Live timing, for [`Presentation::Live`] and [`Presentation::Event`].
    pub live: Option<LiveTiming>,
    /// Declared total duration: the sum of a media playlist's segments, or
    /// a static MPD's `mediaPresentationDuration`.
    pub duration: Option<Duration>,
    /// Video choices (HLS variants with video, DASH video representations of
    /// the first period). Empty when the manifest could not be parsed.
    pub video: Vec<VideoOption>,
    /// Audio choices (HLS audio renditions; DASH audio sets of the first
    /// period).
    pub audio: Vec<AudioOption>,
    /// Whether the planner can give the sound without the picture: a track of
    /// its own, or a variant with nothing else. A stream that carries both in
    /// one file cannot, so audio is not to be offered for it.
    pub audio_alone: bool,
    /// Subtitle choices (HLS subtitle renditions; DASH text sets of the
    /// first period).
    pub subtitles: Vec<SubtitleOption>,
    /// What the planner answers.
    pub verdict: Verdict,
}

/// A DASH `frameRate` (`25`, `30000/1001`), bounded.
fn frame_rate(v: &str) -> Option<f64> {
    let v = v.trim();
    let r = match v.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?);
            (d > 0.0).then(|| n / d)?
        }
        None => v.parse::<f64>().ok()?,
    };
    (r.is_finite() && r > 0.0 && r <= 1000.0).then_some(r)
}

/// Classifies a manifest fetched from `base_url`.
///
/// `Err` only when the text is not a manifest at all, is too large, or is
/// not well-formed enough to classify; a manifest that is readable but that
/// VoltGet will not download is `Ok` with [`Verdict::Refused`].
pub fn probe(base_url: &Url, text: &str, limits: &Limits) -> Result<StreamReport, MediaError> {
    limits.check_manifest_size(text.len())?;
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    if body.trim_start().starts_with("#EXTM3U") {
        probe_hls(base_url, text, limits)
    } else if body.chars().take(4096).collect::<String>().contains("<MPD") {
        probe_dash(base_url, text, limits)
    } else {
        Err(malformed("not an HLS playlist or DASH manifest"))
    }
}

// ── key systems ────────────────────────────────────────────────────────

const WIDEVINE: &str = "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed";
const PLAYREADY: &str = "9a04f079-9840-4286-ab92-e65be0885f95";
const FAIRPLAY: &str = "94ce86fb-07ff-4f43-adb8-93d2fa968ca2";
const CLEARKEY: &[&str] = &[
    "e2719d58-a985-b3c9-781a-b030af78d30e",
    "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b",
];

/// A DASH `ContentProtection@schemeIdUri` or HLS `KEYFORMAT`, by name.
fn key_system(id: &str) -> KeySystem {
    let id = id.trim().to_ascii_lowercase();
    let uuid = id.strip_prefix("urn:uuid:").unwrap_or(&id);
    if uuid == WIDEVINE {
        KeySystem::Widevine
    } else if uuid == PLAYREADY || id == "com.microsoft.playready" {
        KeySystem::PlayReady
    } else if uuid == FAIRPLAY || id == "com.apple.streamingkeydelivery" {
        KeySystem::FairPlay
    } else if CLEARKEY.contains(&uuid) || id == "org.w3.clearkey" {
        KeySystem::ClearKey
    } else if id == "urn:mpeg:dash:mp4protection:2011" {
        KeySystem::CommonEncryption
    } else {
        KeySystem::Other
    }
}

#[derive(Default)]
struct ProtectionScan {
    aes128: bool,
    systems: Vec<KeySystem>,
}

impl ProtectionScan {
    fn add(&mut self, system: KeySystem) {
        if !self.systems.contains(&system) {
            self.systems.push(system);
        }
    }

    /// One HLS `EXT-X-KEY` or `EXT-X-SESSION-KEY`.
    fn hls_key(&mut self, attrs: &Attrs<'_>) {
        let method = attrs.get("METHOD").unwrap_or("");
        let format = attrs.get("KEYFORMAT").filter(|f| *f != "identity");
        let uri = attrs.get("URI").unwrap_or("");
        let skd = uri.trim().to_ascii_lowercase().starts_with("skd:");
        match method {
            "NONE" | "" => {}
            "AES-128" => match (format, skd) {
                (None, false) => self.aes128 = true,
                (Some(f), _) => self.add(key_system(f)),
                (None, true) => self.add(KeySystem::FairPlay),
            },
            // SAMPLE-AES, SAMPLE-AES-CTR, SAMPLE-AES-CENC, ISO-23001-7 and
            // anything else: sample-level or licensed encryption.
            _ => match (format, skd) {
                (Some(f), _) => self.add(key_system(f)),
                (None, true) => self.add(KeySystem::FairPlay),
                (None, false) => self.add(KeySystem::SampleAes),
            },
        }
    }

    fn finish(mut self) -> Protection {
        if !self.systems.is_empty() {
            self.systems.sort();
            Protection::Drm {
                systems: self.systems,
            }
        } else if self.aes128 {
            Protection::Aes128
        } else {
            Protection::Clear
        }
    }
}

// ── HLS ────────────────────────────────────────────────────────────────

fn probe_hls(base_url: &Url, text: &str, limits: &Limits) -> Result<StreamReport, MediaError> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut features = Features {
        periods: 1,
        ..Features::default()
    };
    let mut protection = ProtectionScan::default();
    let mut master = false;
    let mut end_list = false;
    let mut playlist_type = None;
    let mut target = None;
    for (index, raw) in body.split('\n').enumerate() {
        if index >= limits.max_lines {
            return Err(crate::error::too_large(format!(
                "more than {} lines",
                limits.max_lines
            )));
        }
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        if !line.starts_with("#EXT") {
            continue;
        }
        let (tag, value) = line.split_once(':').unwrap_or((line, ""));
        match tag {
            "#EXT-X-STREAM-INF" => master = true,
            "#EXT-X-I-FRAME-STREAM-INF" => features.i_frame_playlists = true,
            "#EXT-X-ENDLIST" => end_list = true,
            "#EXT-X-PLAYLIST-TYPE" => match value.trim() {
                "VOD" => playlist_type = Some(true),
                "EVENT" => playlist_type = Some(false),
                _ => {}
            },
            "#EXT-X-TARGETDURATION" => target = value.trim().parse::<u64>().ok(),
            "#EXT-X-BYTERANGE" => features.byte_ranges = true,
            "#EXT-X-MAP" => features.fmp4 = true,
            "#EXT-X-DISCONTINUITY" => features.discontinuities += 1,
            "#EXT-X-PROGRAM-DATE-TIME" => features.program_date_time = true,
            "#EXT-X-GAP" => features.gaps = true,
            "#EXT-X-PART" | "#EXT-X-PART-INF" | "#EXT-X-PRELOAD-HINT" => {
                features.low_latency_parts = true;
                if tag == "#EXT-X-PART"
                    && Attrs::parse(value, "EXT-X-PART").is_ok_and(|a| a.get("GAP") == Some("YES"))
                {
                    features.gaps = true;
                }
            }
            "#EXT-X-DATERANGE" => features.date_ranges = true,
            "#EXT-X-MEDIA" => {
                if let Ok(a) = Attrs::parse(value, "EXT-X-MEDIA") {
                    if a.get("TYPE") == Some("CLOSED-CAPTIONS") {
                        features.closed_captions = true;
                    }
                }
            }
            "#EXT-X-KEY" | "#EXT-X-SESSION-KEY" => {
                // A list the parser would reject is the parser's to report.
                if let Ok(a) = Attrs::parse(value, "EXT-X-KEY") {
                    protection.hls_key(&a);
                }
            }
            _ => {}
        }
    }
    let presentation = if master {
        Presentation::Unknown
    } else if end_list || playlist_type == Some(true) {
        Presentation::Vod
    } else if playlist_type == Some(false) {
        Presentation::Event
    } else {
        Presentation::Live
    };
    let live = matches!(presentation, Presentation::Live | Presentation::Event).then(|| {
        LiveTiming {
            target_duration: target.map(Duration::from_secs),
            ..LiveTiming::default()
        }
    });
    let mut report = StreamReport {
        format: if master {
            Format::HlsMaster
        } else {
            Format::HlsMedia
        },
        presentation,
        protection: protection.finish(),
        features,
        live,
        duration: None,
        video: Vec::new(),
        audio: Vec::new(),
        audio_alone: false,
        subtitles: Vec::new(),
        verdict: Verdict::Downloadable,
    };
    report.verdict = match hls::parse_playlist(base_url, text, limits) {
        Err(e) => Verdict::Refused(e),
        Ok(Playlist::Master(m)) => {
            report.video = m
                .variants
                .iter()
                .filter(|v| !v.is_audio_only())
                .map(|v| VideoOption {
                    height: v.height(),
                    width: v.resolution.map(|(w, _)| w),
                    bandwidth: v.bandwidth,
                    codecs: (!v.codecs.is_empty()).then(|| v.codecs.join(",")),
                    fps: v.frame_rate.filter(|f| f.is_finite() && *f > 0.0 && *f <= 1000.0),
                    id: None,
                    mark: Some(plan::variant_mark(v)),
                })
                .collect();
            report.audio = m
                .audio_renditions
                .iter()
                .map(|r| AudioOption {
                    language: r.language.clone(),
                    name: Some(r.name.clone()),
                    default: r.default,
                })
                .collect();
            report.subtitles = m
                .subtitle_renditions
                .iter()
                .map(|s| SubtitleOption {
                    language: s.language.clone(),
                    name: Some(s.name.clone()),
                    forced: s.forced,
                })
                .collect();
            report.audio_alone = plan::select_hls(&m, Quality::Audio).is_ok();
            match plan::select_hls(&m, Quality::Best) {
                Ok(_) => Verdict::NeedsMediaPlaylists,
                Err(e) => Verdict::Refused(e),
            }
        }
        Ok(Playlist::Media(m)) => {
            let secs: f64 = m.segments.iter().map(|s| s.duration).sum();
            report.duration = Some(Duration::from_secs_f64(secs));
            match plan::plan_hls(&m, Quality::Best) {
                Ok(_) => Verdict::Downloadable,
                Err(e) => Verdict::Refused(e),
            }
        }
    };
    Ok(report)
}

// ── DASH ───────────────────────────────────────────────────────────────

/// `video`, `audio`, `text`, or `None`, from `contentType`, `mimeType` or
/// `codecs` on the set or its first representation.
fn dash_kind(set: &Node) -> Option<&'static str> {
    let first = set.child("Representation");
    let attr = |name: &str| set.attr(name).or_else(|| first.and_then(|r| r.attr(name)));
    if let Some(t) = set.attr("contentType") {
        return match t {
            "video" => Some("video"),
            "audio" => Some("audio"),
            "text" => Some("text"),
            _ => None,
        };
    }
    let mime = attr("mimeType").unwrap_or("");
    let codecs = attr("codecs").unwrap_or("").to_ascii_lowercase();
    if mime.starts_with("video/") {
        Some("video")
    } else if mime.starts_with("audio/") {
        Some("audio")
    } else if mime.starts_with("text/")
        || mime == "application/ttml+xml"
        || codecs.starts_with("stpp")
        || codecs.starts_with("wvtt")
    {
        Some("text")
    } else {
        None
    }
}

fn protection_of(node: &Node, scan: &mut ProtectionScan) {
    for cp in node.children_named("ContentProtection") {
        scan.add(key_system(cp.attr("schemeIdUri").unwrap_or("")));
    }
}

fn duration_attr(node: &Node, name: &str) -> Option<Duration> {
    node.attr(name)
        .and_then(|v| parse_duration_ns(v).ok())
        .map(Duration::from_nanos)
}

fn note_addressing(node: &Node, features: &mut Features) {
    if let Some(t) = node.child("SegmentTemplate") {
        if t.child("SegmentTimeline").is_some() {
            features.segment_timeline = true;
        } else {
            features.segment_template = true;
        }
    }
    if let Some(list) = node.child("SegmentList") {
        features.segment_list = true;
        if list
            .children_named("SegmentURL")
            .any(|s| s.attr("mediaRange").is_some())
        {
            features.byte_ranges = true;
        }
    }
    if node.child("SegmentBase").is_some() {
        features.segment_base = true;
    }
}

fn probe_dash(base_url: &Url, text: &str, limits: &Limits) -> Result<StreamReport, MediaError> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let root = xml::parse(body, limits)?;
    if root.name != "MPD" {
        return Err(malformed("root element is not MPD"));
    }
    let dynamic = root.attr("type").map(str::trim) == Some("dynamic");
    let mut features = Features::default();
    let mut scan = ProtectionScan::default();
    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    for (p, period) in root.children_named("Period").enumerate() {
        features.periods = features.periods.saturating_add(1);
        note_addressing(period, &mut features);
        for set in period.children_named("AdaptationSet") {
            protection_of(set, &mut scan);
            note_addressing(set, &mut features);
            let kind = dash_kind(set);
            let mime = set.attr("mimeType").unwrap_or("");
            if mime.ends_with("/mp4") {
                features.fmp4 = true;
            }
            for rep in set.children_named("Representation") {
                protection_of(rep, &mut scan);
                note_addressing(rep, &mut features);
                if rep.attr("mimeType").is_some_and(|m| m.ends_with("/mp4")) {
                    features.fmp4 = true;
                }
                if rep.child("SegmentTemplate").is_none()
                    && rep.child("SegmentList").is_none()
                    && rep.child("SegmentBase").is_none()
                    && set.child("SegmentTemplate").is_none()
                    && set.child("SegmentList").is_none()
                    && set.child("SegmentBase").is_none()
                    && period.child("SegmentTemplate").is_none()
                    && period.child("SegmentList").is_none()
                    && period.child("SegmentBase").is_none()
                {
                    features.segment_base = true;
                }
                if p == 0 && kind == Some("video") {
                    let num = |name: &str| {
                        rep.attr(name)
                            .or_else(|| set.attr(name))
                            .and_then(|v| v.trim().parse::<u32>().ok())
                    };
                    video.push(VideoOption {
                        height: num("height"),
                        width: num("width"),
                        bandwidth: rep
                            .attr("bandwidth")
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0),
                        codecs: rep
                            .attr("codecs")
                            .or_else(|| set.attr("codecs"))
                            .map(str::to_owned),
                        fps: rep.attr("frameRate").or_else(|| set.attr("frameRate")).and_then(frame_rate),
                        id: rep.attr("id").map(|i| i.chars().take(128).collect()),
                        mark: None,
                    });
                }
            }
            if p == 0 {
                match kind {
                    Some("audio") => audio.push(AudioOption {
                        language: set.attr("lang").map(str::to_owned),
                        name: None,
                        default: false,
                    }),
                    Some("text") => subtitles.push(SubtitleOption {
                        language: set.attr("lang").map(str::to_owned),
                        name: None,
                        forced: false,
                    }),
                    _ => {}
                }
            }
        }
    }
    let live = dynamic.then(|| LiveTiming {
        target_duration: None,
        minimum_update_period: duration_attr(&root, "minimumUpdatePeriod"),
        time_shift_buffer_depth: duration_attr(&root, "timeShiftBufferDepth"),
        has_availability_start_time: root.attr("availabilityStartTime").is_some(),
    });
    let verdict = if !dynamic && features.periods > 1 {
        // Joined period by period (ad breaks, chapters), when a stream copy
        // can join them.
        match dash::parse_mpd_periods(base_url, text, limits)
            .and_then(|p| plan::plan_dash_periods(&p, Quality::Best, &plan::TrackPreferences::default()))
        {
            Ok(_) => Verdict::Downloadable,
            Err(e) => Verdict::Refused(e),
        }
    } else {
        match dash::parse_mpd(base_url, text, limits) {
            Err(e) => Verdict::Refused(e),
            Ok(mpd) => match plan::plan_dash(&mpd, Quality::Best) {
                Ok(_) => Verdict::Downloadable,
                Err(e) => Verdict::Refused(e),
            },
        }
    };
    if features.periods > 1 {
        // Subtitles are fetched for one-period presentations only: a track
        // from the first period would cover only its part of the programme.
        subtitles.clear();
    }
    Ok(StreamReport {
        format: Format::Dash,
        presentation: if dynamic {
            Presentation::Live
        } else {
            Presentation::Vod
        },
        protection: scan.finish(),
        features,
        live,
        duration: if dynamic {
            None
        } else {
            duration_attr(&root, "mediaPresentationDuration")
        },
        video,
        audio_alone: !audio.is_empty(),
        audio,
        subtitles,
        verdict,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_is_had_alone_only_from_a_track_or_a_variant_of_its_own() {
        let base = Url::parse("https://h.example/a/master.m3u8").unwrap();
        let alone = |text: &str| probe(&base, text, &Limits::default()).unwrap().audio_alone;
        let muxed = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"avc1.4d401e,mp4a.40.2\"\nv.m3u8\n";
        assert!(!alone(muxed), "sound and picture in one file");
        assert!(alone(&format!("{muxed}#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"\na.m3u8\n")));
        let group = |uri: &str| {
            format!("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"g\",NAME=\"en\",LANGUAGE=\"en\"{uri}\n#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"g\"\nv.m3u8\n")
        };
        assert!(alone(&group(",URI=\"en.m3u8\"")));
        assert!(!alone(&group("")), "a rendition without an address is inside the variant");
        assert!(!alone("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n1.ts\n#EXT-X-ENDLIST\n"), "a media playlist says nothing about its sound");
    }

    #[test]
    fn key_systems_by_name_and_uuid() {
        assert_eq!(key_system("urn:uuid:EDEF8BA9-79D6-4ACE-A3C8-27DCD51D21ED"), KeySystem::Widevine);
        assert_eq!(key_system("urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"), KeySystem::PlayReady);
        assert_eq!(key_system("com.microsoft.playready"), KeySystem::PlayReady);
        assert_eq!(key_system("com.apple.streamingkeydelivery"), KeySystem::FairPlay);
        assert_eq!(key_system("urn:uuid:94ce86fb-07ff-4f43-adb8-93d2fa968ca2"), KeySystem::FairPlay);
        assert_eq!(key_system("urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e"), KeySystem::ClearKey);
        assert_eq!(key_system("org.w3.clearkey"), KeySystem::ClearKey);
        assert_eq!(key_system("urn:mpeg:dash:mp4protection:2011"), KeySystem::CommonEncryption);
        assert_eq!(key_system("urn:uuid:5e629af5-38da-4063-8977-97ffbd9902d4"), KeySystem::Other);
        assert_eq!(key_system(""), KeySystem::Other);
    }

    fn scan(line: &str) -> Protection {
        let mut s = ProtectionScan::default();
        s.hls_key(&Attrs::parse(line, "EXT-X-KEY").expect("valid attribute list"));
        s.finish()
    }

    #[test]
    fn hls_key_tags_classify_without_decrypting_anything() {
        assert_eq!(scan("METHOD=NONE"), Protection::Clear);
        assert_eq!(scan(r#"METHOD=AES-128,URI="k.bin""#), Protection::Aes128);
        assert_eq!(scan(r#"METHOD=AES-128,URI="k.bin",KEYFORMAT="identity""#), Protection::Aes128);
        let drm = |systems: &[KeySystem]| Protection::Drm { systems: systems.to_vec() };
        assert_eq!(scan(r#"METHOD=SAMPLE-AES,URI="k""#), drm(&[KeySystem::SampleAes]));
        assert_eq!(
            scan(r#"METHOD=SAMPLE-AES,URI="skd://abc",KEYFORMAT="com.apple.streamingkeydelivery",KEYFORMATVERSIONS="1""#),
            drm(&[KeySystem::FairPlay])
        );
        assert_eq!(scan(r#"METHOD=AES-128,URI="skd://abc""#), drm(&[KeySystem::FairPlay]));
        assert_eq!(
            scan(r#"METHOD=SAMPLE-AES-CTR,URI="data:text/plain;base64,AAAA",KEYFORMAT="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed""#),
            drm(&[KeySystem::Widevine])
        );
        assert_eq!(
            scan(r#"METHOD=AES-128,URI="k",KEYFORMAT="com.microsoft.playready""#),
            drm(&[KeySystem::PlayReady])
        );
    }
}
