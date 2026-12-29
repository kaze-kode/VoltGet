// SPDX-License-Identifier: AGPL-3.0-only
//! Turning parsed manifests into a concrete download plan.
//!
//! A [`StreamPlan`] lists exactly which bytes to fetch, in order, and what
//! must happen to them afterwards. It never pretends: when separate video and
//! audio tracks have to be combined it says [`StreamPlan::needs_mux`], and
//! when MP3 output needs re-encoding it says [`StreamPlan::needs_transcode`].
//! Both require an external helper (ffmpeg) that this crate does not run.
//!
//! HLS planning is two-step because a multivariant playlist lists streams but
//! no segments: [`select_hls`] picks the media playlists to fetch, then
//! [`plan_hls_selected`] builds the plan from them. A bare media playlist goes
//! straight to [`plan_hls`].

use serde::{Deserialize, Serialize};
use url::Url;

use crate::dash::{AdaptationSet, ContentKind, LiveMpd, Mpd, Representation, TextSet};
use crate::error::{unsupported, MediaError};
use crate::hls::{AudioRendition, MasterPlaylist, MediaPlaylist, Segment, SegmentKey, Variant};

/// Which audio and subtitle tracks to prefer, beyond the [`Quality`].
///
/// The default prefers nothing, and every `*_with` function given it
/// behaves exactly as its plain counterpart. A preference is a preference:
/// when no track matches, the choice falls back to the default one rather
/// than failing the download.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackPreferences {
    /// Audio language as a BCP 47 tag (`de`, `pt-BR`). A track whose tag is
    /// equal (ignoring case) wins over one whose primary subtag merely
    /// matches (`pt` for `pt-BR`).
    pub audio_language: Option<String>,
    /// Subtitle language, matched the same way. `None` selects no subtitles.
    pub subtitle_language: Option<String>,
    /// Exactly this video variant or representation, as an earlier probe
    /// listed it (Video Intelligence V1). Unlike the languages this is a
    /// choice, not a preference: when the manifest no longer has it, or two
    /// different entries could be it, planning fails with
    /// [`MediaError::ChoiceGone`] and no other quality is taken.
    pub video: Option<VideoPick>,
}

/// One video variant (HLS) or representation (DASH), identified across
/// fetches of the same manifest: by `Representation@id` for DASH, by
/// height, bandwidth and codecs for HLS (whose variant URIs may be signed).
/// Where several entries share those, `mark` tells them apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoPick {
    /// DASH `Representation@id`.
    pub id: Option<String>,
    /// Declared height.
    pub height: Option<u32>,
    /// Declared bandwidth.
    pub bandwidth: u64,
    /// Declared codecs, comma-separated as the manifest gives them.
    pub codecs: Option<String>,
    /// [`variant_mark`] of the chosen HLS variant. `None` in choices saved
    /// before it was recorded.
    pub mark: Option<String>,
}

/// A short, stable mark of an HLS variant: its address without the query
/// (where tokens are), and what else the playlist declares about it. A hash,
/// so it names no address.
pub fn variant_mark(v: &Variant) -> String {
    let mut u = v.uri.clone();
    u.set_query(None);
    let said = format!("{}|{:?}|{:?}|{:?}|{:?}", u.as_str(), v.resolution, v.frame_rate, v.audio_group, v.subtitle_group);
    // FNV-1a: only to tell the few variants of one playlist apart.
    let h = said.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{h:016x}")
}

/// The one entry of `found` that is the chosen one. Entries `same` calls one
/// and the same (a manifest listing a stream twice) count once.
fn only<'a, T: ?Sized>(found: &[&'a T], same: impl Fn(&T, &T) -> bool) -> Result<&'a T, MediaError> {
    match found {
        [] => Err(MediaError::ChoiceGone),
        [first, rest @ ..] if rest.iter().all(|o| same(first, o)) => Ok(first),
        _ => Err(MediaError::ChoiceGone),
    }
}

impl VideoPick {
    /// The same choice in a later period, whose representations may have
    /// other ids and slightly other bandwidths (an ad break, a chapter): the
    /// very one when it is there, else the one of the same height nearest in
    /// bandwidth. A period without that height does not have the choice.
    fn in_period(&self, first: &Mpd, later: &Mpd) -> Result<VideoPick, MediaError> {
        fn videos(m: &Mpd) -> impl Iterator<Item = &Representation> {
            m.adaptation_sets.iter().filter(|s| s.kind == ContentKind::Video).flat_map(|s| s.representations.iter())
        }
        if videos(later).any(|r| self.matches_dash(r)) {
            return Ok(self.clone());
        }
        let chosen = videos(first).find(|r| self.matches_dash(r)).ok_or(MediaError::ChoiceGone)?;
        let near = videos(later).filter(|r| r.height == chosen.height).min_by_key(|r| r.bandwidth.abs_diff(chosen.bandwidth)).ok_or(MediaError::ChoiceGone)?;
        Ok(VideoPick { id: Some(near.id.clone()), height: near.height, bandwidth: near.bandwidth, codecs: near.codecs.clone(), mark: None })
    }

    fn hls<'a>(&self, video: &[&'a Variant]) -> Result<&'a Variant, MediaError> {
        let found: Vec<&Variant> = video.iter().copied().filter(|v| self.matches_hls(v)).collect();
        // Several entries with the same numbers: only the mark says which.
        let marked: Vec<&Variant> = match &self.mark {
            Some(m) if found.len() > 1 => found.iter().copied().filter(|v| variant_mark(v) == *m).collect(),
            _ => found,
        };
        only(&marked, |a, b| variant_mark(a) == variant_mark(b))
    }

    fn matches_hls(&self, v: &Variant) -> bool {
        let codecs = (!v.codecs.is_empty()).then(|| v.codecs.join(","));
        self.height == v.height() && self.bandwidth == v.bandwidth && self.codecs == codecs
    }

    fn matches_dash(&self, r: &Representation) -> bool {
        let numbers = self.height == r.height && self.bandwidth == r.bandwidth;
        match &self.id {
            // Choices saved before the numbers were recorded have only the id.
            Some(id) => *id == r.id && (self.bandwidth == 0 || numbers),
            None => numbers && (self.codecs.is_none() || self.codecs == r.codecs),
        }
    }
}

