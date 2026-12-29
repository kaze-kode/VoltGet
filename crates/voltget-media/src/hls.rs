// SPDX-License-Identifier: AGPL-3.0-only
//! HLS playlists (RFC 8216): parsing and AES-128 segment decryption.
//!
//! [`parse_playlist`] turns a playlist into either a [`MasterPlaylist`]
//! (variant streams and audio renditions) or a [`MediaPlaylist`] (segments).
//! Planning lives in [`crate::plan`]. Anything that would lead to output we
//! cannot actually decrypt or play (SAMPLE-AES, non-identity key formats) is
//! refused here with [`MediaError::Unsupported`] rather than skipped.

use aes::Aes128;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use url::Url;

use crate::error::{malformed, safe_token, too_large, unsupported, MediaError};
use crate::limits::Limits;
use crate::urls;

/// An inclusive byte range: `(first byte, last byte)`.
pub type ByteRange = (u64, u64);

/// A parsed HLS playlist.
#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    /// A multivariant ("master") playlist.
    Master(MasterPlaylist),
    /// A media playlist listing segments.
    Media(MediaPlaylist),
}

/// A multivariant playlist. It lists streams but no segments, so planning a
/// download from one needs the chosen media playlists fetched first; see
/// [`crate::plan::select_hls`].
#[derive(Debug, Clone, PartialEq)]
pub struct MasterPlaylist {
    /// `EXT-X-STREAM-INF` entries, in playlist order.
    pub variants: Vec<Variant>,
    /// `EXT-X-MEDIA` entries with `TYPE=AUDIO`, in playlist order.
    pub audio_renditions: Vec<AudioRendition>,
    /// `EXT-X-MEDIA` entries with `TYPE=SUBTITLES` that name a usable URI, in
    /// playlist order. Recorded, never required: an entry without a `URI`, or
    /// whose `URI` the URL policy refuses, is left out rather than failing a
    /// playlist whose video and audio are fine. At most
    /// [`Limits::max_renditions`] are kept.
    pub subtitle_renditions: Vec<SubtitleRendition>,
}

/// One variant stream (`EXT-X-STREAM-INF`).
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    /// Media playlist URL, resolved against the master playlist.
    pub uri: Url,
    /// Peak bits per second.
    pub bandwidth: u64,
    /// `(width, height)` in pixels.
    pub resolution: Option<(u32, u32)>,
    /// RFC 6381 codec strings, e.g. `avc1.640028`, `mp4a.40.2`.
    pub codecs: Vec<String>,
    /// Maximum frame rate.
    pub frame_rate: Option<f64>,
    /// `AUDIO` group id referencing [`AudioRendition::group_id`].
    pub audio_group: Option<String>,
    /// `SUBTITLES` group id referencing [`SubtitleRendition::group_id`].
    pub subtitle_group: Option<String>,
}

impl Variant {
    /// Picture height, if the playlist declared a resolution.
    pub fn height(&self) -> Option<u32> {
        self.resolution.map(|(_, h)| h)
    }

    /// True when `CODECS` is present and every codec in it is an audio codec.
    /// Without `CODECS` we cannot know, so the answer is false.
    pub fn is_audio_only(&self) -> bool {
        !self.codecs.is_empty() && self.codecs.iter().all(|c| is_audio_codec(c))
    }
}

/// Whether an RFC 6381 codec string names an audio codec.
pub(crate) fn is_audio_codec(codec: &str) -> bool {
    let fourcc = codec
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        fourcc.as_str(),
        "mp4a"
            | "ac-3"
            | "ec-3"
            | "ac-4"
            | "opus"
            | "flac"
            | "alac"
            | "mp3"
            | "vorbis"
            | "dtsc"
            | "dtse"
            | "dtsh"
            | "dtsl"
            | "dtsx"
            | "mha1"
            | "mhm1"
    )
}

/// An alternative audio rendition (`EXT-X-MEDIA:TYPE=AUDIO`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioRendition {
    /// `GROUP-ID`.
    pub group_id: String,
    /// `NAME`.
    pub name: String,
    /// `LANGUAGE`.
    pub language: Option<String>,
    /// `DEFAULT=YES`.
    pub default: bool,
    /// Media playlist URL. `None` means the audio is carried inside the
    /// variant streams that reference this group.
    pub uri: Option<Url>,
}

