// SPDX-License-Identifier: AGPL-3.0-only
//! Finishing streams with the system's own muxer (`CoreConfig::track_tool`)
//! and no FFmpeg configured: what Android does.
//!
//! The tool here is a stand-in that copies real encoded media, so these tests
//! cover what the Core does around it: which streams reach it, that what it
//! made is checked before it is published, and what happens when it stops or
//! makes something short. Android's own muxer is tested on Android
//! (`MediaToolTest`). Needs `VOLTGET_DEV_HELPERS`, as `media_pipeline` does.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_app_api::track_tool::{Copier, CopyJob, TrackRead, TrackSort, TrackTool, TrackToolError};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadDetails, DownloadErrorKind, DownloadId, DownloadState, InterfaceSource, MediaContainer, MediaKind,
    MediaOperation, MediaQuality, MediaRequest, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_helpers::resolve::DevCache;
use voltget_helpers::{HelperKind, Helpers};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn loopback() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(903),
        ipv6_if_index: 903,
        name: "TestLink".into(),
        description: "synthetic loopback adapter".into(),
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
    static N: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-bysystem-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// What goes wrong in the tool.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The file is written short.
    Truncates,
    /// It takes until it is told to stop.
    Hangs,
}

struct Tool {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    api: u32,
    fault: Fault,
    copies: AtomicU64,
}