/// How well a declared language tag satisfies a wanted one: 2 equal
/// (ignoring case), 1 same primary subtag, 0 not at all.
pub(crate) fn language_rank(declared: Option<&str>, wanted: &str) -> u8 {
    let Some(declared) = declared.map(str::trim).filter(|d| !d.is_empty()) else {
        return 0;
    };
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return 0;
    }
    if declared.eq_ignore_ascii_case(wanted) {
        return 2;
    }
    let primary = |t: &str| t.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
    if primary(declared) == primary(wanted) {
        1
    } else {
        0
    }
}

/// Requested output, matching the browser protocol's quality values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    /// Highest resolution, then highest bandwidth.
    Best,
    /// At most 2160 lines.
    P2160,
    /// At most 1440 lines.
    P1440,
    /// At most 1080 lines.
    P1080,
    /// At most 720 lines.
    P720,
    /// At most 480 lines.
    P480,
    /// At most 360 lines.
    P360,
    /// The audio track only, as delivered.
    Audio,
    /// The audio track only, to be transcoded to MP3 by a helper.
    Mp3,
}

impl Quality {
    /// The height cap for `pN` qualities.
    pub fn max_height(self) -> Option<u32> {
        match self {
            Quality::P2160 => Some(2160),
            Quality::P1440 => Some(1440),
            Quality::P1080 => Some(1080),
            Quality::P720 => Some(720),
            Quality::P480 => Some(480),
            Quality::P360 => Some(360),
            Quality::Best | Quality::Audio | Quality::Mp3 => None,
        }
    }

    /// True for [`Quality::Audio`] and [`Quality::Mp3`].
    pub fn is_audio_only(self) -> bool {
        matches!(self, Quality::Audio | Quality::Mp3)
    }
}

/// Something to fetch: a URL and optionally an inclusive byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    /// Absolute http(s) URL that passed the crate's URL policy.
    pub url: Url,
    /// `(first byte, last byte)`, inclusive, as in an HTTP `Range` header.
    pub byte_range: Option<(u64, u64)>,
}

impl Resource {
    pub(crate) fn whole(url: Url) -> Self {
        Resource {
            url,
            byte_range: None,
        }
    }
}

/// How a fetched resource must be decrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encryption {
    /// Plain bytes.
    None,
    /// AES-128-CBC with PKCS#7 padding; see [`crate::hls::decrypt_aes128`].
    Aes128 {
        /// Where to fetch the 16-byte key.
        key_uri: Url,
        /// The IV to use, already derived from the sequence number if the
        /// playlist gave none.
        iv: [u8; 16],
    },
}

/// What a track carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    /// Video only, or video whose audio status the manifest does not state.
    Video,
    /// Audio only.
    Audio,
    /// Video and audio multiplexed together.
    Muxed,
}

/// The container the fetched segments form when concatenated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerHint {
    /// MPEG transport stream.
    Ts,
    /// Fragmented MP4 (CMAF).
    Fmp4,
    /// WebM.
    Webm,
}

/// One track: an optional initialization section followed by segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackPlan {
    /// What the track carries.
    pub kind: TrackKind,
    /// Initialization section, written before the first segment.
    pub init: Option<Resource>,
    /// Encryption of the initialization section.
    pub init_encryption: Encryption,
    /// Media segments in playback order.
    pub segments: Vec<Resource>,
    /// Encryption per segment; always the same length as `segments`.
    pub encryption: Vec<Encryption>,
    /// Indices into `segments` where a new discontinuity sequence starts
    /// (HLS `EXT-X-DISCONTINUITY`), ascending, never 0. Empty: one
    /// continuous stream, which concatenates byte for byte. Otherwise each
    /// sequence must be joined so its timestamps follow the one before.
    pub discontinuities: Vec<usize>,
}

/// A complete download plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPlan {
    /// One track, or video followed by audio.
    pub tracks: Vec<TrackPlan>,
    /// Separate video and audio tracks must be muxed into one file. This
    /// needs an external helper; without one the caller must not claim to
    /// have produced a single playable file.
    pub needs_mux: bool,
    /// The audio must be transcoded (MP3 output). Also helper-only.
    pub needs_transcode: bool,
    /// Container of the first track's concatenated segments.
    pub container_hint: ContainerHint,
}

/// The media playlists chosen from a multivariant playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsSelection {
    /// The media playlist to fetch for the main track.
    pub primary: Url,
    /// What the main track carries.
    pub primary_kind: TrackKind,
    /// A separate audio media playlist to fetch as well.
    pub audio: Option<Url>,
    /// The request was for MP3.
    pub needs_transcode: bool,
    /// Language of the chosen audio rendition, when one was chosen and it
    /// declares one.
    pub audio_language: Option<String>,
    /// A subtitle media playlist (WebVTT segments) matching
    /// [`TrackPreferences::subtitle_language`], from the chosen variant's
    /// `SUBTITLES` group. `None` when none was asked for or none matches.
    pub subtitles: Option<Url>,
}

/// Index of the first item with the greatest key.
fn first_max<K: Ord>(items: impl Iterator<Item = (usize, K)>) -> Option<usize> {
    let mut best: Option<(usize, K)> = None;
    for (i, key) in items {
        if best.as_ref().is_none_or(|(_, b)| key > *b) {
            best = Some((i, key));
        }
    }
    best.map(|(i, _)| i)
}

