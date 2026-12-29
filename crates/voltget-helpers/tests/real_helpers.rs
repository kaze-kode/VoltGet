// SPDX-License-Identifier: AGPL-3.0-only
//! Against the real, approved helper binaries.
//!
//! Needs `VOLTGET_DEV_HELPERS` pointing at the development cache described in
//! `docs/MEDIA-HELPERS.md`. Without it every test FAILS: these are the proof of
//! real helper behaviour, and a skipped one once counted as a pass. Media fixtures are generated locally by FFmpeg
//! (test patterns, a sine tone), so nothing here uses the network.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_helpers::ffmpeg::{self, Container, FfmpegError};
use voltget_helpers::process::{self, RunError, RunOptions};
use voltget_helpers::resolve::{DevCache, FixedPaths, APPROVED};
use voltget_helpers::{HelperBinary, HelperError, HelperKind, HelperSource, Helpers};

fn cache() -> Option<DevCache> {
    Some(DevCache::required())
}

/// A working directory the test owns: fixtures, verified copies and the
/// helpers' own temporary files. It goes when the test ends, whether it
/// passed, panicked, or returned early because the cache is not set up.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-helpers-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn opts(dir: &Path, secs: u64) -> RunOptions {
    RunOptions::new(dir.join("tmp"), Duration::from_secs(secs), Arc::new(AtomicBool::new(false)))
}

async fn helpers(dir: &Path) -> Option<(HelperBinary, HelperBinary, HelperBinary)> {
    let h = Helpers::new(Box::new(cache()?), dir.join("verify"));
    Some((
        h.resolve(HelperKind::Ffmpeg).await.unwrap(),
        h.resolve(HelperKind::Ffprobe).await.unwrap(),
        h.resolve(HelperKind::YtDlp).await.unwrap(),
    ))
}

/// How many processes of this helper are running: on Windows by its image
/// name, on Linux every process whose program is this helper's file (a
/// helper runs from its descriptor, so its command name is not the file's;
/// yt-dlp_linux's second process is started from the file by its path).
#[cfg(windows)]
fn running(helper: &HelperBinary) -> usize {
    let image = helper.path.file_name().unwrap().to_string_lossy().into_owned();
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("IMAGENAME eq {image}"), "/FO", "CSV", "/NH"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.starts_with(&format!("\"{image}\""))).count()
}

#[cfg(not(windows))]
fn running(helper: &HelperBinary) -> usize {
    let file = std::fs::canonicalize(&helper.path).unwrap();
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
        .filter(|e| {
            // Gone meanwhile, or exited and not yet reaped: not running.
            let zombie = match std::fs::read_to_string(e.path().join("stat")) {
                Ok(s) => s.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z')),
                Err(_) => true,
            };
            !zombie && std::fs::read_link(e.path().join("exe")).is_ok_and(|p| p == file)
        })
        .count()
}