fn run(exe: &Path, args: &[std::ffi::OsString]) -> Result<String, TrackToolError> {
    let out = Command::new(exe).args(args).output().unwrap();
    if !out.status.success() {
        return Err(TrackToolError::Failed(String::from_utf8_lossy(&out.stderr).into_owned()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl TrackTool for Tool {
    fn copier(&self) -> Copier {
        Copier::android(self.api)
    }

    fn read(&self, file: &Path, _: &Arc<AtomicBool>) -> Result<Vec<TrackRead>, TrackToolError> {
        let mut args: Vec<std::ffi::OsString> =
            ["-v", "error", "-count_packets", "-show_entries", "stream=codec_type,codec_name,height,duration,nb_read_packets:format=duration", "-of", "json"].iter().map(Into::into).collect();
        args.push(file.into());
        let v: serde_json::Value = serde_json::from_str(&run(&self.ffprobe, &args)?).unwrap();
        let secs = |v: &serde_json::Value| v["duration"].as_str().and_then(|d| d.parse::<f64>().ok());
        let whole = secs(&v["format"]).unwrap_or(0.0);
        Ok(v["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let sort = match s["codec_type"].as_str()? {
                    "video" => TrackSort::Video,
                    "audio" => TrackSort::Audio,
                    _ => return None,
                };
                Some(TrackRead {
                    sort,
                    codec: s["codec_name"].as_str()?.into(),
                    samples: s["nb_read_packets"].as_str()?.parse().ok()?,
                    duration_ms: (secs(s).unwrap_or(whole) * 1000.0) as u64,
                    height: s["height"].as_u64().map(|h| h as u32),
                })
            })
            .collect())
    }

    fn copy(&self, job: &CopyJob, cancel: &Arc<AtomicBool>) -> Result<Vec<TrackRead>, TrackToolError> {
        self.copies.fetch_add(1, Ordering::SeqCst);
        if self.fault == Fault::Hangs {
            while !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Err(TrackToolError::Cancelled);
        }
        let mut args: Vec<std::ffi::OsString> = ["-nostdin", "-v", "error", "-y"].iter().map(Into::into).collect();
        for i in &job.inputs {
            if i.files.len() > 1 {
                let list = job.output.with_extension("list");
                std::fs::write(&list, i.files.iter().map(|f| format!("file '{}'\n", f.display().to_string().replace('\\', "/"))).collect::<String>()).unwrap();
                args.extend(["-f", "concat", "-safe", "0", "-i"].iter().map(Into::into));
                args.push(list.into());
            } else {
                args.push("-i".into());
                args.push(i.files[0].as_os_str().into());
            }
        }
        for (n, i) in job.inputs.iter().enumerate() {
            for (want, kind) in [(i.video, "v"), (i.audio, "a")] {
                if want {
                    args.extend(["-map".into(), format!("{n}:{kind}:0?").into()]);
                }
            }
        }
        args.extend(["-c", "copy"].iter().map(Into::into));
        let whole = {
            let mut a = args.clone();
            a.push(job.output.as_os_str().into());
            run(&self.ffmpeg, &a)?;
            self.read(&job.output, cancel)?
        };
        if self.fault == Fault::Truncates {
            args.extend(["-t", "2"].iter().map(Into::into));
            args.push(job.output.as_os_str().into());
            run(&self.ffmpeg, &args)?;
        }
        Ok(whole)
    }
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
    tool: Arc<Tool>,
}

async fn paths(dir: &Path) -> (PathBuf, PathBuf) {
    let helpers = Helpers::new(Box::new(DevCache::required()), dir.join("helper-verify"));
    (helpers.resolve(HelperKind::Ffmpeg).await.unwrap().path.clone(), helpers.resolve(HelperKind::Ffprobe).await.unwrap().path.clone())
}

impl Harness {
    async fn start(dir: &Path, api: u32, fault: Fault) -> Self {
        let (ffmpeg, ffprobe) = paths(dir).await;
        let tool = Arc::new(Tool { ffmpeg, ffprobe, api, fault, copies: AtomicU64::new(0) });
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.track_tool = Some(tool.clone());
        std::fs::create_dir_all(&cfg.default_download_dir).unwrap();
        Self { core: VoltGetCore::start(cfg).await.unwrap(), dir: dir.to_path_buf(), tool }
    }

    async fn finish(&self, req: CreateDownloadRequest) -> DownloadDetails {
        let id = self.core.create_download(req).await.unwrap();
        self.until(id, |s| s.is_terminal()).await
    }

    async fn until(&self, id: DownloadId, want: impl Fn(DownloadState) -> bool) -> DownloadDetails {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let d = self.core.get_download(id).await.unwrap();
            if want(d.summary.state) {
                return d;
            }
            assert!(Instant::now() < deadline, "stuck in {:?}", d.summary.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn files(&self) -> Vec<String> {
        std::fs::read_dir(self.dir.join("downloads")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    fn tracks(&self, d: &DownloadDetails) -> Vec<(TrackSort, String)> {
        self.tool.read(Path::new(&d.summary.destination), &Arc::new(AtomicBool::new(false))).unwrap().into_iter().map(|t| (t.sort, t.codec)).collect()
    }
}

/// H.264 in two sizes and AAC apart (`apart`), H.264 and AAC together in a
/// transport stream (`ts`), VP9 and Opus apart (`webm`).
async fn package(dir: &Path) -> TestOrigin {
    let (ffmpeg, _) = paths(dir).await;
    let make = |name: &str, args: &str| {
        let out = dir.join(name);
        std::fs::create_dir_all(&out).unwrap();
        let r = Command::new(&ffmpeg).current_dir(&out).args(["-nostdin", "-v", "error"]).args(args.split_whitespace().map(|a| a.replace('|', " "))).output().unwrap();
        assert!(r.status.success(), "fixture {name}: {}", String::from_utf8_lossy(&r.stderr));
    };
    let source = "-f lavfi -i testsrc2=size=320x240:rate=25:duration=6 -f lavfi -i sine=frequency=550:duration=6";
    make("apart", &format!(
        "{source} -map 0:v -map 1:a -c:v libopenh264 -b:v 400k -pix_fmt yuv420p -g 25 -c:a aac -f hls -hls_time 2 -hls_playlist_type vod \
         -master_pl_name master.m3u8 -var_stream_map v:0,agroup:aud,name:video|a:0,agroup:aud,name:audio,default:yes -hls_segment_filename %v_%03d.ts %v.m3u8"
    ));
    make("ts", &format!("{source} -c:v libopenh264 -b:v 400k -pix_fmt yuv420p -g 25 -c:a aac -f hls -hls_time 2 -hls_playlist_type vod -hls_segment_filename s%d.ts index.m3u8"));
    make("webm", &format!(
        "{source} -map 0:v -map 1:a -c:v libvpx-vp9 -deadline realtime -b:v 300k -g 25 -c:a libopus -f dash -seg_duration 2 -use_template 1 -use_timeline 0 manifest.mpd"
    ));
    let mut b = Behaviour::serving(Bytes::new());
    make("whole", &format!("{source} -c:v libopenh264 -b:v 400k -pix_fmt yuv420p -c:a aac film.mp4"));
    for name in ["apart", "ts", "webm", "whole"] {
        for e in std::fs::read_dir(dir.join(name)).unwrap().map(|e| e.unwrap()) {
            let file = e.file_name().to_string_lossy().into_owned();
            let ct = match file.rsplit('.').next() {
                Some("mpd") => "application/dash+xml",
                Some("m3u8") => "application/vnd.apple.mpegurl",
                Some("ts") => "video/mp2t",
                _ => "video/mp4",
            };
            b.routes.push(Route::new(format!("/{name}/{file}"), ct, Bytes::from(std::fs::read(e.path()).unwrap())));
        }
    }
    TestOrigin::start(b).await.unwrap()
}

fn stream(url: String, quality: MediaQuality, container: MediaContainer) -> CreateDownloadRequest {
    let mut media = MediaRequest::new(MediaKind::Stream, quality);
    media.container = container;
    CreateDownloadRequest { media: Some(media), ..CreateDownloadRequest::new(url, "") }
}

#[tokio::test]
async fn separate_picture_and_sound_become_one_checked_file() {
    let dir = scratch("apart");
    let o = package(&dir).await;
    let h = Harness::start(&dir, 34, Fault::None).await;

    let d = h.finish(stream(o.url("/apart/master.m3u8"), MediaQuality::Best, MediaContainer::Auto)).await;
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    assert!(d.summary.destination.ends_with(".mp4"), "{}", d.summary.destination);
    assert_eq!(h.tracks(&d), [(TrackSort::Video, "h264".into()), (TrackSort::Audio, "aac".into())]);
    let made = d.media_output.unwrap();
    assert_eq!((made.container.as_str(), made.operation), ("mp4", MediaOperation::Muxed));
    let v = made.verified.expect("checked before it was published");
    assert_eq!((v.video_codec.as_deref(), v.audio_codec.as_deref(), v.height, v.decoded), (Some("h264"), Some("aac"), Some(240), false));
    assert!((5500..6500).contains(&v.duration_ms), "{v:?}");

    // VP9 and Opus go into WebM, on an Android that can write Opus.
    let d = h.finish(stream(o.url("/webm/manifest.mpd"), MediaQuality::Best, MediaContainer::Auto)).await;
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    assert!(d.summary.destination.ends_with(".webm"), "{}", d.summary.destination);
    assert_eq!(h.tracks(&d), [(TrackSort::Video, "vp9".into()), (TrackSort::Audio, "opus".into())]);
    assert_eq!(h.files().len(), 2, "{:?}", h.files());
}

#[tokio::test]
async fn a_transport_stream_becomes_mp4_and_gives_up_its_sound() {
    let dir = scratch("ts");
    let o = package(&dir).await;
    let h = Harness::start(&dir, 26, Fault::None).await;
    let url = || o.url("/ts/index.m3u8");

    let d = h.finish(stream(url(), MediaQuality::Best, MediaContainer::Auto)).await;
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    assert!(d.summary.destination.ends_with(".mp4"));
    assert_eq!(d.media_output.unwrap().operation, MediaOperation::Remuxed);

    // Its original: as delivered, not touched by the tool.
    let before = h.tool.copies.load(Ordering::SeqCst);
    let d = h.finish(stream(url(), MediaQuality::Best, MediaContainer::Original)).await;
    assert!(d.summary.destination.ends_with(".ts"));
    assert_eq!(h.tool.copies.load(Ordering::SeqCst), before);

    // A video file's sound alone.
    let mut sound = stream(o.url("/whole/film.mp4"), MediaQuality::Audio, MediaContainer::Auto);
    sound.media.as_mut().unwrap().kind = MediaKind::File;
    let d = h.finish(sound).await;
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    assert!(d.summary.destination.ends_with(".m4a"), "{}", d.summary.destination);
    assert_eq!(h.tracks(&d), [(TrackSort::Audio, "aac".into())]);

    // MKV is refused with the reason; nothing is left behind.
    let before = h.files().len();
    let e = h.core.create_download(stream(url(), MediaQuality::Best, MediaContainer::Mkv)).await.unwrap_err();
    assert!(e.to_string().contains("MKV files cannot be made on this device"), "{e}");
    assert_eq!(h.files().len(), before);
    assert_eq!(h.core.list_downloads().await.len(), before);

    // MP4 asked for by name.
    let d = h.finish(stream(url(), MediaQuality::Best, MediaContainer::Mp4)).await;
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    assert!(d.summary.destination.ends_with(".mp4"));
}

/// What this Android cannot write fails with the reason and no file, and what
/// it wrote short is found out.
#[tokio::test]
async fn an_unfit_or_short_file_is_never_published() {
    let dir = scratch("unfit");
    let o = package(&dir).await;
    let h = Harness::start(&dir, 28, Fault::None).await;
    let d = h.finish(stream(o.url("/webm/manifest.mpd"), MediaQuality::Best, MediaContainer::Auto)).await;
    assert_eq!(d.summary.state, DownloadState::Failed, "Android 9 writes no Opus");
    let e = d.summary.error.unwrap();
    assert_eq!(e.kind, DownloadErrorKind::Rejected);
    assert!(e.message.contains("vp9 and opus"), "{}", e.message);

    let dir = scratch("short");
    let h = Harness::start(&dir, 34, Fault::Truncates).await;
    let d = h.finish(stream(o.url("/apart/master.m3u8"), MediaQuality::Best, MediaContainer::Auto)).await;
    assert_eq!(d.summary.state, DownloadState::Failed);
    assert!(d.summary.error.unwrap().message.contains("pieces of its picture"));
    assert!(h.files().iter().all(|n| n.ends_with(".vgparts")), "{:?}", h.files());
}

#[tokio::test]
async fn pausing_stops_the_tool_and_resuming_fetches_nothing_again() {
    let dir = scratch("pause");
    let o = package(&dir).await;
    let id = {
        let h = Harness::start(&dir, 34, Fault::Hangs).await;
        let id = h.core.create_download(stream(o.url("/apart/master.m3u8"), MediaQuality::Best, MediaContainer::Auto)).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while h.tool.copies.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the tool was never asked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        h.core.pause(id).await.unwrap();
        h.until(id, |s| s == DownloadState::Paused).await;
        h.core.shutdown().await.unwrap();
        id
    };
    let h = Harness::start(&dir, 34, Fault::None).await;
    h.core.resume(id).await.unwrap();
    let d = h.until(id, |s| s.is_terminal()).await;
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    for n in 0..3 {
        assert_eq!(o.stats().path_hits(&format!("/apart/video_00{n}.ts")), 1, "segment {n}");
    }
}
