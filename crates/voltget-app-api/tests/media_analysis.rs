// SPDX-License-Identifier: AGPL-3.0-only
//! Video Intelligence analysis (contract `media_v2`) through the public Core
//! API, over real HTTP: what the browser saw becomes choices, a choice becomes
//! a download, and no address ever leaves the Core.
//!
//! These run without media helpers: what needs FFmpeg must not be offered,
//! and what does not need it must work.
//!
//! What a page names may never reach this computer, so the origin binds to
//! one of the machine's own LAN addresses, as the bridge tests do. A machine
//! without one fails these tests: they are not skipped.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde_json::Value;
use voltget_app_api::{
    CoreApiError, CoreConfig, DownloadId, DownloadState, InterfaceSource, MediaAnalysis, MediaAnalysisState, MediaAnalyzeRequest,
    MediaCandidate, MediaCandidateKind, MediaChoice, VoltGetCore,
};
use voltget_core::interfaces::NetInterface;
use voltget_testserver::{Behaviour, Route, TestOrigin};

/// An adapter the Core would use by default, with a LAN IPv4 address.
fn lan_adapter() -> NetInterface {
    voltget_core::interfaces::enumerate()
        .expect("adapters can be listed")
        .into_iter()
        .find(|i| i.eligible_by_default() && i.primary_ipv4().is_some_and(|a| !a.is_loopback() && !a.is_link_local()))
        .expect("these tests need a non-loopback IPv4 adapter to serve the page's media from")
}

