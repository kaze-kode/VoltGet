// SPDX-License-Identifier: AGPL-3.0-only
//! One small real-world validation of the media pipeline over the internet.
//!
//! Runs only with `VOLTGET_REAL_MEDIA=1` and `VOLTGET_DEV_HELPERS` set; ordinary
//! test runs never touch the network. Sources are openly licensed and kept
//! small (about 3–4 MB in total per run):
//!
//! * direct file — "Blender Soft Body Collision Example", video.blender.org,
//!   CC BY-SA, 253 KB;
//! * native HLS and yt-dlp — "PeerTube - Feeds (RSS/Atom) demonstration",
//!   framatube.org, Public Domain Dedication, 42 s, 360p;
//! * native DASH — "Big Buck Bunny" (CC BY 3.0) on Akamai's public DASH test
//!   CDN; the published manifest is parsed and planned whole, and the download
//!   uses the same CDN segments with the presentation trimmed to 8 seconds.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, VoltGetCore, MediaKind, MediaQuality,
    MediaRequest,
};
use voltget_helpers::ffmpeg::{self, ProbeInfo};
use voltget_helpers::resolve::DevCache;
use voltget_helpers::{HelperKind, Helpers, RunOptions};
use voltget_testserver::{Behaviour, Route, TestOrigin};
use sha2::{Digest, Sha256};

const DIRECT: &str = "https://video.blender.org/object-storage/web_videos/fe40b174-484d-4715-82ac-70e10fa5bba5-720.mp4";
const HLS_MASTER: &str = "https://framatube.org/static/streaming-playlists/hls/f57da309-6b92-4fe0-9267-ff8188cc050c/c3da28d1-c91b-449f-8703-453c07a30dfa-master.m3u8";
const PAGE: &str = "https://framatube.org/videos/watch/f57da309-6b92-4fe0-9267-ff8188cc050c";
const MISSING_PAGE: &str = "https://framatube.org/videos/watch/00000000-0000-4000-8000-000000000000";
const DASH_MPD: &str = "https://dash.akamaized.net/akamai/bbb_30fps/bbb_30fps.mpd";
const DASH_BASE: &str = "https://dash.akamaized.net/akamai/bbb_30fps/";

