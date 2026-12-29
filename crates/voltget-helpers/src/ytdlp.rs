// SPDX-License-Identifier: AGPL-3.0-only
//! yt-dlp for video-site pages: extraction only.
//!
//! yt-dlp reads the page (`-J`, structured JSON) and names the streams; it
//! never downloads media for VoltGet. Everything it returns is untrusted and
//! validated here before the media engine sees it: URL schemes and
//! credentials, lengths, counts, format identifiers, and which request headers
//! may be reused. VoltGet's Core then downloads the chosen streams with its own
//! policies, and FFmpeg combines them only if they are separate.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::process::{self, RunError, RunOptions};
use crate::resolve::HelperBinary;

const MAX_FORMATS: usize = 1000;
const MAX_URL: usize = 8192;
const MAX_TITLE: usize = 512;
const MAX_ID: usize = 128;
const MAX_HEADER_VALUE: usize = 1024;
/// Request headers from yt-dlp worth reusing. Never `Cookie` or
/// `Authorization`: credentials come only from the browser, scoped by VoltGet.
const REUSABLE_HEADERS: &[&str] = &["User-Agent", "Accept", "Accept-Language", "Referer", "Origin", "Sec-Fetch-Mode"];

#[derive(Debug, thiserror::Error)]
pub enum YtDlpError {
    #[error(transparent)]
    Run(#[from] RunError),
    #[error("the page could not be read: {0}")]
    ExtractorFailed(String),
    #[error("yt-dlp returned data VoltGet will not use: {0}")]
    Invalid(String),
    #[error("the page is a playlist; VoltGet downloads one video at a time")]
    Playlist,
    /// Listing was asked of a page that is one video, not a playlist.
    #[error("the page is not a playlist")]
    NotAPlaylist,
    #[error("no downloadable format for the requested quality: {0}")]
    NoFormat(String),
}

/// How a chosen stream is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// A plain file over HTTP(S): VoltGet's segmented engine downloads it.
    Direct,
    /// An HLS media playlist: VoltGet's native HLS path downloads it.
    Hls,
    /// A DASH manifest: VoltGet's native DASH path downloads it.
    Dash,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stream {
    pub format_id: String,
    pub url: Url,
    pub delivery: Delivery,
    pub ext: String,
    pub height: Option<u32>,
    pub has_video: bool,
    pub has_audio: bool,
    /// Only headers from [`REUSABLE_HEADERS`], values validated.
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    pub id: String,
    pub title: String,
    pub extractor: String,
    pub duration_secs: Option<f64>,
    pub streams: Vec<Stream>,
    /// Formats present but in a delivery VoltGet does not download natively.
    pub skipped: usize,
    /// Every format, with what quality intelligence needs (natively
    /// downloadable or not).
    pub formats: Vec<FormatInfo>,
    /// Subtitles, then the site's original automatic captions.
    pub subtitles: Vec<SubtitleTrack>,
    pub live: LiveStatus,
    /// `public`, `needs_auth`, `premium_only`, ... as yt-dlp reports it.
    pub availability: Option<String>,
    /// The media's own language, when the site says.
    pub language: Option<String>,
}

/// What to download for a quality.
#[derive(Debug, Clone, PartialEq)]
pub enum Selection {
    /// One stream with video and audio (or audio only for audio qualities).
    Single(Stream),
    /// Separate video and audio streams; FFmpeg combines them.
    Separate { video: Stream, audio: Stream },
}

pub struct ExtractArgs<'a> {
    pub page: &'a Url,
    /// The per-job policy proxy, given in the environment and not among the
    /// arguments: it holds a password.
    pub proxy: &'a str,
    /// Netscape cookie file for this page, written by VoltGet, private to the job.
    pub cookies_file: Option<&'a Path>,
    /// The bundled JavaScript runtime some sites' players need (YouTube's
    /// signature challenges): `("quickjs" | "deno", absolute path)`. It runs
    /// yt-dlp's own bundled solver scripts; nothing is fetched remotely
    /// (`--no-remote-components` stays).
    pub js_runtime: Option<(&'a str, &'a Path)>,
    /// The page that embeds the player, sent as `--referer`: an embedded
    /// player (Vimeo, many hosts) serves its media only to the pages it is
    /// embedded on. Taken only when it is a plain http(s) address.
    pub referer: Option<&'a Url>,
    /// The browser's own User-Agent, so a site that ties its cookies to the
    /// browser sees the same browser (`--user-agent`). Printable ASCII only.
    pub user_agent: Option<&'a str>,
}

/// A referer yt-dlp may send: http(s), no user name or password, bounded.
pub fn referer_ok(u: &Url) -> bool {
    matches!(u.scheme(), "http" | "https") && u.username().is_empty() && u.password().is_none() && u.host_str().is_some() && u.as_str().len() <= 4096
}

