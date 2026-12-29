// SPDX-License-Identifier: AGPL-3.0-only
//! The complete media pipeline with the real, approved helpers, over HTTP.
//!
//! Real encoded media is generated locally by FFmpeg — a DASH package with two
//! video sizes and a separate audio track, and an HLS package with a separate
//! audio rendition — then served by the in-process test server and downloaded
//! by VoltGet: segments through the Core, finished tracks muxed by FFmpeg with
//! stream copy, the output checked with ffprobe and a decode. No network.
//!
//! Needs `VOLTGET_DEV_HELPERS` (see `docs/MEDIA-HELPERS.md`). Without it every
//! test here FAILS: these tests are the proof that real FFmpeg output works,
//! and a skipped one once counted as a pass. Fixtures are encoded with the
//! H.264 encoder the approved build has (libx264 in a GPL build, OpenH264 in
//! the LGPL build VoltGet ships).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_app_api::{
    CoreConfig, CoreEvent, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, InterfaceSource, VoltGetCore,
    MediaContainer, MediaKind, MediaOperation, MediaOutput, MediaQuality, MediaRequest,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_helpers::ffmpeg::{self, ProbeInfo};
use voltget_helpers::process::{self, RunOptions};
use voltget_helpers::resolve::{DevCache, FixedPaths};
use voltget_helpers::{HelperKind, HelperSource, Helpers};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn loopback() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(903),
        ipv6_if_index: 903,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for media pipeline tests".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

fn scratch(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-pipeline-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn dev_cache() -> DevCache {
    DevCache::required()
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
    events: Arc<std::sync::Mutex<Vec<CoreEvent>>>,
}

impl Harness {
    async fn start(dir: &Path, helpers: Option<Helpers>) -> Self {
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.helpers = helpers.map(Arc::new);
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        let core = VoltGetCore::start(cfg).await.unwrap();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut rx = core.subscribe_events();
        let sink = events.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                sink.lock().unwrap().push(ev);
            }
        });
        Self { core, dir: dir.to_path_buf(), events }
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    async fn wait_terminal(&self, id: DownloadId) -> DownloadState {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let d = self.core.get_download(id).await.unwrap();
            if d.summary.state.is_terminal() || d.summary.state == DownloadState::Paused {
                return d.summary.state;
            }
            assert!(Instant::now() < deadline, "stuck in {:?}", d.summary.state);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_state(&self, id: DownloadId, want: DownloadState) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.core.get_download(id).await.unwrap().summary.state != want {
            assert!(Instant::now() < deadline, "never reached {want:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn saw_verifying(&self, id: DownloadId) -> bool {
        self.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::DownloadStateChanged { id: i, state: DownloadState::Verifying, .. } if *i == id))
    }

    /// Files in the download folder other than the given output.
    fn leftovers(&self) -> Vec<String> {
        std::fs::read_dir(self.downloads())
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default()
    }
}

fn helpers_from_cache(dir: &Path, cache: DevCache) -> Helpers {
    Helpers::new(Box::new(cache), dir.join("helper-verify"))
}

fn media(url: String, quality: MediaQuality) -> CreateDownloadRequest {
    CreateDownloadRequest {
        media: Some(MediaRequest::new(MediaKind::Stream, quality)),
        ..CreateDownloadRequest::new(url, "")
    }
}

fn media_as(url: String, container: MediaContainer) -> CreateDownloadRequest {
    let mut req = media(url, MediaQuality::Best);
    req.media.as_mut().unwrap().container = container;
    req
}

/// What the download made, and that it was checked before it was published:
/// FFmpeg is present in these tests, so every output is verified, decoded
/// to the end, and plays as long as its source says (within 2 s or 2 %).
fn assert_output(got: &Option<MediaOutput>, source: &str, container: &str, operation: MediaOperation) {
    let got = got.as_ref().expect("a media download says what it made");
    assert_eq!((got.source.as_str(), got.container.as_str(), got.operation), (source, container, operation));
    let v = got.verified.as_ref().unwrap_or_else(|| panic!("published without verification: {got:?}"));
    assert!(v.decoded, "not decoded to the end: {v:?}");
    if let Some(expected) = v.expected_ms {
        let off = (v.duration_ms as i64 - expected as i64).abs();
        assert!(off <= 2000.max(expected as i64 / 50), "plays {} ms, the source is {expected} ms", v.duration_ms);
    }
}