/// These use the public internet, so they are `#[ignore]`d (reported as
/// ignored, never as passed) and run only when asked for with `--ignored`.
/// Asked for, a missing switch or helper cache is a failure.
fn enabled() -> Option<DevCache> {
    assert_eq!(std::env::var("VOLTGET_REAL_MEDIA").as_deref(), Ok("1"), "set VOLTGET_REAL_MEDIA=1 to run the real-world media validation");
    Some(DevCache::required())
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("voltget-real-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn core(dir: &Path, cache: DevCache) -> VoltGetCore {
    // The machine's real adapters: these tests need the internet.
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.helpers = Some(Arc::new(Helpers::new(Box::new(cache), dir.join("verify"))));
    tokio::fs::create_dir_all(dir.join("downloads")).await.unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

async fn finish(core: &VoltGetCore, id: DownloadId) -> DownloadState {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let d = core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            return d.summary.state;
        }
        assert!(Instant::now() < deadline, "stuck in {:?}", d.summary.state);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn playable(dir: &Path, file: &Path, video: bool, audio: bool) -> ProbeInfo {
    let h = Helpers::new(Box::new(DevCache::from_env().unwrap()), dir.join("verify2"));
    let (ffmpeg, ffprobe) = (h.resolve(HelperKind::Ffmpeg).await.unwrap(), h.resolve(HelperKind::Ffprobe).await.unwrap());
    ffmpeg::validate_playable(&ffmpeg, &ffprobe, file, video, audio, &RunOptions::new(dir.join("p"), Duration::from_secs(120), Arc::new(AtomicBool::new(false))))
        .await
        .unwrap_or_else(|e| panic!("{} not playable: {e}", file.display()))
}

fn media(url: &str, kind: MediaKind, quality: MediaQuality) -> CreateDownloadRequest {
    CreateDownloadRequest {
        media: Some(MediaRequest::new(kind, quality)),
        ..CreateDownloadRequest::new(url, "")
    }
}

fn sha(p: &Path) -> String {
    hex::encode(Sha256::digest(std::fs::read(p).unwrap()))
}

#[tokio::test]
#[ignore = "public internet: run with VOLTGET_REAL_MEDIA=1 and --ignored (Gate H)"]
async fn direct_media_goes_through_the_core_and_is_playable() {
    let Some(cache) = enabled() else { return };
    let dir = scratch("direct");
    let c = core(&dir, cache).await;
    let id = c.create_download(CreateDownloadRequest::new(DIRECT, "")).await.unwrap();
    assert_eq!(finish(&c, id).await, DownloadState::Completed, "{:?}", c.get_download(id).await.unwrap().summary.error);
    let d = c.get_download(id).await.unwrap();
    let path = PathBuf::from(&d.summary.destination);
    assert_eq!(path.file_name().unwrap(), "fe40b174-484d-4715-82ac-70e10fa5bba5-720.mp4");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 253_501);
    assert!(d.range_capable, "served by the segmented engine with ranges");
    if let Some(core_sha) = &d.sha256 {
        assert_eq!(core_sha, &sha(&path));
    }
    let info = playable(&dir, &path, true, false).await;
    assert_eq!(info.video_height(), Some(720));
}

#[tokio::test]
#[ignore = "public internet: run with VOLTGET_REAL_MEDIA=1 and --ignored (Gate H)"]
async fn native_hls_from_a_real_peertube_stream() {
    let Some(cache) = enabled() else { return };
    let dir = scratch("hls");
    let c = core(&dir, cache).await;
    let id = c.create_download(media(HLS_MASTER, MediaKind::Stream, MediaQuality::P360)).await.unwrap();
    assert_eq!(finish(&c, id).await, DownloadState::Completed, "{:?}", c.get_download(id).await.unwrap().summary.error);
    let path = PathBuf::from(c.get_download(id).await.unwrap().summary.destination);
    let info = playable(&dir, &path, true, true).await;
    assert_eq!(info.video_height(), Some(360));
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")));
    assert!((info.duration_secs().unwrap() - 42.0).abs() < 3.0, "{:?}", info.duration_secs());
    eprintln!("native HLS: {} bytes", std::fs::metadata(&path).unwrap().len());
}

#[tokio::test]
#[ignore = "public internet: run with VOLTGET_REAL_MEDIA=1 and --ignored (Gate H)"]
async fn native_dash_from_the_public_test_cdn_with_ffmpeg_mux() {
    let Some(cache) = enabled() else { return };
    let dir = scratch("dash");

    // The published manifest, parsed and planned whole.
    let text = fetch_text(DASH_MPD).await;
    let base = url::Url::parse(DASH_MPD).unwrap();
    let mpd = voltget_media::dash::parse_mpd(&base, &text, &voltget_media::Limits::default()).unwrap();
    let plan = voltget_media::plan::plan_dash(&mpd, MediaQuality::P360).unwrap();
    assert!(plan.needs_mux, "separate video and audio");
    assert_eq!(plan.tracks.len(), 2);
    assert!(plan.tracks.iter().any(|t| t.segments.len() > 150), "about 10.5 minutes of 4 s segments");

    // The same CDN segments, the presentation trimmed to 8 seconds.
    let trimmed = text
        .replacen("mediaPresentationDuration=\"PT634.566S\"", "mediaPresentationDuration=\"PT8S\"", 1)
        .replacen("<BaseURL>./</BaseURL>", &format!("<BaseURL>{DASH_BASE}</BaseURL>"), 1);
    assert!(trimmed.contains(DASH_BASE) && trimmed.contains("PT8S"), "the manifest changed shape; update the trim");
    let lan = voltget_core::interfaces::enumerate()
        .unwrap()
        .into_iter()
        .find(|i| i.is_usable() && i.primary_ipv4().is_some_and(|a| !a.is_loopback() && !a.is_link_local()))
        .unwrap()
        .primary_ipv4()
        .unwrap();
    let mut b = Behaviour::serving(Bytes::new());
    b.routes = vec![Route::new("/bbb.mpd", "application/dash+xml", trimmed)];
    let o = TestOrigin::start_on(format!("{lan}:0").parse().unwrap(), b).await.unwrap();

    let c = core(&dir, cache).await;
    let id = c.create_download(media(&o.url("/bbb.mpd"), MediaKind::Stream, MediaQuality::P360)).await.unwrap();
    assert_eq!(finish(&c, id).await, DownloadState::Completed, "{:?}", c.get_download(id).await.unwrap().summary.error);
    let path = PathBuf::from(c.get_download(id).await.unwrap().summary.destination);
    assert_eq!(path.extension().unwrap(), "mp4");
    let info = playable(&dir, &path, true, true).await;
    assert_eq!(info.video_height(), Some(360));
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")), "stream copy");
    assert!((info.duration_secs().unwrap() - 8.0).abs() < 1.5, "{:?}", info.duration_secs());
    eprintln!("native DASH + mux: {} bytes", std::fs::metadata(&path).unwrap().len());
}

#[tokio::test]
#[ignore = "public internet: run with VOLTGET_REAL_MEDIA=1 and --ignored (Gate H)"]
async fn ytdlp_extracts_a_real_page_and_the_core_downloads_the_stream() {
    let Some(cache) = enabled() else { return };
    let dir = scratch("page");
    let c = core(&dir, cache).await;

    let id = c.create_download(media(PAGE, MediaKind::Page, MediaQuality::P360)).await.unwrap();
    assert_eq!(finish(&c, id).await, DownloadState::Completed, "{:?}", c.get_download(id).await.unwrap().summary.error);
    let path = PathBuf::from(c.get_download(id).await.unwrap().summary.destination);
    assert!(path.file_name().unwrap().to_string_lossy().starts_with("PeerTube - Feeds"), "named from the page title: {}", path.display());
    let info = playable(&dir, &path, true, true).await;
    assert_eq!(info.video_height(), Some(360));

    let id = c.create_download(media(PAGE, MediaKind::Page, MediaQuality::Audio)).await.unwrap();
    assert_eq!(finish(&c, id).await, DownloadState::Completed, "{:?}", c.get_download(id).await.unwrap().summary.error);
    let audio = PathBuf::from(c.get_download(id).await.unwrap().summary.destination);
    let info = playable(&dir, &audio, false, true).await;
    assert!(info.codec("video").is_none());
    eprintln!("yt-dlp page: video {} bytes, audio {} bytes", std::fs::metadata(&path).unwrap().len(), std::fs::metadata(&audio).unwrap().len());
}

#[tokio::test]
#[ignore = "public internet: run with VOLTGET_REAL_MEDIA=1 and --ignored (Gate H)"]
async fn ytdlp_failures_and_cancellation_leave_nothing_behind() {
    let Some(cache) = enabled() else { return };
    let dir = scratch("page-fail");
    let c = core(&dir, cache).await;
    for url in [MISSING_PAGE, "https://example.com/"] {
        let id = c.create_download(media(url, MediaKind::Page, MediaQuality::Best)).await.unwrap();
        assert_eq!(finish(&c, id).await, DownloadState::Failed, "{url}");
        let e = c.get_download(id).await.unwrap().summary.error.unwrap();
        assert_eq!(e.kind, DownloadErrorKind::Rejected, "{url}: {e:?}");
        assert!(!e.message.contains("://"), "no URL in the message: {}", e.message);
        c.remove(id, true).await.unwrap();
    }

    let before = running_ytdlp();
    let id = c.create_download(media(PAGE, MediaKind::Page, MediaQuality::Best)).await.unwrap();
    // Cancelled while it runs: it is hashed first, which takes a slow machine a while.
    let until = Instant::now() + Duration::from_secs(60);
    let mut during = running_ytdlp();
    while during <= before && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(50)).await;
        during = running_ytdlp();
    }
    c.cancel(id).await.unwrap();
    assert_eq!(finish(&c, id).await, DownloadState::Cancelled);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(during > before, "yt-dlp was running when it was cancelled ({before}, then {during})");
    assert_eq!(running_ytdlp(), before, "no yt-dlp process survives cancel");
    let left: Vec<_> = std::fs::read_dir(dir.join("downloads")).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "{left:?}");
    let _ = Ordering::Relaxed;
}