/// A User-Agent yt-dlp may send: printable ASCII and spaces, bounded.
pub fn user_agent_ok(ua: &str) -> bool {
    !ua.trim().is_empty() && ua.len() <= 512 && ua.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// The argument array. Page-controlled data appears only as the URL, after `--`.
pub fn extract_arguments(a: &ExtractArgs<'_>) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-remote-components",
        "--no-update",
        "--no-cache-dir",
        "--no-color",
        "--no-playlist",
        "--flat-playlist",
        "--socket-timeout",
        "30",
        "-J",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    match a.js_runtime {
        Some((name, path)) if matches!(name, "quickjs" | "deno") && path.is_absolute() => {
            // Only the named runtime, at this exact path: none from PATH.
            args.push("--no-js-runtimes".into());
            args.push("--js-runtimes".into());
            let mut v = OsString::from(format!("{name}:"));
            v.push(path.as_os_str());
            args.push(v);
        }
        _ => args.push("--no-js-runtimes".into()),
    }
    if let Some(c) = a.cookies_file {
        args.push("--cookies".into());
        args.push(c.as_os_str().to_owned());
    }
    // `--name=value`: one argument, so a value can never be read as an option.
    if let Some(r) = a.referer.filter(|r| referer_ok(r)) {
        args.push(format!("--referer={}", r.as_str()).into());
    }
    if let Some(ua) = a.user_agent.filter(|u| user_agent_ok(u)) {
        args.push(format!("--user-agent={ua}").into());
    }
    args.push("--".into());
    args.push(a.page.as_str().into());
    args
}

/// `opts` for a run whose every request goes through `a`'s proxy.
fn through_proxy(a: &ExtractArgs<'_>, opts: &RunOptions) -> RunOptions {
    let mut opts = opts.clone();
    opts.env.extend(crate::proxy::environment(a.proxy));
    opts
}

pub async fn extract(ytdlp: &HelperBinary, a: &ExtractArgs<'_>, opts: &RunOptions) -> Result<Extraction, YtDlpError> {
    if !matches!(a.page.scheme(), "http" | "https") || !a.page.username().is_empty() || a.page.password().is_some() {
        return Err(YtDlpError::Invalid("page URL".into()));
    }
    let out = process::run_binary(ytdlp, &extract_arguments(a), &through_proxy(a, opts)).await?;
    if !out.success() {
        // yt-dlp's last "ERROR:" line, without any URL it may quote.
        let line = out
            .stderr_tail
            .lines()
            .rev()
            .find(|l| l.starts_with("ERROR:"))
            .unwrap_or("yt-dlp failed")
            .trim_start_matches("ERROR:")
            .trim();
        return Err(YtDlpError::ExtractorFailed(scrub_urls(line).chars().take(300).collect()));
    }
    parse(&out.stdout)
}

#[derive(Deserialize)]
struct RawInfo {
    #[serde(rename = "_type")]
    kind: Option<String>,
    id: Option<String>,
    title: Option<String>,
    extractor: Option<String>,
    duration: Option<f64>,
    live_status: Option<String>,
    is_live: Option<bool>,
    availability: Option<String>,
    language: Option<String>,
    #[serde(default)]
    subtitles: BTreeMap<String, Vec<RawSub>>,
    #[serde(default)]
    automatic_captions: BTreeMap<String, Vec<RawSub>>,
    #[serde(default)]
    formats: Vec<RawFormat>,
    // A page with a single format and no `formats` list.
    url: Option<String>,
    protocol: Option<String>,
    ext: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    height: Option<u32>,
    #[serde(default)]
    http_headers: BTreeMap<String, String>,
    format_id: Option<String>,
}

#[derive(Deserialize, Clone, Default)]
struct RawFormat {
    format_id: Option<String>,
    url: Option<String>,
    manifest_url: Option<String>,
    protocol: Option<String>,
    ext: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    height: Option<u32>,
    width: Option<u32>,
    #[serde(default)]
    http_headers: BTreeMap<String, String>,
    fps: Option<f64>,
    tbr: Option<f64>,
    abr: Option<f64>,
    vbr: Option<f64>,
    filesize: Option<f64>,
    filesize_approx: Option<f64>,
    language: Option<String>,
    language_preference: Option<i64>,
    dynamic_range: Option<String>,
    has_drm: Option<serde_json::Value>,
    format_note: Option<String>,
}

#[derive(Deserialize, Clone)]
struct RawSub {
    ext: Option<String>,
    url: Option<String>,
    name: Option<String>,
    protocol: Option<String>,
}

/// One format the extractor found, whatever its delivery: what quality
/// intelligence (`voltget_media::choices`) is fed from.
#[derive(Debug, Clone, PartialEq)]
pub struct FormatInfo {
    pub format_id: String,
    /// `None` for a delivery only yt-dlp itself can download.
    pub delivery: Option<Delivery>,
    pub protocol: String,
    pub ext: String,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub has_video: bool,
    pub has_audio: bool,
    pub height: Option<u32>,
    pub width: Option<u32>,
    pub fps: Option<f64>,
    /// Total, video and audio kbit/s as yt-dlp reports them.
    pub tbr: Option<f64>,
    pub vbr: Option<f64>,
    pub abr: Option<f64>,
    /// Exact bytes the site states.
    pub filesize: Option<u64>,
    /// yt-dlp's own estimate.
    pub filesize_approx: Option<u64>,
    pub language: Option<String>,
    /// yt-dlp ranks the site's original audio highest (YouTube: 10).
    pub language_preference: Option<i64>,
    pub hdr: bool,
    /// The site or yt-dlp marks it DRM-protected (also "maybe").
    pub drm: bool,
    pub note: Option<String>,
}

/// A subtitle or caption track the site offers.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleTrack {
    /// The site's key (`en`, `en-US`, `ar`, `en-orig`).
    pub key: String,
    pub name: Option<String>,
    /// Machine-made (automatic captions).
    pub automatic: bool,
    /// Formats offered (`vtt`, `srt`, `ttml`, `json3`, ...) with their URLs.
    pub formats: Vec<(String, Url)>,
}

/// Whether the media is live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStatus {
    NotLive,
    IsLive,
    Upcoming,
    WasLive,
    Unknown,
}

