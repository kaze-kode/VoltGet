// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-083: a playlist or a channel is listed, not downloaded, and each video
//! the user chooses becomes its own download of its own page.
//!
//! The listing runs a real process through the Core's approved-helper check
//! and its confinement: `voltget-fake-ytdlp`, approved by its hash for this
//! test only, records the arguments it was given and answers with a hostile
//! listing. A real yt-dlp against real playlists is not run here.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use voltget_app_api::{
    CoreApiError, CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, MediaAnalysisState, MediaAnalyzeRequest, MediaKind, MediaQuality,
    MediaRequest, MediaSelection, PlaylistDownloads, VoltGetCore, MAX_PLAYLIST_DOWNLOADS,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_helpers::resolve::FixedPaths;
use voltget_helpers::{ApprovedBuild, HelperKind, Helpers};

const FAKE: &str = env!("CARGO_BIN_EXE_voltget-fake-ytdlp");

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-playlist-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(971),
        ipv6_if_index: 971,
        name: "Ethernet".into(),
        description: "synthetic adapter".into(),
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

/// The fake yt-dlp copied into its own folder (it writes `args.txt` there
/// and reads `listing.json`), approved by its hash.
fn fake_ytdlp(dir: &Dir) -> (Helpers, PathBuf) {
    let folder = dir.0.join("yt-dlp");
    std::fs::create_dir_all(&folder).unwrap();
    let exe = folder.join("yt-dlp.exe");
    std::fs::copy(FAKE, &exe).unwrap();
    let sha256: &'static str = Box::leak(hex::encode(Sha256::digest(std::fs::read(&exe).unwrap())).into_boxed_str());
    let approved = ApprovedBuild { kind: HelperKind::YtDlp, version: "2099.01.01-fake", sha256, source: "test", dev_folder: "fake", companions: &[] };
    let paths = FixedPaths(HashMap::from([(HelperKind::YtDlp, exe)]));
    (Helpers::with_approved(Box::new(paths), dir.0.join("verify"), vec![approved]), folder)
}

async fn core(dir: &Dir, helpers: Option<Helpers>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.schedule_ticks = false;
    cfg.helpers = helpers.map(Arc::new);
    VoltGetCore::start(cfg).await.unwrap()
}

fn page(url: &str) -> MediaAnalyzeRequest {
    MediaAnalyzeRequest { page_url: url.into(), ..Default::default() }
}

fn refused(r: Result<impl std::fmt::Debug, CoreApiError>, why: &str) {
    match r {
        Err(CoreApiError::InvalidRequest(m)) => assert!(m.contains(why), "{m:?} should say {why:?}"),
        other => panic!("expected a refusal saying {why:?}, got {other:?}"),
    }
}

const LISTING: &str = r#"{"_type":"playlist","title":"My\u0007 list","playlist_count":10,"entries":[
 {"_type":"url","url":"https://videos.example/watch?v=a","id":"a","title":"A","duration":61.5},
 {"_type":"url","url":"https://videos.example/watch?v=b","id":"b","title":"B\nnext"},
 {"_type":"url","url":"https://videos.example/watch?v=a","id":"a"},
 {"_type":"playlist","url":"https://videos.example/playlist?list=nested"},
 {"_type":"url","url":"file:///C:/Windows/win.ini"},
 {"_type":"url","url":"https://user:pw@videos.example/watch?v=c"},
 {"_type":"url","url":"https://videos.example/watch?v=d","title":"D","duration":-1}
]}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_playlist_is_listed_flat_capped_and_checked_and_nothing_is_downloaded() {
    let dir = scratch("list");
    let (helpers, folder) = fake_ytdlp(&dir);
    std::fs::write(folder.join("listing.json"), LISTING).unwrap();
    let core = core(&dir, Some(helpers)).await;
    let url = "https://videos.example/playlist?list=PL1";

    let p = core.list_media_playlist(page(url), 50).await.unwrap();
    let urls: Vec<&str> = p.entries.iter().map(|e| e.url.as_str()).collect();
    assert_eq!(urls, ["https://videos.example/watch?v=a", "https://videos.example/watch?v=b", "https://videos.example/watch?v=d"], "web pages only, once each");
    assert_eq!(p.skipped, 3, "a nested playlist, a file address and a login in the address");
    assert!(p.truncated, "the source has 10");
    assert_eq!(p.title.as_deref(), Some("My list"), "control characters removed");
    assert_eq!(p.entries[1].title.as_deref(), Some("Bnext"));
    assert_eq!(p.entries[0].duration_secs, Some(61.5));
    assert_eq!(p.entries[2].duration_secs, None, "a negative duration is not one");

    // What the helper was asked: the playlist, flat, capped; the page last,
    // after `--`. That it goes through the Core's proxy:
    // `the_proxys_password_is_in_no_argument_and_every_request_still_goes_through_it`.
    let args: Vec<String> = std::fs::read_to_string(folder.join("args.txt")).unwrap().lines().map(str::to_string).collect();
    assert!(args.iter().any(|a| a == "--yes-playlist") && !args.iter().any(|a| a == "--no-playlist"), "{args:?}");
    assert!(args.iter().any(|a| a == "--flat-playlist"), "{args:?}");
    let at = args.iter().position(|a| a == "--playlist-end").expect("capped");
    assert_eq!(args[at + 1], "50");
    let (_, env) = recorded(&folder, "");
    assert!(env.get("all_proxy").is_some_and(|p| p.starts_with("http://voltget:")), "through the policy proxy: {:?}", env.keys());
    assert_eq!(&args[args.len() - 2..], ["--".to_string(), url.to_string()]);

    // At most what was asked for.
    let two = core.list_media_playlist(page(url), 2).await.unwrap();
    assert_eq!(two.entries.len(), 2);
    assert!(two.truncated);

    // A page that is one video is not listed.
    refused(core.list_media_playlist(page("https://videos.example/watch?v=one"), 50).await, "one video");
    // Nothing was created, and the work folder is gone.
    assert!(core.list_downloads().await.is_empty());
    let left = std::fs::read_dir(dir.0.join("state").join("analysis")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "each listing's work folder is removed");
    core.shutdown().await.unwrap();
}