/// A subtitle rendition (`EXT-X-MEDIA:TYPE=SUBTITLES`). Its media playlist
/// lists WebVTT segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleRendition {
    /// `GROUP-ID`.
    pub group_id: String,
    /// `NAME`.
    pub name: String,
    /// `LANGUAGE`.
    pub language: Option<String>,
    /// `DEFAULT=YES`.
    pub default: bool,
    /// `FORCED=YES`: only the parts a viewer needs (signs, foreign dialogue).
    pub forced: bool,
    /// Media playlist URL, resolved and policy-checked.
    pub uri: Url,
}

/// `EXT-X-PLAYLIST-TYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistType {
    /// `VOD`: the playlist never changes.
    Vod,
    /// `EVENT`: segments are only ever appended until `EXT-X-ENDLIST`.
    Event,
}

/// A media playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    /// `EXT-X-TARGETDURATION`, seconds.
    pub target_duration: u64,
    /// `EXT-X-MEDIA-SEQUENCE` (sequence number of the first segment).
    pub media_sequence: u64,
    /// `EXT-X-ENDLIST` was present. Without it the playlist is live and the
    /// planner refuses it.
    pub end_list: bool,
    /// `EXT-X-PLAYLIST-TYPE`, when present and recognised.
    pub playlist_type: Option<PlaylistType>,
    /// `EXT-X-DISCONTINUITY-SEQUENCE` (0 when absent): how many
    /// discontinuities a live window has already slid past.
    pub discontinuity_sequence: u64,
    /// Segments in order.
    pub segments: Vec<Segment>,
}

/// One media segment.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Resolved segment URL.
    pub uri: Url,
    /// `EXTINF` duration, seconds.
    pub duration: f64,
    /// `EXT-X-BYTERANGE`, with implicit offsets already resolved.
    pub byte_range: Option<ByteRange>,
    /// Media sequence number.
    pub sequence: u64,
    /// Encryption in effect for this segment.
    pub key: SegmentKey,
    /// Media initialization section (`EXT-X-MAP`) in effect.
    pub map: Option<InitMap>,
    /// `EXT-X-DISCONTINUITY` before it: its timestamps, and possibly its
    /// encoding, do not continue the previous segment's (an inserted clip,
    /// an advert). Joined byte for byte with the one before, the two would
    /// form a stream whose clock jumps back.
    pub discontinuity: bool,
    /// Discontinuity sequence number (RFC 8216 6.2.2): the playlist's
    /// `EXT-X-DISCONTINUITY-SEQUENCE`, plus one for every
    /// `EXT-X-DISCONTINUITY` up to and including the one before this segment.
    /// Unlike [`Segment::discontinuity`] it counts a tag before the first
    /// segment, so two refreshes of a live window agree on it: two segments
    /// with different numbers do not continue each other.
    pub discontinuity_sequence: u64,
    /// The server says this segment is missing: an `EXT-X-GAP` tag before
    /// it, or an `EXT-X-PART` with `GAP=YES` among its parts. It is never
    /// fetched; its time is simply absent from the output (the next
    /// segment's timestamps carry on from where they really are).
    pub gap: bool,
}

impl Segment {
    /// The AES-128 IV for this segment: the explicit `IV` attribute, else the
    /// media sequence number as a big-endian 128-bit integer (RFC 8216
    /// §5.2). `None` for unencrypted segments.
    pub fn iv(&self) -> Option<[u8; 16]> {
        match &self.key {
            SegmentKey::None => None,
            SegmentKey::Aes128 { iv, .. } => {
                Some(iv.unwrap_or_else(|| iv_from_sequence(self.sequence)))
            }
        }
    }
}

/// The IV implied by a media sequence number.
pub fn iv_from_sequence(sequence: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&sequence.to_be_bytes());
    iv
}

/// Encryption applying to a segment or initialization section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentKey {
    /// Not encrypted.
    None,
    /// Whole-segment AES-128-CBC with PKCS#7 padding.
    Aes128 {
        /// Where to fetch the 16-byte key.
        key_uri: Url,
        /// Explicit IV, if the playlist gave one.
        iv: Option<[u8; 16]>,
    },
}

/// A media initialization section (`EXT-X-MAP`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitMap {
    /// Resolved URL.
    pub uri: Url,
    /// Optional byte range.
    pub byte_range: Option<ByteRange>,
    /// Encryption in effect where the tag appeared. When AES-128, the IV is
    /// always explicit (RFC 8216 requires it; the parser enforces it).
    pub key: SegmentKey,
}