pub fn parse(json: &[u8]) -> Result<Extraction, YtDlpError> {
    let raw: RawInfo = serde_json::from_slice(json).map_err(|e| YtDlpError::Invalid(format!("JSON: {e}")))?;
    if matches!(raw.kind.as_deref(), Some("playlist") | Some("multi_video")) {
        return Err(YtDlpError::Playlist);
    }
    let mut formats = raw.formats.clone();
    if formats.is_empty() {
        formats.push(RawFormat {
            format_id: raw.format_id.clone().or_else(|| Some("0".into())),
            url: raw.url.clone(),
            protocol: raw.protocol.clone(),
            ext: raw.ext.clone(),
            vcodec: raw.vcodec.clone(),
            acodec: raw.acodec.clone(),
            height: raw.height,
            http_headers: raw.http_headers.clone(),
            ..Default::default()
        });
    }
    if formats.len() > MAX_FORMATS {
        return Err(YtDlpError::Invalid(format!("{} formats", formats.len())));
    }
    let mut streams = Vec::new();
    let mut infos = Vec::new();
    let mut skipped = 0;
    // One format VoltGet refuses (an id or address it does not take) is left
    // out, never used and never guessed at; the others still count. Only a
    // page whose every format is refused fails, with the first reason.
    let mut refused: Option<YtDlpError> = None;
    for f in formats {
        let info = match format_info(&f) {
            Ok(i) => i,
            Err(e) => {
                refused.get_or_insert(e);
                continue;
            }
        };
        match stream(f) {
            Ok(Some(s)) => streams.push(s),
            Ok(None) => skipped += 1,
            Err(e) => {
                refused.get_or_insert(e);
                continue;
            }
        }
        infos.push(info);
    }
    if infos.is_empty() {
        if let Some(e) = refused {
            return Err(e);
        }
    }
    let subtitles = subtitle_tracks(&raw.subtitles, false)?
        .into_iter()
        .chain(subtitle_tracks(&raw.automatic_captions, true)?)
        .collect();
    let live = match (raw.live_status.as_deref(), raw.is_live) {
        (Some("is_live"), _) | (None, Some(true)) => LiveStatus::IsLive,
        (Some("is_upcoming"), _) => LiveStatus::Upcoming,
        (Some("was_live") | Some("post_live"), _) => LiveStatus::WasLive,
        (Some("not_live"), _) | (None, Some(false)) => LiveStatus::NotLive,
        _ => LiveStatus::Unknown,
    };
    let id = raw.id.unwrap_or_default();
    if id.len() > MAX_ID {
        return Err(YtDlpError::Invalid("id too long".into()));
    }
    Ok(Extraction {
        id,
        title: raw.title.unwrap_or_default().chars().take(MAX_TITLE).collect(),
        extractor: raw.extractor.unwrap_or_default().chars().take(64).collect(),
        duration_secs: raw.duration.filter(|d| d.is_finite() && *d >= 0.0),
        streams,
        skipped,
        formats: infos,
        subtitles,
        live,
        availability: raw.availability.filter(|a| a.len() <= 32 && a.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')),
        language: raw.language.as_deref().and_then(clean_language),
    })
}

const MAX_SUBTITLE_TRACKS: usize = 300;

fn clean_language(l: &str) -> Option<String> {
    (l.len() <= 35 && !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).then(|| l.replace('_', "-"))
}

fn finite_kbps(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x > 0.0 && *x < 1_000_000.0)
}

fn bytes(v: Option<f64>) -> Option<u64> {
    v.filter(|x| x.is_finite() && *x > 0.0 && *x < 1e15).map(|x| x as u64)
}

/// What quality intelligence needs from a format, validated.
fn format_info(f: &RawFormat) -> Result<FormatInfo, YtDlpError> {
    let format_id = f.format_id.clone().unwrap_or_default();
    if format_id.is_empty() || format_id.len() > MAX_ID || !format_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b)) {
        return Err(YtDlpError::Invalid("format id".into()));
    }
    let protocol: String = f.protocol.clone().unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(40).collect();
    let delivery = match protocol.as_str() {
        "http" | "https" if f.url.is_some() => Some(Delivery::Direct),
        "m3u8" | "m3u8_native" if f.url.is_some() => Some(Delivery::Hls),
        "http_dash_segments" | "http_dash_segments_generator" if f.manifest_url.is_some() => Some(Delivery::Dash),
        _ => None,
    };
    let codec = |c: &Option<String>| -> Option<String> {
        c.as_deref().filter(|c| *c != "none" && c.len() <= 64).map(|c| c.chars().filter(|x| x.is_ascii_graphic()).collect())
    };
    let (has_video, has_audio) = codecs(f.vcodec.as_deref(), f.acodec.as_deref(), f.height, f.width);
    let drm = match &f.has_drm {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s == "maybe",
        _ => false,
    };
    Ok(FormatInfo {
        format_id,
        delivery,
        protocol,
        ext: media_ext(f.ext.as_deref(), has_video, has_audio),
        vcodec: codec(&f.vcodec),
        acodec: codec(&f.acodec),
        has_video,
        has_audio,
        height: f.height.filter(|h| *h > 0 && *h <= 8640),
        width: f.width.filter(|w| *w > 0 && *w <= 15360),
        fps: f.fps.filter(|x| x.is_finite() && *x > 0.0 && *x <= 1000.0),
        tbr: finite_kbps(f.tbr),
        vbr: finite_kbps(f.vbr),
        abr: finite_kbps(f.abr),
        filesize: bytes(f.filesize),
        filesize_approx: bytes(f.filesize_approx),
        language: f.language.as_deref().and_then(clean_language),
        language_preference: f.language_preference,
        hdr: f.dynamic_range.as_deref().is_some_and(|d| !d.eq_ignore_ascii_case("sdr")),
        drm,
        note: f.format_note.as_deref().map(|n| n.chars().filter(|c| !c.is_control()).take(40).collect()),
    })
}