/// What the fake recorded of a run: its arguments, and the proxy variables it
/// found in its environment. `run` is "" or "download-".
fn recorded(folder: &Path, run: &str) -> (Vec<String>, BTreeMap<String, String>) {
    let lines = |name: &str| -> Vec<String> { std::fs::read_to_string(folder.join(format!("{run}{name}"))).unwrap().lines().map(str::to_string).collect() };
    let env = lines("env.txt").iter().map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap()).collect();
    (lines("args.txt"), env)
}

/// A-15: the policy proxy's password is in no argument of the helper, which
/// on Linux every account on the computer can read while it runs. It is in
/// the environment, for every kind of address and without an exception, so
/// that nothing the helper asks for goes around the proxy. Each kind of run
/// is looked at: a listing, a page's formats, and the download of a format
/// only yt-dlp can fetch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_proxys_password_is_in_no_argument_and_every_request_still_goes_through_it() {
    fn check(what: &str, (args, env): (Vec<String>, BTreeMap<String, String>)) {
        assert!(!args.iter().any(|a| a.contains("voltget:")), "{what}: the credential is in the arguments: {args:?}");
        assert_eq!(env.keys().map(String::as_str).collect::<Vec<_>>(), ["all_proxy", "http_proxy", "https_proxy"], "{what}");
        for (name, url) in &env {
            let (password, at) = url.strip_prefix("http://voltget:").and_then(|r| r.split_once('@')).unwrap_or_else(|| panic!("{what}: {name} is not the policy proxy: {url}"));
            assert!(at.starts_with("127.0.0.1:"), "{what}: {name}: {url}");
            assert!(password.len() >= 16 && !args.iter().any(|a| a.contains(password)), "{what}: {name}: {args:?}");
        }
    }
    let dir = scratch("password");
    let (helpers, folder) = fake_ytdlp(&dir);
    std::fs::write(folder.join("listing.json"), LISTING).unwrap();
    std::fs::write(
        folder.join("video.json"),
        r#"{"_type":"video","id":"ws","title":"Only yt-dlp","webpage_url":"https://videos.example/watch?v=ws","formats":[
 {"format_id":"frag","protocol":"websocket_frag","url":"wss://videos.example/ws","ext":"mp4","vcodec":"avc1.64001f","acodec":"mp4a.40.2","width":1280,"height":720}]}"#,
    )
    .unwrap();
    let core = core(&dir, Some(helpers)).await;

    core.list_media_playlist(page("https://videos.example/playlist?list=PL1"), 50).await.unwrap();
    check("a listing", recorded(&folder, ""));

    let url = "https://videos.example/watch?v=ws";
    let mut media = MediaRequest::new(MediaKind::Page, MediaQuality::Best);
    media.selection = Some(MediaSelection { video_format: Some("frag".into()), audio_format: None });
    let mut req = CreateDownloadRequest::new(url, dir.0.join("downloads").to_string_lossy().into_owned());
    req.media = Some(media);
    let id = core.create_download(req).await.unwrap();
    // The fake writes no media, so the download itself ends in an error.
    let ran = folder.join("download-args.txt");
    for _ in 0..600 {
        if std::fs::read_to_string(&ran).is_ok_and(|a| a.ends_with(url)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(ran.exists(), "the format was asked for: {:?}", core.get_download(id).await);
    let (args, _) = recorded(&folder, "");
    assert_eq!(args.last().map(String::as_str), Some(url), "the page was read first");
    check("a page's formats", recorded(&folder, ""));
    check("a format's download", recorded(&folder, "download-"));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn without_the_site_reader_or_for_a_non_web_page_nothing_is_listed() {
    let dir = scratch("refused");
    let core = core(&dir, None).await;
    refused(core.list_media_playlist(page("https://videos.example/playlist?list=PL1"), 50).await, "not available");
    refused(core.list_media_playlist(page("file:///C:/list.json"), 50).await, "web page");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_chosen_video_becomes_its_own_page_download_and_bad_entries_are_refused_alone() {
    let dir = scratch("create");
    let (helpers, _) = fake_ytdlp(&dir);
    let core = core(&dir, Some(helpers)).await;
    let req = |entries: Vec<String>, folder: &str| PlaylistDownloads {
        entries,
        quality: MediaQuality::Best,
        destination_dir: folder.into(),
        queue: None,
        start: false,
    };

    refused(core.create_playlist_downloads(req(vec![], "")).await, "at least one");
    let many: Vec<String> = (0..=MAX_PLAYLIST_DOWNLOADS).map(|i| format!("https://videos.example/watch?v={i}")).collect();
    // The limit is said, with its number.
    refused(core.create_playlist_downloads(req(many, "")).await, &format!("at most {MAX_PLAYLIST_DOWNLOADS} videos"));
    refused(core.create_playlist_downloads(req(vec!["https://videos.example/watch?v=a".into()], "relative\\folder")).await, "full path");
    assert!(core.list_downloads().await.is_empty(), "a refused request creates nothing");

    let entries = vec![
        "https://videos.example/watch?v=a".to_string(),
        "ftp://videos.example/a.mp4".to_string(),
        "https://videos.example/watch?v=a".to_string(),
        "https://user:secret@videos.example/watch?v=c".to_string(),
        " https://videos.example/watch?v=b ".to_string(),
    ];
    let folder = dir.0.join("downloads").to_string_lossy().into_owned();
    let results = core.create_playlist_downloads(req(entries, &folder)).await.unwrap();
    assert_eq!(results.len(), 5, "one answer per entry, in order");
    assert!(results[0].id.is_some() && results[0].error.is_none());
    assert_eq!(results[1].error.as_deref(), Some("not a video page"));
    assert_eq!(results[2].error.as_deref(), Some("listed twice"));
    assert_eq!(results[3].error.as_deref(), Some("not a video page"));
    assert!(!results[3].url.contains("secret"), "a refused entry's login is not repeated: {}", results[3].url);
    assert!(results[4].id.is_some(), "{:?}", results[4]);

    let all = core.list_downloads().await;
    assert_eq!(all.len(), 2);
    for r in [&results[0], &results[4]] {
        let d = core.get_download(r.id.unwrap()).await.unwrap().summary;
        assert_eq!(d.state, DownloadState::Queued, "added, not started");
        assert!(d.media.is_some(), "a video page download, read again when it starts");
    }
    core.shutdown().await.unwrap();
}

/// One video page from the site reader whose formats are all DRM-protected
/// (yt-dlp's `has_drm`, `true` or `"maybe"`): refused with its reason, nothing
/// offered or created. With one format not protected (the control) the same
/// page is offered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_protected_video_from_the_site_reader_is_refused_with_its_reason() {
    let dir = scratch("drm");
    let (helpers, folder) = fake_ytdlp(&dir);
    let video = |second_drm: &str| {
        format!(
            r#"{{"_type":"video","id":"drm","title":"Protected film","webpage_url":"https://videos.example/watch?v=drm","formats":[
 {{"format_id":"hd","protocol":"https","url":"https://videos.example/hd.mp4","ext":"mp4","vcodec":"avc1.64001f","acodec":"mp4a.40.2","width":1280,"height":720,"has_drm":true}},
 {{"format_id":"sd","protocol":"https","url":"https://videos.example/sd.mp4","ext":"mp4","vcodec":"avc1.4d401e","acodec":"mp4a.40.2","width":640,"height":360,"has_drm":{second_drm}}}]}}"#
        )
    };
    let core = core(&dir, Some(helpers)).await;
    let url = "https://videos.example/watch?v=drm";

    std::fs::write(folder.join("video.json"), video(r#""maybe""#)).unwrap();
    let a = core.analyze_media(page(url)).await.unwrap();
    assert_eq!(a.state, MediaAnalysisState::Protected, "{a:?}");
    assert!(a.reason.as_deref().is_some_and(|r| r.contains("protected (DRM)")), "{:?}", a.reason);
    assert!(a.video.is_empty() && a.audio.is_empty(), "nothing is offered");
    assert!(core.list_downloads().await.is_empty(), "nothing is created");

    std::fs::write(folder.join("video.json"), video("false")).unwrap();
    let c = core.analyze_media(page(url)).await.unwrap();
    assert_ne!(c.state, MediaAnalysisState::Protected, "one format is not protected: {c:?}");
    assert!(!c.video.is_empty(), "the unprotected format is offered: {c:?}");
    core.shutdown().await.unwrap();
}