/// Run FFmpeg to build fixtures (test patterns and a tone, encoded). It runs
/// in `dir`, where muxers that write several files (DASH) put them.
async fn make(dir: &Path, args: &[&str]) {
    let helpers = helpers_from_cache(dir, dev_cache());
    let ffmpeg = helpers.resolve(HelperKind::Ffmpeg).await.unwrap();
    let x264 = has_encoder(&ffmpeg.path, dir, "libx264").await;
    let mut a: Vec<std::ffi::OsString> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            // An x264-only option: the LGPL build encodes with OpenH264.
            "-sc_threshold" if !x264 => i += 1,
            "libx264" if !x264 => a.push("libopenh264".into()),
            other => a.push(other.into()),
        }
        i += 1;
    }
    let out = process::run(&ffmpeg.path, &a, &RunOptions::new(dir.to_path_buf(), Duration::from_secs(300), Arc::new(AtomicBool::new(false))))
        .await
        .unwrap();
    assert!(out.success(), "fixture: {}", out.stderr_tail);
}

async fn probe(dir: &Path, file: &Path) -> ProbeInfo {
    let helpers = helpers_from_cache(dir, dev_cache());
    let ffmpeg = helpers.resolve(HelperKind::Ffmpeg).await.unwrap();
    let ffprobe = helpers.resolve(HelperKind::Ffprobe).await.unwrap();
    ffmpeg::validate_playable(&ffmpeg, &ffprobe, file, false, false, &RunOptions::new(dir.join("probe-tmp"), Duration::from_secs(60), Arc::new(AtomicBool::new(false))))
        .await
        .unwrap_or_else(|e| panic!("{} is not playable: {e}", file.display()))
}

/// Whether this FFmpeg has an encoder (fixtures only; the product never encodes video).
async fn has_encoder(ffmpeg: &Path, dir: &Path, name: &str) -> bool {
    let a: Vec<std::ffi::OsString> = ["-hide_banner", "-encoders"].iter().map(Into::into).collect();
    let out = process::run(ffmpeg, &a, &RunOptions::new(dir.join("enc-tmp"), Duration::from_secs(60), Arc::new(AtomicBool::new(false))))
        .await
        .unwrap();
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.split_whitespace().nth(1) == Some(name))
}

/// Decode a whole file with FFmpeg, stopping at the first error: every
/// frame, not only the opening and closing seconds the product checks.
async fn decodes_completely(dir: &Path, file: &Path) {
    let helpers = helpers_from_cache(dir, dev_cache());
    let ffmpeg = helpers.resolve(HelperKind::Ffmpeg).await.unwrap();
    let mut a: Vec<std::ffi::OsString> = ["-nostdin", "-hide_banner", "-v", "error", "-xerror", "-i"].iter().map(Into::into).collect();
    a.push(file.as_os_str().into());
    a.extend(["-f", "null", "-"].iter().map(Into::into));
    let out = process::run(&ffmpeg.path, &a, &RunOptions::new(dir.join("decode-tmp"), Duration::from_secs(300), Arc::new(AtomicBool::new(false))))
        .await
        .unwrap();
    assert!(out.success() && out.stderr_tail.trim().is_empty(), "{} does not decode completely: {}", file.display(), out.stderr_tail);
}

/// Every file in `root` as a route under `prefix`.
fn routes_for(root: &Path, prefix: &str) -> Vec<Route> {
    std::fs::read_dir(root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let ct = match name.rsplit('.').next() {
                Some("mpd") => "application/dash+xml",
                Some("m3u8") => "application/vnd.apple.mpegurl",
                Some("ts") => "video/mp2t",
                _ => "video/mp4",
            };
            Route::new(format!("{prefix}/{name}"), ct, Bytes::from(std::fs::read(e.path()).unwrap()))
        })
        .collect()
}

async fn origin(routes: Vec<Route>) -> TestOrigin {
    let mut b = Behaviour::serving(Bytes::new());
    b.routes = routes;
    TestOrigin::start(b).await.unwrap()
}

/// A DASH package: 854x480 and 640x360 H.264 video, AAC audio, 6 seconds.
async fn dash_package(dir: &Path) -> PathBuf {
    let out = dir.join("dash");
    std::fs::create_dir_all(&out).unwrap();
    make(&out, &[
        "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc=size=854x480:rate=25:duration=6",
        "-f", "lavfi", "-i", "sine=frequency=330:duration=6",
        "-filter_complex", "[0:v]split=2[hi][lo0];[lo0]scale=640:360[lo]",
        "-map", "[hi]", "-map", "[lo]", "-map", "1:a",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-sc_threshold", "0", "-c:a", "aac",
        "-b:v:0", "600k", "-b:v:1", "300k",
        "-f", "dash", "-seg_duration", "2", "-use_template", "1", "-use_timeline", "0",
        "-adaptation_sets", "id=0,streams=0,1 id=1,streams=2",
        "manifest.mpd",
    ])
    .await;
    out
}

