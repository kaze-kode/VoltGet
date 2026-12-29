// SPDX-License-Identifier: AGPL-3.0-only
//! Video Intelligence: what a page's media really is, and the person's choice
//! of it (contract `media_v2`, `docs/VIDEO-INTELLIGENCE.md`).
//!
//! The router decides how a page's media is read:
//!
//! * a manifest the browser saw (HLS, DASH) — VoltGet reads it itself, first,
//!   on every site: one GET, no helper process, so the choice is there in well
//!   under a second (round 93: IDM reads the player's own traffic the same way);
//! * otherwise, or when that read fails, the site-aware extractor (yt-dlp,
//!   bundled, approved build, confined) when it is available — first for a
//!   known video site whose player loads no manifest (YouTube);
//! * a media file the browser saw — offered as it is, and as audio; also what
//!   is left when the extractor fails;
//! * on a known video site, a large captured stream is also asked about at the
//!   site reader: when it offers the same picture as one whole file, that is
//!   one more choice, because one file downloads faster than segments.
//!
//! What is found is told as it is found (`media_flight`): the choices of the
//! player's own stream can be taken while the site reader still runs, and
//! what it adds comes after them, under the same id, never in their place.
//!
//! An embedded player is read with the page that embeds it as its referer,
//! and a Vimeo page through its player (`site_target`): yt-dlp's `vimeo.com`
//! page reader needs a signed-in account, its player reader does not.
//!
//! Whatever reads it, the result is one [`MediaAnalysis`] of real choices
//! (`voltget_media::choices`). The addresses behind them stay here, in memory,
//! for 15 minutes; the browser only ever sends back an analysis id and a
//! choice id.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use voltget_media::choices::{self, AudioCodec, ChoiceKind, Delivery, Mp3Preset, Size, SourceFormat, VideoCodec};
use voltget_media::probe::{Format as ProbeFormat, Presentation, Protection, StreamReport, Verdict};

use crate::dto::*;
use crate::media_flight::Reporter;
use crate::{ApiResult, CoreApiError, CoreState, VoltGetCore};

const TTL: Duration = Duration::from_secs(15 * 60);
const MAX_ENTRIES: usize = 256;
const MAX_CANDIDATES: usize = 30;
/// Most captured manifests one analysis reads to find the whole presentation.
const MAX_MANIFESTS_READ: usize = 4;
/// A captured stream at least this large is worth asking the site reader
/// whether the same picture comes as one file. Round 93, Vimeo's 720p: one
/// file at 78-80 Mbit/s against its HLS at 63 Mbit/s saves about 0.026 s
/// per MB; the read (2.5-2.7 s) and the one file's longer check cost about
/// 4 s, so it pays from about 150 MB.
const ONE_FILE_WORTH: u64 = 128 * 1024 * 1024;
/// The same, for a stream whose size is unknown but its length is (128 MB
/// at 4 Mbit/s). A stream that says neither is not asked about: the wait
/// would be paid with nothing to say it pays.
const ONE_FILE_WORTH_SECS: f64 = 4.5 * 60.0;
/// The longest the site reader is asked for it. Nobody waits for the answer:
/// the stream's own choices are there already.
const ONE_FILE_WAIT: Duration = Duration::from_secs(30);
/// The longest a whole analysis takes, less than the browser's own patience
/// (`lib/videos.js`): it is VoltGet that says what happened.
const ANALYSIS_LIMIT: Duration = Duration::from_secs(95);
/// How long a complete answer waits for a manifest the player loaded after
/// it, which would be the better one.
const NEWER_WAIT: Duration = Duration::from_millis(400);
/// Site readers running at once, for all browsers and agents together: each
/// is a process of its own.
static SITE_READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
/// Manifests read at once, for all.
static MANIFEST_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(12);

/// The choice an analysis recommends (else its first).
fn recommended(video: &[serde_json::Value]) -> Option<&serde_json::Value> {
    video.iter().find(|c| c.get("recommended").and_then(serde_json::Value::as_bool) == Some(true)).or(video.first())
}

/// The browser extension's list of video sites (`VG.VIDEO_SITES`), the one
/// list both sides use: read from the extension's own file when VoltGet is
/// built, so the Core and the extension cannot disagree about which pages
/// are video-site pages.
const VIDEO_SITES_JS: &str = include_str!("../../../extensions/browser/lib/videosites.js");

/// The array after `VG.VIDEO_SITES`, read as JSON: lower-case host names.
fn parse_video_sites(js: &str) -> Option<Vec<String>> {
    let at = js.find("VG.VIDEO_SITES")?;
    let open = at + js[at..].find('[')?;
    let close = open + js[open..].find(']')?;
    let sites: Vec<String> = serde_json::from_str(&js[open..=close]).ok()?;
    let host = |s: &String| !s.is_empty() && s.contains('.') && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    (!sites.is_empty() && sites.iter().all(host)).then_some(sites)
}

/// Video sites whose pages are best read by the site-aware extractor even
/// when the browser saw a manifest (titles, languages and subtitles come
/// from the site's own data). Others go native first.
fn site_first_hosts() -> &'static [String] {
    static SITES: OnceLock<Vec<String>> = OnceLock::new();
    // The file is part of the build; `the_video_site_list_is_the_extension_s`
    // fails if it ever stops parsing.
    SITES.get_or_init(|| parse_video_sites(VIDEO_SITES_JS).unwrap_or_default())
}

#[derive(Clone)]
enum Route {
    /// A manifest: `url`, read natively.
    Native { url: String, cookie: Option<String> },
    /// A plain media file.
    File { url: String, cookie: Option<String> },
    /// A page read by the extractor: `page` as it was read (a Vimeo page
    /// through its player), with `referer` the page that embeds it.
    Site { page: String, live_manifest: Option<String>, referer: Option<String> },
}

#[derive(Clone)]
struct Entry {
    created: Instant,
    route: Route,
    request: MediaAnalyzeRequest,
    title: Option<String>,
    choices: Vec<choices::Choice>,
    /// For native choices: the audio format's language, by format id.
    languages: HashMap<String, String>,
    /// Choices added from another reading of the same video, each with its
    /// own way there.
    added: HashMap<String, Added>,
    /// What each choice can become, by choice id: what was shown.
    outputs: HashMap<String, Vec<MediaContainer>>,
}

#[derive(Clone)]
struct Added {
    route: Route,
    title: Option<String>,
    /// The subtitles that reading offers.
    subtitles: Vec<String>,
}

fn store() -> &'static Mutex<HashMap<String, Entry>> {
    static S: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn new_id() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// F18: refuse, before anything is fetched, a media download whose peak disk
/// need does not fit on the volume of `folder` (where it is staged and
/// published). The nearest existing folder answers for one not made yet;
/// unknown free space is not a refusal.
pub(crate) fn check_room(folder: &std::path::Path, need: u64) -> ApiResult<()> {
    let free = folder.ancestors().find_map(voltget_core::disk::free_space);
    match free {
        Some(free) if free < need => {
            let gb = |b: u64| format!("{:.1} GB", b as f64 / 1e9);
            Err(CoreApiError::InvalidRequest(format!(
                "Not enough free space: this needs about {} while it downloads and finishes, and {} is free there.",
                gb(need),
                gb(free)
            )))
        }
        _ => Ok(()),
    }
}

fn keep(entry: Entry) -> String {
    let id = new_id();
    let mut s = store().lock().unwrap();
    s.retain(|_, e| e.created.elapsed() < TTL);
    if s.len() >= MAX_ENTRIES {
        if let Some(oldest) = s.iter().min_by_key(|(_, e)| e.created).map(|(k, _)| k.clone()) {
            s.remove(&oldest);
        }
    }
    s.insert(id.clone(), entry);
    id
}

/// An answer that was not the one taken: nobody was told its id.
fn drop_entry(id: &str) {
    if !id.is_empty() {
        store().lock().unwrap().remove(id);
    }
}

fn option_id(v: &serde_json::Value) -> &str {
    v.get("id").and_then(serde_json::Value::as_str).unwrap_or_default()
}

/// Put choices of `more` (those `take` picks) after the ones of `first`,
/// under its id. What `first` offered stays as and where it was.
fn append(first: &MediaAnalysis, more: &MediaAnalysis, take: impl Fn(&serde_json::Value) -> bool, mark: Option<&str>) -> MediaAnalysis {
    let mut out = first.clone();
    out.partial = false;
    let mut s = store().lock().unwrap();
    let Some(from) = s.get(&more.analysis_id).cloned() else { return out };
    let Some(to) = s.get_mut(&first.analysis_id) else { return out };
    let subtitles: Vec<String> = more.subtitles.iter().map(|t| t.key.clone()).collect();
    for (list, new) in [(&mut out.video, &more.video), (&mut out.audio, &more.audio)] {
        for v in new.iter().filter(|v| take(v)) {
            let id = option_id(v);
            let Some(c) = from.choices.iter().find(|c| c.id == id) else { continue };
            if to.choices.iter().any(|c| c.id == id) {
                continue;
            }
            to.choices.push(c.clone());
            if let Some(o) = from.outputs.get(id) {
                to.outputs.insert(id.to_string(), o.clone());
            }
            to.added.insert(id.to_string(), Added { route: from.route.clone(), title: from.title.clone(), subtitles: subtitles.clone() });
            let mut v = v.clone();
            v["recommended"] = false.into();
            if let Some(m) = mark {
                v[m] = true.into();
            }
            list.push(v);
        }
    }
    if out.subtitles.is_empty() {
        out.subtitles = more.subtitles.clone();
    }
    s.remove(&more.analysis_id);
    out
}