/// Subtitle tracks, URLs validated like formats'. Automatic captions keep
/// only the site's original (YouTube offers machine translations into every
/// language, which are not the video's captions).
fn subtitle_tracks(map: &BTreeMap<String, Vec<RawSub>>, automatic: bool) -> Result<Vec<SubtitleTrack>, YtDlpError> {
    if map.len() > MAX_SUBTITLE_TRACKS * 2 {
        return Err(YtDlpError::Invalid(format!("{} subtitle languages", map.len())));
    }
    let mut out = Vec::new();
    for (key, subs) in map {
        if key == "live_chat" {
            continue;
        }
        let Some(key) = clean_language(key) else { continue };
        if automatic && !(key.ends_with("-orig") || subs.iter().any(|s| s.name.as_deref().is_some_and(|n| n.contains("Original")))) {
            continue;
        }
        let mut formats = Vec::new();
        for s in subs.iter().take(16) {
            if s.protocol.as_deref().is_some_and(|p| !matches!(p, "http" | "https")) {
                continue;
            }
            let (Some(ext), Some(raw)) = (&s.ext, &s.url) else { continue };
            let ext = ext.to_ascii_lowercase();
            // Only a subtitle format names the subtitle file (audit run 3).
            if !SUBTITLE_EXTS.contains(&ext.as_str()) {
                continue;
            }
            if raw.len() > MAX_URL {
                continue;
            }
            let Ok(url) = Url::parse(raw) else { continue };
            if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() || url.host_str().is_none() {
                continue;
            }
            formats.push((ext, url));
        }
        if !formats.is_empty() {
            let name = subs.iter().find_map(|s| s.name.clone()).map(|n| n.chars().filter(|c| !c.is_control()).take(80).collect());
            out.push(SubtitleTrack { key, name, automatic, formats });
        }
        if out.len() >= MAX_SUBTITLE_TRACKS {
            break;
        }
    }
    Ok(out)
}

/// A validated stream, `None` for a delivery VoltGet does not download natively.
fn stream(f: RawFormat) -> Result<Option<Stream>, YtDlpError> {
    let format_id = f.format_id.unwrap_or_default();
    if format_id.is_empty()
        || format_id.len() > MAX_ID
        || !format_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
    {
        return Err(YtDlpError::Invalid("format id".into()));
    }
    let protocol = f.protocol.unwrap_or_default();
    let (delivery, raw_url) = match protocol.as_str() {
        "http" | "https" => (Delivery::Direct, f.url),
        "m3u8" | "m3u8_native" => (Delivery::Hls, f.url),
        "http_dash_segments" | "http_dash_segments_generator" => (Delivery::Dash, f.manifest_url),
        _ => return Ok(None),
    };
    let Some(raw_url) = raw_url else { return Ok(None) };
    if raw_url.len() > MAX_URL {
        return Err(YtDlpError::Invalid("URL too long".into()));
    }
    let url = Url::parse(&raw_url).map_err(|_| YtDlpError::Invalid("URL".into()))?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() || url.host_str().is_none() {
        return Err(YtDlpError::Invalid(format!("a {} URL", url.scheme())));
    }
    let (has_video, has_audio) = codecs(f.vcodec.as_deref(), f.acodec.as_deref(), f.height, f.width);
    let ext = media_ext(f.ext.as_deref(), has_video, has_audio);
    let headers = f
        .http_headers
        .into_iter()
        .filter_map(|(k, v)| {
            let name = REUSABLE_HEADERS.iter().find(|h| h.eq_ignore_ascii_case(&k))?;
            (v.len() <= MAX_HEADER_VALUE && !v.chars().any(|c| c.is_control())).then(|| (name.to_string(), v))
        })
        .collect();
    Ok(Some(Stream {
        format_id,
        url,
        delivery,
        ext,
        height: f.height.filter(|h| *h > 0 && *h <= 8640),
        has_video,
        has_audio,
        headers,
    }))
}

/// What a format carries. yt-dlp uses `"none"` for an absent track; some
/// extractors leave codecs unknown, and then a format with a picture size is
/// taken to carry video and audio (a normal web video), one without to be
/// audio only.
fn codecs(vcodec: Option<&str>, acodec: Option<&str>, height: Option<u32>, width: Option<u32>) -> (bool, bool) {
    let known = |c: Option<&str>| c.map(|c| c != "none");
    match (known(vcodec), known(acodec)) {
        (Some(v), Some(a)) => (v, a),
        (Some(v), None) => (v, true),
        (None, Some(a)) => (height.is_some() || width.is_some(), a),
        (None, None) => {
            let video = height.is_some() || width.is_some();
            (video, true)
        }
    }
}

/// Quality names match the browser protocol and the native media planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    Video { max_height: Option<u32> },
    Audio,
}
/// Containers and files a media format may be saved as.
const MEDIA_EXTS: &[&str] = &[
    "mp4", "m4a", "m4v", "mov", "webm", "mkv", "mka", "3gp", "flv", "f4v", "avi", "wmv", "wma", "asf", "ts", "mts", "mpg", "mpeg", "mp3", "aac", "ogg", "oga", "ogv", "opus", "flac", "wav", "alac", "aiff",
];

/// Subtitle formats a track may be saved as.
const SUBTITLE_EXTS: &[&str] = &["vtt", "srt", "ass", "ssa", "ttml", "dfxp", "sbv", "lrc", "srv1", "srv2", "srv3", "json3"];

/// The extension a format's file is published with: the extractor's when
/// it is a media container, else one that says what the stream holds. The
/// page decides what the extractor reports, and the extension becomes the
/// file's (`.hta`, `.lnk`, `.exe` would run when opened; audit run 3).
fn media_ext(raw: Option<&str>, has_video: bool, has_audio: bool) -> String {
    let e = raw.unwrap_or_default().to_ascii_lowercase();
    if MEDIA_EXTS.contains(&e.as_str()) {
        e
    } else if has_video {
        "mp4".into()
    } else if has_audio {
        "m4a".into()
    } else {
        "bin".into()
    }
}


fn delivery_rank(d: Delivery) -> u8 {
    match d {
        Delivery::Direct => 3,
        Delivery::Hls => 2,
        Delivery::Dash => 1,
    }
}