/// Chooses among video candidates by height and bandwidth.
///
/// `pN`: the highest candidate no taller than N (ties: highest bandwidth);
/// if none fits, the shortest one. `Best`: tallest, then highest bandwidth.
/// Candidates without a declared height are considered only when no
/// candidate declares one, and are then ranked by bandwidth alone.
fn pick_video(candidates: &[(Option<u32>, u64)], quality: Quality) -> Option<usize> {
    let known = || {
        candidates
            .iter()
            .enumerate()
            .filter_map(|(i, (h, bw))| h.map(|h| (i, h, *bw)))
    };
    if known().next().is_none() {
        return first_max(candidates.iter().enumerate().map(|(i, (_, bw))| (i, *bw)));
    }
    match quality.max_height() {
        None => first_max(known().map(|(i, h, bw)| (i, (h, bw)))),
        Some(cap) => first_max(
            known()
                .filter(|(_, h, _)| *h <= cap)
                .map(|(i, h, bw)| (i, (h, bw))),
        )
        .or_else(|| first_max(known().map(|(i, h, bw)| (i, (std::cmp::Reverse(h), bw))))),
    }
}

fn preferred_rendition<'a>(
    renditions: impl Iterator<Item = &'a AudioRendition> + Clone,
    language: Option<&str>,
) -> Option<&'a AudioRendition> {
    if let Some(wanted) = language {
        let best = renditions
            .clone()
            .map(|r| language_rank(r.language.as_deref(), wanted))
            .max()
            .unwrap_or(0);
        if best > 0 {
            let matching = renditions
                .clone()
                .filter(move |r| language_rank(r.language.as_deref(), wanted) == best);
            return matching.clone().find(|r| r.default).or_else(|| matching.clone().next());
        }
    }
    renditions
        .clone()
        .find(|r| r.default)
        .or_else(|| renditions.clone().next())
}

/// A subtitle rendition of `group` in the wanted language: an exact tag
/// before a primary-subtag match, `DEFAULT=YES` before `FORCED=YES` (a forced
/// track carries only part of the dialogue), then playlist order.
fn subtitle_for(master: &MasterPlaylist, group: Option<&str>, wanted: Option<&str>) -> Option<Url> {
    let (group, wanted) = (group?, wanted?);
    master
        .subtitle_renditions
        .iter()
        .filter(|s| s.group_id == group)
        .map(|s| (language_rank(s.language.as_deref(), wanted), s))
        .filter(|(rank, _)| *rank > 0)
        // `max_by_key` keeps the last of equals; reversed, that is the first.
        .rev()
        .max_by_key(|(rank, s)| (*rank, s.default, !s.forced))
        .map(|(_, s)| s.uri.clone())
}

/// Picks the media playlist(s) to fetch from a multivariant playlist.
///
/// For [`Quality::Audio`] and [`Quality::Mp3`]: an `EXT-X-MEDIA` audio
/// rendition with its own URI (from the group of the highest-bandwidth
/// variant that has one, preferring `DEFAULT=YES`); failing that, the
/// lowest-bandwidth variant if its `CODECS` are all audio; otherwise
/// [`MediaError::NoAudioOnlyTrack`].
pub fn select_hls(master: &MasterPlaylist, quality: Quality) -> Result<HlsSelection, MediaError> {
    select_hls_with(master, quality, &TrackPreferences::default())
}

/// [`select_hls`] with track preferences: the audio rendition in the wanted
/// language when the chosen variant's group has one, and a subtitle playlist
/// when one is asked for and offered.
pub fn select_hls_with(
    master: &MasterPlaylist,
    quality: Quality,
    prefs: &TrackPreferences,
) -> Result<HlsSelection, MediaError> {
    let language = prefs.audio_language.as_deref();
    let subtitles_wanted = prefs.subtitle_language.as_deref();
    if master.variants.is_empty() {
        return Err(MediaError::NoTrack);
    }
    let needs_transcode = quality == Quality::Mp3;
    let with_uri = |group: &str| {
        let group = group.to_owned();
        master
            .audio_renditions
            .iter()
            .filter(move |r| r.group_id == group && r.uri.is_some())
    };

    if quality.is_audio_only() {
        let mut by_bandwidth: Vec<_> = master.variants.iter().collect();
        by_bandwidth.sort_by_key(|v| std::cmp::Reverse(v.bandwidth));
        // A group offering the wanted language first, in bandwidth order;
        // then the plain choice.
        let in_language = language.and_then(|wanted| {
            by_bandwidth
                .iter()
                .filter_map(|v| v.audio_group.as_deref())
                .find_map(|g| {
                    with_uri(g)
                        .any(|r| language_rank(r.language.as_deref(), wanted) > 0)
                        .then(|| preferred_rendition(with_uri(g), Some(wanted)))
                        .flatten()
                })
        });
        let from_group = in_language.or_else(|| {
            by_bandwidth
                .iter()
                .filter_map(|v| v.audio_group.as_deref())
                .find_map(|g| preferred_rendition(with_uri(g), language))
        });
        let rendition = from_group.or_else(|| {
            preferred_rendition(master.audio_renditions.iter().filter(|r| r.uri.is_some()), language)
        });
        if let Some((r, uri)) = rendition.and_then(|r| r.uri.clone().map(|u| (r, u))) {
            return Ok(HlsSelection {
                primary: uri,
                primary_kind: TrackKind::Audio,
                audio: None,
                needs_transcode,
                audio_language: r.language.clone(),
                subtitles: None,
            });
        }
        let lowest = first_max(
            master
                .variants
                .iter()
                .enumerate()
                .map(|(i, v)| (i, std::cmp::Reverse(v.bandwidth))),
        )
        .and_then(|i| master.variants.get(i));
        return match lowest {
            Some(v) if v.is_audio_only() => Ok(HlsSelection {
                primary: v.uri.clone(),
                primary_kind: TrackKind::Audio,
                audio: None,
                needs_transcode,
                audio_language: None,
                subtitles: None,
            }),
            _ => Err(MediaError::NoAudioOnlyTrack),
        };
    }

    let video: Vec<_> = master
        .variants
        .iter()
        .filter(|v| !v.is_audio_only())
        .collect();
    if video.is_empty() {
        // An audio-only stream: the best we can do is its best audio.
        let idx = first_max(
            master
                .variants
                .iter()
                .enumerate()
                .map(|(i, v)| (i, v.bandwidth)),
        );
        let v = idx
            .and_then(|i| master.variants.get(i))
            .ok_or(MediaError::NoTrack)?;
        return Ok(HlsSelection {
            primary: v.uri.clone(),
            primary_kind: TrackKind::Audio,
            audio: None,
            needs_transcode,
            audio_language: None,
            subtitles: subtitle_for(master, v.subtitle_group.as_deref(), subtitles_wanted),
        });
    }
    let candidates: Vec<_> = video.iter().map(|v| (v.height(), v.bandwidth)).collect();
    let chosen = match &prefs.video {
        Some(p) => p.hls(&video)?,
        None => pick_video(&candidates, quality).and_then(|i| video.get(i)).copied().ok_or(MediaError::NoTrack)?,
    };
    let audio = chosen.audio_group.as_deref().and_then(|group| {
        preferred_rendition(
            master
                .audio_renditions
                .iter()
                .filter(|r| r.group_id == group),
            language,
        )
    });
    // A rendition without a URI means the audio is inside the variant itself.
    let audio_uri = audio.and_then(|r| r.uri.clone());
    Ok(HlsSelection {
        primary: chosen.uri.clone(),
        primary_kind: if audio_uri.is_some() {
            TrackKind::Video
        } else {
            TrackKind::Muxed
        },
        audio: audio_uri,
        needs_transcode,
        audio_language: audio.and_then(|r| r.language.clone()),
        subtitles: subtitle_for(master, chosen.subtitle_group.as_deref(), subtitles_wanted),
    })
}