/// How many yt-dlp programs run now.
#[cfg(windows)]
fn running_ytdlp() -> usize {
    let image = "yt-dlp.exe";
    let out = std::process::Command::new("tasklist").args(["/FI", &format!("IMAGENAME eq {image}"), "/FO", "CSV", "/NH"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.starts_with(&format!("\"{image}\""))).count()
}

/// How many yt-dlp programs run now (an ended one not yet collected has no
/// program any more).
#[cfg(not(windows))]
fn running_ytdlp() -> usize {
    std::fs::read_dir("/proc").unwrap().filter_map(|e| std::fs::read_link(e.ok()?.path().join("exe")).ok()).filter(|exe| exe.to_string_lossy().contains("yt-dlp")).count()
}

async fn fetch_text(url: &str) -> String {
    let iface = voltget_core::interfaces::enumerate()
        .unwrap()
        .into_iter()
        .find(|i| i.is_usable() && i.has_gateway)
        .unwrap();
    let client = voltget_core::net::InterfaceClient::new(
        Arc::new(iface),
        voltget_core::net::tls::client_config().unwrap(),
        voltget_core::net::ClientConfigOpts::default(),
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
    );
    let ctx = voltget_core::net::RequestContext::for_url(url).unwrap();
    let got = voltget_core::net::fetch::fetch(
        &client,
        &ctx,
        &url.parse().unwrap(),
        None,
        voltget_core::net::fetch::FetchLimits { max_bytes: 1 << 20, idle: Duration::from_secs(30) },
    )
    .await
    .unwrap();
    String::from_utf8(got.body.to_vec()).unwrap()
}
