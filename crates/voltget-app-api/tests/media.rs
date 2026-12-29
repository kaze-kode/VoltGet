// SPDX-License-Identifier: AGPL-3.0-only
//! Streamed media (HLS and DASH) through the public Core API, over real HTTP.
//!
//! The origin is the in-process test server serving playlists, manifests,
//! segments and keys as routes. Outputs are checked byte for byte against what
//! the stream describes, and structurally: MPEG-TS sync bytes every 188 bytes,
//! and fragmented MP4 as an unbroken sequence of `ftyp moov (moof mdat)*`
//! boxes — the shapes players read.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use bytes::Bytes;
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadSource, DownloadSourceKind,
    DownloadState, InterfaceSource, VoltGetCore, MediaContainer, MediaKind, MediaOperation, MediaOutput, MediaQuality, MediaRequest,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin};
use sha2::{Digest, Sha256};

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(902),
        ipv6_if_index: 902,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for media tests".into(),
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
        Self::with_per_origin(None).await
    }

    /// With the per-host connection cap set, when given.
    async fn with_per_origin(per_origin: Option<usize>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-media-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        if let Some(n) = per_origin {
            cfg.session.limits.per_origin = n;
        }
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        Self {
            core: VoltGetCore::start(cfg).await.unwrap(),
            dir,
        }
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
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

    /// That no working folder is left. One goes when the finished download's
    /// record is on disk, a moment after the download says it is done.
    async fn parts_cleared(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(self.parts_dirs().is_empty()) {
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    /// Leftover segment folders: a finished, failed-and-removed or cancelled
    /// stream must not leave any. Staged (`<id>.media` in the data folder's
    /// staging folder), and never in the downloads folder.
    fn parts_dirs(&self) -> Vec<String> {
        let names = |dir: PathBuf, suffix: &'static str| -> Vec<String> {
            std::fs::read_dir(dir)
                .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(suffix)).collect())
                .unwrap_or_default()
        };
        assert!(names(self.downloads(), ".vgparts").is_empty(), "no segment folder in the downloads folder");
        names(self.dir.join("state").join("staging"), ".media")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn stream(url: String, quality: MediaQuality) -> CreateDownloadRequest {
    CreateDownloadRequest {
        media: Some(MediaRequest::new(MediaKind::Stream, quality)),
        ..CreateDownloadRequest::new(url, "")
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

fn assert_ts(bytes: &[u8]) {
    assert!(!bytes.is_empty() && bytes.len() % 188 == 0, "TS length {} is not whole packets", bytes.len());
    for (i, chunk) in bytes.chunks(188).enumerate() {
        assert_eq!(chunk[0], 0x47, "packet {i} lost its sync byte");
    }
}

fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

/// Top-level box types, requiring the boxes to tile the file exactly.
fn mp4_boxes(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        assert!(at + 8 <= bytes.len(), "truncated box header at {at}");
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        assert!(size >= 8 && at + size <= bytes.len(), "box at {at} has impossible size {size}");
        out.push(String::from_utf8_lossy(&bytes[at + 4..at + 8]).into_owned());
        at += size;
    }
    out
}

fn encrypt(key: &[u8; 16], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into()).encrypt_padded_vec_mut::<Pkcs7>(plain)
}

fn sha256(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

async fn origin(routes: Vec<Route>) -> TestOrigin {
    let mut b = Behaviour::serving(Bytes::new());
    b.routes = routes;
    TestOrigin::start(b).await.unwrap()
}

#[tokio::test]
async fn hls_master_picks_the_quality_decrypts_aes_and_writes_a_valid_ts() {
    let key = *b"0123456789abcdef";
    let iv2 = [7u8; 16];
    let s1 = ts_segment(1, 40);
    let s2 = ts_segment(2, 40);
    let s3 = ts_segment(3, 25);
    // Segment 3 uses the IV implied by its media sequence number (12).
    let mut iv3 = [0u8; 16];
    iv3[8..].copy_from_slice(&12u64.to_be_bytes());

    let master = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"\n720/index.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\n360/index.m3u8\n";
    let media360 = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:10\n\
         #EXTINF:6.0,\nseg1.ts?token=a\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"/keys/k1?token=b\",IV=0x{}\n#EXTINF:6.0,\nseg2.ts\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"/keys/k1?token=b\"\n#EXTINF:4.0,\nseg3.ts\n#EXT-X-ENDLIST\n",
        hex::encode(iv2)
    );
    let o = origin(vec![
        Route::new("/show/master.m3u8", "application/vnd.apple.mpegurl", master),
        Route::new("/show/720/index.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nnever.ts\n#EXT-X-ENDLIST\n"),
        Route::new("/show/360/index.m3u8", "application/vnd.apple.mpegurl", media360),
        Route::new("/show/360/seg1.ts", "video/mp2t", s1.clone()),
        Route::new("/show/360/seg2.ts", "video/mp2t", encrypt(&key, &iv2, &s2)),
        Route::new("/show/360/seg3.ts", "video/mp2t", encrypt(&key, &iv3, &s3)),
        Route::new("/keys/k1", "application/octet-stream", key.to_vec()),
    ])
    .await;
    let h = Harness::start().await;

    let id = h.core.create_download(stream(o.url("/show/master.m3u8"), MediaQuality::P480)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);

    let d = h.core.get_download(id).await.unwrap();
    let path = PathBuf::from(&d.summary.destination);
    assert_eq!(path.file_name().unwrap(), "show.ts", "named after the stream, .ts for MPEG-TS");
    let out = std::fs::read(&path).unwrap();
    let expected = [s1, s2, s3].concat();
    assert_eq!(out.len(), expected.len());
    assert!(out == expected, "decrypted segments joined in order");
    assert_ts(&out);
    assert_eq!(d.sha256.as_deref(), Some(sha256(&out).as_str()));
    // Automatic, without FFmpeg: kept as delivered, and said so.
    assert_eq!(
        d.media_output,
        Some(MediaOutput::new("ts", "ts", MediaOperation::Kept))
    );
    assert_eq!(o.stats().path_hits("/show/720/index.m3u8"), 0, "the 720p variant exceeds the 480p cap");
    assert_eq!(o.stats().path_hits("/keys/k1"), 1, "one key fetch for both segments");
    assert!(h.parts_cleared().await);
}

/// A stream served over HTTPS where ALPN agrees HTTP/2: every segment and
/// the key arrive over h2, the AES segments decrypt, and the segments share a
/// few connections rather than one each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_hls_stream_over_http2_decrypts_and_shares_connections() {
    let key = *b"fedcba9876543210";
    let segs: Vec<Vec<u8>> = (0..12u8).map(|i| ts_segment(i + 1, 30)).collect();
    let mut playlist = String::from("#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-KEY:METHOD=AES-128,URI=\"/h2/key\"
");
    let mut b = Behaviour::serving(Bytes::new());
    for (i, seg) in segs.iter().enumerate() {
        playlist.push_str(&format!("#EXTINF:2.0,
s{i}.ts
"));
        // No IV attribute: the IV is the media sequence number.
        let mut iv = [0u8; 16];
        iv[8..].copy_from_slice(&(i as u64).to_be_bytes());
        b.routes.push(Route::new(format!("/h2/s{i}.ts"), "video/mp2t", encrypt(&key, &iv, seg)));
    }
    playlist.push_str("#EXT-X-ENDLIST
");
    b.routes.push(Route::new("/h2/index.m3u8", "application/vnd.apple.mpegurl", playlist));
    b.routes.push(Route::new("/h2/key", "application/octet-stream", key.to_vec()));
    let (o, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let h = Harness::start().await;

    let id = h.core.create_download(stream(o.url("/h2/index.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let out = std::fs::read(&d.summary.destination).unwrap();
    assert!(out == segs.concat(), "every segment decrypted and joined in order");
    assert_ts(&out);

    let h2 = o.stats().h2_connections.load(std::sync::atomic::Ordering::Relaxed);
    let connections: u64 = o.stats().connections_by_source().values().sum();
    let requests = o.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!("h2 media: {requests} requests over {connections} connections, {h2} of them HTTP/2");
    assert!(h2 >= 1 && h2 == connections, "every connection agreed HTTP/2: {h2} of {connections}");
    assert!(requests >= 14, "playlist, key and twelve segments: {requests}");
    assert!(connections < requests / 2, "segments share HTTP/2 connections: {connections} for {requests} requests");
    assert_eq!(o.stats().path_hits("/h2/key"), 1, "one key fetch for every segment");
}

#[tokio::test]
async fn hls_fmp4_with_byte_ranges_becomes_a_valid_mp4() {
    let init = [mp4_box(b"ftyp", b"isom\0\0\x02\0"), mp4_box(b"moov", &[1u8; 64])].concat();
    let seg_a = [mp4_box(b"moof", &[2u8; 40]), mp4_box(b"mdat", &[3u8; 900])].concat();
    let seg_b = [mp4_box(b"moof", &[4u8; 40]), mp4_box(b"mdat", &[5u8; 700])].concat();
    // One file holding everything; the playlist addresses it by ranges.
    let blob = [init.clone(), seg_a.clone(), seg_b.clone()].concat();
    let playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n\
         #EXT-X-MAP:URI=\"media.mp4\",BYTERANGE=\"{}@0\"\n\
         #EXTINF:4.0,\n#EXT-X-BYTERANGE:{}@{}\nmedia.mp4\n\
         #EXTINF:4.0,\n#EXT-X-BYTERANGE:{}\nmedia.mp4\n#EXT-X-ENDLIST\n",
        init.len(),
        seg_a.len(),
        init.len(),
        seg_b.len()
    );
    let o = origin(vec![
        Route::new("/v/clip-42.m3u8", "application/vnd.apple.mpegurl", playlist),
        Route::new("/v/media.mp4", "video/mp4", blob.clone()),
    ])
    .await;
    let h = Harness::start().await;

    let id = h.core.create_download(stream(o.url("/v/clip-42.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    let path = PathBuf::from(&d.summary.destination);
    assert_eq!(path.file_name().unwrap(), "clip-42.mp4");
    let out = std::fs::read(&path).unwrap();
    assert!(out == blob);
    assert_eq!(mp4_boxes(&out), ["ftyp", "moov", "moof", "mdat", "moof", "mdat"]);
}

const DASH_AV: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT8S" minBufferTime="PT2S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate initialization="v-$RepresentationID$-init.mp4" media="v-$RepresentationID$-$Number%03d$.m4s" duration="4" timescale="1" startNumber="1"/>
      <Representation id="720" bandwidth="2000000" width="1280" height="720" codecs="avc1.4d401f"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
      <SegmentTemplate initialization="a-init.mp4" media="a-$Number%03d$.m4s" duration="4" timescale="1" startNumber="1"/>
      <Representation id="aac" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

#[tokio::test]
async fn dash_audio_only_downloads_natively_and_separate_tracks_say_ffmpeg_is_needed() {
    let a_init = [mp4_box(b"ftyp", b"M4A \0\0\x02\0"), mp4_box(b"moov", &[9u8; 32])].concat();
    let a1 = [mp4_box(b"moof", &[1u8; 16]), mp4_box(b"mdat", &[2u8; 300])].concat();
    let a2 = [mp4_box(b"moof", &[3u8; 16]), mp4_box(b"mdat", &[4u8; 300])].concat();
    let o = origin(vec![
        Route::new("/d/concert.mpd", "application/dash+xml", DASH_AV),
        Route::new("/d/a-init.mp4", "audio/mp4", a_init.clone()),
        Route::new("/d/a-001.m4s", "audio/mp4", a1.clone()),
        Route::new("/d/a-002.m4s", "audio/mp4", a2.clone()),
    ])
    .await;
    let h = Harness::start().await;

    // Audio only: init + segments is a complete fragmented MP4 audio file.
    let id = h.core.create_download(stream(o.url("/d/concert.mpd"), MediaQuality::Audio)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let path = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert_eq!(path.extension().unwrap(), "m4a");
    let out = std::fs::read(&path).unwrap();
    assert!(out == [a_init, a1, a2].concat());
    assert_eq!(mp4_boxes(&out), ["ftyp", "moov", "moof", "mdat", "moof", "mdat"]);

    // Video with separate audio: not faked as a silent video.
    let id = h.core.create_download(stream(o.url("/d/concert.mpd"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert_eq!(err.kind, DownloadErrorKind::NeedsHelper);
    assert!(err.message.contains("FFmpeg"), "{}", err.message);
    assert_eq!(o.stats().path_hits("/d/v-720-init.mp4"), 0, "nothing is fetched for output that cannot be made");

    // MP3 needs FFmpeg too, and is known to before anything is created.
    let e = h.core.create_download(stream(o.url("/d/concert.mpd"), MediaQuality::Mp3)).await.unwrap_err();
    assert!(e.to_string().contains("FFmpeg"), "{e}");
    // So does choosing MP4 or MKV, whatever the stream is; Original does not.
    for container in [MediaContainer::Mp4, MediaContainer::Mkv] {
        let mut req = stream(o.url("/d/concert.mpd"), MediaQuality::Audio);
        req.media.as_mut().unwrap().container = container;
        let e = h.core.create_download(req).await.unwrap_err();
        assert!(e.to_string().contains("FFmpeg") && e.to_string().contains("file type"), "{e}");
    }
    let mut req = stream(o.url("/d/concert.mpd"), MediaQuality::Audio);
    req.media.as_mut().unwrap().container = MediaContainer::Original;
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    assert_eq!(h.core.get_download(id).await.unwrap().media_output.unwrap().operation, MediaOperation::Kept);
    assert!(h.parts_cleared().await);
}

const DASH_TWO_LANGUAGES: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT8S" minBufferTime="PT2S">
  <Period>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
      <SegmentTemplate initialization="en-init.mp4" media="en-$Number%03d$.m4s" duration="4" timescale="1" startNumber="1"/>
      <Representation id="en" bandwidth="192000" codecs="mp4a.40.2"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="de">
      <SegmentTemplate initialization="de-init.mp4" media="de-$Number%03d$.m4s" duration="4" timescale="1" startNumber="1"/>
      <Representation id="de" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// A stream with its audio in two languages: the request's language picks
/// the track (exactly, or by its language alone: `de-AT` takes `de`), over
/// the one the stream would otherwise give (the better English). A language
/// the stream does not have keeps that usual choice; a value that is not a
/// language tag is refused before anything is created.
#[tokio::test]
async fn the_audio_language_asked_for_picks_the_stream_track() {
    let track = |tag: u8| {
        let init = [mp4_box(b"ftyp", b"M4A \0\0\x02\0"), mp4_box(b"moov", &[tag; 32])].concat();
        let s1 = [mp4_box(b"moof", &[tag; 16]), mp4_box(b"mdat", &[tag + 1; 300])].concat();
        let s2 = [mp4_box(b"moof", &[tag + 2; 16]), mp4_box(b"mdat", &[tag + 3; 300])].concat();
        (init, s1, s2)
    };
    let (en, de) = (track(10), track(20));
    let mut routes = vec![Route::new("/d/talk.mpd", "application/dash+xml", DASH_TWO_LANGUAGES)];
    for (lang, (init, s1, s2)) in [("en", &en), ("de", &de)] {
        routes.push(Route::new(format!("/d/{lang}-init.mp4"), "audio/mp4", init.clone()));
        routes.push(Route::new(format!("/d/{lang}-001.m4s"), "audio/mp4", s1.clone()));
        routes.push(Route::new(format!("/d/{lang}-002.m4s"), "audio/mp4", s2.clone()));
    }
    let o = origin(routes).await;
    let h = Harness::start().await;
    let fetch = |language: Option<&str>| {
        let mut req = stream(o.url("/d/talk.mpd"), MediaQuality::Audio);
        req.media.as_mut().unwrap().audio_language = language.map(str::to_string);
        req
    };
    for (language, want) in [(None, &en), (Some("de"), &de), (Some("DE-at"), &de)] {
        let id = h.core.create_download(fetch(language)).await.unwrap();
        assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{language:?}: {:?}", h.core.get_download(id).await.unwrap().summary.error);
        let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
        assert!(out == [want.0.clone(), want.1.clone(), want.2.clone()].concat(), "{language:?}: the wrong track");
    }
    assert_eq!(o.stats().path_hits("/d/de-001.m4s"), 2, "the German track only when it was asked for");
    // A language the stream does not have is refused before anything is
    // fetched. It once fell back to the English track silently, and a merged
    // file was then labelled with the language asked for.
    let id = h.core.create_download(fetch(Some("fr"))).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(e.message.contains("no \"fr\" audio") && e.message.contains("\"en\""), "{}", e.message);
    assert_eq!(o.stats().path_hits("/d/en-001.m4s"), 1, "nothing fetched for the refused request");
    for bad in ["", "d", "de_DE", "de-", "toolonglanguage", "de-AT-x-\u{e9}"] {
        let e = h.core.create_download(fetch(Some(bad))).await.unwrap_err();
        assert!(e.to_string().contains("language tag"), "{bad:?}: {e}");
    }
    assert!(h.parts_cleared().await);
}

#[tokio::test]
async fn a_failed_stream_resumes_without_refetching_finished_segments_and_cancel_cleans_up() {
    let s: Vec<Vec<u8>> = (1..=4).map(|i| ts_segment(i, 20)).collect();
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns1.ts\n#EXTINF:2,\ns2.ts\n#EXTINF:2,\ns3.ts\n#EXTINF:2,\ns4.ts\n#EXT-X-ENDLIST\n";
    let mut routes = vec![Route::new("/r/lesson.m3u8", "application/vnd.apple.mpegurl", playlist)];
    for (i, seg) in s.iter().enumerate().take(3) {
        routes.push(Route::new(format!("/r/s{}.ts", i + 1), "video/mp2t", seg.clone()));
    }
    // s4 is missing: the first attempt fails with 404.
    let mut missing = Route::new("/r/s4.ts", "text/plain", "not found");
    missing.status = 404;
    let mut first = routes.clone();
    first.push(missing);
    let o = origin(first).await;
    let h = Harness::start().await;

    let id = h.core.create_download(stream(o.url("/r/lesson.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(err.message.contains("404") && !err.message.contains("s4.ts"), "status and host only: {}", err.message);
    assert_eq!(h.parts_dirs().len(), 1, "finished segments are kept for a retry");

    routes.push(Route::new("/r/s4.ts", "video/mp2t", s[3].clone()));
    o.set(|b| b.routes = routes.clone());
    let first_hits: Vec<u64> = (1..=3).map(|i| o.stats().path_hits(&format!("/r/s{i}.ts"))).collect();
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let after: Vec<u64> = (1..=3).map(|i| o.stats().path_hits(&format!("/r/s{i}.ts"))).collect();
    assert_eq!(first_hits, after, "segments finished before the failure are not fetched again");
    let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
    assert!(out == s.concat());
    assert!(h.parts_cleared().await);

    // An empty segment is a failure, not a finished stream; removing the
    // failed stream leaves nothing behind.
    let broken = origin(vec![
        Route::new("/c/long.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:2,\nfirst.ts\n#EXTINF:2,\nempty.ts\n#EXT-X-ENDLIST\n"),
        Route::new("/c/first.ts", "video/mp2t", ts_segment(9, 4)),
        Route::new("/c/empty.ts", "video/mp2t", ""),
    ])
    .await;
    let id = h.core.create_download(stream(broken.url("/c/long.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(e.message.contains("empty stream segment"), "an empty segment is not success: {}", e.message);
    assert_eq!(h.parts_dirs().len(), 1);
    h.core.remove(id, true).await.unwrap();
    assert!(h.parts_cleared().await, "removing a failed stream removes its segments");
}

#[tokio::test]
async fn removing_a_finished_stream_keeps_the_file() {
    let segs: Vec<Vec<u8>> = (0..2).map(|i| ts_segment(40 + i, 4)).collect();
    let o = origin(vec![
        Route::new("/k/v.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U
#EXT-X-TARGETDURATION:2
#EXTINF:2,
a.ts
#EXTINF:2,
b.ts
#EXT-X-ENDLIST
"),
        Route::new("/k/a.ts", "video/mp2t", segs[0].clone()),
        Route::new("/k/b.ts", "video/mp2t", segs[1].clone()),
    ])
    .await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/k/v.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let dest = h.core.get_download(id).await.unwrap().summary.destination;
    h.core.remove(id, false).await.unwrap();
    assert!(h.core.get_download(id).await.is_none());
    assert_eq!(std::fs::read(&dest).expect("the stream's file stays"), segs.concat());
}

#[tokio::test]
async fn hostile_and_unsupported_streams_are_refused_with_clear_reasons() {
    let huge = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n{}#EXT-X-ENDLIST\n",
        "#EXTINF:0.5,\ns.ts\n".repeat(150_000)
    );
    let o = origin(vec![
        Route::new("/h/sample-aes.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"),
        Route::new("/h/huge.m3u8", "application/vnd.apple.mpegurl", huge),
        Route::new("/h/page.html", "text/html", "<html><body>not a stream</body></html>"),
        Route::new("/h/file-scheme.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:2,\nfile:///C:/Windows/win.ini\n#EXT-X-ENDLIST\n"),
        Route::new("/h/a.ts", "video/mp2t", ts_segment(1, 2)),
    ])
    .await;
    let h = Harness::start().await;
    let fail = |path: &'static str| {
        let url = o.url(path);
        let h = &h;
        async move {
            let id = h.core.create_download(stream(url, MediaQuality::Best)).await.unwrap();
            assert_eq!(h.wait_terminal(id).await, DownloadState::Failed, "{path}");
            h.core.get_download(id).await.unwrap().summary.error.unwrap()
        }
    };
    // A live playlist is not refused any more: it is captured
    // (`tests/live_capture.rs`).
    let e = fail("/h/sample-aes.m3u8").await;
    assert_eq!(e.kind, DownloadErrorKind::Unsupported, "{}", e.message);
    assert!(e.message.contains("SAMPLE-AES"), "{}", e.message);
    assert_eq!(e.code, voltget_app_api::ErrorCode::MediaDrmProtected, "DRM has its own code");
    assert!(!e.retryable);
    let e = fail("/h/huge.m3u8").await;
    assert_eq!(e.kind, DownloadErrorKind::Rejected, "{}", e.message);
    assert!(e.message.contains("limit"), "{}", e.message);
    let e = fail("/h/page.html").await;
    assert!(e.message.contains("not an HLS playlist or DASH manifest"), "{}", e.message);
    let e = fail("/h/file-scheme.m3u8").await;
    assert_eq!(e.kind, DownloadErrorKind::Rejected, "{}", e.message);
    assert!(e.message.contains("won't fetch") && e.message.contains("http and https"), "{}", e.message);
    assert_eq!(o.stats().path_hits("/h/a.ts"), 0);
    assert!(h.parts_cleared().await);

    // A video page needs yt-dlp; nothing is fetched.
    let id = h
        .core
        .create_download(CreateDownloadRequest {
            media: Some(MediaRequest::new(MediaKind::Page, MediaQuality::Best)),
            ..CreateDownloadRequest::new(o.url("/h/page.html"), "")
        })
        .await
        .unwrap_err();
    // Refused when asked for: nothing is created to fail later.
    assert!(id.to_string().contains("yt-dlp"), "{id}");
}

#[tokio::test]
async fn a_stream_from_the_browser_cannot_reach_this_machine() {
    let o = origin(vec![
        Route::new("/b/show.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n"),
        Route::new("/b/a.ts", "video/mp2t", ts_segment(1, 2)),
    ])
    .await;
    let h = Harness::start().await;
    let mut req = stream(o.url("/b/show.m3u8"), MediaQuality::Best);
    req.source = Some(DownloadSource {
        kind: DownloadSourceKind::BrowserAdd,
        browser: Some("Firefox".into()),
        private: false,
    });
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(e.message.contains("points at this computer"), "{}", e.message);
    assert_eq!(o.stats().path_hits("/b/show.m3u8"), 0);
    let _ = Path::new("");
}

/// What a stream is, asked before anything is downloaded (MP3 Phase J
/// request 1): one request for the manifest, nothing created, and the
/// same confinement a download of it has.
#[tokio::test]
async fn a_stream_is_probed_before_it_is_downloaded() {
    use voltget_app_api::{StreamFormat, StreamKeySystem, StreamPresentation, StreamProtection};
    let master = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.m3u8\"\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Deutsch\",LANGUAGE=\"de\",URI=\"de.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,AUDIO=\"a\"\n360.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,AUDIO=\"a\"\n720.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,AUDIO=\"a\"\n720b.m3u8\n";
    let live = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n";
    let drm = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT8S" minBufferTime="PT2S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
      <SegmentTemplate initialization="v-init.mp4" media="v-$Number$.m4s" duration="4" timescale="1" startNumber="1"/>
      <Representation id="v" bandwidth="2000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let o = origin(vec![
        Route::new("/p/master.m3u8", "application/vnd.apple.mpegurl", master),
        Route::new("/p/live.m3u8", "application/vnd.apple.mpegurl", live),
        Route::new("/p/drm.mpd", "application/dash+xml", drm),
        Route::new("/p/page.html", "text/html", "<html><body>not a stream</body></html>"),
    ])
    .await;
    let h = Harness::start().await;
    let ask = |path: &str| stream(o.url(path), MediaQuality::Best);

    let p = h.core.probe_stream(&ask("/p/master.m3u8")).await.unwrap();
    assert_eq!((p.format, p.presentation, p.protection), (StreamFormat::HlsMaster, StreamPresentation::Unknown, StreamProtection::Clear));
    assert_eq!(p.heights, [720, 360], "highest first, each once");
    assert_eq!(p.audio_languages, ["en", "de"]);
    assert!(p.downloadable && p.refused.is_none());

    let p = h.core.probe_stream(&ask("/p/live.m3u8")).await.unwrap();
    assert_eq!((p.format, p.presentation), (StreamFormat::HlsMedia, StreamPresentation::Live));
    assert!(!p.downloadable);
    assert_eq!(p.refused.unwrap().code, voltget_app_api::ErrorCode::MediaUnsupported, "the error a download would fail with");

    let p = h.core.probe_stream(&ask("/p/drm.mpd")).await.unwrap();
    assert_eq!((p.format, p.protection, p.key_systems.as_slice()), (StreamFormat::Dash, StreamProtection::Drm, [StreamKeySystem::Widevine].as_slice()));
    assert_eq!(p.refused.unwrap().code, voltget_app_api::ErrorCode::MediaDrmProtected);

    assert!(h.core.probe_stream(&ask("/p/page.html")).await.is_err(), "a page is not a stream");
    assert!(h.core.list_downloads().await.is_empty(), "a probe creates nothing");
    for path in ["/p/master.m3u8", "/p/live.m3u8", "/p/drm.mpd"] {
        assert_eq!(o.stats().path_hits(path), 1, "{path}: one request");
    }
    assert_eq!(o.stats().path_hits("/p/720.m3u8"), 0, "the manifest only");

    // From the browser, this computer is out of reach, as for a download.
    let mut req = ask("/p/master.m3u8");
    req.source = Some(DownloadSource { kind: DownloadSourceKind::BrowserAdd, browser: Some("Firefox".into()), private: false });
    let e = h.core.probe_stream(&req).await.unwrap_err();
    assert!(e.to_string().contains("points at this computer"), "{e}");
    assert_eq!(o.stats().path_hits("/p/master.m3u8"), 1, "nothing reached it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_file_representation_larger_than_any_segment_cap_downloads_through_the_engine() {
    // One whole file per quality is common for DASH. It used to be buffered
    // as a "segment" and refused past 256 MiB; it is now a normal engine
    // download: ranged, streamed to disk, no memory copy of the file.
    const SIZE: usize = 300 * 1024 * 1024;
    let mpd = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT600S" minBufferTime="PT2S">
  <Period>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <Representation id="aac" bandwidth="128000" codecs="mp4a.40.2">
        <BaseURL>lecture-audio.m4a</BaseURL>
        <SegmentBase indexRange="40-99"><Initialization range="0-39"/></SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let head = [mp4_box(b"ftyp", b"M4A \0\0\x02\0"), mp4_box(b"moov", &[9u8; 16])].concat();
    let mut body = head.clone();
    body.extend(mp4_box(b"mdat", &vec![0x5a; SIZE - head.len() - 8]));
    assert_eq!(body.len(), SIZE);
    let expected = hex::encode(Sha256::digest(&body));
    let o = origin(vec![
        Route::new("/w/lecture.mpd", "application/dash+xml", mpd),
        Route::new("/w/lecture-audio.m4a", "audio/mp4", body),
    ])
    .await;
    let h = Harness::start().await;

    let id = h.core.create_download(stream(o.url("/w/lecture.mpd"), MediaQuality::Audio)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let d = h.core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
            break;
        }
        assert!(Instant::now() < deadline, "stuck in {:?}", d.summary.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let path = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), SIZE as u64);
    let got = hex::encode(Sha256::digest(std::fs::read(&path).unwrap()));
    assert_eq!(got, expected, "byte-exact");
    assert!(
        o.stats().path_hits("/w/lecture-audio.m4a") >= 2,
        "fetched by the segmented engine (probe and ranges), not as one buffered request"
    );
    assert!(h.parts_cleared().await);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retrying_is_reported_only_when_a_stream_is_really_stuck_on_retries() {
    let s: Vec<Vec<u8>> = (1..=3).map(|i| ts_segment(i, 10)).collect();
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns1.ts\n#EXTINF:2,\ns2.ts\n#EXTINF:2,\ns3.ts\n#EXT-X-ENDLIST\n";
    let run = |routes: Vec<Route>| async move {
        let o = origin(routes).await;
        let h = Harness::start().await;
        let mut events = h.core.subscribe_events();
        let id = h
            .core
            .create_download(CreateDownloadRequest {
                media: Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best)),
                ..CreateDownloadRequest::new(o.url("/q/talk.m3u8"), "")
            })
            .await
            .unwrap();
        let mut flags = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Ok(voltget_app_api::CoreEvent::DownloadProgress(p))) if p.id == id => flags.push(p.retrying),
                _ => {}
            }
            let d = h.core.get_download(id).await.unwrap().summary;
            if d.state.is_terminal() {
                assert_eq!(d.state, DownloadState::Completed, "{:?}", d.error);
                assert!(!d.retrying);
                break;
            }
            assert!(Instant::now() < deadline);
        }
        flags
    };
    let base = |second: Route| {
        vec![
            Route::new("/q/talk.m3u8", "application/vnd.apple.mpegurl", playlist),
            Route::new("/q/s1.ts", "video/mp2t", s[0].clone()),
            second,
            Route::new("/q/s3.ts", "video/mp2t", s[2].clone()),
        ]
    };

    // One quick failure and a retry that works: routine, never shown.
    let flags = run(base(Route::new("/q/s2.ts", "video/mp2t", s[1].clone()).failing_first(1))).await;
    assert!(!flags.contains(&true), "a sub-second retry was reported: {flags:?}");

    // Two slow failures before it works: several seconds with nothing
    // arriving while the engine retries.
    let flags = run(base(
        Route::new("/q/s2.ts", "video/mp2t", s[1].clone())
            .failing_first(2)
            .delayed(Duration::from_millis(2500)),
    ))
    .await;
    assert!(flags.contains(&true), "a stream stuck on retries was never reported: {flags:?}");
    assert_eq!(flags.last(), Some(&false), "the notice clears once bytes flow again: {flags:?}");
}

/// Signed links that expire mid-stream: the refused segment makes the job
/// fetch the manifest again, carry on with the fresh links, and keep what it
/// already has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_signed_link_is_refreshed_and_finished_segments_are_kept() {
    let segs: Vec<Vec<u8>> = (1..=6).map(|i| ts_segment(i, 30)).collect();
    let playlist = |token: &str| {
        let mut p = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
        for i in 1..=6 {
            p.push_str(&format!("#EXTINF:2,\ns{i}.ts?t={token}\n"));
        }
        p.push_str("#EXT-X-ENDLIST\n");
        Bytes::from(p)
    };
    let mut routes = vec![Route::sequence("/sig/index.m3u8", "application/vnd.apple.mpegurl", vec![playlist("old"), playlist("new")])];
    for (i, seg) in segs.iter().enumerate() {
        let r = Route::new(format!("/sig/s{}.ts", i + 1), "video/mp2t", seg.clone());
        // The first three are served either way; the rest only with the
        // fresh token, as a CDN does once the old signature has expired.
        routes.push(if i < 3 { r } else { r.requiring_query("t=new") });
    }
    let o = origin(routes).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/sig/index.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
    assert!(out == segs.concat(), "every segment, in order");
    assert_eq!(o.stats().path_hits("/sig/index.m3u8"), 2, "one refresh");
    for i in 1..=3 {
        assert_eq!(o.stats().path_hits(&format!("/sig/s{i}.ts")), 1, "s{i} was kept, not fetched again");
    }
    assert!(h.parts_cleared().await);

    // A link that stays refused fails after the refreshes, with the refusal.
    let refused = origin(vec![
        Route::new("/deny/index.m3u8", "application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXT-X-ENDLIST\n"),
        Route::new("/deny/a.ts", "video/mp2t", ts_segment(1, 4)).requiring_query("never"),
        Route::new("/deny/b.ts", "video/mp2t", ts_segment(2, 4)).requiring_query("never"),
    ])
    .await;
    let id = h.core.create_download(stream(refused.url("/deny/index.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    assert_eq!(refused.stats().path_hits("/deny/index.m3u8"), 3, "the first plan and two refreshes");
    let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(e.message.contains("403"), "{}", e.message);
}

/// Segments are connections like any other: the per-host cap holds them,
/// and without a tight cap the pace climbs past its start. Speed is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn segments_respect_the_connection_cap_adapt_and_report_speed() {
    let segs: Vec<Vec<u8>> = (0..48).map(|i| ts_segment(i as u8, 200)).collect();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..segs.len() {
        playlist.push_str(&format!("#EXTINF:2,\ns{i}.ts\n"));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    let routes = |prefix: &str| {
        let mut r = vec![Route::new(format!("/{prefix}/index.m3u8"), "application/vnd.apple.mpegurl", playlist.clone())];
        for (i, seg) in segs.iter().enumerate() {
            r.push(Route::new(format!("/{prefix}/s{i}.ts"), "video/mp2t", seg.clone()).delayed(Duration::from_millis(150)));
        }
        r
    };

    let capped = origin(routes("cap")).await;
    let h = Harness::with_per_origin(Some(2)).await;
    let id = h.core.create_download(stream(capped.url("/cap/index.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    assert!(capped.stats().peak_concurrency() <= 2, "peak {}", capped.stats().peak_concurrency());

    let open = origin(routes("open")).await;
    let h = Harness::start().await;
    let mut events = h.core.subscribe_events();
    let id = h.core.create_download(stream(open.url("/open/index.m3u8"), MediaQuality::Best)).await.unwrap();
    let mut fastest = 0;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(Ok(voltget_app_api::CoreEvent::DownloadProgress(p))) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            if p.id == id {
                fastest = fastest.max(p.speed_bps);
            }
        }
        if h.core.get_download(id).await.unwrap().summary.state.is_terminal() || Instant::now() > deadline {
            break;
        }
    }
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    assert!(open.stats().peak_concurrency() > 2, "the pace climbed past its start: peak {}", open.stats().peak_concurrency());
    assert!(fastest > 0, "a stream reports its speed");
    let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
    assert!(out == segs.concat());
}

/// RC2 issue 04 (review): a resumed stream's segments found on disk are
/// progress, not a second's transfer. Its speed, the peak that is kept and
/// the throughput graph read only what arrives: one segment a tick at most
/// here, never the whole of what an earlier run left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_stream_reports_no_speed_for_the_segments_it_finds_on_disk() {
    const PACKETS: usize = 1000;
    let seg_bytes = (PACKETS * 188) as u64;
    let segs: Vec<Vec<u8>> = (1..=6).map(|i| ts_segment(i, PACKETS)).collect();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..segs.len() {
        playlist.push_str(&format!("#EXTINF:2,\ns{i}.ts\n"));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    let mut routes = vec![Route::new("/peak/index.m3u8", "application/vnd.apple.mpegurl", playlist)];
    for (i, seg) in segs.iter().enumerate() {
        // One at a time (cap 1), 1.5 s each: never two in one second's tick.
        routes.push(Route::new(format!("/peak/s{i}.ts"), "video/mp2t", seg.clone()).delayed(Duration::from_millis(1500)));
    }
    let o = origin(routes).await;
    let h = Harness::with_per_origin(Some(1)).await;
    let id = h.core.create_download(stream(o.url("/peak/index.m3u8"), MediaQuality::Best)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while h.core.get_download(id).await.unwrap().summary.downloaded_bytes < 3 * seg_bytes {
        assert!(Instant::now() < deadline, "three segments never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.core.pause(id).await.unwrap();
    while h.core.get_download(id).await.unwrap().summary.state != DownloadState::Paused {
        assert!(Instant::now() < deadline, "never paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let found = h.core.get_download(id).await.unwrap().summary.downloaded_bytes;
    assert!(found >= 3 * seg_bytes, "kept on disk: {found}");

    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    let peak = d.peak_bps.expect("a stream that moved has a peak");
    // A segment every 1.5 s or more, whole at once: any 3 s window holds at
    // most three of them, so the speed over it is at most one segment a
    // second (the link's own rate is two thirds of that).
    assert!(peak <= seg_bytes, "peak {peak} B/s: at most one {seg_bytes}-byte segment a second arrived, the {found} bytes found on resume did not");
    assert!(d.throughput.iter().all(|p| p.speed_bps <= seg_bytes), "the graph has no resume spike either: {:?}", d.throughput);
    let out = std::fs::read(d.summary.destination).unwrap();
    assert!(out == segs.concat());
}

/// RC2 issue 04 (review, batch 2, minor): segments that run side by side and
/// finish in the same second used to land in one tick as that second's
/// transfer, kept as the peak (here three times the link's real speed). Their
/// bytes now count as they arrive, measured over three seconds: the peak
/// stays near the real rate of two throttled connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn segments_finishing_together_keep_the_peak_near_the_real_rate() {
    const RATE: u64 = 256 * 1024;
    const SEGS: usize = 4;
    // about 6 s per segment at RATE, two at a time (the pace's start). The
    // speed is measured once a second and must show before one segment's
    // worth of bytes is there (3 s): with segments half as long a busy
    // machine had half a second for it.
    let packets = (6 * RATE / 188) as usize;
    let seg_bytes = (packets * 188) as u64;
    let body = ts_segment(9, packets * SEGS);
    let mut playlist = String::from("#EXTM3U
#EXT-X-TARGETDURATION:6
");
    for i in 0..SEGS as u64 {
        playlist.push_str(&format!("#EXTINF:6,
#EXT-X-BYTERANGE:{seg_bytes}@{}
/clip.ts
", i * seg_bytes));
    }
    playlist.push_str("#EXT-X-ENDLIST
");
    let mut b = Behaviour::serving(Bytes::from(body.clone()));
    // each response is throttled on its own: two segments together are 2 x RATE
    b.throttle_bps = Some(RATE);
    b.routes = vec![Route::new("/together/index.m3u8", "application/vnd.apple.mpegurl", playlist)];
    let o = TestOrigin::start(b).await.unwrap();
    let h = Harness::with_per_origin(Some(2)).await;
    let id = h.core.create_download(stream(o.url("/together/index.m3u8"), MediaQuality::Best)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut mid_speed = false;
    loop {
        let d = h.core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            break;
        }
        mid_speed |= d.summary.state == DownloadState::Downloading && d.summary.downloaded_bytes < seg_bytes && d.summary.speed_bps > 0;
        assert!(Instant::now() < deadline, "stuck in {:?}", d.summary.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    let real = 2 * RATE;
    let peak = d.peak_bps.expect("a stream that moved has a peak");
    assert!(peak <= real * 5 / 4, "peak {peak} B/s with two {RATE} B/s connections: segments finishing together were counted in one tick");
    assert!(peak >= real / 2, "peak {peak} B/s: the window still reads the real rate ({real} B/s)");
    assert!(d.throughput.iter().all(|p| p.speed_bps <= real * 5 / 4), "the graph has no spike either: {:?}", d.throughput);
    assert!(mid_speed, "a speed was shown before the first segment was whole");
    let out = std::fs::read(d.summary.destination).unwrap();
    assert!(out == body);
}

/// RC2 issue 04 (review, batch 2): a whole file whose server gives no length
/// is streamed without the engine, and its bytes count as they arrive. They
/// used to count only once the file was whole: the speed read nothing while
/// it came, then the whole file as one second's transfer, kept as the peak
/// and drawn on the graph (here about 5.7 times the link's speed).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_whole_file_without_a_length_reports_the_speed_it_arrives_at() {
    const RATE: u64 = 256 * 1024;
    // 1,504,000 bytes: about 5.7 s at RATE
    let body = ts_segment(7, 8000);
    let len = body.len() as u64;
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n/clip.ts\n#EXT-X-ENDLIST\n";
    let mut b = Behaviour::serving(Bytes::from(body.clone()));
    // no Content-Length (chunked) and no ranges: the engine cannot take it
    b.send_length = false;
    b.support_ranges = false;
    b.throttle_bps = Some(RATE);
    b.routes = vec![Route::new("/nolen/index.m3u8", "application/vnd.apple.mpegurl", playlist)];
    let o = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/nolen/index.m3u8"), MediaQuality::Best)).await.unwrap();
    // while it streams, the progress and the speed move with it
    let (mut mid_progress, mut mid_speed) = (false, false);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let d = h.core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            break;
        }
        if d.summary.state == DownloadState::Downloading && d.summary.downloaded_bytes > 0 && d.summary.downloaded_bytes < len {
            mid_progress = true;
            mid_speed |= d.summary.speed_bps > 0;
        }
        assert!(Instant::now() < deadline, "stuck in {:?}", d.summary.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    let peak = d.peak_bps.expect("a stream that moved has a peak");
    assert!(peak <= 2 * RATE, "peak {peak} B/s on a {RATE} B/s link: the {len}-byte file was counted in one tick");
    assert!(d.throughput.iter().all(|p| p.speed_bps <= 2 * RATE), "the graph has no end spike either: {:?}", d.throughput);
    assert!(mid_progress, "progress moved before the file was whole");
    assert!(mid_speed, "a speed was shown before the file was whole");
    let out = std::fs::read(d.summary.destination).unwrap();
    assert!(out == body);
}

// ── N-MED-01: storms ───────────────────────────────────────────────────────

fn vod(prefix: &str, n: usize, query: &str, each: &str) -> String {
    let mut p = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 1..=n {
        p.push_str(&format!("{each}#EXTINF:2,\n{prefix}{i}.ts{query}\n"));
    }
    p.push_str("#EXT-X-ENDLIST\n");
    p
}

/// Ten good segments, then thirty that are gone: 404 is not asked twice,
/// and 410 makes the job fetch the manifest again, twice, before it stops.
/// Either way the job ends promptly with the status, nothing is published,
/// and once the segments are back a resume finishes the exact stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storm_of_404s_or_410s_ends_promptly_and_a_resume_finishes_the_stream() {
    let segs: Vec<Vec<u8>> = (1..=40).map(|i| ts_segment(i, 10)).collect();
    for status in [404u16, 410] {
        let prefix = format!("/g{status}");
        let good = |i: usize| Route::new(format!("{prefix}/s{i}.ts"), "video/mp2t", segs[i - 1].clone());
        let mut routes = vec![Route::new(format!("{prefix}/v.m3u8"), "application/vnd.apple.mpegurl", vod("s", 40, "", ""))];
        routes.extend((1..=10).map(good));
        let mut gone = routes.clone();
        gone.extend((11..=40).map(|i| {
            let mut r = Route::new(format!("{prefix}/s{i}.ts"), "text/plain", "gone");
            r.status = status;
            r
        }));
        let o = origin(gone).await;
        let h = Harness::start().await;
        let started = Instant::now();
        let id = h.core.create_download(stream(o.url(&format!("{prefix}/v.m3u8")), MediaQuality::Best)).await.unwrap();
        assert_eq!(h.wait_terminal(id).await, DownloadState::Failed, "{status}");
        let took = started.elapsed();
        let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
        assert!(err.message.contains(&status.to_string()), "{status}: {}", err.message);
        let plans = o.stats().path_hits(&format!("{prefix}/v.m3u8"));
        let most = (11..=40).map(|i| o.stats().path_hits(&format!("{prefix}/s{i}.ts"))).max().unwrap();
        assert_eq!(plans, if status == 404 { 1 } else { 3 }, "{status}: manifest readings");
        assert!(most <= plans, "{status}: a gone segment was asked {most} times over {plans} plans");
        assert!(took < Duration::from_secs(15), "{status}: took {took:?} to end");
        assert_eq!(h.parts_dirs().len(), 1, "{status}: what finished is kept");
        assert!(std::fs::read_dir(h.downloads()).unwrap().next().is_none(), "{status}: nothing published");

        routes.extend((11..=40).map(good));
        o.set(|b| b.routes = routes.clone());
        h.core.resume(id).await.unwrap();
        assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{status}");
        let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
        assert!(out == segs.concat(), "{status}: every segment, in order, once");
        assert!(h.parts_cleared().await);
        eprintln!("N-MED-01 {status} storm: failed after {took:?}, {plans} manifest readings");
    }
}

/// Every segment answers 503 twice before it serves: each is retried until
/// it arrives, and the stream is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storm_of_503s_on_every_segment_is_retried_through() {
    let segs: Vec<Vec<u8>> = (1..=16).map(|i| ts_segment(i, 10)).collect();
    let mut routes = vec![Route::new("/u/v.m3u8", "application/vnd.apple.mpegurl", vod("s", 16, "", ""))];
    routes.extend(segs.iter().enumerate().map(|(i, s)| Route::new(format!("/u/s{}.ts", i + 1), "video/mp2t", s.clone()).failing_first(2)));
    let o = origin(routes).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/u/v.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
    assert!(out == segs.concat());
    for i in 1..=16 {
        assert_eq!(o.stats().path_hits(&format!("/u/s{i}.ts")), 3, "s{i}: two refusals and the answer");
    }
}

/// Signed links that expire three times in one download, more than the two
/// refreshes a run allows: the run ends with the refusal, keeping every
/// segment it finished, and a resume carries on with fresh links and
/// fetches none of those again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn links_that_keep_expiring_end_the_run_clearly_and_a_resume_keeps_what_finished() {
    let segs: Vec<Vec<u8>> = (1..=8).map(|i| ts_segment(i, 10)).collect();
    // Generation g of the manifest signs every link with g; segments
    // 2g-1 and 2g are served only with it: one connection, so in order, the
    // links expire every two segments.
    let readings: Vec<Bytes> = (1..=4).map(|g| Bytes::from(vod("s", 8, &format!("?t={g}"), ""))).collect();
    let mut routes = vec![Route::sequence("/x/v.m3u8", "application/vnd.apple.mpegurl", readings)];
    routes.extend(segs.iter().enumerate().map(|(i, s)| Route::new(format!("/x/s{}.ts", i + 1), "video/mp2t", s.clone()).requiring_query(format!("t={}", i / 2 + 1))));
    let o = origin(routes).await;
    let h = Harness::with_per_origin(Some(1)).await;
    let id = h.core.create_download(stream(o.url("/x/v.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Failed);
    let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(err.message.contains("403"), "{}", err.message);
    assert_eq!(o.stats().path_hits("/x/v.m3u8"), 3, "the plan and two refreshes");
    let kept: Vec<u64> = (1..=6).map(|i| o.stats().path_hits(&format!("/x/s{i}.ts"))).collect();

    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
    assert!(out == segs.concat());
    let after: Vec<u64> = (1..=6).map(|i| o.stats().path_hits(&format!("/x/s{i}.ts"))).collect();
    assert_eq!(kept, after, "segments finished before the run ended are not fetched again");
}

/// A discontinuity before every segment of a transport stream: joined byte
/// for byte, as a player is given it, with no helper needed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_discontinuity_before_every_segment_still_joins_into_one_stream() {
    let segs: Vec<Vec<u8>> = (1..=24).map(|i| ts_segment(i, 6)).collect();
    let mut routes = vec![Route::new("/d/v.m3u8", "application/vnd.apple.mpegurl", vod("s", 24, "", "#EXT-X-DISCONTINUITY\n"))];
    routes.extend(segs.iter().enumerate().map(|(i, s)| Route::new(format!("/d/s{}.ts", i + 1), "video/mp2t", s.clone())));
    let o = origin(routes).await;
    let h = Harness::start().await;
    let id = h.core.create_download(stream(o.url("/d/v.m3u8"), MediaQuality::Best)).await.unwrap();
    assert_eq!(h.wait_terminal(id).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let out = std::fs::read(h.core.get_download(id).await.unwrap().summary.destination).unwrap();
    assert!(out == segs.concat());
    assert_ts(&out);
}