/// Plans a download from a single media playlist.
///
/// A bare media playlist says nothing about its codecs, so audio-only
/// qualities cannot be honoured and return [`MediaError::NoAudioOnlyTrack`].
pub fn plan_hls(media: &MediaPlaylist, quality: Quality) -> Result<StreamPlan, MediaError> {
    if quality.is_audio_only() {
        return Err(MediaError::NoAudioOnlyTrack);
    }
    let (track, hint) = hls_track(media, TrackKind::Muxed)?;
    Ok(StreamPlan {
        tracks: vec![track],
        needs_mux: false,
        needs_transcode: false,
        container_hint: hint,
    })
}

/// Plans a download from the media playlists named by an [`HlsSelection`].
///
/// `audio` must be given exactly when `selection.audio` is set.
pub fn plan_hls_selected(
    selection: &HlsSelection,
    primary: &MediaPlaylist,
    audio: Option<&MediaPlaylist>,
) -> Result<StreamPlan, MediaError> {
    if selection.audio.is_some() != audio.is_some() {
        return Err(MediaError::MismatchedInput(
            "an audio media playlist must be given exactly when the selection has one",
        ));
    }
    let (primary_track, hint) = hls_track(primary, selection.primary_kind)?;
    let mut tracks = vec![primary_track];
    if let Some(audio) = audio {
        tracks.push(hls_track(audio, TrackKind::Audio)?.0);
    }
    Ok(StreamPlan {
        needs_mux: tracks.len() > 1,
        tracks,
        needs_transcode: selection.needs_transcode,
        container_hint: hint,
    })
}

/// What to fetch for one segment of a live HLS capture
/// ([`crate::live::LiveSegment::segment`]): the segment and, when it has
/// one, its initialization section, each with its decryption. SAMPLE-AES
/// and DRM never get here: the playlist parser refuses them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFetch {
    /// The initialization section in effect for the segment.
    pub init: Option<(Resource, Encryption)>,
    /// The segment.
    pub segment: (Resource, Encryption),
}

/// [`LiveFetch`] for a segment a live tracker handed out.
pub fn hls_live_fetch(segment: &Segment) -> Result<LiveFetch, MediaError> {
    let init = match &segment.map {
        Some(map) => Some((
            Resource {
                url: map.uri.clone(),
                byte_range: map.byte_range,
            },
            hls_encryption(&map.key, None)?,
        )),
        None => None,
    };
    Ok(LiveFetch {
        init,
        segment: (
            Resource {
                url: segment.uri.clone(),
                byte_range: segment.byte_range,
            },
            hls_encryption(&segment.key, Some(segment.sequence))?,
        ),
    })
}

fn hls_encryption(key: &SegmentKey, sequence: Option<u64>) -> Result<Encryption, MediaError> {
    match key {
        SegmentKey::None => Ok(Encryption::None),
        SegmentKey::Aes128 { key_uri, iv } => {
            let iv = match (iv, sequence) {
                (Some(iv), _) => *iv,
                (None, Some(seq)) => crate::hls::iv_from_sequence(seq),
                (None, None) => {
                    return Err(crate::error::malformed(
                        "encrypted EXT-X-MAP without an explicit IV",
                    ));
                }
            };
            Ok(Encryption::Aes128 {
                key_uri: key_uri.clone(),
                iv,
            })
        }
    }
}