/// Wait for the count of a helper's processes to come back down to `before`.
///
/// A process tree takes a moment to finish exiting after it is killed, and
/// the other tests in this binary run helpers of their own at the same time:
/// a single reading can catch either. What matters is that nothing is left
/// once that settles, so the count is given a few seconds to get there.
async fn settles_to(image: &HelperBinary, before: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = running(image);
        if now <= before || Instant::now() > deadline {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Fixture encoding only (the product never encodes video): an LGPL build
/// has OpenH264 where a GPL build has libx264.
async fn gen(ffmpeg: &HelperBinary, dir: &Path, args: &[&str]) {
    let list: Vec<OsString> = ["-hide_banner", "-encoders"].iter().map(OsString::from).collect();
    let encoders = process::run(&ffmpeg.path, &list, &opts(dir, 60)).await.unwrap();
    let x264 = String::from_utf8_lossy(&encoders.stdout).lines().any(|l| l.split_whitespace().nth(1) == Some("libx264"));
    let a: Vec<OsString> = args.iter().map(|&x| OsString::from(if x == "libx264" && !x264 { "libopenh264" } else { x })).collect();
    let out = process::run(&ffmpeg.path, &a, &opts(dir, 120)).await.unwrap();
    assert!(out.success(), "fixture generation failed: {}", out.stderr_tail);
}

#[tokio::test]
async fn approved_builds_resolve_and_anything_else_is_refused() {
    let Some(c) = cache() else { return };
    let dir = scratch("resolve");
    let real = c.candidate(HelperKind::Ffmpeg).expect("ffmpeg in the development cache");
    let h = Helpers::new(Box::new(c), dir.join("v"));
    for kind in [HelperKind::Ffmpeg, HelperKind::Ffprobe, HelperKind::YtDlp] {
        let b = h.resolve(kind).await.unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        let approved = APPROVED.iter().find(|a| a.kind == kind && a.sha256 == b.sha256).expect("an approved build");
        assert_eq!(b.version, approved.version);
    }

    // Missing.
    let none = Helpers::new(Box::new(FixedPaths::default()), dir.join("v2"));
    assert_eq!(none.resolve(HelperKind::Ffmpeg).await.unwrap_err(), HelperError::Missing(HelperKind::Ffmpeg));

    // Corrupted: the same binary with one byte changed.
    let corrupt = dir.join(format!("ffmpeg-corrupt{}", std::env::consts::EXE_SUFFIX));
    let mut bytes = std::fs::read(&real).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&corrupt, &bytes).unwrap();
    let paths = FixedPaths([(HelperKind::Ffmpeg, corrupt)].into_iter().collect());
    let h2 = Helpers::new(Box::new(paths), dir.join("v3"));
    assert_eq!(h2.resolve(HelperKind::Ffmpeg).await.unwrap_err(), HelperError::NotApproved(HelperKind::Ffmpeg));

    // Right hash, different reported version: refused too.
    let mut pins = APPROVED.to_vec();
    for p in pins.iter_mut().filter(|p| p.kind == HelperKind::Ffmpeg) {
        p.version = "8.0-not-this-one";
    }
    let paths = FixedPaths([(HelperKind::Ffmpeg, real.clone())].into_iter().collect());
    let h3 = Helpers::with_approved(Box::new(paths), dir.join("v4"), pins);
    assert!(matches!(h3.resolve(HelperKind::Ffmpeg).await.unwrap_err(), HelperError::WrongVersion { .. }));

    // A relative path is never trusted.
    let paths = FixedPaths([(HelperKind::Ffmpeg, PathBuf::from(HelperKind::Ffmpeg.file().1))].into_iter().collect());
    let h4 = Helpers::new(Box::new(paths), dir.join("v5"));
    assert!(h4.resolve(HelperKind::Ffmpeg).await.is_err());
}

#[tokio::test]
async fn cancel_timeout_and_output_flood_end_the_whole_process_tree() {
    let dir = scratch("process");
    let Some((ffmpeg, _, ytdlp)) = helpers(&dir).await else { return };

    // yt-dlp's executable is a bootloader plus a child process. Point it at a
    // server that accepts and never answers, then cancel.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/never", silent.local_addr().unwrap().port());
    let before = running(&ytdlp);
    let cancel = Arc::new(AtomicBool::new(false));
    let o = RunOptions::new(dir.join("tmp"), Duration::from_secs(120), cancel.clone());
    let flag = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        flag.store(true, Ordering::Relaxed);
    });
    let args: Vec<OsString> = ["--ignore-config", "--no-cache-dir", "-J", "--socket-timeout", "100", "--", &url].iter().map(OsString::from).collect();
    let started = Instant::now();
    let r = process::run(&ytdlp.path, &args, &o).await;
    assert!(matches!(r, Err(RunError::Cancelled)), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(settles_to(&ytdlp, before).await <= before, "no yt-dlp process (bootloader or child) survives cancellation");

    // A helper that runs too long.
    let before = running(&ffmpeg);
    let args: Vec<OsString> = ["-nostdin", "-hide_banner", "-re", "-f", "lavfi", "-i", "sine=frequency=440:duration=3600", "-f", "null", "-"].iter().map(OsString::from).collect();
    let r = process::run(&ffmpeg.path, &args, &opts(&dir, 2)).await;
    assert!(matches!(r, Err(RunError::TimedOut(_))), "{r:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(settles_to(&ffmpeg, before).await <= before, "no ffmpeg survives a timeout");

    // A helper that floods stdout is stopped, not buffered without limit.
    let args: Vec<OsString> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "sine=duration=3600", "-f", "s16le", "-"].iter().map(OsString::from).collect();
    let mut o = opts(&dir, 60);
    o.max_stdout = 1024 * 1024;
    let r = process::run(&ffmpeg.path, &args, &o).await;
    assert!(matches!(r, Err(RunError::OutputTooLarge)), "{r:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(settles_to(&ffmpeg, before).await <= before, "no ffmpeg survives an output flood");
    drop(silent);
}

#[tokio::test]
async fn separate_tracks_are_muxed_by_stream_copy_into_a_playable_file() {
    let dir = scratch("mux");
    let Some((ffmpeg, ffprobe, _)) = helpers(&dir).await else { return };
    let video = dir.join("video only.mp4");
    let audio = dir.join("audio only.m4a");
    let v = video.to_string_lossy().into_owned();
    let a = audio.to_string_lossy().into_owned();
    gen(&ffmpeg, &dir, &["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=25:duration=3", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-an", &v]).await;
    gen(&ffmpeg, &dir, &["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=3", "-c:a", "aac", "-vn", &a]).await;

    let vinfo = ffmpeg::probe(&ffprobe, &video, &opts(&dir, 60)).await.unwrap();
    let ainfo = ffmpeg::probe(&ffprobe, &audio, &opts(&dir, 60)).await.unwrap();
    let container = Container::for_codecs(vinfo.codec("video"), ainfo.codec("audio"));
    assert_eq!(container, Container::Mp4);

    let out = dir.join("final (1).mp4");
    ffmpeg::mux_copy(&ffmpeg, &video, &audio, &out, container, &opts(&dir, 120)).await.unwrap();
    let info = ffmpeg::validate_playable(&ffmpeg, &ffprobe, &out, true, true, &opts(&dir, 120)).await.unwrap();
    assert_eq!(info.codec("video"), Some("h264"), "video copied, not re-encoded");
    assert_eq!(info.codec("audio"), Some("aac"), "audio copied, not re-encoded");
    assert!((info.duration_secs().unwrap() - 3.0).abs() < 0.3);

    // The destination already exists: refused before FFmpeg runs, file untouched.
    let before = std::fs::read(&out).unwrap();
    let again = ffmpeg::mux_copy(&ffmpeg, &video, &audio, &out, container, &opts(&dir, 120)).await;
    assert!(matches!(again, Err(FfmpegError::Input(_))), "{again:?}");
    assert_eq!(std::fs::read(&out).unwrap(), before);

    // Malformed input: an error, and not a playable result.
    let junk = dir.join("junk.mp4");
    std::fs::write(&junk, b"this is not a video").unwrap();
    let bad_out = dir.join("bad.mp4");
    assert!(ffmpeg::mux_copy(&ffmpeg, &junk, &audio, &bad_out, Container::Mp4, &opts(&dir, 60)).await.is_err());
    assert!(ffmpeg::validate_playable(&ffmpeg, &ffprobe, &junk, true, false, &opts(&dir, 60)).await.is_err());

    // A truncated file (a crashed or cut-off write) is not accepted as playable.
    let truncated = dir.join("truncated.mp4");
    let full = std::fs::read(&out).unwrap();
    std::fs::write(&truncated, &full[..full.len() / 3]).unwrap();
    assert!(ffmpeg::validate_playable(&ffmpeg, &ffprobe, &truncated, true, true, &opts(&dir, 60)).await.is_err());
}

#[tokio::test]
async fn remux_copies_and_mp3_is_the_only_encode() {
    let dir = scratch("remux");
    let Some((ffmpeg, ffprobe, _)) = helpers(&dir).await else { return };
    let ts = dir.join("stream.ts");
    let t = ts.to_string_lossy().into_owned();
    gen(&ffmpeg, &dir, &["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=25:duration=2", "-f", "lavfi", "-i", "sine=duration=2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest", "-f", "mpegts", &t]).await;

    let mp4 = dir.join("stream.mp4");
    ffmpeg::remux_copy(&ffmpeg, &ts, &mp4, Container::Mp4, &opts(&dir, 120)).await.unwrap();
    let info = ffmpeg::validate_playable(&ffmpeg, &ffprobe, &mp4, true, true, &opts(&dir, 120)).await.unwrap();
    assert_eq!((info.codec("video"), info.codec("audio")), (Some("h264"), Some("aac")));
    assert!(info.format.as_ref().unwrap().format_name.as_deref().unwrap().contains("mp4"));

    let mp3 = dir.join("audio.mp3");
    ffmpeg::audio_to_mp3(&ffmpeg, &ts, &mp3, &opts(&dir, 120)).await.unwrap();
    let info = ffmpeg::validate_playable(&ffmpeg, &ffprobe, &mp3, false, true, &opts(&dir, 120)).await.unwrap();
    assert_eq!(info.codec("audio"), Some("mp3"));
    assert!(info.codec("video").is_none());
    // Independently of FFmpeg: every frame is MPEG Layer III and they add up
    // to the two seconds encoded.
    let r = voltget_media::mp3::scan(std::io::BufReader::new(std::fs::File::open(&mp3).unwrap())).unwrap_or_else(|e| panic!("not an MP3: {e}"));
    assert!((r.duration_secs - 2.0).abs() < 0.15, "{r:?}");
    assert!(r.xing, "{r:?}");

    // An AAC track named .mp3 is not an MP3, whatever its name says.
    let fake = dir.join("renamed.mp3");
    let fk = fake.to_string_lossy().into_owned();
    gen(&ffmpeg, &dir, &["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "sine=duration=1", "-c:a", "aac", "-f", "adts", &fk]).await;
    assert!(voltget_media::mp3::scan(std::fs::File::open(&fake).unwrap()).is_err(), "AAC in an .mp3 name must be refused");
}

/// O2: the unpacked yt-dlp VoltGet installs runs only while its folder is exactly the approved one, also
/// when something changes after it was resolved.
#[cfg(windows)]
#[tokio::test]
async fn the_unpacked_ytdlp_runs_only_from_an_untouched_folder() {
    let from = DevCache::required().candidate(HelperKind::YtDlp).expect("yt-dlp in the development cache");
    let build = APPROVED.iter().find(|a| a.kind == HelperKind::YtDlp && !a.companions.is_empty()).expect("the unpacked build is approved");
    let dir = scratch("unpacked");
    let home = dir.join("yt-dlp");
    let exe = home.join("yt-dlp.exe");
    for name in ["yt-dlp.exe"].into_iter().chain(build.companions.iter().map(|c| c.name)) {
        let to = home.join(name);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(from.parent().unwrap().join(name), to).unwrap();
    }
    let at = |exe: &Path| FixedPaths([(HelperKind::YtDlp, exe.to_path_buf())].into_iter().collect());
    let refused = |n: &'static str| {
        let h = Helpers::new(Box::new(at(&exe)), dir.join(n));
        async move { h.resolve(HelperKind::YtDlp).await.err() }
    };
    let bin = Helpers::new(Box::new(at(&exe)), dir.join("v")).resolve(HelperKind::YtDlp).await.unwrap();
    assert_eq!(bin.companions.len(), build.companions.len());
    let args: Vec<OsString> = ["--ignore-config", "--version"].iter().map(OsString::from).collect();
    assert!(process::run_binary(&bin, &args, &opts(&dir, 60)).await.unwrap().success());

    let changed = |r: Result<process::RunOutput, RunError>| matches!(r, Err(RunError::Changed));
    // Added.
    let extra = home.join("_internal").join("planted.pyd");
    std::fs::write(&extra, b"MZ").unwrap();
    assert!(changed(process::run_binary(&bin, &args, &opts(&dir, 60)).await));
    assert_eq!(refused("v2").await, Some(HelperError::NotApproved(HelperKind::YtDlp)));
    std::fs::remove_file(&extra).unwrap();
    // Altered.
    let module = home.join("_internal").join("base_library.zip");
    let good = std::fs::read(&module).unwrap();
    std::fs::write(&module, [&good[..], b"x"].concat()).unwrap();
    assert!(changed(process::run_binary(&bin, &args, &opts(&dir, 60)).await));
    assert_eq!(refused("v3").await, Some(HelperError::NotApproved(HelperKind::YtDlp)));
    // Missing.
    std::fs::remove_file(&module).unwrap();
    assert!(process::run_binary(&bin, &args, &opts(&dir, 60)).await.is_err());
    assert_eq!(refused("v4").await, Some(HelperError::NotApproved(HelperKind::YtDlp)));
    // Whole again: it runs.
    std::fs::write(&module, &good).unwrap();
    assert!(process::run_binary(&bin, &args, &opts(&dir, 60)).await.unwrap().success());
}

/// O2, a measurement (run by name): a checked start of each approved build of the same yt-dlp, by turns.
#[cfg(windows)]
#[tokio::test]
#[ignore = "a measurement"]
async fn how_long_a_checked_ytdlp_start_takes() {
    let root = PathBuf::from(std::env::var_os("VOLTGET_DEV_HELPERS").expect("the helper cache"));
    let dir = scratch("o2time");
    let args: Vec<OsString> = ["--ignore-config", "--version"].iter().map(OsString::from).collect();
    let mut bins = Vec::new();
    for b in APPROVED.iter().filter(|b| b.kind == HelperKind::YtDlp) {
        let exe = root.join("yt-dlp").join(b.dev_folder).join("yt-dlp.exe");
        let h = Helpers::new(Box::new(FixedPaths([(HelperKind::YtDlp, exe)].into_iter().collect())), dir.join("v"));
        bins.push((b.dev_folder, h.resolve(HelperKind::YtDlp).await.unwrap(), Vec::new()));
    }
    for _ in 0..15 {
        for (_, bin, times) in &mut bins {
            let t = Instant::now();
            assert!(process::run_binary(bin, &args, &opts(&dir, 60)).await.unwrap().success());
            times.push(t.elapsed().as_millis());
        }
    }
    for (name, _, times) in &mut bins {
        times.sort_unstable();
        println!("{name}: median {} ms, {}..{} ms, n={}", times[times.len() / 2], times[0], times[times.len() - 1], times.len());
    }
}