pub fn select(x: &Extraction, want: Want) -> Result<Selection, YtDlpError> {
    // Within the cap: the highest picture, then the delivery VoltGet handles
    // best. Nothing within the cap: the smallest picture there is.
    let pick = |candidates: Vec<&Stream>, cap: Option<u32>| -> Option<Stream> {
        let fits = |s: &Stream| cap.is_none_or(|c| s.height.is_some_and(|h| h <= c));
        let within: Vec<&Stream> = candidates.iter().copied().filter(|s| fits(s)).collect();
        if within.is_empty() {
            candidates
                .into_iter()
                .max_by_key(|s| (std::cmp::Reverse(s.height.unwrap_or(u32::MAX)), delivery_rank(s.delivery)))
                .cloned()
        } else {
            within
                .into_iter()
                .max_by_key(|s| (s.height.unwrap_or(0), delivery_rank(s.delivery)))
                .cloned()
        }
    };
    match want {
        Want::Audio => {
            let audio_only: Vec<&Stream> = x.streams.iter().filter(|s| s.has_audio && !s.has_video).collect();
            pick(audio_only, None)
                .map(Selection::Single)
                .ok_or_else(|| YtDlpError::NoFormat("no audio-only stream".into()))
        }
        Want::Video { max_height } => {
            let muxed = pick(x.streams.iter().filter(|s| s.has_video && s.has_audio).collect(), max_height);
            let video = pick(x.streams.iter().filter(|s| s.has_video && !s.has_audio).collect(), max_height);
            let audio = pick(x.streams.iter().filter(|s| s.has_audio && !s.has_video).collect(), None);
            let height = |s: &Option<Stream>| s.as_ref().and_then(|s| s.height).unwrap_or(0);
            let muxed_fits = muxed.as_ref().is_some_and(|m| max_height.is_none_or(|c| m.height.is_some_and(|h| h <= c)));
            match (muxed, video, audio) {
                (m, Some(v), Some(a)) if !muxed_fits || height(&Some(v.clone())) > height(&m) => {
                    Ok(Selection::Separate { video: v, audio: a })
                }
                (Some(m), _, _) => Ok(Selection::Single(m)),
                _ => Err(YtDlpError::NoFormat("no stream with both video and audio".into())),
            }
        }
    }
}

/// The streams for exact format ids chosen from an earlier analysis. The
/// page is extracted again at download time (its addresses expire), so a
/// format id that has gone is an error, never a silent substitute.
pub fn select_ids(x: &Extraction, video: Option<&str>, audio: Option<&str>) -> Result<Selection, YtDlpError> {
    let find = |id: &str| -> Result<Stream, YtDlpError> {
        x.streams
            .iter()
            .find(|s| s.format_id == id)
            .cloned()
            .ok_or_else(|| YtDlpError::NoFormat(format!("format {id} is no longer offered")))
    };
    match (video, audio) {
        (Some(v), Some(a)) if v == a => Ok(Selection::Single(find(v)?)),
        (Some(v), Some(a)) => Ok(Selection::Separate { video: find(v)?, audio: find(a)? }),
        (Some(one), None) | (None, Some(one)) => Ok(Selection::Single(find(one)?)),
        (None, None) => Err(YtDlpError::NoFormat("nothing chosen".into())),
    }
}

/// Remove anything URL-like from a message before it is shown or stored.
pub(crate) fn scrub_urls(s: &str) -> String {
    s.split_whitespace()
        .map(|w| if w.contains("://") { "<url>" } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

// ── playlists and channels (ENG-083) ────────────────────────────────────────

/// The most entries one playlist read lists. A channel can hold tens of
/// thousands of videos; the user chooses from the first of them.
pub const MAX_PLAYLIST_ENTRIES: u32 = 500;
const MAX_ENTRY_URL: usize = 4096;
const MAX_ENTRY_TITLE: usize = 200;

/// One video of a playlist, as listed (nothing about it is extracted yet:
/// each one chosen is read on its own, exactly as a single video page is,
/// so its formats, its DRM check and its cookies are its own).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistEntry {
    /// The video's own page.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
}

/// A playlist or a channel's videos, as listed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub entries: Vec<PlaylistEntry>,
    /// More entries than were listed (the source said how many, or the
    /// read stopped at the limit).
    pub truncated: bool,
    /// Entries left out because they were not a video page VoltGet can read
    /// (another playlist, a non-web address).
    pub skipped: u32,
}

/// The argument array for listing a playlist: as [`extract_arguments`], but
/// the playlist is listed (flat: one line per entry, nothing extracted) and
/// stops after `most` entries. Page-controlled data appears only as the URL,
/// after `--`.
pub fn playlist_arguments(a: &ExtractArgs<'_>, most: u32) -> Vec<OsString> {
    let mut args = extract_arguments(a);
    let at = args.iter().position(|x| x == "--no-playlist").expect("extract_arguments names --no-playlist");
    args[at] = "--yes-playlist".into();
    let dashes = args.iter().position(|x| x == "--").expect("the URL follows --");
    args.splice(dashes..dashes, ["--playlist-end".into(), OsString::from(most.clamp(1, MAX_PLAYLIST_ENTRIES).to_string())]);
    args
}

fn clean_title(t: &str) -> Option<String> {
    let s: String = t.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_ENTRY_TITLE).collect();
    (!s.is_empty()).then_some(s)
}

#[derive(Deserialize)]
struct RawPlaylist {
    #[serde(rename = "_type")]
    kind: Option<String>,
    title: Option<String>,
    playlist_count: Option<u64>,
    #[serde(default)]
    entries: Vec<RawEntry>,
}

#[derive(Deserialize)]
struct RawEntry {
    #[serde(rename = "_type")]
    kind: Option<String>,
    url: Option<String>,
    webpage_url: Option<String>,
    id: Option<String>,
    title: Option<String>,
    duration: Option<f64>,
}