fn hls_track(
    media: &MediaPlaylist,
    kind: TrackKind,
) -> Result<(TrackPlan, ContainerHint), MediaError> {
    if !media.end_list {
        return Err(unsupported("live stream"));
    }
    // Segments the server marks as missing (EXT-X-GAP) are left out. A
    // discontinuity tag in front of one moves to the next segment kept.
    let mut kept: Vec<(&Segment, bool)> = Vec::with_capacity(media.segments.len());
    let mut carried = false;
    for s in &media.segments {
        if s.gap {
            carried |= s.discontinuity;
            continue;
        }
        let boundary = (s.discontinuity || carried) && !kept.is_empty();
        carried = false;
        kept.push((s, boundary));
    }
    let first = kept.first().map(|(s, _)| *s).ok_or(MediaError::NoTrack)?;
    // Concatenation only works with a single initialization section.
    if kept.iter().any(|(s, _)| s.map != first.map) {
        return Err(unsupported("multiple EXT-X-MAP initialization sections"));
    }
    let (init, init_encryption) = match &first.map {
        Some(map) => (
            Some(Resource {
                url: map.uri.clone(),
                byte_range: map.byte_range,
            }),
            hls_encryption(&map.key, None)?,
        ),
        None => (None, Encryption::None),
    };
    let hint = if init.is_some() {
        ContainerHint::Fmp4
    } else {
        ContainerHint::Ts
    };
    let segments = kept
        .iter()
        .map(|(s, _)| Resource {
            url: s.uri.clone(),
            byte_range: s.byte_range,
        })
        .collect();
    let encryption = kept
        .iter()
        .map(|(s, _)| hls_encryption(&s.key, Some(s.sequence)))
        .collect::<Result<_, _>>()?;
    Ok((
        TrackPlan {
            kind,
            init,
            init_encryption,
            segments,
            encryption,
            discontinuities: kept.iter().enumerate().filter(|(_, (_, b))| *b).map(|(i, _)| i).collect(),
        },
        hint,
    ))
}

/// Plans a download from a parsed MPD.
///
/// Video is chosen as described on [`Quality`]; audio is the
/// highest-bandwidth audio representation. Refuses with
/// `Unsupported("DRM-protected")` if a chosen representation or its
/// adaptation set carries `ContentProtection`.
pub fn plan_dash(mpd: &Mpd, quality: Quality) -> Result<StreamPlan, MediaError> {
    plan_dash_with(mpd, quality, &TrackPreferences::default())
}

/// [`plan_dash`] with track preferences: audio is the highest-bandwidth
/// representation among the adaptation sets in the wanted language, when any
/// set declares it; otherwise among all. Subtitles are not planned for DASH.
pub fn plan_dash_with(
    mpd: &Mpd,
    quality: Quality,
    prefs: &TrackPreferences,
) -> Result<StreamPlan, MediaError> {
    plan_dash_chosen(mpd, quality, prefs).map(|(plan, _)| plan)
}

/// The (set, representation) pairs chosen for each track, video first.
type DashChoice<'m> = Vec<((&'m AdaptationSet, &'m Representation), TrackKind)>;

/// The language the MPD declares for the audio [`plan_dash_with`] would
/// choose with the same arguments: what the downloaded audio really is.
/// `None` when no audio is chosen or its set declares no language. A wanted
/// language no set matches does not make it so: the planner falls back to
/// the best audio, and this says which language that is.
pub fn dash_audio_language(mpd: &Mpd, quality: Quality, prefs: &TrackPreferences) -> Option<String> {
    choose_dash(mpd, quality, prefs)
        .ok()?
        .into_iter()
        .find(|(_, kind)| *kind == TrackKind::Audio)
        .and_then(|((set, _), _)| set.language.clone())
        .filter(|l| !l.trim().is_empty())
}

/// Whether a declared language is the wanted one, or the same language in
/// another region (`pt` for `pt-BR`), as the planners rank them.
pub fn language_matches(declared: &str, wanted: &str) -> bool {
    language_rank(Some(declared), wanted) > 0
}

/// [`plan_dash_with`], also returning the representation behind each track.
fn plan_dash_chosen<'m>(
    mpd: &'m Mpd,
    quality: Quality,
    prefs: &TrackPreferences,
) -> Result<(StreamPlan, Vec<&'m Representation>), MediaError> {
    let chosen = choose_dash(mpd, quality, prefs)?;
    let needs_transcode = quality == Quality::Mp3;

    let mut tracks = Vec::new();
    for ((set, rep), kind) in &chosen {
        if set.protected || rep.protected {
            return Err(unsupported("DRM-protected"));
        }
        let (init, segments) = rep.expand(&mpd.limits)?;
        if segments.is_empty() {
            return Err(MediaError::NoTrack);
        }
        tracks.push(TrackPlan {
            kind: *kind,
            init,
            init_encryption: Encryption::None,
            encryption: vec![Encryption::None; segments.len()],
            discontinuities: Vec::new(),
            segments,
        });
    }
    let container_hint = dash_container(&chosen);
    let reps = chosen.iter().map(|((_, rep), _)| *rep).collect();
    Ok((
        StreamPlan {
            needs_mux: tracks.len() > 1,
            tracks,
            needs_transcode,
            container_hint,
        },
        reps,
    ))
}

/// The container of the first chosen track, from its mime type.
fn dash_container(chosen: &DashChoice<'_>) -> ContainerHint {
    let mime = chosen
        .first()
        .and_then(|((set, rep), _)| rep.mime_type.as_deref().or(set.mime_type.as_deref()))
        .unwrap_or_default();
    if mime.contains("webm") {
        ContainerHint::Webm
    } else if mime.contains("mp2t") {
        ContainerHint::Ts
    } else {
        ContainerHint::Fmp4
    }
}