/// What a video choice can become without changing its picture or sound, as
/// the browser shows it: what is delivered first (the default), then the
/// containers that hold these very codecs. Only what is known to fit.
fn outputs(c: &choices::Choice, formats: &[SourceFormat], ffmpeg: bool) -> Vec<(MediaContainer, String, choices::Processing)> {
    use choices::Processing as P;
    if c.kind != ChoiceKind::Video {
        return vec![(MediaContainer::Original, c.container.clone(), c.processing)];
    }
    let merged = c.processing == P::Merge;
    let delivered = if merged {
        // Combined into the container its codecs fit; not known before it is
        // read when the source does not name them.
        if c.container == "ts" { "auto".to_string() } else { c.container.clone() }
    } else {
        c.video_format.as_ref().and_then(|id| formats.iter().find(|f| &f.id == id)).and_then(|f| f.container.clone()).unwrap_or_else(|| c.container.clone())
    };
    let mut out = vec![(MediaContainer::Original, delivered.clone(), if merged { P::Merge } else { P::None })];
    if ffmpeg {
        let done = if merged { P::Merge } else { P::Remux };
        let mp4 = matches!(c.vcodec, Some(VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::Av1))
            && matches!(c.acodec, Some(AudioCodec::Aac | AudioCodec::Mp3 | AudioCodec::Ac3 | AudioCodec::Eac3));
        if mp4 && delivered != "mp4" {
            out.push((MediaContainer::Mp4, "mp4".into(), done));
        }
        if delivered != "mkv" {
            out.push((MediaContainer::Mkv, "mkv".into(), done));
        }
    }
    out
}

fn http_url(u: &str) -> bool {
    u.len() <= 8192 && url::Url::parse(u).is_ok_and(|p| matches!(p.scheme(), "http" | "https") && p.username().is_empty() && p.password().is_none() && p.host_str().is_some())
}

fn host_of(u: &str) -> String {
    url::Url::parse(u).ok().and_then(|p| p.host_str().map(str::to_ascii_lowercase)).unwrap_or_default()
}

fn site_first(page: &str) -> bool {
    let h = host_of(page);
    site_first_hosts().iter().any(|s| h == *s || h.ends_with(&format!(".{s}")))
}

fn hex_hash(h: &str) -> bool {
    (6..=20).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What the extractor reads for a page, and the referer it sends.
///
/// * a Vimeo video page (`vimeo.com/ID`, `vimeo.com/ID/HASH`, or under
///   `/channels/`, `/groups/…/videos/`, `/showcase/…/video/`): its player,
///   `player.vimeo.com/video/ID` (with `?h=HASH` for an unlisted one), with
///   the page as referer;
/// * any other frame: itself, with the site that embeds it as referer when
///   the frame is another address.
///
/// The embedding page goes as its origin only (`https://blog.example/`), as
/// a browser's default referrer policy sends it across sites: enough for a
/// player that checks where it is embedded, nothing of the page's path.
pub(crate) fn site_target(page: &str, embedder: Option<&str>) -> (String, Option<String>) {
    let embedder = embedder
        .filter(|e| http_url(e) && !same_origin(e, page))
        .and_then(|e| url::Url::parse(e).ok())
        .map(|e| e.origin().ascii_serialization() + "/");
    let Ok(u) = url::Url::parse(page) else { return (page.to_string(), embedder) };
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "vimeo.com" || host == "www.vimeo.com" {
        let segs: Vec<&str> = u.path_segments().map(|s| s.filter(|x| !x.is_empty()).collect()).unwrap_or_default();
        let at = segs.iter().position(|s| (5..=12).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()));
        let shaped = match (at, segs.first().copied()) {
            (Some(0), _) => true,
            (Some(i), Some("channels" | "groups" | "showcase" | "album")) => i >= 2,
            _ => false,
        };
        if let (Some(i), true) = (at, shaped) {
            let id = segs[i];
            let hash = segs
                .get(i + 1)
                .copied()
                .filter(|h| hex_hash(h))
                .map(str::to_string)
                .or_else(|| u.query_pairs().find(|(k, _)| k == "h").map(|(_, v)| v.into_owned()).filter(|h| hex_hash(h)));
            let player = match hash {
                Some(h) => format!("https://player.vimeo.com/video/{id}?h={h}"),
                None => format!("https://player.vimeo.com/video/{id}"),
            };
            return (player, Some(embedder.unwrap_or_else(|| page.to_string())));
        }
    }
    (page.to_string(), embedder)
}

fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

/// Checks on the Video Intelligence fields of a request (all optional).
pub(crate) fn validate_media_request(m: &MediaRequest) -> ApiResult<()> {
    let id_ok = |s: &str| !s.is_empty() && s.len() <= 300 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+:,-".contains(&b));
    if let Some(sel) = &m.selection {
        for id in [&sel.video_format, &sel.audio_format].into_iter().flatten() {
            if !id_ok(id) {
                return Err(CoreApiError::InvalidRequest("a format choice is not one VoltGet offered".into()));
            }
        }
    }
    if m.subtitles.len() > 32 || m.subtitles.iter().any(|k| k.is_empty() || k.len() > 35 || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')) {
        return Err(CoreApiError::InvalidRequest("subtitle choices must be language tags".into()));
    }
    if m.title_hint.as_deref().is_some_and(|t| t.chars().count() > MAX_MEDIA_TITLE_CHARS || t.chars().any(char::is_control)) {
        return Err(CoreApiError::InvalidRequest("the title is too long or has control characters".into()));
    }
    if m.kind == MediaKind::File && !matches!(m.quality, MediaQuality::Audio | MediaQuality::Mp3 | MediaQuality::Best) {
        return Err(CoreApiError::InvalidRequest("a media file is downloaded as it is, as its audio, or as an MP3".into()));
    }
    Ok(())
}

/// The exact video variant a stream choice names:
/// `hls:<h>:<bw>:<codecs>:<mark>` or `dash2:<h>:<bw>:<codecs>:<id>`. Choices
/// saved by an earlier VoltGet: `hls:<h>:<bw>:<codecs>` and `dash:<id>`.
pub(crate) fn video_pick(sel: Option<&MediaSelection>) -> Option<voltget_media::plan::VideoPick> {
    let v = sel?.video_format.as_deref()?;
    if let Some(id) = v.strip_prefix("dash:") {
        return Some(voltget_media::plan::VideoPick { id: Some(id.to_string()), ..Default::default() });
    }
    let (rest, dash) = match v.strip_prefix("hls:") {
        Some(r) => (r, false),
        None => (v.strip_prefix("dash2:")?, true),
    };
    let mut parts = rest.splitn(4, ':');
    let height = parts.next()?.parse::<u32>().ok().filter(|h| *h > 0);
    let bandwidth = parts.next()?.parse::<u64>().ok()?;
    let codecs = parts.next().filter(|c| !c.is_empty()).map(str::to_string);
    let last = parts.next().filter(|m| !m.is_empty()).map(str::to_string);
    let (id, mark) = if dash { (last, None) } else { (None, last) };
    Some(voltget_media::plan::VideoPick { id, height, bandwidth, codecs, mark })
}

/// Characters a format id may have to be sent back and forth ([`validate_media_request`]).
fn plain_id(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+:,-".contains(&b))
}

/// The formats a manifest's report describes, as quality intelligence sees
/// them. HLS variants carry their sound (inside, or as a rendition VoltGet
/// combines); DASH keeps video and audio apart.
fn native_formats(r: &StreamReport) -> (Vec<SourceFormat>, HashMap<String, String>) {
    let duration = r.duration.map(|d| d.as_secs_f64());
    let mut out = Vec::new();
    let mut langs = HashMap::new();
    let is_dash = r.format == ProbeFormat::Dash;
    // What an HLS stream's segments are, joined: MP4 pieces or a TS.
    let piece = if r.features.fmp4 { "mp4" } else { "ts" };
    for v in &r.video {
        let codecs: Vec<String> = v.codecs.as_deref().unwrap_or("").split(',').map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
        let vcodec = codecs.iter().map(|c| VideoCodec::from_codec(c)).find(|c| *c != VideoCodec::Other);
        let acodec = codecs.iter().map(|c| AudioCodec::from_codec(c)).find(|c| *c != AudioCodec::Other);
        let id = if is_dash {
            // An id that cannot travel is left out: its numbers say it.
            let id = v.id.as_deref().filter(|i| plain_id(i)).unwrap_or_default();
            format!("dash2:{}:{}:{}:{id}", v.height.unwrap_or(0), v.bandwidth, v.codecs.as_deref().unwrap_or_default().replace(' ', ""))
        } else {
            format!("hls:{}:{}:{}:{}", v.height.unwrap_or(0), v.bandwidth, v.codecs.as_deref().unwrap_or_default(), v.mark.as_deref().unwrap_or_default())
        };
        let size = match duration {
            Some(d) if v.bandwidth > 0 => Size::Estimated((v.bandwidth as f64 / 8.0 * d) as u64),
            _ => Size::Unknown,
        };
        out.push(SourceFormat {
            id,
            has_video: true,
            // HLS: the variant's sound comes with it (or is combined from its
            // rendition by VoltGet); DASH: audio is its own set.
            has_audio: !is_dash,
            height: v.height,
            width: v.width,
            fps: v.fps,
            vcodec: vcodec.or(Some(VideoCodec::Other)),
            acodec: if is_dash { None } else { acodec },
            container: Some(if is_dash { dash_container(vcodec) } else { piece }.into()),
            bitrate: Some(v.bandwidth),
            size,
            delivery: if is_dash { Delivery::Dash } else { Delivery::Hls },
            ..Default::default()
        });
    }
    // A media playlist on its own (a player that loads no master, or the
    // one rendition it chose): the stream as it is, one choice. Its download
    // plans the media playlist itself (`plan_hls`), so the id names nothing
    // to pick (round 93; it was offered nothing and called unsupported).
    if r.video.is_empty() && r.audio.is_empty() && r.format != ProbeFormat::Dash && r.verdict == Verdict::Downloadable {
        out.push(SourceFormat {
            id: "hls:0:0:".into(),
            has_video: true,
            has_audio: true,
            container: Some(piece.into()),
            size: Size::Unknown,
            delivery: Delivery::Hls,
            ..Default::default()
        });
    }
    // Audio tracks: one per language, as the manifest lists them.
    for (i, a) in r.audio.iter().enumerate() {
        let id = format!("audio:{i}");
        if let Some(l) = &a.language {
            langs.insert(id.clone(), l.clone());
        }
        out.push(SourceFormat {
            id,
            has_audio: true,
            language: a.language.clone(),
            default_audio: a.default,
            acodec: Some(AudioCodec::Aac),
            container: Some(if is_dash { "m4a".into() } else { "ts".into() }),
            delivery: if is_dash { Delivery::Dash } else { Delivery::Hls },
            ..Default::default()
        });
    }
    (out, langs)
}