/// A flat playlist listing from yt-dlp, checked: each entry an `http(s)`
/// page without a login, bounded; titles cleaned; at most `most` entries.
/// A page that is not a playlist is [`YtDlpError::NotAPlaylist`].
pub fn parse_playlist(json: &[u8], most: u32) -> Result<Playlist, YtDlpError> {
    let raw: RawPlaylist = serde_json::from_slice(json).map_err(|e| YtDlpError::Invalid(format!("JSON: {e}")))?;
    if !matches!(raw.kind.as_deref(), Some("playlist") | Some("multi_video")) {
        return Err(YtDlpError::NotAPlaylist);
    }
    let most = most.clamp(1, MAX_PLAYLIST_ENTRIES) as usize;
    let mut entries = Vec::new();
    let mut skipped = 0u32;
    let mut seen = std::collections::BTreeSet::new();
    for e in raw.entries {
        // A channel's tab is a playlist of its own: listed by opening it,
        // not here.
        if matches!(e.kind.as_deref(), Some("playlist") | Some("multi_video")) {
            skipped += 1;
            continue;
        }
        let page = e.webpage_url.or(e.url).and_then(|u| url::Url::parse(u.trim()).ok());
        let ok = page.as_ref().is_some_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some() && u.username().is_empty() && u.password().is_none() && u.as_str().len() <= MAX_ENTRY_URL);
        let Some(page) = page.filter(|_| ok) else {
            skipped += 1;
            continue;
        };
        if !seen.insert(page.as_str().to_string()) {
            continue;
        }
        if entries.len() >= most {
            break;
        }
        entries.push(PlaylistEntry {
            url: page.into(),
            id: e.id.filter(|i| !i.is_empty() && i.len() <= 128 && i.chars().all(|c| c.is_ascii_graphic())),
            title: e.title.as_deref().and_then(clean_title),
            duration_secs: e.duration.filter(|d| d.is_finite() && *d >= 0.0),
        });
    }
    let truncated = raw.playlist_count.is_some_and(|n| n > entries.len() as u64 + u64::from(skipped)) || entries.len() >= most;
    Ok(Playlist { title: raw.title.as_deref().and_then(clean_title), entries, truncated, skipped })
}