/// Picks the video representation for `quality` and the audio one (in the
/// preferred language when any set declares it), without expanding them.
fn choose_dash<'m>(
    mpd: &'m Mpd,
    quality: Quality,
    prefs: &TrackPreferences,
) -> Result<DashChoice<'m>, MediaError> {
    let of_kind = |kind: ContentKind| -> Vec<(&AdaptationSet, &Representation)> {
        mpd.adaptation_sets
            .iter()
            .filter(|s| s.kind == kind)
            .flat_map(|s| s.representations.iter().map(move |r| (s, r)))
            .collect()
    };
    let videos = of_kind(ContentKind::Video);
    let mut audios = of_kind(ContentKind::Audio);
    if let Some(wanted) = prefs.audio_language.as_deref() {
        let best = audios
            .iter()
            .map(|(s, _)| language_rank(s.language.as_deref(), wanted))
            .max()
            .unwrap_or(0);
        if best > 0 {
            audios.retain(|(s, _)| language_rank(s.language.as_deref(), wanted) == best);
        }
    }
    let best_audio = first_max(
        audios
            .iter()
            .enumerate()
            .map(|(i, (_, r))| (i, r.bandwidth)),
    )
    .and_then(|i| audios.get(i));

    let chosen_video = if quality.is_audio_only() {
        None
    } else {
        let candidates: Vec<_> = videos
            .iter()
            .map(|(_, r)| (r.height, r.bandwidth))
            .collect();
        match &prefs.video {
            Some(p) => {
                let found: Vec<_> = videos.iter().filter(|(_, r)| p.matches_dash(r)).collect();
                Some(only(&found, |a, b| a.1 == b.1)?)
            }
            None => pick_video(&candidates, quality).and_then(|i| videos.get(i)),
        }
    };

    let mut chosen = Vec::new();
    match (chosen_video, best_audio) {
        (Some(v), a) => {
            chosen.push((*v, TrackKind::Video));
            if let Some(a) = a {
                chosen.push((*a, TrackKind::Audio));
            }
        }
        (None, Some(a)) => chosen.push((*a, TrackKind::Audio)),
        (None, None) if quality.is_audio_only() => return Err(MediaError::NoAudioOnlyTrack),
        (None, None) => return Err(MediaError::NoTrack),
    }
    Ok(chosen)
}

/// One track of a live DASH capture: which representation to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveDashTrack {
    /// What it carries.
    pub kind: TrackKind,
    /// `Representation@id`, to hand to [`crate::live::DashLiveTracker::new`].
    pub representation_id: String,
}

/// What a live DASH capture follows: one [`crate::live::DashLiveTracker`]
/// per track, all fed the same MPD readings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveDashPlan {
    /// Video followed by audio, or one track.
    pub tracks: Vec<LiveDashTrack>,
    /// Separate video and audio must be muxed (helper-only, as for VOD).
    pub needs_mux: bool,
    /// MP3 output was asked for (helper-only).
    pub needs_transcode: bool,
    /// Container of the first track's segments.
    pub container_hint: ContainerHint,
}

/// Chooses the representations of a live MPD exactly as [`plan_dash_with`]
/// chooses them for a static one, and refuses the same things: DRM
/// (`ContentProtection` on a chosen set or representation is
/// `Unsupported("DRM-protected")`; nothing is fetched), and no track. A
/// chosen representation that is not addressed by a `SegmentTemplate` is
/// `Unsupported`, because its segments have no time a capture could follow.
///
/// Unlike the static planner it does not require segments yet: a stream
/// whose availability start is still ahead plans, and its first readings
/// simply bring nothing.
pub fn plan_dash_live(
    live: &LiveMpd,
    quality: Quality,
    prefs: &TrackPreferences,
) -> Result<LiveDashPlan, MediaError> {
    let chosen = choose_dash(&live.mpd, quality, prefs)?;
    let mut tracks = Vec::with_capacity(chosen.len());
    for ((set, rep), kind) in &chosen {
        if set.protected || rep.protected {
            return Err(unsupported("DRM-protected"));
        }
        if !rep.is_template() {
            return Err(unsupported("live DASH without SegmentTemplate addressing"));
        }
        tracks.push(LiveDashTrack {
            kind: *kind,
            representation_id: rep.id.clone(),
        });
    }
    Ok(LiveDashPlan {
        needs_mux: tracks.len() > 1,
        tracks,
        needs_transcode: quality == Quality::Mp3,
        container_hint: dash_container(&chosen),
    })
}

/// The live subtitle representation in `language` (chosen as
/// [`plan_dash_subtitles`] chooses), as `(Representation@id, format)`, to
/// follow with its own [`crate::live::DashLiveTracker`]. `None` when no
/// text set matches or the match is not addressed by a `SegmentTemplate`.
pub fn plan_dash_live_subtitles(live: &LiveMpd, language: &str) -> Option<(String, SubtitleFormat)> {
    let (set, rep) = choose_dash_subtitles(&live.mpd, language)?;
    if !rep.is_template() {
        return None;
    }
    Some((rep.id.clone(), subtitle_format(set, rep, rep.has_init())))
}

/// What a subtitle track's segments are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    /// WebVTT text: segments join by dropping each later segment's
    /// `WEBVTT` header block (HLS keeps `X-TIMESTAMP-MAP` per segment).
    WebVtt,
    /// TTML (IMSC) documents: one file, or segments that are each a full
    /// document.
    Ttml,
    /// Fragmented MP4 carrying `wvtt` or `stpp` samples, with an
    /// initialization section.
    Fmp4,
}

/// A subtitle track to fetch: the planner lists what, the job decides how
/// it is kept (a sidecar file, or muxed when the user chose a container
/// that holds text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitlePlan {
    /// The track's declared language.
    pub language: Option<String>,
    /// What the segments are.
    pub format: SubtitleFormat,
    /// Initialization section ([`SubtitleFormat::Fmp4`] only).
    pub init: Option<Resource>,
    /// Segments in order (one for a single-file track).
    pub segments: Vec<Resource>,
    /// Encryption per segment (HLS AES-128 only; always the same length as
    /// `segments`).
    pub encryption: Vec<Encryption>,
}

