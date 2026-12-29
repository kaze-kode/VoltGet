// SPDX-License-Identifier: AGPL-3.0-only
//! Live HLS and DASH capture through the public Core API, over real HTTP
//! (MP3 Phase J item 3).
//!
//! The origin's playlist advances one reading at a time (`Route::sequence`),
//! or is replaced while the capture runs, so every live behaviour is a
//! deterministic local test: the window sliding, a gap, the end, a reload
//! failing, DRM appearing, the user stopping and keeping, pausing and
//! continuing. Outputs are checked byte for byte against the segments the
//! capture says it kept.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use voltget_app_api::{
    CaptureEndReason, CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, ErrorCode, InterfaceSource, MediaKind,
    MediaQuality, MediaRequest, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(903),
        ipv6_if_index: 903,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for live capture tests".into(),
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

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-live-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        Self { core: VoltGetCore::start(cfg).await.unwrap(), dir }
    }

    /// Quit VoltGet and start it again on the same data.
    async fn restart(&mut self) {
        self.core.shutdown().await.unwrap();
        let mut cfg = CoreConfig::new(self.dir.join("state"), self.dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        self.core = VoltGetCore::start(cfg).await.unwrap();
    }

    async fn wait_until(&self, id: DownloadId, what: &str, ok: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let s = self.core.get_download(id).await.unwrap().summary;
            if ok(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "waiting for {what}; still {:?} {:?}", s.state, s.capture);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_terminal(&self, id: DownloadId) -> DownloadState {
        self.wait_until(id, "the end", |s| s.state.is_terminal()).await.state
    }

    /// That no working folder is left. One goes when the finished download's
    /// record is on disk, a moment after the download says it is done.
    async fn parts_cleared(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(self.parts_dirs() == 0) {
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    fn parts_dirs(&self) -> usize {
        std::fs::read_dir(self.dir.join("state").join("staging"))
            .map(|rd| rd.filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().ends_with(".media")).count())
            .unwrap_or(0)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn stream(url: String) -> CreateDownloadRequest {
    CreateDownloadRequest { media: Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best)), ..CreateDownloadRequest::new(url, "") }
}

/// Three MPEG-TS packets whose payload starts with the segment's number.
fn ts_segment(tag: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(3 * 188);
    for p in 0..3u64 {
        v.push(0x47);
        v.extend_from_slice(&tag.to_be_bytes());
        v.extend((9..188u64).map(|i| (tag.wrapping_mul(31).wrapping_add(p * 7 + i)) as u8));
    }
    v
}

/// The numbers of the segments a captured file holds, in order, each
/// checked to be the segment served under that number.
fn numbers_of(out: &[u8]) -> Vec<u64> {
    assert_eq!(out.len() % 564, 0, "whole segments only");
    out.chunks(564)
        .map(|seg| {
            let n = u64::from_be_bytes(seg[1..9].try_into().unwrap());
            assert!(seg == ts_segment(n), "segment {n} is what was served");
            n
        })
        .collect()
}

/// A live window of one-second segments `first .. first + count`.
fn window(first: u64, count: u64, extra: &str, end: bool) -> Bytes {
    let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n{extra}");
    for n in first..first + count {
        text.push_str(&format!("#EXTINF:1.0,\ns{n}.ts?token=t{first}\n"));
    }
    if end {
        text.push_str("#EXT-X-ENDLIST\n");
    }
    Bytes::from(text)
}

fn segment_routes(prefix: &str, numbers: impl Iterator<Item = u64>) -> Vec<Route> {
    numbers.map(|n| Route::new(format!("{prefix}/s{n}.ts"), "video/mp2t", ts_segment(n))).collect()
}

async fn origin(routes: Vec<Route>) -> TestOrigin {
    let mut b = Behaviour::serving(Bytes::new());
    b.routes = routes;
    TestOrigin::start(b).await.unwrap()
}

fn concat(numbers: &[u64]) -> Vec<u8> {
    numbers.iter().flat_map(|&n| ts_segment(n)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_stream_is_captured_until_it_ends_and_counts_only_what_it_kept() {
    // Readings 1 and 2 are the planners' (on demand, then live); then the
    // window slides, skips 4 (it left between two readings), and ends.
    let readings = vec![
        window(0, 3, "", false),
        window(0, 3, "", false),
        window(0, 3, "", false),
        window(1, 3, "", false),
        window(5, 3, "", false),
        window(6, 3, "", true),
    ];
    let mut routes = vec![Route::sequence("/live/index.m3u8", "application/vnd.apple.mpegurl", readings)];
    routes.extend(segment_routes("/live", (0..=8).filter(|&n| n != 4)));
    let o = origin(routes).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/live/index.m3u8"))).await.unwrap();

    // While capturing: no total and no percentage, only what is kept.
    let running = h.wait_until(id, "a capture under way", |s| s.capture.is_some_and(|c| c.segments > 0) && s.state == DownloadState::Downloading).await;
    assert_eq!(running.total_bytes, None, "a live capture has no size to reach");
    assert!(running.capture.unwrap().end.is_none());
    assert_eq!(running.downloaded_bytes, running.capture.unwrap().segments * 564, "bytes are kept segments only");

    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap().summary;
    let c = d.capture.expect("the capture's record");
    assert_eq!(c.end, Some(CaptureEndReason::Ended));
    assert_eq!(c.segments, 8);
    assert_eq!(c.captured_secs, 8.0);
    assert_eq!(c.missed_segments, 1, "segment 4 left the window unseen");
    assert_eq!((c.failed_segments, c.resumes, c.restarts), (0, 0, 0));
    let out = std::fs::read(&d.destination).unwrap();
    assert!(out == concat(&[0, 1, 2, 3, 5, 6, 7, 8]), "exactly the kept segments, in order");
    assert_eq!(d.total_bytes, Some(out.len() as u64));
    assert_eq!(o.stats().path_hits("/live/s4.ts"), 0, "nothing invented for the gap");
    assert!(h.parts_cleared().await);
    // A finished capture cannot be stopped again.
    assert!(h.core.stop_capture(id).await.is_err());
}

/// An ever-advancing window: reading `k` holds `k .. k + 3`.
fn endless(prefix: &str, readings: u64) -> Vec<Route> {
    let windows = (0..readings).map(|k| window(k, 3, "", false)).collect();
    let mut routes = vec![Route::sequence(format!("{prefix}/index.m3u8"), "application/vnd.apple.mpegurl", windows)];
    routes.extend(segment_routes(prefix, 0..readings + 3));
    routes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_and_keep_finalises_exactly_what_was_captured_and_a_failing_reload_is_tolerated() {
    let o = origin(endless("/ch", 200)).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/ch/index.m3u8"))).await.unwrap();
    h.wait_until(id, "three kept segments", |s| s.capture.is_some_and(|c| c.segments >= 3)).await;

    // The playlist fails for a while: the capture waits it out.
    let saved = o.behaviour_snapshot().routes;
    let mut failing = saved.clone();
    failing[0].status = 503;
    o.set(|b| b.routes = failing);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let during = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(during.state, DownloadState::Downloading, "a reload failing is not the end");
    assert!(during.error.is_none());
    o.set(|b| b.routes = saved);
    let before = during.capture.unwrap().segments;
    h.wait_until(id, "capturing again", |s| s.capture.is_some_and(|c| c.segments > before)).await;

    h.core.stop_capture(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap().summary;
    let c = d.capture.unwrap();
    assert_eq!(c.end, Some(CaptureEndReason::Stopped));
    assert!(c.segments > before);
    let out = std::fs::read(&d.destination).unwrap();
    assert_eq!(out.len() as u64, c.segments * 564, "the file is the kept segments and nothing else");
    assert_eq!(out.len() % 188, 0);
    // In order, each once: the first kept segment's number, then on, with
    // what the failure made it miss left out rather than invented.
    let firsts: Vec<u64> = numbers_of(&out);
    assert!(firsts.windows(2).all(|w| w[0] < w[1]), "no segment twice, none out of order: {firsts:?}");
    assert_eq!(c.missed_segments, firsts.windows(2).map(|w| w[1] - w[0] - 1).sum::<u64>());
    assert!(h.parts_cleared().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_capture_continues_after_what_it_kept_and_cancel_discards_it() {
    let o = origin(endless("/p", 400)).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/p/index.m3u8"))).await.unwrap();
    h.wait_until(id, "three kept segments", |s| s.capture.is_some_and(|c| c.segments >= 3)).await;
    h.core.pause(id).await.unwrap();
    let paused = h.wait_until(id, "paused", |s| s.state == DownloadState::Paused).await;
    let kept = paused.capture.expect("the capture is still shown").segments;
    assert!(paused.capture.unwrap().end.is_none(), "paused, not ended");
    assert_eq!(h.parts_dirs(), 1, "what was kept stays on disk");

    h.core.resume(id).await.unwrap();
    let resumed = h.wait_until(id, "capturing again", |s| s.capture.is_some_and(|c| c.segments > kept + 1)).await;
    assert_eq!(resumed.capture.unwrap().resumes, 1, "a continued capture says so");
    h.core.stop_capture(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap().summary;
    let out = std::fs::read(&d.destination).unwrap();
    let numbers: Vec<u64> = numbers_of(&out);
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "the continued capture took nothing twice: {numbers:?}");
    assert_eq!(numbers.len() as u64, d.capture.unwrap().segments);

    // Cancel discards a capture and its folder.
    let id = h.core.create_download(stream(o.url("/p/index.m3u8"))).await.unwrap();
    h.wait_until(id, "a capture under way", |s| s.capture.is_some_and(|c| c.segments >= 1)).await;
    h.core.cancel(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Cancelled);
    assert!(h.parts_cleared().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drm_appearing_mid_capture_ends_it_with_what_was_kept_and_nothing_kept_is_a_failure() {
    let drm = "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n";
    let readings = vec![window(0, 3, "", false), window(0, 3, "", false), window(0, 3, "", false), window(1, 3, drm, false)];
    let mut routes = vec![Route::sequence("/d/index.m3u8", "application/vnd.apple.mpegurl", readings)];
    routes.extend(segment_routes("/d", 0..6));
    let o = origin(routes).await;
    let h = Harness::start().await;
    let started = Instant::now();
    let id = h.core.create_download(stream(o.url("/d/index.m3u8"))).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    // Refused at once, not retried until reloading is given up on.
    assert!(started.elapsed() < Duration::from_secs(15), "DRM ended the capture after {:?}", started.elapsed());
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.capture.unwrap().end, Some(CaptureEndReason::Failed));
    assert!(std::fs::read(&d.destination).unwrap() == concat(&[0, 1, 2]), "the clear part only");
    assert_eq!(o.stats().path_hits("/d/s3.ts"), 0, "nothing protected is fetched");

    // DRM before anything was kept: the download fails as protected, which
    // is what it is, not as a stream that sent nothing.
    let readings = vec![window(0, 3, "", false), window(0, 3, "", false), window(1, 3, drm, false)];
    let mut routes = vec![Route::sequence("/f/index.m3u8", "application/vnd.apple.mpegurl", readings)];
    routes.extend(segment_routes("/f", 0..6));
    let o3 = origin(routes).await;
    let id = h.core.create_download(stream(o3.url("/f/index.m3u8"))).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert_eq!(e.code, ErrorCode::MediaDrmProtected, "{}", e.message);
    assert_eq!(o3.stats().path_hits("/f/s1.ts"), 0);
    assert!(h.parts_cleared().await);

    // A stream whose segments all fail ends after six in a row, with nothing
    // kept and so no file to show for it.
    let event = "#EXT-X-PLAYLIST-TYPE:EVENT\n";
    let mut empty = vec![Route::sequence("/e/index.m3u8", "application/vnd.apple.mpegurl", vec![window(0, 6, event, false)])];
    for n in 0..6 {
        let mut gone = Route::new(format!("/e/s{n}.ts"), "text/plain", "gone");
        gone.status = 404;
        empty.push(gone);
    }
    let o2 = origin(empty).await;
    let id = h.core.create_download(stream(o2.url("/e/index.m3u8"))).await.unwrap();
    let started = Instant::now();
    let state = loop {
        let s = h.core.get_download(id).await.unwrap().summary;
        if s.state.is_terminal() {
            break s;
        }
        assert!(started.elapsed() < Duration::from_secs(120), "still {:?}", s.capture);
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(state.state, DownloadState::Failed);
    assert_eq!(state.error.unwrap().code, ErrorCode::MediaLiveNothingCaptured);
    let c = state.capture.expect("what it tried is still recorded");
    assert_eq!((c.segments, c.failed_segments, c.end), (0, 6, Some(CaptureEndReason::Failed)));
    assert!(h.parts_cleared().await, "nothing kept, nothing left behind");
}

/// A live MPD with `$Number$` one-second segments, available from `start`.
fn live_mpd(start: SystemTime) -> String {
    let secs = start.duration_since(UNIX_EPOCH).unwrap().as_secs();
    let ast = chrono_like(secs);
    format!(
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" availabilityStartTime="{ast}" minimumUpdatePeriod="PT1S" timeShiftBufferDepth="PT6S">
  <Period id="p0" start="PT0S">
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="1" startNumber="1" initialization="init.mp4" media="$Number$.m4s"/>
      <Representation id="v" bandwidth="1000000" width="854" height="480"/>
    </AdaptationSet>
  </Period>
</MPD>"#
    )
}

/// `secs` after 1970 as an `xs:dateTime` in UTC.
fn chrono_like(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    // Civil from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

fn fragment(n: u64) -> Vec<u8> {
    [mp4_box(b"moof", &n.to_be_bytes()), mp4_box(b"mdat", &[n as u8; 32])].concat()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_dash_stream_is_captured_with_its_initialization_section_once() {
    let start = SystemTime::now() - Duration::from_secs(30);
    let init = [mp4_box(b"ftyp", b"iso6"), mp4_box(b"moov", b"track")].concat();
    let mut routes = vec![
        Route::new("/dash/live.mpd", "application/dash+xml", live_mpd(start)),
        Route::new("/dash/init.mp4", "video/mp4", init.clone()),
    ];
    routes.extend((1..=200u64).map(|n| Route::new(format!("/dash/{n}.m4s"), "video/iso.segment", fragment(n))));
    let o = origin(routes).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/dash/live.mpd"))).await.unwrap();
    let running = h.wait_until(id, "four kept segments", |s| s.capture.is_some_and(|c| c.segments >= 4)).await;
    assert_eq!(running.total_bytes, None);
    h.core.stop_capture(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap().summary;
    let c = d.capture.unwrap();
    assert_eq!(c.end, Some(CaptureEndReason::Stopped));
    let out = std::fs::read(&d.destination).unwrap();
    assert!(out.starts_with(&init), "the initialization section first");
    assert_eq!(out.windows(4).filter(|w| w == b"moov").count(), 1, "and only once");
    let fragments = &out[init.len()..];
    assert_eq!(fragments.len() as u64, c.segments * fragment(1).len() as u64);
    let numbers: Vec<u64> = fragments.chunks(fragment(1).len()).map(|f| u64::from_be_bytes(f[8..16].try_into().unwrap())).collect();
    assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1), "consecutive, each once: {numbers:?}");
    assert_eq!(c.captured_secs, c.segments as f64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capture_interrupted_by_quitting_is_still_one_and_continues_after_what_it_kept() {
    let o = origin(endless("/q", 400)).await;
    let mut h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/q/index.m3u8"))).await.unwrap();
    h.wait_until(id, "three kept segments", |s| s.capture.is_some_and(|c| c.segments >= 3)).await;
    h.restart().await;

    // The record came back from the job store: still a capture, not ended.
    let back = h.core.get_download(id).await.unwrap().summary;
    let kept = back.capture.expect("the capture's record is kept").segments;
    assert!(kept >= 3 && back.capture.unwrap().end.is_none(), "{:?}", back.capture);
    assert_eq!(back.total_bytes, None, "still no size to reach");
    if !back.state.is_active() {
        h.core.resume(id).await.unwrap();
    }
    h.wait_until(id, "capturing again", |s| s.capture.is_some_and(|c| c.segments > kept + 1)).await;
    h.core.stop_capture(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.capture.unwrap().resumes, 1);
    let out = std::fs::read(&d.destination).unwrap();
    let numbers: Vec<u64> = numbers_of(&out);
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "nothing twice across the restart: {numbers:?}");
    assert!(numbers.len() as u64 >= kept + 2);
    assert!(h.parts_cleared().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_that_ends_while_paused_finishes_the_capture_instead_of_replanning_it() {
    let o = origin(endless("/v", 400)).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/v/index.m3u8"))).await.unwrap();
    h.wait_until(id, "three kept segments", |s| s.capture.is_some_and(|c| c.segments >= 3)).await;
    h.core.pause(id).await.unwrap();
    let paused = h.wait_until(id, "paused", |s| s.state == DownloadState::Paused).await;
    let kept = paused.capture.unwrap().segments;

    // Meanwhile the stream ended: its playlist is now complete, and holds
    // only a later stretch. Planned afresh it would be another download.
    let last = 380;
    let mut routes = vec![Route::new("/v/index.m3u8", "application/vnd.apple.mpegurl", window(last, 3, "", true))];
    routes.extend(segment_routes("/v", 0..404));
    o.set(|b| b.routes = routes);
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap().summary;
    let c = d.capture.unwrap();
    assert_eq!(c.end, Some(CaptureEndReason::Ended));
    assert_eq!(c.segments, kept + 3, "what was kept, then what the ended stream still offered");
    let out = std::fs::read(&d.destination).unwrap();
    let numbers: Vec<u64> = numbers_of(&out);
    assert_eq!(numbers[numbers.len() - 3..], [last, last + 1, last + 2]);
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");
    assert!(c.missed_segments > 0, "the stretch it never saw is recorded as missed");
}

fn encrypt(key: &[u8; 16], sequence: u64, plain: &[u8]) -> Vec<u8> {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&sequence.to_be_bytes());
    cbc::Encryptor::<aes::Aes128>::new(key.into(), (&iv).into()).encrypt_padded_vec_mut::<Pkcs7>(plain)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secure_capture_decrypts_its_segments_and_stops_at_a_plain_http_one() {
    let key = *b"0123456789abcdef";
    let plain = origin(segment_routes("/x", 0..10)).await;
    let keyed = "#EXT-X-KEY:METHOD=AES-128,URI=\"/m/key\"\n";
    let clear = window(0, 3, keyed, false);
    // A later reading names a segment on a plain HTTP host.
    let mixed = Bytes::from(format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n{keyed}#EXTINF:1.0,\ns1.ts\n#EXTINF:1.0,\ns2.ts\n#EXTINF:1.0,\n{}\n",
        plain.url("/x/s3.ts")
    ));
    let mut b = Behaviour::serving(Bytes::new());
    b.routes.push(Route::sequence("/m/index.m3u8", "application/vnd.apple.mpegurl", vec![clear.clone(), clear.clone(), clear, mixed]));
    b.routes.push(Route::new("/m/key", "application/octet-stream", key.to_vec()));
    for n in 0..3u64 {
        b.routes.push(Route::new(format!("/m/s{n}.ts"), "video/mp2t", encrypt(&key, n, &ts_segment(n))));
    }
    let (o, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/m/index.m3u8"))).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.capture.unwrap().end, Some(CaptureEndReason::Failed));
    assert!(std::fs::read(&d.destination).unwrap() == concat(&[0, 1, 2]), "decrypted, and only what came securely");
    assert_eq!(plain.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "nothing was fetched over plain HTTP");
    assert_eq!(o.stats().path_hits("/m/key"), 1, "one key for the capture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_capture_whose_stream_has_gone_is_finished_from_what_it_kept() {
    let o = origin(endless("/g", 400)).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/g/index.m3u8"))).await.unwrap();
    h.wait_until(id, "three kept segments", |s| s.capture.is_some_and(|c| c.segments >= 3)).await;
    h.core.pause(id).await.unwrap();
    let kept = h.wait_until(id, "paused", |s| s.state == DownloadState::Paused).await.capture.unwrap().segments;

    // The stream is gone: its playlist is not there any more.
    let mut gone = Route::new("/g/index.m3u8", "text/plain", "gone");
    gone.status = 404;
    let mut routes = vec![gone];
    routes.extend(segment_routes("/g", 0..404));
    o.set(|b| b.routes = routes);
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap().summary;
    let c = d.capture.unwrap();
    assert_eq!(c.end, Some(CaptureEndReason::Failed), "it says the stream could not be read again");
    assert_eq!(c.segments, kept);
    let out = std::fs::read(&d.destination).unwrap();
    assert_eq!(numbers_of(&out).len() as u64, kept, "exactly what was kept");
    assert!(h.parts_cleared().await);
}

// ── N-MED-01 ────────────────────────────────────────────────────────────────

/// Segments in a row are gone (404, then 410) while the window slides. Five
/// are each recorded as failed, none is invented, and the capture goes on
/// to the stream's end with everything else, in order. Six is the limit:
/// the capture ends as failed, finished from exactly what it kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_gone_segments_mid_capture_is_recorded_and_the_capture_goes_on() {
    for (burst, end) in [(5u64, CaptureEndReason::Ended), (6, CaptureEndReason::Failed)] {
        let prefix = format!("/b{burst}");
        let mut readings: Vec<Bytes> = vec![window(0, 3, "", false), window(0, 3, "", false)];
        readings.extend((0..14).map(|k| window(k, 3, "", k == 13)));
        let mut routes = vec![Route::sequence(format!("{prefix}/index.m3u8"), "application/vnd.apple.mpegurl", readings)];
        let gone = 4..4 + burst;
        for n in 0..16u64 {
            routes.push(if gone.contains(&n) {
                let mut r = Route::new(format!("{prefix}/s{n}.ts"), "text/plain", "gone");
                r.status = if n < 7 { 404 } else { 410 };
                r
            } else {
                Route::new(format!("{prefix}/s{n}.ts"), "video/mp2t", ts_segment(n))
            });
        }
        let o = origin(routes).await;
        let h = Harness::start().await;
        let id = h.core.create_download(stream(o.url(&format!("{prefix}/index.m3u8")))).await.unwrap();
        assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{burst}: {:?}", h.core.get_download(id).await.unwrap().summary.error);
        let d = h.core.get_download(id).await.unwrap().summary;
        let c = d.capture.unwrap();
        assert_eq!(c.end, Some(end), "{burst}: {c:?}");
        assert_eq!(c.failed_segments, burst, "{burst}: {c:?}");
        let kept: Vec<u64> = if end == CaptureEndReason::Ended { (0..16).filter(|n| !gone.contains(n)).collect() } else { (0..4).collect() };
        assert_eq!(numbers_of(&std::fs::read(&d.destination).unwrap()), kept, "{burst}");
        assert_eq!(d.downloaded_bytes, kept.len() as u64 * 564, "{burst}: only kept bytes count");
        assert!(h.parts_cleared().await);
    }
}

/// The playlist stops changing and never ends: after the stall budget (a
/// minute) the capture ends as stalled, with exactly what it kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-MED-01 live stall: about 70 s"]
async fn a_live_playlist_that_stops_changing_ends_as_stalled_with_what_was_kept() {
    let mut readings: Vec<Bytes> = vec![window(0, 3, "", false), window(0, 3, "", false)];
    readings.extend((0..5).map(|k| window(k, 3, "", false)));
    let mut routes = vec![Route::sequence("/st/index.m3u8", "application/vnd.apple.mpegurl", readings)];
    routes.extend(segment_routes("/st", 0..8));
    let o = origin(routes).await;
    let h = Harness::start().await;
    let started = Instant::now();
    let id = h.core.create_download(stream(o.url("/st/index.m3u8"))).await.unwrap();
    while !h.core.get_download(id).await.unwrap().summary.state.is_terminal() {
        assert!(started.elapsed() < Duration::from_secs(180), "no end after {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let took = started.elapsed();
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.state, DownloadState::Completed, "{:?}", d.error);
    let c = d.capture.unwrap();
    assert_eq!(c.end, Some(CaptureEndReason::Stalled));
    assert_eq!(numbers_of(&std::fs::read(&d.destination).unwrap()), (0..7).collect::<Vec<u64>>());
    assert!(took >= Duration::from_secs(60), "stalled after {took:?}, before the budget");
    eprintln!("N-MED-01: stalled capture ended after {took:?}, {} reloads", o.stats().path_hits("/st/index.m3u8"));
}