/// List a playlist or a channel's videos (at most `most`).
pub async fn enumerate(ytdlp: &HelperBinary, a: &ExtractArgs<'_>, most: u32, opts: &RunOptions) -> Result<Playlist, YtDlpError> {
    if !matches!(a.page.scheme(), "http" | "https") || !a.page.username().is_empty() || a.page.password().is_some() {
        return Err(YtDlpError::Invalid("page URL".into()));
    }
    let out = process::run_binary(ytdlp, &playlist_arguments(a, most), &through_proxy(a, opts)).await?;
    if !out.success() {
        let line = out.stderr_tail.lines().rev().find(|l| l.starts_with("ERROR:")).unwrap_or("yt-dlp failed").trim_start_matches("ERROR:").trim();
        return Err(YtDlpError::ExtractorFailed(scrub_urls(line).chars().take(300).collect()));
    }
    parse_playlist(&out.stdout, most)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(id: &str, protocol: &str, v: Option<&str>, a: Option<&str>, h: Option<u32>) -> serde_json::Value {
        serde_json::json!({"format_id": id, "url": format!("https://cdn.example/{id}"), "protocol": protocol, "ext": "mp4",
            "vcodec": v, "acodec": a, "height": h,
            "http_headers": {"User-Agent": "UA", "Cookie": "session=secret", "Authorization": "Bearer x", "Referer": "https://site.example/"}})
    }

    fn info(formats: Vec<serde_json::Value>) -> Extraction {
        parse(serde_json::json!({"id": "abc", "title": "A clip", "extractor": "Test", "duration": 12.5, "formats": formats}).to_string().as_bytes()).unwrap()
    }

    #[test]
    fn arguments_keep_the_page_url_last_after_the_separator() {
        let page = Url::parse("https://site.example/watch?v=--exec=calc").unwrap();
        let args = extract_arguments(&ExtractArgs { page: &page, proxy: "http://voltget:t@127.0.0.1:9", cookies_file: None, js_runtime: None, referer: None, user_agent: None });
        let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(strs[strs.len() - 2], "--");
        assert_eq!(strs.last().unwrap(), page.as_str());
        for flag in ["--ignore-config", "--no-plugin-dirs", "--no-update", "--no-js-runtimes", "--no-remote-components", "-J", "--no-playlist"] {
            assert!(strs.iter().any(|s| s == flag), "{flag}");
        }
        assert!(!strs.iter().any(|s| s == "-U" || s == "--exec"));
    }

    /// A-15: on Linux every account on the computer can read them while
    /// yt-dlp runs.
    #[test]
    fn no_argument_holds_the_proxys_password() {
        let page = Url::parse("https://site.example/watch?v=1").unwrap();
        let a = ExtractArgs {
            page: &page,
            proxy: "http://voltget:SECRETTOKEN@127.0.0.1:9",
            cookies_file: Some(Path::new("cookies.txt")),
            js_runtime: None,
            referer: Some(&page),
            user_agent: Some("UA"),
        };
        for args in [extract_arguments(&a), playlist_arguments(&a, 50)] {
            assert!(!args.iter().any(|x| x.to_string_lossy().contains("SECRETTOKEN")), "{args:?}");
        }
        // In the environment for every scheme, without an exception, and not
        // where the options are printed.
        let opts = through_proxy(&a, &RunOptions::new("tmp".into(), std::time::Duration::from_secs(1), Default::default()));
        let names: Vec<&str> = opts.env.iter().filter(|(_, v)| v == a.proxy).map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["http_proxy", "https_proxy", "all_proxy"]);
        assert_eq!(opts.env.len(), 3);
        let printed = format!("{opts:?}");
        assert!(printed.contains("https_proxy") && !printed.contains("SECRETTOKEN"), "{printed}");
    }

    #[test]
    fn referer_and_user_agent_go_as_single_arguments_and_only_when_safe() {
        let page = Url::parse("https://player.vimeo.com/video/1").unwrap();
        let embedder = Url::parse("https://blog.example/post").unwrap();
        let args = |r: Option<&Url>, ua: Option<&str>| -> Vec<String> {
            extract_arguments(&ExtractArgs { page: &page, proxy: "http://voltget:t@127.0.0.1:9", cookies_file: None, js_runtime: None, referer: r, user_agent: ua })
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let a = args(Some(&embedder), Some("Mozilla/5.0 (Windows NT 10.0) Chrome/130"));
        assert!(a.contains(&"--referer=https://blog.example/post".to_string()));
        assert!(a.contains(&"--user-agent=Mozilla/5.0 (Windows NT 10.0) Chrome/130".to_string()));
        // Both before `--`: the page stays the only value after it.
        let dash = a.iter().position(|s| s == "--").unwrap();
        assert!(a.iter().position(|s| s.starts_with("--referer=")).unwrap() < dash);
        assert_eq!(a.last().unwrap(), page.as_str());
        // A referer with credentials, a non-http one, or a UA with control characters is not sent.
        let creds = Url::parse("https://u:p@blog.example/").unwrap();
        let file = Url::parse("file:///C:/x").unwrap();
        for r in [&creds, &file] {
            assert!(!args(Some(r), None).iter().any(|s| s.starts_with("--referer")));
        }
        assert!(!args(None, Some("UA\r\nX: 1")).iter().any(|s| s.starts_with("--user-agent")));
        assert!(!args(None, Some("  ")).iter().any(|s| s.starts_with("--user-agent")));
    }

    #[test]
    fn one_refused_format_is_left_out_not_the_whole_page() {
        // A site that names one rendition oddly (a space, brackets) still
        // gives its other formats; the odd one is never used.
        let x = parse(
            serde_json::json!({"id": "x", "formats": [fmt("hls audio (English)", "m3u8_native", None, Some("mp4a"), None), fmt("hls-720", "https", Some("avc1"), Some("mp4a"), Some(720))]})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(x.formats.len(), 1);
        assert_eq!(x.streams[0].format_id, "hls-720");
        let mut js = fmt("1", "https", None, None, Some(360));
        js["url"] = "javascript:alert(1)".into();
        let x = parse(serde_json::json!({"id": "x", "formats": [js, fmt("2", "https", Some("avc1"), Some("mp4a"), Some(480))]}).to_string().as_bytes()).unwrap();
        assert_eq!((x.formats.len(), x.streams.len()), (1, 1));
        assert!(x.streams.iter().all(|s| s.url.scheme() == "https"));
    }

    #[test]
    fn untrusted_values_are_validated_and_credentials_never_reused() {
        let x = info(vec![fmt("18", "https", Some("avc1"), Some("mp4a"), Some(360))]);
        let s = &x.streams[0];
        assert_eq!(s.headers, vec![("Referer".to_string(), "https://site.example/".to_string()), ("User-Agent".to_string(), "UA".to_string())]);

        let bad = |f: serde_json::Value| parse(serde_json::json!({"id": "x", "formats": [f]}).to_string().as_bytes());
        let mut js = fmt("1", "https", None, None, Some(360));
        js["url"] = "javascript:alert(1)".into();
        assert!(matches!(bad(js), Err(YtDlpError::Invalid(_))));
        let mut file = fmt("1", "https", None, None, Some(360));
        file["url"] = "file:///C:/Windows/win.ini".into();
        assert!(matches!(bad(file), Err(YtDlpError::Invalid(_))));
        let mut creds = fmt("1", "https", None, None, Some(360));
        creds["url"] = "https://user:pw@cdn.example/v".into();
        assert!(matches!(bad(creds), Err(YtDlpError::Invalid(_))));
        assert!(matches!(bad(fmt("../../x", "https", None, None, None)), Err(YtDlpError::Invalid(_))));
        let mut inject = fmt("1", "https", None, None, Some(360));
        inject["http_headers"] = serde_json::json!({"User-Agent": "UA\r\nX-Evil: 1"});
        assert!(bad(inject).unwrap().streams[0].headers.is_empty(), "a header with CR/LF is dropped");
        // Deliveries VoltGet does not download natively are skipped, not guessed at.
        let x = parse(serde_json::json!({"id": "x", "formats": [fmt("r", "rtmp", None, None, None), fmt("f", "f4m", None, None, None)]}).to_string().as_bytes()).unwrap();
        assert_eq!((x.streams.len(), x.skipped), (0, 2));
        // Too many formats is refused outright.
        let many: Vec<_> = (0..1001).map(|i| fmt(&i.to_string(), "https", None, None, Some(360))).collect();
        assert!(parse(serde_json::json!({"id": "x", "formats": many}).to_string().as_bytes()).is_err());
        assert!(matches!(parse(br#"{"_type": "playlist", "entries": []}"#), Err(YtDlpError::Playlist)));
    }

    #[test]
    fn selection_prefers_muxed_unless_separate_is_better_within_the_cap() {
        let x = info(vec![
            fmt("18", "https", Some("avc1"), Some("mp4a"), Some(360)),
            fmt("137", "https", Some("avc1"), Some("none"), Some(1080)),
            fmt("136", "https", Some("avc1"), Some("none"), Some(720)),
            fmt("134", "https", Some("avc1"), Some("none"), Some(360)),
            fmt("140", "https", Some("none"), Some("mp4a"), None),
        ]);
        match select(&x, Want::Video { max_height: Some(720) }).unwrap() {
            Selection::Separate { video, audio } => {
                assert_eq!(video.format_id, "136");
                assert_eq!(audio.format_id, "140");
            }
            other => panic!("{other:?}"),
        }
        match select(&x, Want::Video { max_height: Some(360) }).unwrap() {
            Selection::Single(s) => assert_eq!(s.format_id, "18", "equal height: no mux needed"),
            other => panic!("{other:?}"),
        }
        match select(&x, Want::Audio).unwrap() {
            Selection::Single(s) => assert_eq!(s.format_id, "140"),
            other => panic!("{other:?}"),
        }
        // Nothing under the cap: the smallest there is.
        match select(&x, Want::Video { max_height: Some(144) }).unwrap() {
            Selection::Single(s) | Selection::Separate { video: s, .. } => assert_eq!(s.height, Some(360)),
        }
    }

    #[test]
    fn unknown_codecs_follow_picture_size_and_direct_files_win_ties() {
        // PeerTube: codecs unknown, the same height as a file and as HLS.
        let x = info(vec![
            fmt("Audio_only", "https", None, None, None),
            fmt("360p", "https", None, None, Some(360)),
            fmt("4", "m3u8_native", Some("avc1.64001f"), Some("mp4a.40.2"), Some(360)),
            fmt("720p", "https", None, None, Some(720)),
        ]);
        match select(&x, Want::Video { max_height: Some(480) }).unwrap() {
            Selection::Single(s) => {
                assert_eq!(s.format_id, "360p");
                assert_eq!(s.delivery, Delivery::Direct);
            }
            other => panic!("{other:?}"),
        }
        match select(&x, Want::Audio).unwrap() {
            Selection::Single(s) => assert_eq!(s.format_id, "Audio_only"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn error_messages_do_not_repeat_urls() {
        assert_eq!(scrub_urls("Unable to download https://site.example/v?token=abc: 403"), "Unable to download <url> 403");
    }

    /// ENG-083: listing a playlist changes only what must change: the
    /// playlist is listed, flat and capped, the URL still last after `--`;
    /// a single video's extraction keeps `--no-playlist`.
    #[test]
    fn a_playlist_is_listed_flat_and_capped_and_one_video_still_reads_alone() {
        let page = Url::parse("https://site.example/playlist?list=PL1&--exec=calc").unwrap();
        let a = ExtractArgs { page: &page, proxy: "http://voltget:t@127.0.0.1:9", cookies_file: None, js_runtime: None, referer: None, user_agent: None };
        let strs: Vec<String> = playlist_arguments(&a, 50).iter().map(|x| x.to_string_lossy().into_owned()).collect();
        assert!(strs.iter().any(|s| s == "--yes-playlist") && !strs.iter().any(|s| s == "--no-playlist"));
        assert!(strs.iter().any(|s| s == "--flat-playlist") && strs.iter().any(|s| s == "-J"));
        let at = strs.iter().position(|s| s == "--playlist-end").unwrap();
        assert_eq!(strs[at + 1], "50");
        assert_eq!(strs[strs.len() - 2], "--");
        assert_eq!(strs.last().unwrap(), page.as_str(), "the page is still the last argument, after --");
        let capped: Vec<String> = playlist_arguments(&a, 100_000).iter().map(|x| x.to_string_lossy().into_owned()).collect();
        assert!(capped.iter().any(|s| s == &MAX_PLAYLIST_ENTRIES.to_string()));
        let single: Vec<String> = extract_arguments(&a).iter().map(|x| x.to_string_lossy().into_owned()).collect();
        assert!(single.iter().any(|s| s == "--no-playlist"), "one video is read as before");
    }

    #[test]
    fn a_listing_keeps_only_video_pages_it_can_read() {
        let json = serde_json::json!({
            "_type": "playlist", "title": "My \u{7}list", "playlist_count": 9,
            "entries": [
                {"_type": "url", "url": "https://site.example/watch?v=a", "id": "a", "title": "First", "duration": 61.0},
                {"_type": "url", "url": "https://site.example/watch?v=b", "id": "b", "title": "Second\nline", "duration": -1.0},
                {"_type": "url", "url": "javascript:alert(1)", "id": "c"},
                {"_type": "url", "url": "https://user:pw@site.example/watch?v=d"},
                {"_type": "playlist", "url": "https://site.example/@chan/shorts", "title": "Shorts"},
                {"_type": "url", "url": "https://site.example/watch?v=a"},
                {"_type": "url", "url": "https://site.example/watch?v=e", "webpage_url": "https://site.example/watch?v=e&pp=1"}
            ]
        });
        let p = parse_playlist(json.to_string().as_bytes(), 100).unwrap();
        let urls: Vec<&str> = p.entries.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(urls, ["https://site.example/watch?v=a", "https://site.example/watch?v=b", "https://site.example/watch?v=e&pp=1"]);
        assert_eq!(p.skipped, 3, "a non-web address, a login in an address, a nested playlist");
        assert_eq!(p.title.as_deref(), Some("My list"));
        assert_eq!(p.entries[1].title.as_deref(), Some("Secondline"));
        assert_eq!(p.entries[0].duration_secs, Some(61.0));
        assert_eq!(p.entries[1].duration_secs, None);
        assert!(p.truncated, "the source has more than it listed");
        // Capped, and a page that is one video is not a playlist.
        let many = serde_json::json!({"_type": "playlist", "entries": (0..20).map(|i| serde_json::json!({"url": format!("https://site.example/v{i}")})).collect::<Vec<_>>()});
        let p = parse_playlist(many.to_string().as_bytes(), 5).unwrap();
        assert_eq!((p.entries.len(), p.truncated), (5, true));
        let one = serde_json::json!({"_type": "video", "id": "x", "formats": []});
        assert!(matches!(parse_playlist(one.to_string().as_bytes(), 5), Err(YtDlpError::NotAPlaylist)));
    }

    // Audit run 3 (RC2 c374b0d0): lead voltget-helpers:ytdlp:stream:format-ext-unchecked. Written to fail on RC2 and pass once fixed.
    #[test]
    fn a_format_extension_that_is_not_media_never_names_the_file() {
        let mut f = fmt("18", "https", Some("avc1"), Some("mp4a"), Some(360));
        f["ext"] = "hta".into();
        let x = info(vec![f]);
        // Refusing the stream is as good as replacing the extension.
        if let Ok(Selection::Single(s)) = select(&x, Want::Video { max_height: None }) {
            assert_ne!(s.ext, "hta", "the page's format extension would become the published file's");
        }
    }
}