/// Plans a subtitle media playlist (fetched from
/// [`HlsSelection::subtitles`]). Like a video track it must be complete
/// (`EXT-X-ENDLIST`), gap segments are left out, and DRM is refused by the
/// parser; `EXT-X-MAP` means fragmented MP4, otherwise WebVTT.
pub fn plan_hls_subtitles(media: &MediaPlaylist, language: Option<&str>) -> Result<SubtitlePlan, MediaError> {
    let (track, _) = hls_track(media, TrackKind::Muxed)?;
    if track.init_encryption != Encryption::None {
        return Err(unsupported("encrypted subtitle initialization section"));
    }
    Ok(SubtitlePlan {
        language: language.map(str::to_owned),
        format: if track.init.is_some() {
            SubtitleFormat::Fmp4
        } else {
            SubtitleFormat::WebVtt
        },
        init: track.init,
        segments: track.segments,
        encryption: track.encryption,
    })
}

/// Plans the DASH subtitle track in `language` (exact tag first, then the
/// primary subtag): the highest-bandwidth readable representation of the
/// best-matching text set. `Ok(None)` when no text set matches.
pub fn plan_dash_subtitles(mpd: &Mpd, language: &str) -> Result<Option<SubtitlePlan>, MediaError> {
    let Some((set, rep)) = choose_dash_subtitles(mpd, language) else {
        return Ok(None);
    };
    let (init, segments) = rep.expand(&mpd.limits)?;
    if segments.is_empty() {
        return Err(MediaError::NoTrack);
    }
    let format = subtitle_format(set, rep, init.is_some());
    Ok(Some(SubtitlePlan {
        language: set.language.clone(),
        format,
        init,
        encryption: vec![Encryption::None; segments.len()],
        segments,
    }))
}

/// The best-matching text set for `language` and its highest-bandwidth
/// representation.
fn choose_dash_subtitles<'m>(mpd: &'m Mpd, language: &str) -> Option<(&'m TextSet, &'m Representation)> {
    let best = mpd
        .text_sets
        .iter()
        .map(|s| language_rank(s.language.as_deref(), language))
        .max()
        .unwrap_or(0);
    if best == 0 {
        return None;
    }
    let set = mpd
        .text_sets
        .iter()
        .find(|s| language_rank(s.language.as_deref(), language) == best)?;
    let rep = first_max(set.representations.iter().enumerate().map(|(i, r)| (i, r.bandwidth)))
        .and_then(|i| set.representations.get(i))?;
    Some((set, rep))
}

/// What a DASH text representation's segments are.
fn subtitle_format(set: &TextSet, rep: &Representation, has_init: bool) -> SubtitleFormat {
    let mime = rep.mime_type.as_deref().or(set.mime_type.as_deref()).unwrap_or("");
    let codecs = rep
        .codecs
        .as_deref()
        .or(set.codecs.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    if mime.ends_with("/mp4") || (has_init && (codecs.starts_with("wvtt") || codecs.starts_with("stpp"))) {
        SubtitleFormat::Fmp4
    } else if mime.contains("ttml") || codecs.starts_with("stpp") {
        SubtitleFormat::Ttml
    } else {
        SubtitleFormat::WebVtt
    }
}

/// The periods of a multi-period MPD, planned to be joined in order.
///
/// Each period is its own plan, with its own initialization sections and
/// segment numbering; the job joins them as consecutive sequences (as it
/// joins HLS discontinuities: each period's timestamps follow the last).
/// [`plan_dash_periods`] has already checked that a stream copy can join
/// them: same tracks, same kinds, same container, same codecs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeriodsPlan {
    /// One plan per period, in presentation order.
    pub periods: Vec<StreamPlan>,
    /// Separate video and audio tracks (the same in every period).
    pub needs_mux: bool,
    /// MP3 output was asked for.
    pub needs_transcode: bool,
    /// Container of every period's segments.
    pub container_hint: ContainerHint,
}

impl PeriodsPlan {
    /// One plan whose tracks run through every period. Each period is a
    /// discontinuity sequence of its track that begins with that period's
    /// own initialization section, so a join by sequence keeps every
    /// period's sample description and each period's timestamps follow the
    /// last. The track itself then has no shared `init`: a joiner puts that
    /// before every sequence, and periods do not share one. One period gives
    /// back its plan unchanged.
    pub fn joined(self) -> StreamPlan {
        let PeriodsPlan { mut periods, needs_mux, needs_transcode, container_hint } = self;
        if periods.len() == 1 {
            return periods.remove(0);
        }
        let kinds = periods[0].tracks.iter().map(|t| t.kind);
        let mut tracks: Vec<TrackPlan> = kinds
            .map(|kind| TrackPlan {
                kind,
                init: None,
                init_encryption: Encryption::None,
                segments: Vec::new(),
                encryption: Vec::new(),
                discontinuities: Vec::new(),
            })
            .collect();
        for period in periods {
            // plan_dash_periods refused any period whose tracks differ.
            for (track, part) in tracks.iter_mut().zip(period.tracks) {
                let start = track.segments.len();
                if start > 0 {
                    track.discontinuities.push(start);
                }
                if let Some(init) = part.init {
                    track.segments.push(init);
                    track.encryption.push(part.init_encryption);
                }
                track.segments.extend(part.segments);
                track.encryption.extend(part.encryption);
            }
        }
        StreamPlan { tracks, needs_mux, needs_transcode, container_hint }
    }
}

/// RFC 6381 codec families of a `codecs` attribute, sorted: `avc1.640028`
/// and `avc3.4d401f` are both H.264, `hvc1`/`hev1` both HEVC. `None` when
/// the manifest does not say.
fn codec_families(codecs: Option<&str>) -> Option<Vec<String>> {
    let codecs = codecs?.trim();
    if codecs.is_empty() {
        return None;
    }
    let mut out: Vec<String> = codecs
        .split(',')
        .map(|c| {
            let fourcc = c.trim().split('.').next().unwrap_or("").to_ascii_lowercase();
            match fourcc.as_str() {
                "avc3" => "avc1".to_owned(),
                "hev1" => "hvc1".to_owned(),
                "dvhe" => "dvh1".to_owned(),
                _ => fourcc,
            }
        })
        .collect();
    out.sort();
    out.dedup();
    Some(out)
}