/// An HLS package: TS video in one rendition, AAC audio in a separate audio group.
async fn hls_package(dir: &Path) -> PathBuf {
    let out = dir.join("hls");
    std::fs::create_dir_all(&out).unwrap();
    let seg = out.join("%v_%03d.ts").to_string_lossy().into_owned();
    let variant = out.join("%v.m3u8").to_string_lossy().into_owned();
    make(dir, &[
        "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25:duration=6",
        "-f", "lavfi", "-i", "sine=frequency=550:duration=6",
        "-map", "0:v", "-map", "1:a",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-sc_threshold", "0", "-c:a", "aac",
        "-f", "hls", "-hls_time", "2", "-hls_playlist_type", "vod",
        "-master_pl_name", "master.m3u8",
        "-var_stream_map", "v:0,agroup:aud,name:video a:0,agroup:aud,name:audio,default:yes",
        "-hls_segment_filename", &seg,
        &variant,
    ])
    .await;
    out
}

/// One period's worth of DASH: H.264 video of `size` and AAC audio, `secs`
/// long, in `dir/name`.
async fn dash_period_package(dir: &Path, name: &str, src: &str, size: &str, secs: u32) -> PathBuf {
    let out = dir.join(name);
    std::fs::create_dir_all(&out).unwrap();
    let video = format!("{src}=size={size}:rate=25:duration={secs}");
    let tone = format!("sine=frequency=440:duration={secs}");
    make(&out, &[
        "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", &video,
        "-f", "lavfi", "-i", &tone,
        "-map", "0:v", "-map", "1:a",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-sc_threshold", "0", "-c:a", "aac", "-ar", "48000",
        "-f", "dash", "-seg_duration", "2", "-use_template", "1", "-use_timeline", "0",
        "-adaptation_sets", "id=0,streams=0 id=1,streams=1",
        "manifest.mpd",
    ])
    .await;
    out
}

/// A two-period MPD (a 4 s programme, then a 2 s break) built from two
/// FFmpeg DASH packages, each period with its own initialization sections
/// under its own `BaseURL`.
fn two_periods(programme: &Path, brk: &Path) -> String {
    let inner = |pkg: &Path| {
        let mpd = std::fs::read_to_string(pkg.join("manifest.mpd")).unwrap();
        let open = mpd.find("<Period").unwrap();
        let body = open + mpd[open..].find('>').unwrap() + 1;
        let close = mpd.find("</Period>").unwrap();
        mpd[body..close].to_owned()
    };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT6S" minBufferTime="PT2S" profiles="urn:mpeg:dash:profile:isoff-live:2011">
<Period id="programme" duration="PT4S"><BaseURL>a/</BaseURL>{}</Period>
<Period id="break" duration="PT2S"><BaseURL>b/</BaseURL>{}</Period>
</MPD>"#,
        inner(programme),
        inner(brk)
    )
}

/// Multi-period DASH (Stage B P8): the periods are planned with one choice
/// and joined, each by its own initialization section, so the file plays
/// through the break with every period's timestamps after the last.
#[tokio::test]
async fn dash_periods_are_joined_into_one_verified_file() {
    let cache = dev_cache();
    let dir = scratch("periods");
    let programme = dash_period_package(&dir, "a", "testsrc", "854x480", 4).await;
    let brk = dash_period_package(&dir, "b", "testsrc2", "854x480", 2).await;
    let mut routes = routes_for(&programme, "/v/a");
    routes.extend(routes_for(&brk, "/v/b"));
    routes.push(Route::new("/v/show.mpd", "application/dash+xml", Bytes::from(two_periods(&programme, &brk))));
    let o = origin(routes).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, cache))).await;

    let id = h.core.create_download(media(o.url("/v/show.mpd"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let path = PathBuf::from(&d.summary.destination);
    assert_eq!(path.extension().unwrap(), "mp4");
    let info = probe(&dir, &path).await;
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")), "streams copied, not re-encoded");
    assert_eq!(info.video_height(), Some(480));
    let secs = info.duration_secs().unwrap();
    assert!((secs - 6.0).abs() < 0.5, "both periods, one after the other: {secs} s");
    decodes_completely(&dir, &path).await;
    assert_output(&d.media_output, "mp4+m4a", "mp4", MediaOperation::Muxed);
    assert_eq!(d.media_output.as_ref().unwrap().verified.as_ref().unwrap().expected_ms, Some(6000), "planned from both periods");
    assert_eq!(h.leftovers(), vec![path.file_name().unwrap().to_string_lossy().into_owned()], "no parts or temporary files remain");

    // Audio only, through the same periods.
    let id = h.core.create_download(media(o.url("/v/show.mpd"), MediaQuality::Audio)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let audio = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    let info = probe(&dir, &audio).await;
    assert_eq!((info.codec("audio"), info.codec("video")), (Some("aac"), None));
    assert!((info.duration_secs().unwrap() - 6.0).abs() < 0.5);
}

/// The audio's language as the manifest declares it reaches the file even
/// when none was asked for: a merged file once came out "und" because only
/// a language the user picked was written.
#[tokio::test]
async fn a_merged_file_carries_the_language_its_manifest_declares() {
    let cache = dev_cache();
    let dir = scratch("declared-language");
    let pkg = dir.join("dash");
    std::fs::create_dir_all(&pkg).unwrap();
    make(&pkg, &[
        "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc=size=640x360:rate=25:duration=4",
        "-f", "lavfi", "-i", "sine=frequency=440:duration=4",
        "-map", "0:v", "-map", "1:a",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-sc_threshold", "0", "-c:a", "aac",
        "-metadata:s:a:0", "language=de",
        "-f", "dash", "-seg_duration", "2", "-use_template", "1", "-use_timeline", "0",
        "-adaptation_sets", "id=0,streams=0 id=1,streams=1",
        "manifest.mpd",
    ])
    .await;
    let mpd = std::fs::read_to_string(pkg.join("manifest.mpd")).unwrap();
    assert!(mpd.contains("lang=\"de\""), "the fixture declares German audio: {mpd}");
    let o = origin(routes_for(&pkg, "/v")).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, cache))).await;

    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let info = probe(&dir, &PathBuf::from(&d.summary.destination)).await;
    // German as ISO 639-1 or either ISO 639-2 form (MP4 stores 639-2).
    let german = |l: &str| ["de", "deu", "ger"].contains(&l.to_ascii_lowercase().as_str());
    assert!(info.audio_language().is_some_and(german), "tagged as declared: {:?}", info.audio_language());
    let verified = d.media_output.unwrap().verified.unwrap();
    assert!(verified.audio_language.as_deref().is_some_and(german), "{verified:?}");
}