/// Parses an HLS playlist fetched from `base_url`.
///
/// Tolerates a UTF-8 BOM, CRLF line endings, blank lines, comments and
/// unknown tags. The first line must be `#EXTM3U`.
pub fn parse_playlist(base_url: &Url, text: &str, limits: &Limits) -> Result<Playlist, MediaError> {
    limits.check_manifest_size(text.len())?;
    urls::check(base_url, limits)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parser = Parser::new(base_url, limits);
    for (index, raw) in text.split('\n').enumerate() {
        if index >= limits.max_lines {
            return Err(too_large(format!("more than {} lines", limits.max_lines)));
        }
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        if index == 0 {
            if line != "#EXTM3U" {
                return Err(malformed("first line is not #EXTM3U"));
            }
            continue;
        }
        parser.line(line, index + 1)?;
    }
    parser.finish()
}

struct Parser<'a> {
    base: &'a Url,
    limits: &'a Limits,
    max_duration_secs: f64,
    variants: Vec<Variant>,
    renditions: Vec<AudioRendition>,
    subtitles: Vec<SubtitleRendition>,
    saw_stream_inf: bool,
    pending_variant: Option<PendingVariant>,
    pending_inf: Option<f64>,
    pending_range: Option<(u64, Option<u64>)>,
    pending_discontinuity: bool,
    /// `EXT-X-GAP`, or a `GAP=YES` part, seen since the last segment.
    pending_gap: bool,
    /// URL and exclusive end offset of the previous segment's sub-range, for
    /// `EXT-X-BYTERANGE` without an explicit offset.
    previous_range: Option<(Url, u64)>,
    key: SegmentKey,
    map: Option<InitMap>,
    target_duration: Option<u64>,
    media_sequence: u64,
    end_list: bool,
    playlist_type: Option<PlaylistType>,
    discontinuity_sequence: u64,
    /// Discontinuity tags seen so far, for [`Segment::discontinuity_sequence`].
    discontinuities_seen: u64,
    segments: Vec<Segment>,
    total_duration: f64,
    /// Resolved URL bytes the segments hold so far, with their key and init
    /// copies ([`Limits::max_playlist_url_bytes`]).
    url_bytes: usize,
}

struct PendingVariant {
    bandwidth: u64,
    resolution: Option<(u32, u32)>,
    codecs: Vec<String>,
    frame_rate: Option<f64>,
    audio_group: Option<String>,
    subtitle_group: Option<String>,
}

impl<'a> Parser<'a> {
    fn new(base: &'a Url, limits: &'a Limits) -> Self {
        Parser {
            base,
            limits,
            max_duration_secs: limits.max_total_duration.as_secs_f64(),
            variants: Vec::new(),
            renditions: Vec::new(),
            subtitles: Vec::new(),
            saw_stream_inf: false,
            pending_variant: None,
            pending_inf: None,
            pending_range: None,
            pending_discontinuity: false,
            pending_gap: false,
            previous_range: None,
            key: SegmentKey::None,
            map: None,
            target_duration: None,
            media_sequence: 0,
            end_list: false,
            playlist_type: None,
            discontinuity_sequence: 0,
            discontinuities_seen: 0,
            segments: Vec::new(),
            total_duration: 0.0,
            url_bytes: 0,
        }
    }