/// DASH video is delivered as MP4 pieces, except VP8 (WebM's own).
fn dash_container(v: Option<VideoCodec>) -> &'static str {
    if v == Some(VideoCodec::Vp8) { "webm" } else { "mp4" }
}

fn site_formats(x: &voltget_helpers::ytdlp::Extraction) -> Vec<SourceFormat> {
    x.formats
        .iter()
        .filter(|f| !f.drm && (f.has_video || f.has_audio))
        .map(|f| SourceFormat {
            id: f.format_id.clone(),
            has_video: f.has_video,
            has_audio: f.has_audio,
            height: f.height,
            width: f.width,
            fps: f.fps,
            vcodec: f.vcodec.as_deref().map(VideoCodec::from_codec),
            acodec: f.acodec.as_deref().map(AudioCodec::from_codec),
            hdr: f.hdr,
            container: Some(if f.ext.is_empty() { "mp4".into() } else { f.ext.clone() }),
            bitrate: f.tbr.map(|k| (k * 1000.0) as u64),
            audio_bitrate: f.abr.map(|k| (k * 1000.0) as u64),
            language: f.language.clone(),
            default_audio: f.language_preference.is_some_and(|p| p >= 10),
            size: match (f.filesize, f.filesize_approx) {
                (Some(b), _) => Size::Exact(b),
                (None, Some(b)) => Size::Estimated(b),
                _ => Size::Unknown,
            },
            delivery: match f.delivery {
                Some(voltget_helpers::ytdlp::Delivery::Direct) => Delivery::Direct,
                Some(voltget_helpers::ytdlp::Delivery::Hls) => Delivery::Hls,
                Some(voltget_helpers::ytdlp::Delivery::Dash) => Delivery::Dash,
                None => Delivery::Extractor,
            },
        })
        .collect()
}

/// [`outputs`] of every choice, as [`Entry`] keeps them.
fn all_outputs(cs: &[choices::Choice], formats: &[SourceFormat], ffmpeg: bool) -> HashMap<String, Vec<MediaContainer>> {
    cs.iter().map(|c| (c.id.clone(), outputs(c, formats, ffmpeg).into_iter().map(|o| o.0).collect())).collect()
}

fn to_values(cs: &[choices::Choice], formats: &[SourceFormat], ffmpeg: bool) -> Vec<serde_json::Value> {
    cs.iter()
        .filter_map(|c| {
            let mut v = serde_json::to_value(c).ok()?;
            v["outputs"] = outputs(c, formats, ffmpeg).into_iter().map(|(id, container, processing)| serde_json::json!({ "id": id, "container": container, "processing": processing })).collect();
            Some(v)
        })
        .collect()
}

/// The word for a failure ([`MediaAnalysis::code`]).
fn word(code: ErrorCode, url: Option<&str>) -> &'static str {
    use ErrorCode as C;
    let ended = || url.and_then(crate::media_job::address_ends).is_some_and(|t| t <= crate::unix_now());
    match code {
        C::HttpUnauthorized | C::HttpForbidden | C::HttpGone | C::HttpNotFound if ended() => "expired",
        C::HttpUnauthorized | C::HttpForbidden => "refused",
        C::HttpNotFound | C::HttpGone => "gone",
        C::Timeout | C::Stalled => "timed_out",
        C::HttpServerError | C::HttpThrottled => "server_busy",
        C::DnsFailed | C::ConnectionFailed | C::TlsFailed | C::NoAdapter | C::ProxyFailed | C::ProxyAuthRejected => "network",
        C::MediaDrmProtected => "protected",
        C::MediaHelperMissing | C::MediaHelperRejected => "helper_missing",
        C::MediaNotAStream | C::MediaManifestInvalid => "not_readable",
        C::MediaUnsupported => "unsupported",
        _ => "failed",
    }
}

/// The same, from what the site reader says of a page.
fn site_word(said: &str) -> &'static str {
    let s = said.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| s.contains(w));
    if has(&["unsupported url"]) {
        "unsupported"
    } else if has(&["sign in", "log in", "login", "cookies", "private video", "members-only", "registered users"]) {
        "sign_in"
    } else if has(&["your country", "your location", "geo restrict", "geo-restrict"]) {
        "region"
    } else if has(&["http error 404", "http error 410", "removed", "unavailable", "does not exist", "no longer"]) {
        "gone"
    } else if has(&["http error 401", "http error 403"]) {
        "refused"
    } else if has(&["http error 429", "http error 5"]) {
        "server_busy"
    } else if has(&["timed out", "timeout"]) {
        "timed_out"
    } else if has(&["unable to connect", "connection", "name resolution", "getaddrinfo"]) {
        "network"
    } else if has(&["drm"]) {
        "protected"
    } else {
        "failed"
    }
}

fn answer(id: String, state: MediaAnalysisState, engine: &str, reason: Option<String>, can_process: bool) -> MediaAnalysis {
    MediaAnalysis {
        analysis_id: id,
        state,
        title: None,
        duration_secs: None,
        engine: engine.into(),
        video: Vec::new(),
        audio: Vec::new(),
        audio_languages: Vec::new(),
        subtitles: Vec::new(),
        reason,
        can_process,
        existing: Vec::new(),
        code: match state {
            MediaAnalysisState::Protected => Some("protected".into()),
            MediaAnalysisState::Unsupported => Some("unsupported".into()),
            MediaAnalysisState::Unavailable | MediaAnalysisState::Error => Some("failed".into()),
            MediaAnalysisState::Ready | MediaAnalysisState::Live => None,
        },
        partial: false,
    }
}

fn coded(mut a: MediaAnalysis, code: &str) -> MediaAnalysis {
    a.code = Some(code.into());
    a
}

/// An answer that settles an analysis: choices, a live stream, or protection.
fn clear(state: MediaAnalysisState) -> bool {
    matches!(state, MediaAnalysisState::Ready | MediaAnalysisState::Live | MediaAnalysisState::Protected)
}

impl Entry {
    /// Whether `container` was among the outputs shown for `c`.
    fn offers(&self, c: &choices::Choice, container: MediaContainer) -> bool {
        self.outputs.get(&c.id).is_some_and(|o| o.contains(&container))
    }
}

impl CoreState {
    /// Read a page's media and say exactly what can be downloaded from it.
    pub async fn analyze_media(self: &Arc<Self>, req: MediaAnalyzeRequest) -> ApiResult<MediaAnalysis> {
        self.analyze_media_with(req, None).await
    }

    /// [`Self::analyze_media`], telling `on_partial` every answer that can be
    /// used before the last one: choices taken from it stay good. The same
    /// question asked twice is read once ([`crate::media_flight`]), and
    /// nothing goes on once the returned future is dropped by all who asked.
    pub async fn analyze_media_with(self: &Arc<Self>, req: MediaAnalyzeRequest, on_partial: Option<&(dyn Fn(MediaAnalysis) + Send + Sync)>) -> ApiResult<MediaAnalysis> {
        if !http_url(&req.page_url) {
            return Err(CoreApiError::InvalidRequest("the page's address must be http:// or https://".into()));
        }
        if req.candidates.len() > MAX_CANDIDATES || req.candidates.iter().any(|c| !http_url(&c.url)) {
            return Err(CoreApiError::InvalidRequest("a media address is not http:// or https://".into()));
        }
        if req.page_title.as_deref().is_some_and(|t| t.chars().count() > MAX_MEDIA_TITLE_CHARS) {
            return Err(CoreApiError::InvalidRequest("the page title is too long".into()));
        }
        let asked = Instant::now();
        let progressive = on_partial.is_some();
        let key = crate::media_flight::key(&req, progressive);
        if req.fresh {
            self.flights.forget(&key);
        } else if let Some(mut a) = self.flights.kept(&key) {
            let route = store().lock().unwrap().get(&a.analysis_id).map(|e| e.route.clone());
            if let Some(route) = route {
                let of = match &route {
                    Route::Native { url, .. } | Route::File { url, .. } => url.as_str(),
                    Route::Site { .. } => req.page_url.as_str(),
                };
                a.existing = self.existing_for(of).await;
                tracing::info!(state = ?a.state, engine = %a.engine, ms = asked.elapsed().as_millis() as u64, "media analysis: answered again");
                return Ok(a);
            }
        }
        let first = std::sync::atomic::AtomicU64::new(0);
        let tell = |a: MediaAnalysis| {
            let _ = first.compare_exchange(0, asked.elapsed().as_millis().max(1) as u64, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed);
            if let Some(f) = on_partial {
                f(a);
            }
        };
        let (me, k, manifests, others) = (
            self.clone(),
            key.clone(),
            req.candidates.iter().filter(|c| matches!(c.kind, MediaCandidateKind::Hls | MediaCandidateKind::Dash)).count(),
            req.candidates.iter().filter(|c| matches!(c.kind, MediaCandidateKind::Video | MediaCandidateKind::Audio)).count(),
        );
        let (r, joined) = self
            .flights
            .join(&key, progressive, progressive.then_some(&tell as &(dyn Fn(MediaAnalysis) + Send + Sync)), move |report| {
                // Boxed: an analysis is a large future.
                Box::pin(async move {
                    let urls: Vec<String> = req.candidates.iter().map(|c| c.url.clone()).collect();
                    let r = match tokio::time::timeout(ANALYSIS_LIMIT, me.read_media(&req, &report)).await {
                        Ok(Ok(a)) if clear(a.state) => Ok(a),
                        Ok(r) => report.last_partial().map(Ok).unwrap_or(r),
                        Err(_) => Ok(report.last_partial().unwrap_or_else(|| {
                            coded(answer(String::new(), MediaAnalysisState::Error, "native", Some("Reading this video took too long.".into()), false), "timed_out")
                        })),
                    }
                    .map(|a| MediaAnalysis { partial: false, ..a });
                    if let Ok(a) = &r {
                        me.flights.keep(&k, a, crate::media_job::keep_for(urls.iter().map(String::as_str), TTL));
                    }
                    r
                })
            })
            .await;
        // What a slow or failed analysis was, for the diagnostics report: no
        // address, title or site.
        let ms = asked.elapsed().as_millis() as u64;
        let first_ms = first.load(std::sync::atomic::Ordering::Relaxed);
        match &r {
            Ok(a) => tracing::info!(state = ?a.state, code = a.code.as_deref().unwrap_or("-"), engine = %a.engine, choices = a.video.len() + a.audio.len(), manifests, files = others, first_ms, ms, joined, "media analysis"),
            Err(_) => tracing::info!(state = "error", manifests, files = others, first_ms, ms, joined, "media analysis"),
        }
        r
    }