/// A break encoded at another picture size than the programme: the join
/// either plays through completely or the download fails. A file that
/// stops decoding at the break is never published as complete.
#[tokio::test]
async fn a_period_with_another_picture_size_is_never_published_broken() {
    let cache = dev_cache();
    let dir = scratch("periods-size");
    let programme = dash_period_package(&dir, "a", "testsrc", "854x480", 4).await;
    let brk = dash_period_package(&dir, "b", "testsrc2", "640x360", 2).await;
    let mut routes = routes_for(&programme, "/v/a");
    routes.extend(routes_for(&brk, "/v/b"));
    routes.push(Route::new("/v/show.mpd", "application/dash+xml", Bytes::from(two_periods(&programme, &brk))));
    let o = origin(routes).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, cache))).await;

    let id = h.core.create_download(media(o.url("/v/show.mpd"), MediaQuality::Best)).await.unwrap();
    let state = h.wait_terminal(id).await;
    let d = h.core.get_download(id).await.unwrap();
    eprintln!("period with another picture size: {state:?} {:?}", d.summary.error);
    match state {
        DownloadState::Completed => {
            let path = PathBuf::from(&d.summary.destination);
            decodes_completely(&dir, &path).await;
            assert!((probe(&dir, &path).await.duration_secs().unwrap() - 6.0).abs() < 0.5);
            assert_output(&d.media_output, "mp4+m4a", "mp4", MediaOperation::Muxed);
        }
        DownloadState::Failed => assert!(h.leftovers().is_empty(), "a failed join leaves no file behind: {:?}", h.leftovers()),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn dash_separate_tracks_are_downloaded_natively_then_muxed_by_stream_copy() {
    let cache = dev_cache();
    let dir = scratch("dash");
    let pkg = dash_package(&dir).await;
    let o = origin(routes_for(&pkg, "/v")).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, cache))).await;

    // Best: the 480p video and the audio, combined.
    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    assert!(h.saw_verifying(id), "finalising is reported before Complete");
    let d = h.core.get_download(id).await.unwrap();
    let path = PathBuf::from(&d.summary.destination);
    assert_eq!(path.extension().unwrap(), "mp4");
    let info = probe(&dir, &path).await;
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")), "streams copied, not re-encoded");
    assert_eq!(info.video_height(), Some(480));
    assert!((info.duration_secs().unwrap() - 6.0).abs() < 0.5);
    assert_eq!(d.sha256.as_deref(), Some(sha(&path).as_str()));
    assert_eq!(h.leftovers(), vec![path.file_name().unwrap().to_string_lossy().into_owned()], "no parts or temporary files remain");
    assert_output(&d.media_output, "mp4+m4a", "mp4", MediaOperation::Muxed);

    // p360: the smaller video, and a second output never overwrites the first.
    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::P360)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let second = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert_ne!(second, path);
    assert!(second.file_name().unwrap().to_string_lossy().contains("(2)"));
    assert_eq!(probe(&dir, &second).await.video_height(), Some(360));

    // Audio only: no mux needed, the native fMP4 audio is the output.
    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Audio)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let audio = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert_eq!(audio.extension().unwrap(), "m4a");
    let info = probe(&dir, &audio).await;
    assert_eq!((info.codec("audio"), info.codec("video")), (Some("aac"), None));

    // MP3: the one encode, validated.
    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Mp3)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let mp3 = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert_eq!(mp3.extension().unwrap(), "mp3");
    assert_eq!(probe(&dir, &mp3).await.codec("audio"), Some("mp3"));
    // Independently of FFmpeg: every frame is MPEG Layer III, and the frames
    // add up to the source's six seconds (LAME's priming adds a frame or two).
    let frames = voltget_media::mp3::scan(std::io::BufReader::new(std::fs::File::open(&mp3).unwrap())).unwrap_or_else(|e| panic!("not an MP3: {e}"));
    assert!((frames.duration_secs - 6.0).abs() < 0.2, "{frames:?}");
    assert!(frames.xing, "a VBR (Xing) header, as `-q:a` makes: {frames:?}");
    assert!(frames.bitrate_range_kbps.0 < frames.bitrate_range_kbps.1 || frames.frames < 4, "variable bitrate: {frames:?}");
    eprintln!("mp3 evidence: {frames:?}");
    decodes_completely(&dir, &mp3).await;
    assert_eq!(h.core.get_download(id).await.unwrap().media_output.unwrap().operation, MediaOperation::Encoded);

    // MKV chosen: the same streams, copied into Matroska.
    let id = h.core.create_download(media_as(o.url("/v/manifest.mpd"), MediaContainer::Mkv)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let mkv = PathBuf::from(&d.summary.destination);
    assert_eq!(mkv.extension().unwrap(), "mkv");
    let info = probe(&dir, &mkv).await;
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")));
    assert_output(&d.media_output, "mp4+m4a", "mkv", MediaOperation::Muxed);
}