    fn line(&mut self, line: &str, number: usize) -> Result<(), MediaError> {
        if line.is_empty() {
            return Ok(());
        }
        if !line.starts_with('#') {
            return self.uri_line(line, number);
        }
        if !line.starts_with("#EXT") {
            return Ok(()); // comment
        }
        let (tag, value) = match line.split_once(':') {
            Some((t, v)) => (t, v),
            None => (line, ""),
        };
        match tag {
            "#EXT-X-STREAM-INF" => self.stream_inf(value, number),
            "#EXT-X-MEDIA" => self.media(value),
            "#EXTINF" => self.extinf(value, number),
            "#EXT-X-TARGETDURATION" => {
                self.target_duration = Some(parse_u64(value, "EXT-X-TARGETDURATION")?);
                Ok(())
            }
            "#EXT-X-MEDIA-SEQUENCE" => {
                if !self.segments.is_empty() || self.pending_inf.is_some() {
                    return Err(malformed(format!(
                        "line {number}: EXT-X-MEDIA-SEQUENCE after the first segment"
                    )));
                }
                self.media_sequence = parse_u64(value, "EXT-X-MEDIA-SEQUENCE")?;
                Ok(())
            }
            "#EXT-X-ENDLIST" => {
                self.end_list = true;
                Ok(())
            }
            "#EXT-X-BYTERANGE" => {
                self.pending_range = Some(parse_range_spec(value, "EXT-X-BYTERANGE")?);
                Ok(())
            }
            "#EXT-X-GAP" => {
                self.pending_gap = true;
                Ok(())
            }
            "#EXT-X-PART" => {
                // Parts are never fetched (only whole segments are), but a
                // missing part means its parent segment is incomplete. A part
                // list the parser cannot read is ignored, as the tag was.
                if let Ok(attrs) = Attrs::parse(value, "EXT-X-PART") {
                    if attrs.get("GAP") == Some("YES") {
                        self.pending_gap = true;
                    }
                }
                Ok(())
            }
            "#EXT-X-DISCONTINUITY" => {
                // Two tags in a row are still one boundary.
                if !self.pending_discontinuity {
                    self.discontinuities_seen = self.discontinuities_seen.saturating_add(1);
                }
                self.pending_discontinuity = true;
                Ok(())
            }
            "#EXT-X-DISCONTINUITY-SEQUENCE" => {
                if !self.segments.is_empty() || self.pending_inf.is_some() {
                    return Err(malformed(format!(
                        "line {number}: EXT-X-DISCONTINUITY-SEQUENCE after the first segment"
                    )));
                }
                self.discontinuity_sequence = parse_u64(value, "EXT-X-DISCONTINUITY-SEQUENCE")?;
                Ok(())
            }
            "#EXT-X-PLAYLIST-TYPE" => {
                // An unknown value is ignored, as an unknown tag would be.
                self.playlist_type = match value.trim() {
                    "VOD" => Some(PlaylistType::Vod),
                    "EVENT" => Some(PlaylistType::Event),
                    _ => self.playlist_type,
                };
                Ok(())
            }
            "#EXT-X-KEY" => self.ext_key(value),
            "#EXT-X-MAP" => self.ext_map(value),
            _ => Ok(()), // unknown or irrelevant tag
        }
    }