    async fn read_media(self: &Arc<Self>, req: &MediaAnalyzeRequest, report: &Reporter) -> ApiResult<MediaAnalysis> {
        let helpers = self.media_helpers().await;
        let ffmpeg = helpers.ffmpeg.status == HelperStatus::Ready;
        let ytdlp = helpers.yt_dlp.status == HelperStatus::Ready;
        let page_title = req.page_title.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);

        let manifest = req.candidates.iter().find(|c| matches!(c.kind, MediaCandidateKind::Hls | MediaCandidateKind::Dash));
        let file = req.candidates.iter().find(|c| matches!(c.kind, MediaCandidateKind::Video | MediaCandidateKind::Audio));

        // 1. The manifest the player itself loaded: one GET, read natively.
        //    A clear answer (ready, live, protected) is final; anything else
        //    is kept to fall back on while the site reader tries.
        let mut native_answer: Option<ApiResult<MediaAnalysis>> = None;
        if manifest.is_some() {
            let a = self.best_manifest(req, ffmpeg, page_title.clone()).await;
            let settled = matches!(&a, Ok(x) if clear(x.state));
            if settled || !ytdlp {
                if let (true, true, Ok(native)) = (ytdlp, report.progressive, &a) {
                    if self.worth_one_file(req, native) {
                        report.partial(native);
                        if let Some(more) = self.with_one_file(req, ffmpeg, native).await {
                            return Ok(more);
                        }
                    }
                }
                return a;
            }
            match &a {
                Ok(x) => tracing::info!(state = ?x.state, "the captured manifest gave no choice; trying the site reader"),
                Err(e) => tracing::info!(error = %e, "the captured manifest could not be read; trying the site reader"),
            }
            native_answer = Some(a);
        }
        // 2. The site reader: a known video site, a manifest that failed, or
        //    a page where the browser saw nothing. What the browser saw is
        //    offered meanwhile, and any failure of the reader falls back on it.
        let mut seen: Option<MediaAnalysis> = None;
        if ytdlp && (site_first(&req.page_url) || native_answer.is_some() || file.is_none()) {
            if let (Some(f), true) = (file, report.progressive) {
                let a = self.analyze_file(req, f, ffmpeg, page_title.clone()).await;
                report.partial(&a);
                seen = Some(a);
            }
            let nothing_else = native_answer.is_none() && file.is_none();
            match self.analyze_site(req, ffmpeg).await {
                Ok(a) if clear(a.state) => {
                    return Ok(match &seen {
                        Some(s) if a.state == MediaAnalysisState::Ready => append(s, &a, |_| true, None),
                        _ => a,
                    })
                }
                Ok(a) if nothing_else => return Ok(a),
                Err(e) if nothing_else => return Err(e),
                Ok(a) => tracing::info!(state = ?a.state, code = ?a.code, "the site reader gave no choice; using what the browser saw"),
                Err(e) => tracing::info!(error = %e, "site extraction failed; using what the browser saw"),
            }
        }
        if let Some(s) = seen {
            return Ok(s);
        }
        if let Some(f) = file {
            return Ok(self.analyze_file(req, f, ffmpeg, page_title).await);
        }
        if let Some(a) = native_answer {
            return a;
        }
        let (reason, code) = if ytdlp {
            ("VoltGet found no video it can download on this page.", "no_video")
        } else {
            ("This player does not expose a video file or stream VoltGet can read.", "no_video")
        };
        Ok(coded(answer(String::new(), MediaAnalysisState::Unsupported, "native", Some(reason.into()), ffmpeg), code))
    }

    /// Whether the site reader is asked for one whole file of a captured
    /// stream: on a video site, when the stream is large enough for that to
    /// matter ([`ONE_FILE_WORTH`]).
    fn worth_one_file(&self, req: &MediaAnalyzeRequest, native: &MediaAnalysis) -> bool {
        if native.state != MediaAnalysisState::Ready || !site_first(&req.page_url) {
            return false;
        }
        let Some(rec) = recommended(&native.video) else { return false };
        match rec.get("size").and_then(|s| s.get("bytes")).and_then(serde_json::Value::as_u64) {
            Some(bytes) => bytes >= ONE_FILE_WORTH,
            None => native.duration_secs.is_some_and(|d| d >= ONE_FILE_WORTH_SECS),
        }
    }

    /// The captured stream's choices and, after them, the site's own when it
    /// is the same picture (or a better one) as one whole file: one file
    /// downloads with many connections at once, a stream segment by segment
    /// (round 93: Vimeo's 720p as one MP4, 78 Mbit/s; the same 720p as HLS,
    /// 54.5 Mbit/s).
    async fn with_one_file(self: &Arc<Self>, req: &MediaAnalyzeRequest, ffmpeg: bool, native: &MediaAnalysis) -> Option<MediaAnalysis> {
        let height = recommended(&native.video).and_then(|c| c.get("height")).and_then(serde_json::Value::as_u64).unwrap_or(0);
        let started = Instant::now();
        let (site, one_file) = match tokio::time::timeout(ONE_FILE_WAIT, self.analyze_site_detail(req, ffmpeg)).await {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                tracing::info!(error = %e, "the site reader could not say whether one file exists; keeping the stream");
                return None;
            }
            Err(_) => {
                tracing::info!(waited_ms = started.elapsed().as_millis() as u64, "the site reader was too slow; keeping the stream");
                return None;
            }
        };
        let rec = recommended(&site.video).cloned();
        let site_height = rec.as_ref().and_then(|c| c.get("height")).and_then(serde_json::Value::as_u64).unwrap_or(0);
        let take = site.state == MediaAnalysisState::Ready && one_file && site_height >= height;
        tracing::info!(take, height, site_height, one_file, waited_ms = started.elapsed().as_millis() as u64, "asked the site reader for one whole file");
        let id = rec.as_ref().map(|c| option_id(c).to_string()).filter(|_| take);
        let Some(id) = id else {
            drop_entry(&site.analysis_id);
            return None;
        };
        Some(append(native, &site, |v| option_id(v) == id, Some("one_file")))
    }

    /// The captured manifest that is the whole presentation. A player loads
    /// its master playlist and then the variant (and audio) playlists it
    /// picks, newest first in the list: the newest is often one variant, a
    /// single quality without its audio. Up to [`MAX_MANIFESTS_READ`] are
    /// read, all at once, one GET each. The newest that offers a choice of
    /// qualities is it, and is not held up by a slow newer one for longer
    /// than [`NEWER_WAIT`]; else the one with the most choices, else the
    /// first answer. Protection is believed once every newer one has spoken.
    async fn best_manifest(self: &Arc<Self>, req: &MediaAnalyzeRequest, ffmpeg: bool, page_title: Option<String>) -> ApiResult<MediaAnalysis> {
        let mut seen = std::collections::HashSet::new();
        let manifests: Vec<MediaCandidate> = req
            .candidates
            .iter()
            .filter(|c| matches!(c.kind, MediaCandidateKind::Hls | MediaCandidateKind::Dash))
            .filter(|c| seen.insert(c.url.split('#').next().unwrap_or(&c.url).to_string()))
            .take(MAX_MANIFESTS_READ)
            .cloned()
            .collect();
        // Of another length than the video the person pointed at: an advert,
        // or another player's.
        let other = |a: &ApiResult<MediaAnalysis>| match (a, req.duration_ms) {
            (Ok(x), Some(ms)) => x.duration_secs.is_some_and(|d| (d - ms as f64 / 1000.0).abs() > (ms as f64 / 1000.0 * 0.02).max(2.0)),
            _ => false,
        };
        let score = |a: &ApiResult<MediaAnalysis>| match a {
            _ if other(a) => 1,
            Ok(x) if matches!(x.state, MediaAnalysisState::Ready | MediaAnalysisState::Live) => 2 + x.video.len() * 4 + x.audio.len(),
            Ok(_) => 1,
            Err(_) => 0,
        };
        let whole = |a: &ApiResult<MediaAnalysis>| matches!(a, Ok(x) if matches!(x.state, MediaAnalysisState::Ready | MediaAnalysisState::Live) && x.video.len() > 1) && !other(a);
        let protected = |a: &ApiResult<MediaAnalysis>| matches!(a, Ok(x) if x.state == MediaAnalysisState::Protected);

        let mut answers: Vec<Option<ApiResult<MediaAnalysis>>> = manifests.iter().map(|_| None).collect();
        // Dropped with this future: what is still being read stops.
        let mut reads = tokio::task::JoinSet::new();
        for (i, m) in manifests.into_iter().enumerate() {
            let (me, req, title) = (self.clone(), req.clone(), page_title.clone());
            reads.spawn(async move {
                let _turn = MANIFEST_READS.acquire().await;
                (i, me.analyze_native(&req, &m, ffmpeg, title).await)
            });
        }
        let mut patience: Option<tokio::time::Instant> = None;
        let chosen = loop {
            let newer_done = |i: usize| answers[..i].iter().all(Option::is_some);
            let first = answers.iter().position(|a| a.as_ref().is_some_and(|a| whole(a) || protected(a)));
            if let Some(i) = first.filter(|i| newer_done(*i)) {
                break Some(i);
            }
            let ready = answers.iter().position(|a| a.as_ref().is_some_and(whole));
            if ready.is_some() && patience.is_none() {
                patience = Some(tokio::time::Instant::now() + NEWER_WAIT);
            }
            let next = match patience {
                Some(until) => match tokio::time::timeout_at(until, reads.join_next()).await {
                    Ok(n) => n,
                    Err(_) => break ready,
                },
                None => reads.join_next().await,
            };
            match next {
                Some(Ok((i, a))) => answers[i] = Some(a),
                Some(Err(e)) => tracing::warn!(error = %e, "reading a manifest stopped unexpectedly"),
                None => {
                    let mut best: Option<usize> = None;
                    for (i, a) in answers.iter().enumerate() {
                        if let Some(a) = a {
                            if best.and_then(|b| answers[b].as_ref()).is_none_or(|b| score(a) > score(b)) {
                                best = Some(i);
                            }
                        }
                    }
                    break best;
                }
            }
        };
        // Where several players share the frame, one of another length is not
        // offered at all rather than offered as this one's.
        let chosen = chosen.filter(|i| !(req.several && answers[*i].as_ref().is_some_and(other)));
        if chosen.is_none() && answers.iter().flatten().any(other) {
            answers.iter().flatten().flatten().for_each(|a| drop_entry(&a.analysis_id));
            return Ok(coded(answer(String::new(), MediaAnalysisState::Unsupported, "native", Some("None of the streams this page loaded is this video.".into()), ffmpeg), "no_video"));
        }
        for (i, a) in answers.iter().enumerate() {
            if let (true, Some(Ok(a))) = (Some(i) != chosen, a) {
                drop_entry(&a.analysis_id);
            }
        }
        chosen.and_then(|i| answers[i].take()).unwrap_or_else(|| Err(CoreApiError::InvalidRequest("no manifest".into())))
    }

    async fn analyze_native(&self, req: &MediaAnalyzeRequest, m: &MediaCandidate, ffmpeg: bool, page_title: Option<String>) -> ApiResult<MediaAnalysis> {
        let cookie = m.cookie.clone().or_else(|| same_origin(&m.url, &req.page_url).then(|| req.cookie.clone()).flatten());
        let probe_req = CreateDownloadRequest {
            cookie: cookie.clone(),
            referer: Some(req.page_url.clone()),
            user_agent: req.user_agent.clone(),
            source: Some(DownloadSource { kind: DownloadSourceKind::BrowserAdd, browser: req.browser.clone(), private: req.private }),
            media: Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best)),
            ..CreateDownloadRequest::new(m.url.clone(), "")
        };
        let report = match self.probe_stream_coded(&probe_req).await {
            Ok(r) => r,
            Err((e, code)) => return Ok(coded(answer(String::new(), MediaAnalysisState::Unavailable, "native", Some(e.to_string()), ffmpeg), word(code, Some(&m.url)))),
        };
        if matches!(report.protection, Protection::Drm { .. }) {
            return Ok(answer(String::new(), MediaAnalysisState::Protected, "native", Some("This video is protected (DRM). VoltGet does not download protected media.".into()), ffmpeg));
        }
        if let Verdict::Refused(why) = &report.verdict {
            if !matches!(report.presentation, Presentation::Live | Presentation::Event) {
                return Ok(answer(String::new(), MediaAnalysisState::Unsupported, "native", Some(why.to_string()), ffmpeg));
            }
        }
        let live = matches!(report.presentation, Presentation::Live | Presentation::Event);
        let (formats, languages) = native_formats(&report);
        let copier = self.config.track_tool.as_ref().map(|t| t.copier());
        let ctx = choices::Context { ffmpeg, copier: copier.clone(), language: None, duration_secs: report.duration.map(|d| d.as_secs_f64()) };
        let mut offer = choices::build(&formats, &ctx);
        // Sound and picture in one file: audio alone would be refused once
        // asked for ("no separate audio track"), so it is not offered.
        if !report.audio_alone {
            offer.audio.clear();
        }
        // HLS variants with a separate audio rendition are combined by VoltGet.
        if report.format != ProbeFormat::Dash && !report.audio.is_empty() {
            for c in offer.video.iter_mut() {
                c.processing = choices::Processing::Merge;
                c.needs_ffmpeg = ffmpeg;
            }
            if !ffmpeg {
                offer.video.retain_mut(|c| {
                    let into = copier.as_ref().and_then(|k| k.container(Some(c.vcodec), Some(c.acodec)));
                    if let Some(into) = into {
                        c.container = into.into();
                    }
                    into.is_some()
                });
            }
        }
        let subtitles = report
            .subtitles
            .iter()
            .filter_map(|s| s.language.clone())
            .map(|l| MediaSubtitleOption { key: l.clone(), language: l, name: None, automatic: false, formats: vec!["vtt".into()] })
            .collect();
        let mut all = offer.video.clone();
        all.extend(offer.audio.clone());
        let existing = self.existing_for(&m.url).await;
        let entry = Entry {
            created: Instant::now(),
            route: Route::Native { url: m.url.clone(), cookie },
            request: req.clone(),
            title: page_title.clone(),
            outputs: all_outputs(&all, &formats, ffmpeg),
            choices: all,
            languages,
            added: HashMap::new(),
        };
        let id = keep(entry);
        Ok(MediaAnalysis {
            analysis_id: id,
            state: if live { MediaAnalysisState::Live } else if offer.video.is_empty() && offer.audio.is_empty() { MediaAnalysisState::Unsupported } else { MediaAnalysisState::Ready },
            title: page_title,
            duration_secs: report.duration.map(|d| d.as_secs_f64()),
            engine: "native".into(),
            video: to_values(&offer.video, &formats, ffmpeg),
            audio: to_values(&offer.audio, &formats, ffmpeg),
            code: None,
            partial: false,
            audio_languages: offer.languages,
            subtitles,
            reason: live.then(|| "A live stream: VoltGet records it until you stop it.".to_string()),
            can_process: ffmpeg || copier.is_some(),
            existing,
        })
    }

    async fn analyze_file(&self, req: &MediaAnalyzeRequest, f: &MediaCandidate, ffmpeg: bool, page_title: Option<String>) -> MediaAnalysis {
        let ext = url::Url::parse(&f.url)
            .ok()
            .and_then(|u| u.path_segments().and_then(|mut s| s.next_back()).and_then(|n| n.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())))
            .filter(|e| e.len() <= 5 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or_else(|| if f.kind == MediaCandidateKind::Audio { "m4a".into() } else { "mp4".into() });
        let is_video = f.kind == MediaCandidateKind::Video;
        let size = f.size.map(Size::Exact).unwrap_or(Size::Unknown);
        let format = SourceFormat {
            id: "file".into(),
            has_video: is_video,
            has_audio: true,
            container: Some(ext.clone()),
            size,
            delivery: Delivery::Direct,
            acodec: match ext.as_str() {
                "mp3" => Some(AudioCodec::Mp3),
                "m4a" | "aac" => Some(AudioCodec::Aac),
                "opus" => Some(AudioCodec::Opus),
                "ogg" | "oga" => Some(AudioCodec::Vorbis),
                "flac" => Some(AudioCodec::Flac),
                _ => None,
            },
            ..Default::default()
        };
        let copier = self.config.track_tool.as_ref().map(|t| t.copier()).filter(|_| !ffmpeg);
        let copies = copier.is_some();
        // Its sound is Opus as good as always; not offered where it could
        // only fail once the whole file is here.
        let deaf = ext == "webm" && copier.as_ref().is_some_and(|k| !k.opus);
        let ctx = choices::Context { ffmpeg, copier, language: None, duration_secs: None };
        let mut offer = choices::build(std::slice::from_ref(&format), &ctx);
        if deaf && is_video {
            offer.audio.clear();
        }
        for c in offer.video.iter_mut() {
            c.label = format!("Original file · {}", ext.to_ascii_uppercase());
            c.recommended = true;
        }
        // Audio from a file: the codec is known only once it is downloaded,
        // so the original's label says what it is when the name does.
        for c in offer.audio.iter_mut().filter(|c| c.kind == ChoiceKind::AudioOriginal) {
            if format.acodec.is_none() {
                c.label = "Original audio (copied from the video)".into();
                c.container = "audio".into();
            }
        }
        let mut all = offer.video.clone();
        all.extend(offer.audio.clone());
        let cookie = f.cookie.clone().or_else(|| same_origin(&f.url, &req.page_url).then(|| req.cookie.clone()).flatten());
        let existing = self.existing_for(&f.url).await;
        let id = keep(Entry { created: Instant::now(), route: Route::File { url: f.url.clone(), cookie }, request: req.clone(), title: page_title.clone(), outputs: all_outputs(&all, std::slice::from_ref(&format), ffmpeg), choices: all, languages: HashMap::new(), added: HashMap::new() });
        MediaAnalysis {
            analysis_id: id,
            state: MediaAnalysisState::Ready,
            title: page_title,
            duration_secs: None,
            engine: "native".into(),
            video: to_values(&offer.video, std::slice::from_ref(&format), ffmpeg),
            audio: to_values(&offer.audio, std::slice::from_ref(&format), ffmpeg),
            code: None,
            partial: false,
            audio_languages: Vec::new(),
            subtitles: Vec::new(),
            reason: None,
            can_process: ffmpeg || copies,
            existing,
        }
    }

    async fn analyze_site(self: &Arc<Self>, req: &MediaAnalyzeRequest, ffmpeg: bool) -> ApiResult<MediaAnalysis> {
        let mut one_file = false;
        self.analyze_site_inner(req, ffmpeg, &mut one_file).await
    }

    /// [`Self::analyze_site`], and whether its recommended choice is one
    /// whole file (picture and sound together, fetched as it is).
    async fn analyze_site_detail(self: &Arc<Self>, req: &MediaAnalyzeRequest, ffmpeg: bool) -> ApiResult<(MediaAnalysis, bool)> {
        let mut one_file = false;
        let a = self.analyze_site_inner(req, ffmpeg, &mut one_file).await?;
        Ok((a, one_file))
    }

    async fn analyze_site_inner(&self, req: &MediaAnalyzeRequest, ffmpeg: bool, one_file: &mut bool) -> ApiResult<MediaAnalysis> {
        let Some(helpers) = self.current_helpers() else {
            return Ok(answer(String::new(), MediaAnalysisState::Unsupported, "site", Some("The site reader is not available.".into()), ffmpeg));
        };
        let (target, referer) = site_target(&req.page_url, req.embedder_url.as_deref());
        let page = url::Url::parse(&target).map_err(|_| CoreApiError::InvalidRequest("not a valid page address".into()))?;
        let referer_url = referer.as_deref().and_then(|r| url::Url::parse(r).ok());
        let mut ctx = voltget_core::net::context::RequestContext::for_url(&target).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;
        ctx.cookie = req.cookie.clone();
        ctx.referer = None;
        if req.user_agent.as_deref().is_some_and(|u| !u.trim().is_empty()) {
            ctx.user_agent = req.user_agent.clone();
        }
        // Browser-sourced: never a local destination.
        ctx.local_destinations = voltget_core::net::context::LocalDestinations::Deny;
        let proxy = self.engine_proxy(&req.page_url).await?;
        // The adapter the site reader's requests leave over when there is no
        // proxy: the first the user's rules allow, as for a probe (O-MED-D5b).
        let Some(iface) = self.select_interfaces(&DownloadPolicy::default(), false).await.adapters.first().map(|a| (**a).clone()) else {
            return Ok(answer(String::new(), MediaAnalysisState::Error, "site", Some("No usable network adapter is available.".into()), ffmpeg)).map(|a| coded(a, "network"));
        };
        let work = self.config.state_dir.join("analysis").join(new_id());
        let _turn = SITE_READERS.acquire().await;
        let extraction = match crate::media_job::extract_for_analysis(&page, &ctx, referer_url.as_ref(), &helpers, proxy, iface, &work, req.private, req.fresh).await {
            Ok(x) => x,
            Err(e) => {
                let mapped = crate::map_media_failure(&e);
                let state = match &e {
                    crate::media_job::MediaFailure::Extraction(voltget_helpers::ytdlp::YtDlpError::ExtractorFailed(m))
                        if m.contains("Unsupported URL") || m.contains("unsupported URL") =>
                    {
                        MediaAnalysisState::Unsupported
                    }
                    crate::media_job::MediaFailure::Extraction(_) => MediaAnalysisState::Unavailable,
                    _ => MediaAnalysisState::Error,
                };
                let said = match &e {
                    crate::media_job::MediaFailure::Extraction(voltget_helpers::ytdlp::YtDlpError::Run(voltget_helpers::RunError::TimedOut(_))) => "timed_out",
                    crate::media_job::MediaFailure::Extraction(x) => site_word(&x.to_string()),
                    _ => word(mapped.code, None),
                };
                return Ok(coded(answer(String::new(), state, "site", Some(mapped.message), ffmpeg), said));
            }
        };
        let title = Some(extraction.title.clone()).filter(|t| !t.trim().is_empty());
        if matches!(extraction.availability.as_deref(), Some("needs_auth" | "premium_only" | "subscriber_only")) && extraction.formats.is_empty() {
            return Ok(answer(String::new(), MediaAnalysisState::Unavailable, "site", Some("This video needs a sign-in VoltGet does not have.".into()), ffmpeg)).map(|a| coded(a, "sign_in"));
        }
        if !extraction.formats.is_empty() && extraction.formats.iter().all(|f| f.drm) {
            return Ok(answer(String::new(), MediaAnalysisState::Protected, "site", Some("This video is protected (DRM). VoltGet does not download protected media.".into()), ffmpeg));
        }
        let live = extraction.live == voltget_helpers::ytdlp::LiveStatus::IsLive;
        if live {
            // A live broadcast: recorded natively from its HLS manifest.
            let manifest = extraction.formats.iter().filter(|f| f.delivery == Some(voltget_helpers::ytdlp::Delivery::Hls) && f.has_video).max_by_key(|f| f.height.unwrap_or(0));
            let Some(m) = manifest.and_then(|f| extraction.streams.iter().find(|s| s.format_id == f.format_id)) else {
                return Ok(answer(String::new(), MediaAnalysisState::Unsupported, "site", Some("This live broadcast has no stream VoltGet can record.".into()), ffmpeg));
            };
            let rec = choices::Choice {
                id: "live".into(),
                kind: ChoiceKind::Video,
                label: format!("Record live · {}p", m.height.unwrap_or(0)),
                video_format: Some(m.format_id.clone()),
                audio_format: Some(m.format_id.clone()),
                height: m.height,
                fps: None,
                vcodec: None,
                acodec: None,
                hdr: false,
                container: "ts".into(),
                has_audio: true,
                language: None,
                size: Size::Unknown,
                // A recording grows until it is stopped.
                disk: Size::Unknown,
                processing: choices::Processing::None,
                needs_ffmpeg: false,
                recommended: true,
            };
            let id = keep(Entry { created: Instant::now(), route: Route::Site { page: target.clone(), live_manifest: Some(m.url.to_string()), referer: referer.clone() }, request: req.clone(), title: title.clone(), outputs: all_outputs(std::slice::from_ref(&rec), &[], false), choices: vec![rec.clone()], languages: HashMap::new(), added: HashMap::new() });
            let mut a = answer(id, MediaAnalysisState::Live, "site", Some("A live broadcast: VoltGet records it until you stop it.".into()), ffmpeg);
            a.title = title;
            a.video = to_values(&[rec], &[], false);
            return Ok(a);
        }
        let formats = site_formats(&extraction);
        let ctx = choices::Context { ffmpeg, copier: None, language: extraction.language.as_deref(), duration_secs: extraction.duration_secs };
        let offer = choices::build(&formats, &ctx);
        *one_file = offer.video.iter().find(|c| c.recommended).is_some_and(|c| {
            c.processing == choices::Processing::None
                && c.video_format.is_some()
                && c.video_format == c.audio_format
                && c.video_format.as_ref().and_then(|id| formats.iter().find(|f| &f.id == id)).is_some_and(|f| f.delivery == Delivery::Direct)
        });
        // The site reader does not see keys an HLS format keeps in its media
        // playlist (Vimeo's FairPlay SAMPLE-AES, round 93): the recommended
        // choice's playlist is read once, and a protected one is said now.
        if let Some(stream) = offer
            .video
            .iter()
            .find(|c| c.recommended)
            .or(offer.video.first())
            .and_then(|c| c.video_format.as_deref())
            .and_then(|id| extraction.streams.iter().find(|s| s.format_id == id))
            .filter(|s| s.delivery == voltget_helpers::ytdlp::Delivery::Hls)
        {
            let probe = CreateDownloadRequest {
                referer: referer.clone(),
                user_agent: req.user_agent.clone(),
                source: Some(DownloadSource { kind: DownloadSourceKind::BrowserAdd, browser: req.browser.clone(), private: req.private }),
                ..CreateDownloadRequest::new(stream.url.to_string(), "")
            };
            if let Ok(r) = self.probe_stream_report(&probe).await {
                if matches!(r.protection, Protection::Drm { .. }) {
                    return Ok(answer(String::new(), MediaAnalysisState::Protected, "site", Some("This video is protected (DRM). VoltGet does not download protected media.".into()), ffmpeg));
                }
            }
        }
        let subtitles: Vec<MediaSubtitleOption> = extraction
            .subtitles
            .iter()
            .filter(|t| t.formats.iter().any(|(e, _)| e == "vtt" || e == "srt"))
            .map(|t| MediaSubtitleOption {
                key: t.key.clone(),
                language: t.key.strip_suffix("-orig").unwrap_or(&t.key).to_string(),
                name: t.name.clone(),
                automatic: t.automatic,
                formats: t.formats.iter().map(|(e, _)| e.clone()).filter(|e| e == "vtt" || e == "srt").collect(),
            })
            .collect();
        let mut all = offer.video.clone();
        all.extend(offer.audio.clone());
        let existing = self.existing_for(&req.page_url).await;
        let state = if offer.video.is_empty() && offer.audio.is_empty() { MediaAnalysisState::Unsupported } else { MediaAnalysisState::Ready };
        let reason = (state == MediaAnalysisState::Unsupported).then(|| "The site offers no format VoltGet can turn into a complete file.".to_string());
        let id = keep(Entry { created: Instant::now(), route: Route::Site { page: target.clone(), live_manifest: None, referer: referer.clone() }, request: req.clone(), title: title.clone(), outputs: all_outputs(&all, &formats, ffmpeg), choices: all, languages: HashMap::new(), added: HashMap::new() });
        Ok(MediaAnalysis {
            analysis_id: id,
            state,
            title,
            duration_secs: extraction.duration_secs,
            engine: "site".into(),
            video: to_values(&offer.video, &formats, ffmpeg),
            audio: to_values(&offer.audio, &formats, ffmpeg),
            code: None,
            partial: false,
            audio_languages: offer.languages,
            subtitles,
            reason,
            can_process: ffmpeg,
            existing,
        })
    }

    /// Downloads of the same media already in VoltGet (not cancelled).
    async fn existing_for(&self, url: &str) -> Vec<ExistingMedia> {
        let Some(id) = self.find_existing(url).await else { return Vec::new() };
        match self.get_download(id).await {
            Some(d) => vec![ExistingMedia {
                download_id: id.0,
                state: d.summary.state,
                file_name: (d.summary.state == DownloadState::Completed)
                    .then(|| std::path::Path::new(&d.summary.destination).file_name().map(|n| n.to_string_lossy().into_owned()))
                    .flatten(),
            }],
            None => Vec::new(),
        }
    }

    /// The download request a choice makes, without creating it: what the
    /// confirmation shows and what [`Self::create_media_download`] creates.
    pub fn media_request_for(&self, analysis_id: &str, choice: &MediaChoice) -> ApiResult<CreateDownloadRequest> {
        self.media_request_of(None, analysis_id, choice)
    }

    /// [`Self::media_request_for`], for the owner the analysis was made for
    /// ([`MediaAnalyzeRequest::owner`]): nobody else's id is taken.
    pub fn media_request_of(&self, owner: Option<&str>, analysis_id: &str, choice: &MediaChoice) -> ApiResult<CreateDownloadRequest> {
        let entry = {
            let s = store().lock().unwrap();
            s.get(analysis_id).cloned()
        }
        .filter(|e| e.created.elapsed() < TTL && e.request.owner.as_deref() == owner)
        .ok_or_else(|| CoreApiError::InvalidRequest("this choice has expired; open the menu again".into()))?;
        let c = entry
            .choices
            .iter()
            .find(|c| c.id == choice.option_id)
            .ok_or_else(|| CoreApiError::InvalidRequest("that is not one of the choices VoltGet offered".into()))?;
        if choice.audio_language.as_deref().is_some_and(|l| !MediaRequest::is_language_tag(l)) {
            return Err(CoreApiError::InvalidRequest("the audio language must be a language tag".into()));
        }
        let quality = match c.kind {
            ChoiceKind::Video => MediaQuality::Best,
            ChoiceKind::AudioOriginal => MediaQuality::Audio,
            ChoiceKind::AudioMp3(_) => MediaQuality::Mp3,
        };
        let mp3_preset = match c.kind {
            ChoiceKind::AudioMp3(p) => Some(p),
            _ => None::<Mp3Preset>,
        };
        let language = choice.audio_language.clone().or_else(|| c.language.clone()).or_else(|| c.audio_format.as_ref().and_then(|a| entry.languages.get(a).cloned()));
        let added = entry.added.get(&c.id);
        let route = added.map_or(&entry.route, |a| &a.route);
        if !choice.container.is_auto() && !entry.offers(c, choice.container) {
            return Err(CoreApiError::InvalidRequest("that file type is not one VoltGet offered for this choice".into()));
        }
        let title = added.and_then(|a| a.title.clone()).or_else(|| entry.title.clone()).or_else(|| entry.request.page_title.clone());
        let mut media = MediaRequest::new(MediaKind::Stream, quality);
        media.mp3_preset = mp3_preset;
        media.audio_language = language.filter(|l| MediaRequest::is_language_tag(l));
        media.subtitles = choice.subtitles.iter().filter(|k| added.is_none_or(|a| a.subtitles.contains(k))).cloned().collect();
        media.container = choice.container;
        media.subtitle_mode = choice.subtitle_mode;
        media.title_hint = title.map(|t| t.chars().filter(|c| !c.is_control()).take(MAX_MEDIA_TITLE_CHARS).collect());
        media.space_needed = match choice.container {
            MediaContainer::Auto => c.disk.bytes(),
            // Kept as delivered it needs only itself; anything made from it is
            // written beside it first.
            MediaContainer::Original if c.kind == ChoiceKind::Video && c.processing != choices::Processing::Merge => c.size.bytes(),
            _ => c.size.bytes().map(|b| b.saturating_mul(2)).or(c.disk.bytes()),
        };
        let mut route_referer: Option<String> = None;
        let (url, cookie, media) = match route {
            Route::Native { url, cookie, .. } => {
                if c.kind == ChoiceKind::Video {
                    media.selection = Some(MediaSelection { video_format: c.video_format.clone(), audio_format: None });
                }
                (url.clone(), cookie.clone(), Some(media))
            }
            Route::File { url, cookie } => {
                if c.kind == ChoiceKind::Video && !choice.container.needs_ffmpeg() {
                    // The file as it is: an ordinary download.
                    (url.clone(), cookie.clone(), None)
                } else {
                    media.kind = MediaKind::File;
                    (url.clone(), cookie.clone(), Some(media))
                }
            }
            Route::Site { live_manifest: Some(m), .. } => {
                media.kind = MediaKind::Stream;
                (m.clone(), None, Some(media))
            }
            Route::Site { page, referer, .. } => {
                route_referer = referer.clone();
                media.kind = MediaKind::Page;
                media.selection = Some(MediaSelection { video_format: c.video_format.clone(), audio_format: c.audio_format.clone() });
                (page.clone(), entry.request.cookie.clone(), Some(media))
            }
        };
        let mut req = CreateDownloadRequest::new(url, choice.destination_dir.clone().unwrap_or_default());
        req.cookie = cookie;
        // A site page read through another address (a Vimeo page through its
        // player, an embedded player) keeps the referer it was read with.
        req.referer = route_referer.or_else(|| Some(entry.request.page_url.clone())).filter(|p| p != &req.url);
        req.user_agent = entry.request.user_agent.clone();
        req.file_name = choice.file_name.clone().filter(|n| !n.trim().is_empty());
        req.start_immediately = choice.start;
        req.media = media;
        req.source = Some(DownloadSource { kind: DownloadSourceKind::BrowserAdd, browser: entry.request.browser.clone(), private: entry.request.private });
        Ok(req)
    }

    /// What a confirmation shows for a choice: its label, its size and
    /// whether that size is exact.
    pub fn media_choice_summary(&self, analysis_id: &str, option_id: &str) -> Option<MediaChoiceSummary> {
        let s = store().lock().unwrap();
        let e = s.get(analysis_id).filter(|e| e.created.elapsed() < TTL)?;
        let c = e.choices.iter().find(|c| c.id == option_id)?;
        Some(MediaChoiceSummary {
            label: c.label.clone(),
            size_bytes: c.size.bytes(),
            size_exact: matches!(c.size, Size::Exact(_)),
            disk_bytes: c.disk.bytes(),
        })
    }

    /// Create the download for a choice from an analysis.
    pub async fn create_media_download(&self, analysis_id: &str, choice: MediaChoice) -> ApiResult<DownloadId> {
        let req = self.media_request_for(analysis_id, &choice)?;
        self.create_download(req).await
    }
}