#[tokio::test]
async fn hls_with_a_separate_audio_rendition_is_muxed_and_retries_and_redirects_work() {
    let cache = dev_cache();
    let dir = scratch("hls");
    let pkg = hls_package(&dir).await;
    let mut routes = routes_for(&pkg, "/show");
    // The first request for one segment fails; the retry must recover.
    for r in routes.iter_mut().filter(|r| r.path == "/show/video_001.ts") {
        *r = r.clone().failing_first(1);
    }
    // The master is reached through a redirect.
    routes.push(Route::redirect("/start.m3u8", "/show/master.m3u8"));
    let o = origin(routes).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, cache))).await;

    let id = h.core.create_download(media(o.url("/start.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let path = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    let info = probe(&dir, &path).await;
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")));
    assert!((info.duration_secs().unwrap() - 6.0).abs() < 0.6);
    assert_eq!(o.stats().path_hits("/show/video_001.ts"), 2, "one failure, one successful retry");
}

#[tokio::test]
async fn an_hls_discontinuity_joins_into_one_playable_stream() {
    dev_cache();
    let dir = scratch("disc");
    let out = dir.join("parts");
    std::fs::create_dir_all(&out).unwrap();
    for (name, src) in [("a.ts", "testsrc=size=320x240:rate=25:duration=2"), ("b.ts", "smptebars=size=320x240:rate=30:duration=2")] {
        let p = out.join(name).to_string_lossy().into_owned();
        make(&dir, &["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", src, "-f", "lavfi", "-i", "sine=duration=2", "-shortest", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-f", "mpegts", &p]).await;
    }
    let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2.0,\nb.ts\n#EXT-X-ENDLIST\n";
    let mut routes = routes_for(&out, "/d");
    routes.push(Route::new("/d/index.m3u8", "application/vnd.apple.mpegurl", playlist));
    let o = origin(routes).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, dev_cache()))).await;
    // Original: the delivered transport stream, untouched.
    let id = h.core.create_download(media_as(o.url("/d/index.m3u8"), MediaContainer::Original)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let path = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    // Timestamps restart after a discontinuity, so a reported duration says
    // little; the output must be exactly both parts, in order, and decode.
    let expected = [std::fs::read(out.join("a.ts")).unwrap(), std::fs::read(out.join("b.ts")).unwrap()].concat();
    assert!(std::fs::read(&path).unwrap() == expected, "both sides of the discontinuity, in order");
    probe(&dir, &path).await;

    // Automatic: whatever it makes of the discontinuity, it is playable.
    let id = h.core.create_download(media(o.url("/d/index.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let auto = PathBuf::from(&d.summary.destination);
    probe(&dir, &auto).await;
    eprintln!("discontinuity, automatic: {:?}", d.media_output);
}

/// Fragmented MP4 across a discontinuity: two encodes whose clocks both
/// start at zero, under one initialization section. Joined byte for byte the
/// second half's frames pile onto the first's timeline (measured: 4.0 s
/// claimed for 8 s of frames); joined by sequence the output is the whole
/// 8 s, in order (MASTER PROMPT 2, B12).
#[tokio::test]
async fn an_fmp4_discontinuity_keeps_the_whole_timeline() {
    dev_cache();
    let dir = scratch("fdisc");
    for n in ["x", "y"] {
        let d = dir.join(n);
        std::fs::create_dir_all(&d).unwrap();
        make(&d, &[
            "-nostdin", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=4",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-sc_threshold", "0", "-c:a", "aac",
            "-f", "hls", "-hls_time", "2", "-hls_playlist_type", "vod", "-hls_segment_type", "fmp4",
            "-hls_fmp4_init_filename", "init.mp4", "-hls_segment_filename", "s%d.m4s", "index.m3u8",
        ])
        .await;
    }
    let playlist = "#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI=\"/x/init.mp4\"
#EXTINF:2.0,
/x/s0.m4s
#EXTINF:2.0,
/x/s1.m4s
#EXT-X-DISCONTINUITY
#EXTINF:2.0,
/y/s0.m4s
#EXTINF:2.0,
/y/s1.m4s
#EXT-X-ENDLIST
";
    let mut routes = routes_for(&dir.join("x"), "/x");
    routes.extend(routes_for(&dir.join("y"), "/y"));
    routes.push(Route::new("/f/index.m3u8", "application/vnd.apple.mpegurl", playlist));
    let o = origin(routes).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, dev_cache()))).await;
    for container in [MediaContainer::Original, MediaContainer::Mp4] {
        let id = h.core.create_download(media_as(o.url("/f/index.m3u8"), container)).await.unwrap();
        assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
        let path = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
        let info = probe(&dir, &path).await;
        let seconds: f64 = info.format.as_ref().and_then(|f| f.duration.as_deref()).and_then(|d| d.parse().ok()).unwrap_or(0.0);
        assert!(seconds > 7.5, "{container:?}: {seconds} s of an 8 s stream");
    }
}

/// A single-rendition HLS package: video and audio together in each TS
/// segment, encoded with `video` and `audio`.
async fn hls_single(dir: &Path, name: &str, video: &str, audio: &str) -> PathBuf {
    let out = dir.join(name);
    std::fs::create_dir_all(&out).unwrap();
    let seg = out.join("s_%03d.ts").to_string_lossy().into_owned();
    let index = out.join("index.m3u8").to_string_lossy().into_owned();
    make(dir, &[
        "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=4",
        "-f", "lavfi", "-i", "sine=frequency=440:duration=4",
        "-c:v", video, "-pix_fmt", "yuv420p", "-g", "25", "-c:a", audio,
        "-f", "hls", "-hls_time", "2", "-hls_playlist_type", "vod",
        "-hls_segment_filename", &seg,
        &index,
    ])
    .await;
    out
}

#[tokio::test]
async fn an_hls_transport_stream_becomes_mp4_by_stream_copy_unless_told_otherwise() {
    let cache = dev_cache();
    let dir = scratch("remux");
    let h264 = hls_single(&dir, "h264", "libx264", "aac").await;
    let mpeg2 = hls_single(&dir, "mpeg2", "mpeg2video", "mp2").await;
    let mut routes = routes_for(&h264, "/a");
    routes.extend(routes_for(&mpeg2, "/m"));
    let o = origin(routes).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, cache))).await;

    // Automatic: H.264 and AAC fit MP4, so the .ts becomes an .mp4, the
    // same streams copied.
    let id = h.core.create_download(media(o.url("/a/index.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let mp4 = PathBuf::from(&d.summary.destination);
    assert_eq!(mp4.extension().unwrap(), "mp4");
    let info = probe(&dir, &mp4).await;
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")), "copied, not re-encoded");
    assert!((info.duration_secs().unwrap() - 4.0).abs() < 0.5);
    assert_output(&d.media_output, "ts", "mp4", MediaOperation::Remuxed);
    assert_eq!(d.sha256.as_deref(), Some(sha(&mp4).as_str()));
    assert_eq!(h.leftovers(), vec![mp4.file_name().unwrap().to_string_lossy().into_owned()], "no .ts or temporary file beside it");

    // Original: the transport stream as delivered.
    let id = h.core.create_download(media_as(o.url("/a/index.m3u8"), MediaContainer::Original)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(PathBuf::from(&d.summary.destination).extension().unwrap(), "ts");
    assert_output(&d.media_output, "ts", "ts", MediaOperation::Kept);

    // MKV chosen.
    let id = h.core.create_download(media_as(o.url("/a/index.m3u8"), MediaContainer::Mkv)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    let mkv = PathBuf::from(&d.summary.destination);
    assert_eq!(mkv.extension().unwrap(), "mkv");
    assert_eq!(probe(&dir, &mkv).await.codec("video"), Some("h264"));
    assert_output(&d.media_output, "ts", "mkv", MediaOperation::Remuxed);

    // MPEG-2 video does not fit MP4. Automatic keeps the .ts, playable...
    let before = h.leftovers().len();
    let id = h.core.create_download(media(o.url("/m/index.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(PathBuf::from(&d.summary.destination).extension().unwrap(), "ts");
    assert_output(&d.media_output, "ts", "ts", MediaOperation::Kept);
    assert_eq!(h.leftovers().len(), before + 1);

    // ...and MP4 chosen is refused with the reason, never re-encoded, and
    // leaves nothing behind.
    let id = h.core.create_download(media_as(o.url("/m/index.m3u8"), MediaContainer::Mp4)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(err.message.contains("mpeg2video") && err.message.contains("MP4"), "{}", err.message);
    assert_eq!(err.kind, DownloadErrorKind::Rejected);
    let outputs: Vec<String> = h.leftovers().into_iter().filter(|n| !n.ends_with(".vgparts")).collect();
    assert_eq!(outputs.len(), before + 1, "no output for the refused choice: {outputs:?}");
}

#[tokio::test]
async fn missing_corrupted_and_failing_helpers_never_produce_a_complete_download() {
    let cache = dev_cache();
    let dir = scratch("helpers");
    let pkg = dash_package(&dir).await;

    // No FFmpeg at all: refused before any segment is fetched.
    let o = origin(routes_for(&pkg, "/v")).await;
    let h = Harness::start(&dir.join("none"), Some(Helpers::new(Box::new(FixedPaths::default()), dir.join("v1")))).await;
    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert_eq!(e.kind, DownloadErrorKind::NeedsHelper);
    assert!(e.message.contains("FFmpeg"), "{}", e.message);
    assert_eq!(o.stats().path_hits("/v/init-stream0.m4s"), 0);

    // A corrupted FFmpeg: not an approved build, never run.
    let real = cache.candidate(HelperKind::Ffmpeg).unwrap();
    let bad = dir.join("ffmpeg.exe");
    let mut bytes = std::fs::read(&real).unwrap();
    bytes[1000] ^= 0x5a;
    std::fs::write(&bad, bytes).unwrap();
    let probe_path = cache.candidate(HelperKind::Ffprobe).unwrap();
    let paths = FixedPaths([(HelperKind::Ffmpeg, bad), (HelperKind::Ffprobe, probe_path)].into_iter().collect());
    let h2 = Harness::start(&dir.join("corrupt"), Some(Helpers::new(Box::new(paths), dir.join("v2")))).await;
    let id = h2.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h2.wait_terminal(id).await, DownloadState::Failed);
    let e = h2.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert_eq!(e.kind, DownloadErrorKind::NeedsHelper);
    assert!(e.message.contains("not an approved build"), "{}", e.message);

    // Malformed media: segments that are not video. Nothing is published.
    let mut junk = routes_for(&pkg, "/v");
    for r in junk.iter_mut().filter(|r| r.path.contains("chunk-stream0")) {
        r.body = Bytes::from_static(b"not really a media segment, just bytes");
    }
    let o2 = origin(junk).await;
    let h3 = Harness::start(&dir.join("junk"), Some(helpers_from_cache(&dir, dev_cache()))).await;
    let id = h3.core.create_download(media(o2.url("/v/manifest.mpd"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h3.wait_terminal(id).await, DownloadState::Failed);
    let e = h3.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(matches!(e.kind, DownloadErrorKind::Integrity | DownloadErrorKind::Internal), "{e:?}");
    let left = h3.leftovers();
    assert!(left.iter().all(|n| n.ends_with(".vgparts")), "only the retryable parts folder remains, no output: {left:?}");
    h3.core.remove(id, true).await.unwrap();
    assert!(h3.leftovers().is_empty(), "removing the failed download removes its parts");

    // The destination folder cannot be written: a failure, never Complete.
    let blocked = dir.join("blocked");
    std::fs::write(&blocked, b"a file where a folder should be").unwrap();
    let mut req = media(o.url("/v/manifest.mpd"), MediaQuality::Audio);
    req.destination_dir = blocked.join("sub").to_string_lossy().into_owned();
    let id = h3.core.create_download(req).await.unwrap();
    assert_eq!(h3.wait_terminal(id).await, DownloadState::Failed);
    assert_eq!(h3.core.get_download(id).await.unwrap().summary.error.unwrap().kind, DownloadErrorKind::Storage);
}

#[tokio::test]
async fn pause_cancel_and_resume_of_a_stream() {
    let cache = dev_cache();
    let dir = scratch("pause");
    let pkg = dash_package(&dir).await;
    let slow: Vec<Route> = routes_for(&pkg, "/v")
        .into_iter()
        .map(|r| if r.path.contains("chunk-stream0-") { r.delayed(Duration::from_millis(700)) } else { r })
        .collect();
    let o = origin(slow).await;
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, cache))).await;

    // Pause mid-download: Paused, finished segments kept, nothing published.
    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Best)).await.unwrap();
    h.wait_state(id, DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    h.core.pause(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Paused);
    // Paused: nothing of it in the downloads folder; its segments are staged.
    assert!(h.leftovers().is_empty(), "{:?}", h.leftovers());
    let parts = dir.join("state").join("staging").join(format!("{}.media", id.0));
    assert!(parts.is_dir(), "the finished segments are kept in staging");

    // VoltGet stops (as after a crash) with the stream unfinished, and a
    // half-written output from an interrupted finalisation is lying around.
    h.core.shutdown().await.unwrap();
    let stale = parts.join("final.mp4");
    std::fs::write(&stale, b"half a file").unwrap();
    let h = Harness::start(&dir, Some(helpers_from_cache(&dir, dev_cache()))).await;
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Paused, "restored explicitly as paused");

    // Resume: completes to a valid file, and the stale output is gone.
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let path = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert!(!stale.exists(), "no stale temporary output survives");
    assert_eq!(h.leftovers(), vec![path.file_name().unwrap().to_string_lossy().into_owned()]);
    let info = probe(&dir, &path).await;
    assert!(info.codec("video").is_some() && info.codec("audio").is_some());

    // Cancel mid-download: Cancelled, and no parts, temporary or output files.
    // The slowed rendition again: an unslowed one can finish inside the wait,
    // and a finished download cannot be cancelled.
    let before = h.leftovers();
    let id = h.core.create_download(media(o.url("/v/manifest.mpd"), MediaQuality::Best)).await.unwrap();
    h.wait_state(id, DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    h.core.cancel(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Cancelled);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.leftovers(), before, "a cancelled stream leaves nothing behind");
}

fn sha(p: &Path) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(std::fs::read(p).unwrap()))
}

/// The site reader (yt-dlp reading a page for an analysis, outside any
/// download) leaves only over an adapter the user's rules allow, as a job's
/// own extraction does (O-MED-D5b). The only adapter here is 127.0.0.2, which
/// cannot reach the page on this machine's LAN address: before, yt-dlp went
/// out on Windows' default route and the page saw it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_site_reader_leaves_only_over_an_adapter_the_rules_allow() {
    assert!(std::net::TcpListener::bind("127.0.0.2:0").is_ok(), "this test needs the loopback alias 127.0.0.2");
    let lan = {
        let s = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        s.connect("192.0.2.1:9").unwrap();
        s.local_addr().unwrap().ip()
    };
    assert!(matches!(lan, std::net::IpAddr::V4(v4) if v4.is_private()), "this test needs a private LAN address: {lan}");
    let mut b = Behaviour::serving(Bytes::new());
    b.routes = vec![Route::new("/watch", "text/html", Bytes::from_static(b"<html><body><video src=\"/v.mp4\"></video></body></html>"))];
    let page = TestOrigin::start_on(std::net::SocketAddr::new(lan, 0), b).await.unwrap();

    let dir = scratch("site-pinned");
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    let mut phone = loopback();
    phone.name = "Phone".into();
    phone.ipv4 = vec!["127.0.0.2".parse().unwrap()];
    cfg.interfaces = InterfaceSource::Fixed(vec![phone]);
    cfg.helpers = Some(Arc::new(Helpers::new(Box::new(dev_cache()), dir.join("verify"))));
    tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    assert_eq!(core.media_helpers().await.yt_dlp.status, voltget_app_api::HelperStatus::Ready, "yt-dlp is not ready, so nothing would be proved");

    let a = core
        .analyze_media(voltget_app_api::MediaAnalyzeRequest { page_url: page.url("/watch"), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(a.engine, "site", "the site reader was not asked: {:?}", a.reason);
    assert_ne!(a.state, voltget_app_api::MediaAnalysisState::Ready, "{:?}", a.reason);
    assert_eq!(page.stats().total_requests.load(Ordering::Relaxed), 0, "the site reader reached the page over an adapter the rules leave out");
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