    fn stream_inf(&mut self, value: &str, number: usize) -> Result<(), MediaError> {
        if self.pending_variant.is_some() {
            return Err(malformed(format!(
                "line {number}: EXT-X-STREAM-INF without a URI"
            )));
        }
        if self.variants.len() >= self.limits.max_variants {
            return Err(too_large(format!(
                "more than {} variants",
                self.limits.max_variants
            )));
        }
        let attrs = Attrs::parse(value, "EXT-X-STREAM-INF")?;
        let bandwidth = parse_u64(
            attrs
                .get("BANDWIDTH")
                .ok_or_else(|| malformed("EXT-X-STREAM-INF without BANDWIDTH"))?,
            "BANDWIDTH",
        )?;
        let resolution = attrs.get("RESOLUTION").map(parse_resolution).transpose()?;
        let codecs = attrs
            .get("CODECS")
            .map(|c| {
                c.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let frame_rate = attrs
            .get("FRAME-RATE")
            .map(|v| parse_decimal(v, "FRAME-RATE"))
            .transpose()?;
        self.saw_stream_inf = true;
        self.pending_variant = Some(PendingVariant {
            bandwidth,
            resolution,
            codecs,
            frame_rate,
            audio_group: attrs.get("AUDIO").map(str::to_owned),
            subtitle_group: attrs.get("SUBTITLES").map(str::to_owned),
        });
        Ok(())
    }

    fn media(&mut self, value: &str) -> Result<(), MediaError> {
        let attrs = Attrs::parse(value, "EXT-X-MEDIA")?;
        if attrs.get("TYPE") == Some("SUBTITLES") {
            self.subtitle(&attrs);
            return Ok(());
        }
        if attrs.get("TYPE") != Some("AUDIO") {
            return Ok(());
        }
        if self.renditions.len() >= self.limits.max_renditions {
            return Err(too_large(format!(
                "more than {} audio renditions",
                self.limits.max_renditions
            )));
        }
        let group_id = attrs
            .get("GROUP-ID")
            .ok_or_else(|| malformed("EXT-X-MEDIA without GROUP-ID"))?;
        let name = attrs
            .get("NAME")
            .ok_or_else(|| malformed("EXT-X-MEDIA without NAME"))?;
        let uri = attrs
            .get("URI")
            .map(|u| urls::resolve(self.base, u, self.limits))
            .transpose()?;
        self.renditions.push(AudioRendition {
            group_id: group_id.to_owned(),
            name: name.to_owned(),
            language: attrs.get("LANGUAGE").map(str::to_owned),
            default: attrs.get("DEFAULT") == Some("YES"),
            uri,
        });
        Ok(())
    }

    /// Records a subtitle rendition when it is complete and its URI passes
    /// the policy. Never an error: before subtitles were read at all, such a
    /// playlist downloaded its video and audio, and it still must.
    fn subtitle(&mut self, attrs: &Attrs<'_>) {
        if self.subtitles.len() >= self.limits.max_renditions {
            return;
        }
        let (Some(group_id), Some(name), Some(uri)) =
            (attrs.get("GROUP-ID"), attrs.get("NAME"), attrs.get("URI"))
        else {
            return;
        };
        let Ok(uri) = urls::resolve(self.base, uri, self.limits) else {
            return;
        };
        self.subtitles.push(SubtitleRendition {
            group_id: group_id.to_owned(),
            name: name.to_owned(),
            language: attrs.get("LANGUAGE").map(str::to_owned),
            default: attrs.get("DEFAULT") == Some("YES"),
            forced: attrs.get("FORCED") == Some("YES"),
            uri,
        });
    }

    fn extinf(&mut self, value: &str, number: usize) -> Result<(), MediaError> {
        if self.pending_inf.is_some() {
            return Err(malformed(format!("line {number}: EXTINF without a URI")));
        }
        let duration_text = value.split_once(',').map_or(value, |(d, _)| d).trim();
        let duration = parse_decimal(duration_text, "EXTINF")?;
        self.total_duration += duration;
        if self.total_duration > self.max_duration_secs {
            return Err(too_large(format!(
                "total duration exceeds {} seconds",
                self.limits.max_total_duration.as_secs()
            )));
        }
        self.pending_inf = Some(duration);
        Ok(())
    }

    fn ext_key(&mut self, value: &str) -> Result<(), MediaError> {
        let attrs = Attrs::parse(value, "EXT-X-KEY")?;
        let method = attrs
            .get("METHOD")
            .ok_or_else(|| malformed("EXT-X-KEY without METHOD"))?;
        match method {
            "NONE" => {
                self.key = SegmentKey::None;
                Ok(())
            }
            "AES-128" => {
                if let Some(format) = attrs.get("KEYFORMAT") {
                    if format != "identity" {
                        return Err(unsupported(format!(
                            "KEYFORMAT {}",
                            safe_token(format, "(non-identity)")
                        )));
                    }
                }
                let uri = attrs
                    .get("URI")
                    .ok_or_else(|| malformed("AES-128 EXT-X-KEY without URI"))?;
                // A key behind `skd:` comes from a FairPlay license exchange,
                // not a fetch: DRM, refused as such rather than as an odd URL.
                if uri
                    .trim_start()
                    .get(..4)
                    .is_some_and(|s| s.eq_ignore_ascii_case("skd:"))
                {
                    return Err(unsupported("FairPlay DRM key (skd:)"));
                }
                let key_uri = urls::resolve(self.base, uri, self.limits)?;
                let iv = attrs.get("IV").map(parse_iv).transpose()?;
                self.key = SegmentKey::Aes128 { key_uri, iv };
                Ok(())
            }
            other => Err(unsupported(
                safe_token(other, "encryption method").to_owned(),
            )),
        }
    }

    fn ext_map(&mut self, value: &str) -> Result<(), MediaError> {
        let attrs = Attrs::parse(value, "EXT-X-MAP")?;
        let uri = attrs
            .get("URI")
            .ok_or_else(|| malformed("EXT-X-MAP without URI"))?;
        let uri = urls::resolve(self.base, uri, self.limits)?;
        let byte_range = match attrs.get("BYTERANGE") {
            Some(spec) => match parse_range_spec(spec, "EXT-X-MAP BYTERANGE")? {
                (len, Some(offset)) => Some(to_inclusive(offset, len)?),
                (_, None) => return Err(malformed("EXT-X-MAP BYTERANGE requires an offset")),
            },
            None => None,
        };
        if let SegmentKey::Aes128 { iv: None, .. } = self.key {
            return Err(malformed(
                "an AES-128 encrypted EXT-X-MAP requires an explicit IV",
            ));
        }
        self.map = Some(InitMap {
            uri,
            byte_range,
            key: self.key.clone(),
        });
        Ok(())
    }

    fn uri_line(&mut self, line: &str, number: usize) -> Result<(), MediaError> {
        if let Some(v) = self.pending_variant.take() {
            let uri = urls::resolve(self.base, line, self.limits)?;
            self.variants.push(Variant {
                uri,
                bandwidth: v.bandwidth,
                resolution: v.resolution,
                codecs: v.codecs,
                frame_rate: v.frame_rate,
                audio_group: v.audio_group,
                subtitle_group: v.subtitle_group,
            });
            return Ok(());
        }
        let Some(duration) = self.pending_inf.take() else {
            return Err(malformed(format!(
                "line {number}: URI without EXTINF or EXT-X-STREAM-INF"
            )));
        };
        let count = self.segments.len() as u64;
        if count >= self.limits.max_segments_per_track {
            return Err(too_large(format!(
                "more than {} segments",
                self.limits.max_segments_per_track
            )));
        }
        let uri = urls::resolve(self.base, line, self.limits)?;
        let byte_range = match self.pending_range.take() {
            None => None,
            Some((len, offset)) => {
                let start = match offset {
                    Some(o) => o,
                    None => match &self.previous_range {
                        Some((prev_uri, end)) if *prev_uri == uri => *end,
                        _ => {
                            return Err(malformed(format!(
                                "line {number}: EXT-X-BYTERANGE without offset must follow a sub-range of the same resource"
                            )))
                        }
                    },
                };
                Some(to_inclusive(start, len)?)
            }
        };
        self.previous_range = byte_range.map(|(_, last)| (uri.clone(), last + 1));
        let sequence = self
            .media_sequence
            .checked_add(count)
            .ok_or_else(|| malformed("media sequence number overflow"))?;
        // Each segment holds its URL and copies of the key and init URLs in
        // effect: bound their sum, not only each one's length.
        let key_len = match &self.key {
            SegmentKey::Aes128 { key_uri, .. } => key_uri.as_str().len(),
            SegmentKey::None => 0,
        };
        let map_len = self.map.as_ref().map_or(0, |m| {
            m.uri.as_str().len()
                + match &m.key {
                    SegmentKey::Aes128 { key_uri, .. } => key_uri.as_str().len(),
                    SegmentKey::None => 0,
                }
        });
        self.url_bytes = self
            .url_bytes
            .saturating_add(uri.as_str().len() + key_len + map_len);
        if self.url_bytes > self.limits.max_playlist_url_bytes {
            return Err(too_large(format!(
                "the playlist's segment URLs come to more than {} bytes",
                self.limits.max_playlist_url_bytes
            )));
        }
        self.segments.push(Segment {
            uri,
            duration,
            byte_range,
            sequence,
            key: self.key.clone(),
            map: self.map.clone(),
            // One before the first segment changes nothing.
            discontinuity: std::mem::take(&mut self.pending_discontinuity) && count > 0,
            discontinuity_sequence: self
                .discontinuity_sequence
                .saturating_add(self.discontinuities_seen),
            gap: std::mem::take(&mut self.pending_gap),
        });
        Ok(())
    }

    fn finish(self) -> Result<Playlist, MediaError> {
        if self.pending_variant.is_some() {
            return Err(malformed(
                "EXT-X-STREAM-INF at end of playlist without a URI",
            ));
        }
        if self.pending_inf.is_some() {
            return Err(malformed("EXTINF at end of playlist without a URI"));
        }
        if self.saw_stream_inf {
            if !self.segments.is_empty() {
                return Err(malformed(
                    "playlist mixes variant streams and media segments",
                ));
            }
            return Ok(Playlist::Master(MasterPlaylist {
                variants: self.variants,
                audio_renditions: self.renditions,
                subtitle_renditions: self.subtitles,
            }));
        }
        let target_duration = self
            .target_duration
            .ok_or_else(|| malformed("media playlist without EXT-X-TARGETDURATION"))?;
        Ok(Playlist::Media(MediaPlaylist {
            target_duration,
            media_sequence: self.media_sequence,
            end_list: self.end_list,
            playlist_type: self.playlist_type,
            discontinuity_sequence: self.discontinuity_sequence,
            segments: self.segments,
        }))
    }
}

/// Decrypts one AES-128-CBC segment and removes its PKCS#7 padding.
pub fn decrypt_aes128(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, MediaError> {
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(MediaError::Decrypt(
            "ciphertext length is not a positive multiple of 16",
        ));
    }
    cbc::Decryptor::<Aes128>::new(key.into(), iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|_| MediaError::Decrypt("invalid PKCS#7 padding"))
}

/// Checks that a fetched key body is exactly 16 bytes, as RFC 8216 requires.
pub fn key_from_bytes(body: &[u8]) -> Result<[u8; 16], MediaError> {
    <[u8; 16]>::try_from(body).map_err(|_| MediaError::Decrypt("AES-128 key is not 16 bytes"))
}

/// Most attributes accepted on one tag. Real tags have about a dozen; the cap
/// keeps the duplicate check from going quadratic on a hostile line.
const MAX_ATTRIBUTES: usize = 64;

/// An RFC 8216 §4.2 attribute list.
#[derive(Debug)]
pub(crate) struct Attrs<'a> {
    items: Vec<(&'a str, &'a str)>,
}

impl<'a> Attrs<'a> {
    pub(crate) fn parse(s: &'a str, tag: &'static str) -> Result<Self, MediaError> {
        let bad = || malformed(format!("invalid attribute list in {tag}"));
        let bytes = s.as_bytes();
        let len = bytes.len();
        let mut items: Vec<(&str, &str)> = Vec::new();
        let mut i = 0;
        let skip_spaces = |mut i: usize| {
            while i < len && bytes[i] == b' ' {
                i += 1;
            }
            i
        };
        loop {
            i = skip_spaces(i);
            if i == len {
                break;
            }
            let key_start = i;
            while i < len && bytes[i] != b'=' && bytes[i] != b',' {
                i += 1;
            }
            if i == len || bytes[i] != b'=' {
                return Err(bad());
            }
            let key = s[key_start..i].trim();
            if key.is_empty() {
                return Err(bad());
            }
            i += 1;
            let value = if i < len && bytes[i] == b'"' {
                let start = i + 1;
                let end = s[start..].find('"').map(|p| start + p).ok_or_else(bad)?;
                i = end + 1;
                &s[start..end]
            } else {
                let start = i;
                while i < len && bytes[i] != b',' {
                    i += 1;
                }
                s[start..i].trim()
            };
            if items.len() >= MAX_ATTRIBUTES {
                return Err(too_large(format!("too many attributes in {tag}")));
            }
            if items.iter().any(|(k, _)| *k == key) {
                return Err(malformed(format!("duplicate attribute in {tag}")));
            }
            items.push((key, value));
            i = skip_spaces(i);
            if i == len {
                break;
            }
            if bytes[i] != b',' {
                return Err(bad());
            }
            i += 1;
        }
        Ok(Attrs { items })
    }