// ── playlists and channels (ENG-083) ────────────────────────────────────────

/// The most videos one playlist request creates.
pub const MAX_PLAYLIST_DOWNLOADS: usize = voltget_helpers::ytdlp::MAX_PLAYLIST_ENTRIES as usize;

/// Videos chosen from a playlist listing, to download each as its own page
/// (ENG-083). Each one is read again when its download starts, exactly as a
/// single video page is: its formats, its sign-in and its DRM check are its
/// own, so a protected video in a playlist is refused like any other.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlaylistDownloads {
    /// The chosen entries' page addresses, as the listing gave them.
    pub entries: Vec<String>,
    /// Best video, the original audio, or MP3 (`MediaQuality`).
    pub quality: MediaQuality,
    #[serde(default)]
    pub destination_dir: String,
    #[serde(default)]
    pub queue: Option<crate::queues::QueueId>,
    /// Start as the queue allows, or add without starting.
    #[serde(default)]
    pub start: bool,
}

/// What became of each chosen entry, in the order given.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlaylistDownloadResult {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<DownloadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl VoltGetCore {
    /// Read a page's media and say exactly what can be downloaded from it.
    pub async fn analyze_media(&self, req: MediaAnalyzeRequest) -> ApiResult<MediaAnalysis> {
        self.state.analyze_media(req).await
    }

    /// [`CoreState::analyze_media_with`].
    pub async fn analyze_media_with(&self, req: MediaAnalyzeRequest, on_partial: Option<&(dyn Fn(MediaAnalysis) + Send + Sync)>) -> ApiResult<MediaAnalysis> {
        self.state.analyze_media_with(req, on_partial).await
    }

    /// List a playlist's or a channel's videos, at most `most`, nothing
    /// downloaded (ENG-083). Read with the same confinement as an analysis
    /// (policy proxy, the user's rules for adapters, a private cookie file
    /// removed at once, approved helper builds only).
    pub async fn list_media_playlist(&self, req: MediaAnalyzeRequest, most: u32) -> ApiResult<voltget_helpers::ytdlp::Playlist> {
        if !http_url(&req.page_url) {
            return Err(CoreApiError::InvalidRequest("a playlist is a web page".into()));
        }
        let Some(helpers) = self.current_helpers() else {
            return Err(CoreApiError::InvalidRequest("the site reader is not available".into()));
        };
        let page = url::Url::parse(&req.page_url).map_err(|_| CoreApiError::InvalidRequest("not a valid page address".into()))?;
        let mut ctx = voltget_core::net::context::RequestContext::for_url(&req.page_url).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;
        ctx.cookie = req.cookie.clone();
        ctx.referer = None;
        if req.user_agent.as_deref().is_some_and(|u| !u.trim().is_empty()) {
            ctx.user_agent = req.user_agent.clone();
        }
        ctx.local_destinations = voltget_core::net::context::LocalDestinations::Deny;
        let proxy = self.engine_proxy(&req.page_url).await?;
        let Some(iface) = self.select_interfaces(&DownloadPolicy::default(), false).await.adapters.first().map(|a| (**a).clone()) else {
            return Err(CoreApiError::InvalidRequest("no usable network adapter is available".into()));
        };
        let work = self.config.state_dir.join("analysis").join(new_id());
        match crate::media_job::list_for_analysis(&page, &ctx, &helpers, proxy, iface, &work, req.private, most).await {
            Ok(p) => Ok(p),
            Err(crate::media_job::MediaFailure::Extraction(voltget_helpers::ytdlp::YtDlpError::NotAPlaylist)) => {
                Err(CoreApiError::InvalidRequest("this page is one video, not a playlist".into()))
            }
            Err(e) => Err(CoreApiError::InvalidRequest(crate::map_media_failure(&e).message)),
        }
    }

    /// Download the chosen entries of a playlist, each as its own video page
    /// (ENG-083). An entry that is not a web page is refused on its own;
    /// at most [`MAX_PLAYLIST_DOWNLOADS`]; one store write for them all.
    pub async fn create_playlist_downloads(&self, req: PlaylistDownloads) -> ApiResult<Vec<PlaylistDownloadResult>> {
        if req.entries.is_empty() {
            return Err(CoreApiError::InvalidRequest("choose at least one video".into()));
        }
        if req.entries.len() > MAX_PLAYLIST_DOWNLOADS {
            return Err(CoreApiError::InvalidRequest(format!("at most {MAX_PLAYLIST_DOWNLOADS} videos at once")));
        }
        if !req.destination_dir.trim().is_empty() && !std::path::Path::new(req.destination_dir.trim()).is_absolute() {
            return Err(CoreApiError::InvalidRequest("the folder must be a full path".into()));
        }
        let mut results: Vec<PlaylistDownloadResult> = Vec::with_capacity(req.entries.len());
        let mut requests = Vec::new();
        let mut at = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for (i, entry) in req.entries.iter().enumerate() {
            let page = entry.trim();
            let ok = url::Url::parse(page).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some() && u.username().is_empty() && u.password().is_none()) && page.len() <= 4096;
            if !ok || !seen.insert(page.to_string()) {
                results.push(PlaylistDownloadResult { url: crate::batch::redacted(page), id: None, error: Some(if ok { "listed twice".into() } else { "not a video page".into() }) });
                continue;
            }
            let mut create = CreateDownloadRequest::new(page.to_string(), req.destination_dir.trim());
            create.media = Some(MediaRequest::as_delivered(MediaKind::Page, req.quality));
            create.queue = req.queue;
            create.start_immediately = req.start;
            requests.push(create);
            at.push(i);
            results.push(PlaylistDownloadResult { url: page.to_string(), id: None, error: None });
        }
        for (slot, created) in at.into_iter().zip(self.create_downloads(requests).await) {
            match created {
                Ok(id) => results[slot].id = Some(id),
                Err(e) => results[slot].error = Some(e.to_string()),
            }
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_picks_round_trip_through_the_selection() {
        let p = video_pick(Some(&MediaSelection { video_format: Some("hls:720:2500000:avc1.64001f,mp4a.40.2".into()), audio_format: None })).unwrap();
        assert_eq!((p.height, p.bandwidth, p.codecs.as_deref()), (Some(720), 2_500_000, Some("avc1.64001f,mp4a.40.2")));
        let p = video_pick(Some(&MediaSelection { video_format: Some("dash:v1080".into()), audio_format: None })).unwrap();
        assert_eq!(p.id.as_deref(), Some("v1080"));
        assert!(video_pick(Some(&MediaSelection { video_format: Some("137".into()), audio_format: None })).is_none(), "a site format id is not a stream pick");
    }

    #[test]
    fn requests_with_strange_choices_are_refused() {
        let mut m = MediaRequest::new(MediaKind::Page, MediaQuality::Best);
        m.selection = Some(MediaSelection { video_format: Some("137 --exec calc".into()), audio_format: None });
        assert!(validate_media_request(&m).is_err());
        m.selection = Some(MediaSelection { video_format: Some("137".into()), audio_format: Some("251-drc".into()) });
        assert!(validate_media_request(&m).is_ok());
        m.subtitles = vec!["en/../x".into()];
        assert!(validate_media_request(&m).is_err());
        m.subtitles = vec!["en-orig".into(), "ar".into()];
        m.title_hint = Some("Line\nbreak".into());
        assert!(validate_media_request(&m).is_err());
        m.title_hint = Some("أغنية جميلة — Live".into());
        assert!(validate_media_request(&m).is_ok());
        let mut f = MediaRequest::new(MediaKind::File, MediaQuality::P720);
        assert!(validate_media_request(&f).is_err());
        f.quality = MediaQuality::Mp3;
        assert!(validate_media_request(&f).is_ok());
    }

    #[test]
    fn known_sites_are_read_by_the_extractor_first() {
        assert!(site_first("https://www.youtube.com/watch?v=x"));
        assert!(site_first("https://artist.bandcamp.com/track/x"), "the extension's list, one source");
        assert!(site_first("https://m.youtube.com/watch?v=x"));
        assert!(!site_first("https://notyoutube.com/v"));
        assert!(!site_first("https://example.com/player"));
        assert!(!site_first("https://youtube.com.evil.example/watch"));
    }

    #[test]
    fn the_video_site_list_is_the_extension_s() {
        // The file the extension loads, parsed: every entry a lower-case host.
        let sites = parse_video_sites(VIDEO_SITES_JS).expect("extensions/browser/lib/videosites.js: VG.VIDEO_SITES as a JSON array");
        assert_eq!(site_first_hosts(), sites.as_slice());
        for expected in ["youtube.com", "youtu.be", "vimeo.com", "bandcamp.com", "streamable.com"] {
            assert!(sites.iter().any(|s| s == expected), "{expected} in {sites:?}");
        }
        let mut unique = sites.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), sites.len(), "no site twice: {sites:?}");
        // What the parser refuses: no list, an empty one, a name that is not a
        // lower-case host, a list that is not JSON.
        assert_eq!(parse_video_sites("VG.OTHER = []"), None);
        assert_eq!(parse_video_sites("VG.VIDEO_SITES = Object.freeze([])"), None);
        assert_eq!(parse_video_sites(r#"VG.VIDEO_SITES = Object.freeze(["YouTube.com"])"#), None);
        assert_eq!(parse_video_sites(r#"VG.VIDEO_SITES = Object.freeze(["localhost"])"#), None);
        assert_eq!(parse_video_sites("VG.VIDEO_SITES = Object.freeze(['youtube.com'])"), None);
        // CRLF, as a Windows checkout writes the file.
        let crlf = VIDEO_SITES_JS.replace("\r\n", "\n").replace('\n', "\r\n");
        assert_eq!(parse_video_sites(&crlf).as_deref(), Some(sites.as_slice()));
    }

    #[test]
    fn no_site_either_old_list_knew_is_lost() {
        // The Core's own list before ENG-088 (media_analysis.rs at 4e9f341) and
        // the extension's (background.js VIDEO_HOST at 4e9f341). The one list
        // is their union: the extension gains bandcamp.com and streamable.com,
        // which the Core already sent to the site reader; nothing is dropped.
        // Space-separated, so the guard below (which looks for a quoted host)
        // does not mistake this record for a second list.
        const SHARED_BEFORE: &str = "youtube.com youtu.be vimeo.com dailymotion.com twitch.tv tiktok.com twitter.com x.com \
                                     facebook.com instagram.com reddit.com soundcloud.com bilibili.com rumble.com odysee.com";
        const CORE_ONLY_BEFORE: &str = "bandcamp.com streamable.com";
        let now = site_first_hosts();
        for old in SHARED_BEFORE.split_whitespace().chain(CORE_ONLY_BEFORE.split_whitespace()) {
            assert!(now.iter().any(|s| s == old), "{old} was lost");
            assert!(site_first(&format!("https://www.{old}/watch")), "{old}: a name under it still counts");
        }
        let mut union: Vec<&str> = SHARED_BEFORE.split_whitespace().chain(CORE_ONLY_BEFORE.split_whitespace()).collect();
        union.sort_unstable();
        let mut current: Vec<&str> = now.iter().map(String::as_str).collect();
        current.sort_unstable();
        assert_eq!(current, union, "the one list is exactly the union of the two it replaced");
    }

    #[test]
    fn no_crate_keeps_a_copy_of_the_video_site_list() {
        // The quoted host dailymotion.com is only ever in the video-site list: a crate's
        // source that spells it has started a second list.
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut found = Vec::new();
        let mut dirs = vec![crates.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                let name = entry.file_name();
                // The entry's own kind: a link to a folder is not walked into.
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    if name != "target" && name != "node_modules" && name != "tests" {
                        dirs.push(path);
                    }
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    if text.contains("\"dailymotion.com\"") {
                        found.push(path.display().to_string());
                    }
                }
            }
        }
        assert!(found.is_empty(), "a second video-site list: {found:?}");
    }

    #[test]
    fn a_vimeo_page_is_read_through_its_player_with_the_page_as_referer() {
        let t = |p: &str, e: Option<&str>| site_target(p, e);
        assert_eq!(t("https://vimeo.com/76979871", None), ("https://player.vimeo.com/video/76979871".into(), Some("https://vimeo.com/76979871".into())));
        // Unlisted: the hash in the path or in `?h=` is the player's `h`.
        assert_eq!(t("https://vimeo.com/123456789/abcdef1234", None).0, "https://player.vimeo.com/video/123456789?h=abcdef1234");
        assert_eq!(t("https://vimeo.com/123456789?h=abcdef1234&share=copy", None).0, "https://player.vimeo.com/video/123456789?h=abcdef1234");
        assert_eq!(t("https://www.vimeo.com/channels/staffpicks/123456789", None).0, "https://player.vimeo.com/video/123456789");
        assert_eq!(t("https://vimeo.com/groups/shortfilms/videos/123456789", None).0, "https://player.vimeo.com/video/123456789");
        // Not a video page: as it is.
        for p in ["https://vimeo.com/user12345678", "https://vimeo.com/channels/staffpicks", "https://vimeo.com/search?q=12345678", "https://notvimeo.com/123456789"] {
            assert_eq!(t(p, None), (p.to_string(), None), "{p}");
        }
        // A hash that is not one is not passed on.
        assert_eq!(t("https://vimeo.com/123456789/settings", None).0, "https://player.vimeo.com/video/123456789");
    }

    #[test]
    fn an_embedded_player_is_read_with_the_embedding_site_as_referer() {
        let (page, referer) = site_target("https://player.vimeo.com/video/1234567?h=ab12cd34", Some("https://blog.example/2026/11/post?id=7#c"));
        assert_eq!(page, "https://player.vimeo.com/video/1234567?h=ab12cd34");
        // Only the origin: nothing of the embedding page's path or query.
        assert_eq!(referer.as_deref(), Some("https://blog.example/"));
        // The tab itself, or a non-http embedder, is no referer.
        assert_eq!(site_target("https://a.example/v", Some("https://a.example/other")).1, None);
        assert_eq!(site_target("https://a.example/v", Some("file:///C:/x")).1, None);
        assert_eq!(site_target("https://a.example/v", Some("https://u:p@b.example/")).1, None);
        // A Vimeo page inside another site's frame: the site is the referer.
        assert_eq!(site_target("https://vimeo.com/76979871", Some("https://blog.example/p")).1.as_deref(), Some("https://blog.example/"));
    }
}