/// Plans every period of a static multi-period MPD (see
/// [`crate::dash::parse_mpd_periods`]) with the same quality and
/// preferences, and refuses, naming the two periods, when a stream copy
/// could not join them: a track appears or disappears, its kind or the
/// container changes, or a declared codec family changes (H.264 to HEVC,
/// AAC to AC-3). DRM in any period is refused as by [`plan_dash`]. The
/// joined track may not exceed [`crate::Limits::max_segments_per_track`].
///
/// One period gives exactly [`plan_dash_with`]'s plan.
pub fn plan_dash_periods(
    periods: &[crate::dash::Period],
    quality: Quality,
    prefs: &TrackPreferences,
) -> Result<PeriodsPlan, MediaError> {
    let first = periods.first().ok_or(MediaError::NoTrack)?;
    let limits = &first.mpd.limits;
    let mut plans: Vec<StreamPlan> = Vec::with_capacity(periods.len());
    let mut codecs_before: Vec<Option<Vec<String>>> = Vec::new();
    let mut totals: Vec<u64> = Vec::new();
    for (i, period) in periods.iter().enumerate() {
        let own;
        let prefs = match (i, &prefs.video) {
            (1.., Some(pick)) => {
                own = TrackPreferences { video: Some(pick.in_period(&first.mpd, &period.mpd)?), ..prefs.clone() };
                &own
            }
            _ => prefs,
        };
        let (plan, reps) = plan_dash_chosen(&period.mpd, quality, prefs)?;
        let codecs: Vec<Option<Vec<String>>> =
            reps.iter().map(|r| codec_families(r.codecs.as_deref())).collect();
        if let Some(before) = plans.last() {
            let refuse = |why: &str| unsupported(format!("periods {i} and {} cannot be joined: {why}", i + 1));
            let kinds = |p: &StreamPlan| p.tracks.iter().map(|t| t.kind).collect::<Vec<_>>();
            if kinds(before) != kinds(&plan) {
                return Err(refuse("the set of tracks changes"));
            }
            if before.container_hint != plan.container_hint {
                return Err(refuse("the container changes"));
            }
            for (track, (a, b)) in plan.tracks.iter().zip(codecs_before.iter().zip(codecs.iter())) {
                if let (Some(a), Some(b)) = (a, b) {
                    if a != b {
                        return Err(refuse(match track.kind {
                            TrackKind::Audio => "the audio codec changes",
                            _ => "the video codec changes",
                        }));
                    }
                }
            }
        }
        totals.resize(plan.tracks.len(), 0);
        for (total, track) in totals.iter_mut().zip(&plan.tracks) {
            *total = total.saturating_add(track.segments.len() as u64);
            if *total > limits.max_segments_per_track {
                return Err(crate::error::too_large(format!(
                    "more than {} segments in one track across periods",
                    limits.max_segments_per_track
                )));
            }
        }
        // A track whose codecs one period does not declare keeps the last
        // declared ones for the next comparison.
        codecs_before = codecs
            .into_iter()
            .zip(codecs_before.into_iter().chain(std::iter::repeat(None)))
            .map(|(now, before)| now.or(before))
            .collect();
        plans.push(plan);
    }
    Ok(PeriodsPlan {
        needs_mux: plans[0].needs_mux,
        needs_transcode: plans[0].needs_transcode,
        container_hint: plans[0].container_hint,
        periods: plans,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LADDER: [(Option<u32>, u64); 5] = [
        (Some(360), 800_000),
        (Some(720), 2_500_000),
        (Some(1080), 5_000_000),
        (Some(1080), 6_000_000),
        (Some(2160), 16_000_000),
    ];

    #[test]
    fn pick_video_table() {
        let cases = [
            (Quality::Best, Some(4)),
            (Quality::P2160, Some(4)),
            (Quality::P1440, Some(3)),
            (Quality::P1080, Some(3)),
            (Quality::P720, Some(1)),
            (Quality::P480, Some(0)),
            (Quality::P360, Some(0)),
        ];
        for (q, expected) in cases {
            assert_eq!(pick_video(&LADDER, q), expected, "{q:?}");
        }
    }

    #[test]
    fn pick_video_falls_back_to_lowest_and_handles_unknown_heights() {
        let tall = [
            (Some(1080), 5_000_000),
            (Some(720), 3_000_000),
            (Some(720), 2_000_000),
        ];
        assert_eq!(pick_video(&tall, Quality::P360), Some(1));
        let unknown = [(None, 1), (None, 3), (None, 2)];
        assert_eq!(pick_video(&unknown, Quality::P360), Some(1));
        let mixed = [(None, 99_000_000), (Some(480), 1_000_000)];
        assert_eq!(pick_video(&mixed, Quality::Best), Some(1));
        assert_eq!(pick_video(&[], Quality::Best), None);
        // Exact ties keep manifest order.
        assert_eq!(
            pick_video(&[(Some(720), 5), (Some(720), 5)], Quality::Best),
            Some(0)
        );
    }

    #[test]
    fn quality_serde_matches_protocol() {
        let all = [
            (Quality::Best, "best"),
            (Quality::P2160, "p2160"),
            (Quality::P1440, "p1440"),
            (Quality::P1080, "p1080"),
            (Quality::P720, "p720"),
            (Quality::P480, "p480"),
            (Quality::P360, "p360"),
            (Quality::Audio, "audio"),
            (Quality::Mp3, "mp3"),
        ];
        for (q, s) in all {
            assert_eq!(serde_json::to_string(&q).ok(), Some(format!("\"{s}\"")));
            assert_eq!(
                serde_json::from_str::<Quality>(&format!("\"{s}\"")).ok(),
                Some(q)
            );
        }
        assert!(serde_json::from_str::<Quality>("\"P1080\"").is_err());
    }
}