    pub(crate) fn get(&self, key: &str) -> Option<&'a str> {
        self.items.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }
}

fn parse_u64(s: &str, what: &str) -> Result<u64, MediaError> {
    let s = s.trim();
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(malformed(format!("invalid integer in {what}")));
    }
    s.parse()
        .map_err(|_| malformed(format!("integer out of range in {what}")))
}

/// Parses a plain decimal (`10`, `9.009`). `str::parse::<f64>` alone would
/// also accept `inf`, `NaN` and exponents, none of which belong here.
fn parse_decimal(s: &str, what: &str) -> Result<f64, MediaError> {
    let bad = || malformed(format!("invalid decimal in {what}"));
    let s = s.trim();
    let mut dots = 0;
    if s.is_empty() || s.len() > 32 || s.starts_with('.') || s.ends_with('.') {
        return Err(bad());
    }
    for b in s.bytes() {
        match b {
            b'0'..=b'9' => {}
            b'.' => dots += 1,
            _ => return Err(bad()),
        }
    }
    if dots > 1 {
        return Err(bad());
    }
    s.parse::<f64>().map_err(|_| bad())
}

fn parse_resolution(s: &str) -> Result<(u32, u32), MediaError> {
    let bad = || malformed("invalid RESOLUTION");
    let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let w = parse_u64(w, "RESOLUTION")?;
    let h = parse_u64(h, "RESOLUTION")?;
    Ok((
        u32::try_from(w).map_err(|_| bad())?,
        u32::try_from(h).map_err(|_| bad())?,
    ))
}