struct Harness {
    core: VoltGetCore,
    adapter: NetInterface,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-analysis-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        let adapter = lan_adapter();
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter.clone()]);
        cfg.progress_interval = Duration::from_millis(50);
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        Self { core: VoltGetCore::start(cfg).await.unwrap(), adapter, dir }
    }

    async fn origin(&self, routes: Vec<Route>) -> TestOrigin {
        let mut b = Behaviour::serving(Bytes::new());
        b.routes = routes;
        let ip = self.adapter.primary_ipv4().unwrap();
        TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), b).await.unwrap()
    }

    async fn wait_terminal(&self, id: DownloadId) -> DownloadState {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let d = self.core.get_download(id).await.unwrap();
            if d.summary.state.is_terminal() {
                return d.summary.state;
            }
            assert!(Instant::now() < deadline, "stuck in {:?}", d.summary.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

/// `n` MPEG-TS packets: 188 bytes each, sync byte 0x47, a distinct payload.
fn ts_segment(tag: u8, packets: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(packets * 188);
    for p in 0..packets {
        v.push(0x47);
        v.extend((1..188).map(|i| tag.wrapping_mul(31).wrapping_add((p * 7 + i) as u8)));
    }
    v
}

fn request(page: &str, candidates: Vec<MediaCandidate>) -> MediaAnalyzeRequest {
    MediaAnalyzeRequest {
        page_url: page.to_string(),
        page_title: Some("A talk about rivers".into()),
        candidates,
        ..Default::default()
    }
}

fn candidate(url: String, kind: MediaCandidateKind, size: Option<u64>) -> MediaCandidate {
    MediaCandidate { url, kind, mime: None, size, cookie: None }
}

fn choose(option_id: &str) -> MediaChoice {
    MediaChoice { option_id: option_id.to_string(), start: true, ..Default::default() }
}

/// Every string anywhere in the analysis as the browser receives it.
fn all_text(a: &MediaAnalysis) -> String {
    serde_json::to_string(a).unwrap()
}

fn kind(c: &Value) -> &str {
    c["kind"].as_str().unwrap()
}

/// Two muxed HLS variants (no helper needed), 3 × 6 s.
fn hls_routes() -> (Vec<Route>, Vec<u8>) {
    let master = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"\n720/index.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\n360/index.m3u8\n";
    let media = |q: &str| format!("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n{q}-1.ts\n#EXTINF:6,\n{q}-2.ts\n#EXTINF:6,\n{q}-3.ts\n#EXT-X-ENDLIST\n");
    let mut routes = vec![
        Route::new("/talk/master.m3u8", "application/vnd.apple.mpegurl", master),
        Route::new("/talk/720/index.m3u8", "application/vnd.apple.mpegurl", media("hi")),
        Route::new("/talk/360/index.m3u8", "application/vnd.apple.mpegurl", media("lo")),
    ];
    let mut lo = Vec::new();
    for i in 1..=3u8 {
        routes.push(Route::new(format!("/talk/720/hi-{i}.ts"), "video/mp2t", ts_segment(100 + i, 6)));
        let s = ts_segment(i, 4);
        lo.extend_from_slice(&s);
        routes.push(Route::new(format!("/talk/360/lo-{i}.ts"), "video/mp2t", s));
    }
    (routes, lo)
}

#[tokio::test]
async fn a_stream_the_page_played_becomes_choices_and_a_choice_becomes_the_file() {
    let (routes, lo) = hls_routes();
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let page = o.url("/watch/rivers");
    let a = h
        .core
        .analyze_media(request(&page, vec![candidate(o.url("/talk/master.m3u8"), MediaCandidateKind::Hls, None)]))
        .await
        .unwrap();

    assert_eq!(a.state, MediaAnalysisState::Ready, "{:?}", a.reason);
    assert_eq!(a.engine, "native");
    assert!(!a.can_process, "no FFmpeg in this run");
    assert_eq!(a.title.as_deref(), Some("A talk about rivers"));
    let heights: Vec<u64> = a.video.iter().map(|c| c["height"].as_u64().unwrap()).collect();
    assert_eq!(heights, vec![720, 360], "both qualities, best first");
    assert_eq!(a.video.iter().filter(|c| c["recommended"] == true).count(), 1, "exactly one recommended");
    for c in &a.video {
        assert_eq!(kind(c), "video");
        assert_eq!(c["needs_ffmpeg"], false, "muxed variants need no helper");
        assert_ne!(c["size"]["exactness"], "exact", "an HLS variant states no byte count: {c}");
    }
    assert!(a.audio.is_empty(), "sound and picture come in one file, so audio alone is not offered only to be refused: {:?}", a.audio);

    // Nothing the browser receives names an address.
    let text = all_text(&a);
    for leak in [o.url("/").as_str(), "m3u8", ".ts", "/talk/"] {
        assert!(!text.contains(leak), "the analysis leaks {leak:?}: {text}");
    }

    // The 360p choice downloads exactly the 360p segments.
    let low = a.video.iter().find(|c| c["height"] == 360).unwrap()["id"].as_str().unwrap().to_string();
    let summary = h.core.media_choice_summary(&a.analysis_id, &low).expect("the choice is known");
    assert!(!summary.label.is_empty(), "the confirmation names the choice");
    let id = h.core.create_media_download(&a.analysis_id, choose(&low)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let path = PathBuf::from(&d.summary.destination);
    assert_eq!(path.file_stem().unwrap(), "A talk about rivers", "named after the page's title");
    assert!(std::fs::read(&path).unwrap() == lo, "the 360p segments, in order, and nothing of the 720p ones");
    assert_eq!(o.stats().path_hits("/talk/720/hi-1.ts"), 0, "the 720p variant is never fetched");
}

#[tokio::test]
async fn a_choice_is_only_ever_one_the_core_offered() {
    let (routes, _) = hls_routes();
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let a = h
        .core
        .analyze_media(request(&o.url("/watch/rivers"), vec![candidate(o.url("/talk/master.m3u8"), MediaCandidateKind::Hls, None)]))
        .await
        .unwrap();
    let real = a.video[0]["id"].as_str().unwrap().to_string();

    let unknown_option = h.core.create_media_download(&a.analysis_id, choose("v-made-up")).await;
    assert!(matches!(unknown_option, Err(CoreApiError::InvalidRequest(_))), "{unknown_option:?}");
    let unknown_analysis = h.core.create_media_download("not-an-analysis", choose(&real)).await;
    assert!(matches!(unknown_analysis, Err(CoreApiError::InvalidRequest(_))), "{unknown_analysis:?}");
    assert!(h.core.media_choice_summary("not-an-analysis", &real).is_none());
    assert!(h.core.list_downloads().await.is_empty(), "nothing was created");
}

#[tokio::test]
async fn protected_media_is_named_and_nothing_is_offered() {
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n\
        #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key-1\",KEYFORMAT=\"com.apple.streamingkeydelivery\",KEYFORMATVERSIONS=\"1\"\n\
        #EXTINF:6,\nseg1.ts\n#EXT-X-ENDLIST\n";
    let h = Harness::start().await;
    let o = h.origin(vec![
        Route::new("/p/index.m3u8", "application/vnd.apple.mpegurl", playlist),
        Route::new("/p/seg1.ts", "video/mp2t", ts_segment(1, 4)),
    ]).await;
    let a = h.core.analyze_media(request(&o.url("/watch/film"), vec![candidate(o.url("/p/index.m3u8"), MediaCandidateKind::Hls, None)])).await.unwrap();
    assert_eq!(a.state, MediaAnalysisState::Protected);
    assert!(a.video.is_empty() && a.audio.is_empty(), "nothing is offered for protected media");
    assert!(a.reason.as_deref().is_some_and(|r| r.contains("DRM")), "{:?}", a.reason);
    assert_eq!(o.stats().path_hits("/p/seg1.ts"), 0, "no protected segment is fetched");
}

#[tokio::test]
async fn a_plain_video_file_is_offered_as_it_is_with_its_exact_size() {
    let blob: Vec<u8> = (0..300_000u32).map(|i| (i * 13 % 251) as u8).collect();
    let h = Harness::start().await;
    let o = h.origin(vec![Route::new("/v/rivers.mp4", "video/mp4", blob.clone())]).await;
    let a = h
        .core
        .analyze_media(request(&o.url("/watch/rivers"), vec![candidate(o.url("/v/rivers.mp4"), MediaCandidateKind::Video, Some(blob.len() as u64))]))
        .await
        .unwrap();
    assert_eq!(a.state, MediaAnalysisState::Ready, "{:?}", a.reason);
    assert_eq!(a.video.len(), 1);
    let v = &a.video[0];
    assert_eq!(v["size"], serde_json::json!({ "exactness": "exact", "bytes": blob.len() }));
    assert_eq!(v["processing"], "none");
    assert!(!all_text(&a).contains("rivers.mp4"), "the file's address stays in the Core");

    let id = h.core.create_media_download(&a.analysis_id, choose(v["id"].as_str().unwrap())).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    assert!(std::fs::read(&d.summary.destination).unwrap() == blob, "the file, byte for byte");
}

#[tokio::test]
async fn what_the_browser_sends_is_checked_before_anything_is_fetched() {
    let h = Harness::start().await;
    let o = h.origin(vec![Route::new("/v/a.mp4", "video/mp4", vec![0u8; 1000])]).await;
    let bad_page = h.core.analyze_media(request("ftp://example.com/page", vec![candidate(o.url("/v/a.mp4"), MediaCandidateKind::Video, None)])).await;
    assert!(matches!(bad_page, Err(CoreApiError::InvalidRequest(_))), "{bad_page:?}");
    let bad_media = h.core.analyze_media(request(&o.url("/w"), vec![candidate("file:///C:/Windows/win.ini".into(), MediaCandidateKind::Video, None)])).await;
    assert!(matches!(bad_media, Err(CoreApiError::InvalidRequest(_))), "{bad_media:?}");
    let many = (0..31).map(|i| candidate(o.url(&format!("/v/{i}.mp4")), MediaCandidateKind::Video, None)).collect();
    assert!(matches!(h.core.analyze_media(request(&o.url("/w"), many)).await, Err(CoreApiError::InvalidRequest(_))));
    let long_title = MediaAnalyzeRequest { page_title: Some("x".repeat(401)), ..request(&o.url("/w"), vec![]) };
    assert!(matches!(h.core.analyze_media(long_title).await, Err(CoreApiError::InvalidRequest(_))));
    assert_eq!(o.stats().path_hits("/v/a.mp4"), 0, "a refused analysis fetches nothing");

    // A page with nothing VoltGet can read says so, without inventing a choice.
    let none = h.core.analyze_media(request(&o.url("/w"), vec![])).await.unwrap();
    assert_eq!(none.state, MediaAnalysisState::Unsupported);
    assert!(none.video.is_empty() && none.audio.is_empty() && none.analysis_id.is_empty());
}

/// F18: every choice says what it needs on disk at its peak, and a planned
/// download that cannot fit on its destination's volume is refused before
/// anything is created or fetched.
#[tokio::test]
async fn a_choice_says_its_disk_need_and_one_that_cannot_fit_is_refused_before_it_starts() {
    let (routes, _) = hls_routes();
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let a = h
        .core
        .analyze_media(request(&o.url("/watch/rivers"), vec![candidate(o.url("/talk/master.m3u8"), MediaCandidateKind::Hls, None)]))
        .await
        .unwrap();
    for c in a.video.iter().chain(a.audio.iter()) {
        assert!(c.get("disk").is_some(), "every choice plans its disk need: {c}");
    }
    let low = a.video.iter().find(|c| c["height"] == 360).unwrap()["id"].as_str().unwrap().to_string();
    let summary = h.core.media_choice_summary(&a.analysis_id, &low).unwrap();
    assert_eq!(summary.disk_bytes, summary.size_bytes, "kept as delivered: it needs only itself");

    // The same request, planned to need more than any disk holds.
    let mut req = h.core.media_request_for(&a.analysis_id, &choose(&low)).unwrap();
    assert_eq!(req.media.as_ref().unwrap().space_needed, summary.disk_bytes);
    req.media.as_mut().unwrap().space_needed = Some(u64::MAX / 4);
    let refused = h.core.create_download(req).await;
    match refused {
        Err(CoreApiError::InvalidRequest(m)) => assert!(m.starts_with("Not enough free space"), "{m}"),
        other => panic!("not refused: {other:?}"),
    }
    assert!(h.core.list_downloads().await.is_empty(), "nothing was created");
    assert_eq!(o.stats().path_hits("/talk/360/lo-1.ts"), 0, "nothing was fetched");
}

/// Round 93: a player loads its master playlist and then the variants it
/// plays, so the newest captured manifest is often one variant. The analysis
/// reads the captured manifests until it finds the whole presentation.
#[tokio::test]
async fn the_master_playlist_is_found_among_the_variants_the_player_loaded() {
    let (routes, _) = hls_routes();
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let newest_first = vec![
        candidate(o.url("/talk/720/index.m3u8"), MediaCandidateKind::Hls, None),
        candidate(o.url("/talk/360/index.m3u8"), MediaCandidateKind::Hls, None),
        candidate(o.url("/talk/master.m3u8"), MediaCandidateKind::Hls, None),
    ];
    let t = std::time::Instant::now();
    let a = h.core.analyze_media(request(&o.url("/watch/rivers"), newest_first)).await.unwrap();
    assert_eq!(a.state, MediaAnalysisState::Ready, "{:?}", a.reason);
    let heights: Vec<u64> = a.video.iter().map(|c| c["height"].as_u64().unwrap_or(0)).collect();
    assert_eq!(heights, vec![720, 360], "the master's two qualities, not one variant's");
    assert!(t.elapsed() < std::time::Duration::from_secs(5), "three GETs at most: {:?}", t.elapsed());
    // A lone variant still gives its one quality.
    let one = h.core.analyze_media(request(&o.url("/watch/rivers"), vec![candidate(o.url("/talk/360/index.m3u8"), MediaCandidateKind::Hls, None)])).await.unwrap();
    assert_eq!(one.state, MediaAnalysisState::Ready, "{:?}", one.reason);
    assert_eq!(one.video.len(), 1);
}

/// Round 93 (Vimeo's web player): the master names no keys; every variant
/// is SAMPLE-AES with a FairPlay `skd:` key. The analysis says "protected"
/// before anything is offered, instead of a download failing afterwards.
#[tokio::test]
async fn keys_only_in_the_variants_are_found_before_anything_is_offered() {
    let master = "#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.64001f\"
v/720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.64001e\"
v/360.m3u8
";
    let locked = "#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm\",KEYFORMAT=\"com.apple.streamingkeydelivery\"
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:6,
s1.m4s
#EXT-X-ENDLIST
";
    let routes = vec![
        Route::new("/p/master.m3u8", "application/vnd.apple.mpegurl", master),
        Route::new("/p/v/720.m3u8", "application/vnd.apple.mpegurl", locked),
        Route::new("/p/v/360.m3u8", "application/vnd.apple.mpegurl", locked),
    ];
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let a = h.core.analyze_media(request(&o.url("/watch/locked"), vec![candidate(o.url("/p/master.m3u8"), MediaCandidateKind::Hls, None)])).await.unwrap();
    assert_eq!(a.state, MediaAnalysisState::Protected, "{:?}", a.reason);
    assert!(a.video.is_empty() && a.audio.is_empty(), "nothing offered");
    assert!(h.core.list_downloads().await.is_empty());
}

/// VC-01, VC-06: the same question asked by several at once is read once, and
/// asked again a moment later is answered from what was read. Another
/// player, or another browser profile, is another question.
#[tokio::test]
async fn the_same_question_is_read_once_and_never_shared_with_another_asker() {
    let (routes, _) = hls_routes();
    let h = Harness::start().await;
    let slow = routes.into_iter().map(|r| if r.path.ends_with("master.m3u8") { r.delayed(Duration::from_millis(400)) } else { r }).collect();
    let o = h.origin(slow).await;
    let ask = |owner: &str, target: &str| {
        let mut r = request(&o.url("/watch/rivers"), vec![candidate(o.url("/talk/master.m3u8"), MediaCandidateKind::Hls, None)]);
        r.owner = Some(owner.into());
        r.target = Some(target.into());
        r
    };
    let reads = || o.stats().path_hits("/talk/master.m3u8");
    let (a, b, c) = tokio::join!(h.core.analyze_media(ask("p1", "t1")), h.core.analyze_media(ask("p1", "t1")), h.core.analyze_media(ask("p1", "t1")));
    let id = a.unwrap().analysis_id;
    assert_eq!((b.unwrap().analysis_id, c.unwrap().analysis_id), (id.clone(), id.clone()));
    assert_eq!(reads(), 1, "one read for three asks");

    let t = Instant::now();
    assert_eq!(h.core.analyze_media(ask("p1", "t1")).await.unwrap().analysis_id, id);
    assert!(t.elapsed() < Duration::from_millis(250), "asked again: {:?}", t.elapsed());
    assert_eq!(reads(), 1);

    assert_ne!(h.core.analyze_media(ask("p1", "t2")).await.unwrap().analysis_id, id);
    assert_ne!(h.core.analyze_media(ask("p2", "t1")).await.unwrap().analysis_id, id);
    let mut again = ask("p1", "t1");
    again.fresh = true;
    assert_ne!(h.core.analyze_media(again).await.unwrap().analysis_id, id);
    assert_eq!(reads(), 4);

    // Its choices are its owner's only.
    let v = h.core.analyze_media(ask("p2", "t1")).await.unwrap();
    let option = choose(v.video[0]["id"].as_str().unwrap());
    assert!(h.core.media_request_of(Some("p1"), &v.analysis_id, &option).is_err());
    assert!(h.core.media_request_for(&v.analysis_id, &option).is_err());
    assert!(h.core.media_request_of(Some("p2"), &v.analysis_id, &option).is_ok());
}

/// VC-05: captured manifests are read side by side, and a slow one the
/// player loaded later does not hold up a complete answer.
#[tokio::test]
async fn a_slow_manifest_does_not_hold_up_a_complete_one() {
    let (mut routes, _) = hls_routes();
    routes.push(Route::new("/talk/ad.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nx.ts\n#EXT-X-ENDLIST\n").delayed(Duration::from_secs(8)));
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let newest_first = ["/talk/ad.m3u8", "/talk/720/index.m3u8", "/talk/master.m3u8"].map(|p| candidate(o.url(p), MediaCandidateKind::Hls, None)).to_vec();
    let t = Instant::now();
    let a = h.core.analyze_media(request(&o.url("/watch/rivers"), newest_first)).await.unwrap();
    assert_eq!(a.video.len(), 2);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

/// VC-03, VC-08: every choice says what file it becomes, the source's own
/// first; without FFmpeg nothing else is offered, and an unoffered one is
/// refused rather than replaced. A failure carries a word for its reason.
#[tokio::test]
async fn a_choice_names_the_file_it_becomes_and_a_failure_its_reason() {
    let (mut routes, lo) = hls_routes();
    let mut gone = Route::new("/talk/gone.m3u8", "text/plain", "");
    gone.status = 404;
    let mut refused = Route::new("/talk/refused.m3u8", "text/plain", "");
    refused.status = 403;
    routes.extend([gone, refused, Route::new("/talk/not.m3u8", "text/html", "<html>hello</html>")]);
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let read = |p: &str| request(&o.url("/watch/rivers"), vec![candidate(o.url(p), MediaCandidateKind::Hls, None)]);
    let a = h.core.analyze_media(read("/talk/master.m3u8")).await.unwrap();
    assert_eq!(a.video[1]["outputs"], serde_json::json!([{ "id": "original", "container": "ts", "processing": "none" }]));
    let mut c = choose(a.video[1]["id"].as_str().unwrap());
    c.container = voltget_app_api::MediaContainer::Mp4;
    assert!(h.core.media_request_for(&a.analysis_id, &c).is_err());
    c.container = voltget_app_api::MediaContainer::Original;
    let id = h.core.create_media_download(&a.analysis_id, c).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    assert!(d.summary.destination.ends_with(".ts"), "{}", d.summary.destination);
    assert!(std::fs::read(&d.summary.destination).unwrap() == lo, "the 360p chosen, as it was delivered");

    for (path, code) in [("/talk/gone.m3u8", "gone"), ("/talk/refused.m3u8", "refused"), ("/talk/refused.m3u8?expires=1600000000", "expired"), ("/talk/not.m3u8", "not_readable")] {
        let a = h.core.analyze_media(read(path)).await.unwrap();
        assert_eq!(a.code.as_deref(), Some(code), "{path}: {:?}", a.reason);
        assert!(a.video.is_empty());
    }
}

/// VC-09: the chosen quality is gone when its download starts: an error that
/// says so, and no other quality in its place.
#[tokio::test]
async fn a_chosen_quality_that_is_gone_fails_and_is_not_replaced() {
    let (mut routes, _) = hls_routes();
    let only_720 = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"\n720/index.m3u8\n";
    let first = routes.remove(0);
    routes.push(Route::sequence("/talk/master.m3u8", "application/vnd.apple.mpegurl", vec![first.body.clone(), Bytes::from(only_720)]));
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let a = h.core.analyze_media(request(&o.url("/watch/rivers"), vec![candidate(o.url("/talk/master.m3u8"), MediaCandidateKind::Hls, None)])).await.unwrap();
    let id = h.core.create_media_download(&a.analysis_id, choose(a.video[1]["id"].as_str().unwrap())).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(serde_json::to_value(d.summary.error.as_ref().unwrap()).unwrap()["code"], "media_choice_gone");
    assert_eq!(o.stats().path_hits("/talk/720/hi-1.ts"), 0);
}

/// D2: two players in one frame. Each gets the stream of its own length,
/// whichever was loaded last; one whose stream was not seen gets none.
#[tokio::test]
async fn a_player_is_given_the_stream_of_its_own_length_only() {
    let (mut routes, _) = hls_routes();
    let other = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nz.ts\n#EXTINF:10,\nz.ts\n#EXTINF:10,\nz.ts\n#EXTINF:10,\nz.ts\n#EXT-X-ENDLIST\n";
    routes.push(Route::new("/other.m3u8", "application/vnd.apple.mpegurl", other));
    let h = Harness::start().await;
    let o = h.origin(routes).await;
    let ask = |secs: u64| {
        let both = vec![candidate(o.url("/other.m3u8"), MediaCandidateKind::Hls, None), candidate(o.url("/talk/master.m3u8"), MediaCandidateKind::Hls, None)];
        MediaAnalyzeRequest { duration_ms: Some(secs * 1000), several: true, ..request(&o.url("/watch/rivers"), both) }
    };
    let talk = h.core.analyze_media(ask(18)).await.unwrap();
    assert_eq!((talk.video.len(), talk.duration_secs), (2, Some(18.0)));
    let long = h.core.analyze_media(ask(40)).await.unwrap();
    assert_eq!((long.video.len(), long.duration_secs), (1, Some(40.0)));
    let neither = h.core.analyze_media(ask(300)).await.unwrap();
    assert_eq!((neither.state, neither.code.as_deref()), (MediaAnalysisState::Unsupported, Some("no_video")));
}