/// Parses `0x` followed by up to 32 hex digits, left-padding shorter values
/// (the IV is a 128-bit big-endian number).
fn parse_iv(s: &str) -> Result<[u8; 16], MediaError> {
    let bad = || malformed("invalid IV in EXT-X-KEY");
    let hex = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .ok_or_else(bad)?;
    if hex.is_empty() || hex.len() > 32 {
        return Err(bad());
    }
    let mut iv = [0u8; 16];
    let digits: Vec<u8> = hex
        .bytes()
        .map(|b| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        })
        .collect::<Option<_>>()
        .ok_or_else(bad)?;
    // Fill nibbles from the least significant end.
    for (n, digit) in digits.iter().rev().enumerate() {
        let byte = 15 - n / 2;
        iv[byte] |= if n % 2 == 0 { *digit } else { *digit << 4 };
    }
    Ok(iv)
}

/// Parses `<length>[@<offset>]`.
fn parse_range_spec(s: &str, what: &str) -> Result<(u64, Option<u64>), MediaError> {
    let s = s.trim();
    match s.split_once('@') {
        Some((len, offset)) => Ok((parse_u64(len, what)?, Some(parse_u64(offset, what)?))),
        None => Ok((parse_u64(s, what)?, None)),
    }
}

fn to_inclusive(start: u64, len: u64) -> Result<ByteRange, MediaError> {
    if len == 0 {
        return Err(malformed("zero-length byte range"));
    }
    let last = start
        .checked_add(len - 1)
        .filter(|last| *last < u64::MAX)
        .ok_or_else(|| malformed("byte range overflows"))?;
    Ok((start, last))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribute_lists() {
        let a = Attrs::parse(
            r#"BANDWIDTH=1280000,CODECS="avc1.4d401f,mp4a.40.2", RESOLUTION=640x360"#,
            "T",
        )
        .expect("valid");
        assert_eq!(a.get("BANDWIDTH"), Some("1280000"));
        assert_eq!(a.get("CODECS"), Some("avc1.4d401f,mp4a.40.2"));
        assert_eq!(a.get("RESOLUTION"), Some("640x360"));
        assert_eq!(a.get("MISSING"), None);
        assert!(Attrs::parse(r#"URI="unterminated"#, "T").is_err());
        assert!(Attrs::parse("A=1,A=2", "T").is_err());
        assert!(Attrs::parse("NOVALUE", "T").is_err());
        assert!(Attrs::parse(r#"A="x"B=1"#, "T").is_err());
        let many: Vec<String> = (0..100).map(|i| format!("K{i}=1")).collect();
        assert!(matches!(
            Attrs::parse(&many.join(","), "T"),
            Err(MediaError::TooLarge(_))
        ));
    }

    #[test]
    fn decimals_reject_non_numbers() {
        assert_eq!(parse_decimal("9.009", "x"), Ok(9.009));
        assert_eq!(parse_decimal("10", "x"), Ok(10.0));
        for s in ["inf", "NaN", "1e3", "-1", "", ".5", "5.", "1.2.3", "+1"] {
            assert!(parse_decimal(s, "x").is_err(), "{s}");
        }
    }

    #[test]
    fn iv_parsing_pads_and_validates() {
        let iv = parse_iv("0x000102030405060708090A0B0C0D0E0F").expect("valid");
        assert_eq!(iv, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let short = parse_iv("0x1ff").expect("valid");
        assert_eq!(short[14..], [0x01, 0xff]);
        assert_eq!(short[..14], [0u8; 14]);
        assert!(parse_iv("000102").is_err());
        assert!(parse_iv("0x").is_err());
        assert!(parse_iv("0xZZ").is_err());
        assert!(parse_iv(&format!("0x{}", "0".repeat(33))).is_err());
    }

    #[test]
    fn iv_from_sequence_is_big_endian_low_bytes() {
        let iv = iv_from_sequence(0x0102_0304_0506_0708);
        assert_eq!(iv, [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn byte_range_arithmetic() {
        assert_eq!(to_inclusive(10, 5), Ok((10, 14)));
        assert!(to_inclusive(0, 0).is_err());
        assert!(to_inclusive(u64::MAX, 2).is_err());
        // The exclusive end (last + 1) must stay representable for offset continuation.
        assert!(to_inclusive(u64::MAX, 1).is_err());
        assert_eq!(
            to_inclusive(u64::MAX - 1, 1),
            Ok((u64::MAX - 1, u64::MAX - 1))
        );
        assert_eq!(parse_range_spec("100@5", "x"), Ok((100, Some(5))));
        assert_eq!(parse_range_spec("100", "x"), Ok((100, None)));
        assert!(parse_range_spec("@5", "x").is_err());
    }

    #[test]
    fn audio_codec_classification() {
        assert!(is_audio_codec("mp4a.40.2"));
        assert!(is_audio_codec("ec-3"));
        assert!(is_audio_codec("Opus"));
        assert!(!is_audio_codec("avc1.640028"));
        assert!(!is_audio_codec("hvc1.1.6.L93.B0"));
        assert!(!is_audio_codec("wvtt"));
    }
}
