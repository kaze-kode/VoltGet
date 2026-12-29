// SPDX-License-Identifier: AGPL-3.0-only
//! Quality selection and plan shape for HLS and DASH.

use voltget_media::dash::parse_mpd;
use voltget_media::hls::{parse_playlist, MasterPlaylist, MediaPlaylist, Playlist};
use voltget_media::plan::{plan_dash, plan_hls, plan_hls_selected, select_hls, HlsSelection};
use voltget_media::{ContainerHint, Encryption, Limits, MediaError, Quality, StreamPlan, TrackKind};
use url::Url;

fn base() -> Url {
    Url::parse("https://media.example.com/v/master.m3u8").unwrap()
}

fn master(text: &str) -> MasterPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Master(m)) => m,
        other => panic!("expected master, got {other:?}"),
    }
}

fn media(text: &str) -> MediaPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Media(m)) => m,
        other => panic!("expected media, got {other:?}"),
    }
}

/// Variants deliberately out of order, with two 1080p entries.
const LADDER: &str = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Commentary\",URI=\"audio/commentary.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Main\",DEFAULT=YES,URI=\"audio/main.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f\",AUDIO=\"a\"
720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=16000000,RESOLUTION=3840x2160,CODECS=\"hvc1.2.4.L150\",AUDIO=\"a\"
2160.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028\",AUDIO=\"a\"
1080-hi.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e\",AUDIO=\"a\"
360.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028\",AUDIO=\"a\"
1080-lo.m3u8
";

fn file(sel: &HlsSelection) -> String {
    sel.primary
        .path()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn hls_quality_selection_table() {
    let m = master(LADDER);
    let cases = [
        (Quality::Best, "2160.m3u8"),
        (Quality::P2160, "2160.m3u8"),
        (Quality::P1440, "1080-hi.m3u8"),
        (Quality::P1080, "1080-hi.m3u8"),
        (Quality::P720, "720.m3u8"),
        (Quality::P480, "360.m3u8"),
        (Quality::P360, "360.m3u8"),
    ];
    for (q, expected) in cases {
        let sel = select_hls(&m, q).unwrap();
        assert_eq!(file(&sel), expected, "{q:?}");
        assert_eq!(sel.primary_kind, TrackKind::Video, "{q:?}");
        // DEFAULT=YES wins over document order.
        assert_eq!(
            sel.audio.as_ref().map(Url::as_str),
            Some("https://media.example.com/v/audio/main.m3u8")
        );
        assert!(!sel.needs_transcode);
    }
}

#[test]
fn hls_falls_back_to_lowest_when_nothing_fits() {
    let m = master(
        "#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080
1080.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720
720-lo.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720
720-hi.m3u8
",
    );
    let sel = select_hls(&m, Quality::P480).unwrap();
    assert_eq!(file(&sel), "720-hi.m3u8");
    // Without audio renditions the variant carries its own audio.
    assert_eq!(sel.primary_kind, TrackKind::Muxed);
    assert_eq!(sel.audio, None);
}

#[test]
fn hls_audio_and_mp3_use_the_separate_rendition() {
    let m = master(LADDER);
    let sel = select_hls(&m, Quality::Audio).unwrap();
    assert_eq!(
        sel.primary.as_str(),
        "https://media.example.com/v/audio/main.m3u8"
    );
    assert_eq!(sel.primary_kind, TrackKind::Audio);
    assert_eq!(sel.audio, None);
    assert!(!sel.needs_transcode);

    let sel = select_hls(&m, Quality::Mp3).unwrap();
    assert_eq!(
        sel.primary.as_str(),
        "https://media.example.com/v/audio/main.m3u8"
    );
    assert!(sel.needs_transcode);

    let audio = media("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na0.aac\n#EXT-X-ENDLIST\n");
    let plan = plan_hls_selected(&sel, &audio, None).unwrap();
    assert_eq!(plan.tracks.len(), 1);
    assert_eq!(plan.tracks[0].kind, TrackKind::Audio);
    assert!(plan.needs_transcode);
    assert!(!plan.needs_mux);
}

#[test]
fn hls_audio_only_variant_is_used_only_when_its_codecs_are_all_audio() {
    let audio_variant = master(
        "#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"
720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=96000,CODECS=\"mp4a.40.2\"
audio.m3u8
",
    );
    let sel = select_hls(&audio_variant, Quality::Audio).unwrap();
    assert_eq!(file(&sel), "audio.m3u8");
    assert_eq!(sel.primary_kind, TrackKind::Audio);
    // The audio-only variant is not a video candidate.
    assert_eq!(
        file(&select_hls(&audio_variant, Quality::P360).unwrap()),
        "720.m3u8"
    );

    let muxed_only = master(
        "#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"
720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"
360.m3u8
",
    );
    assert_eq!(
        select_hls(&muxed_only, Quality::Audio),
        Err(MediaError::NoAudioOnlyTrack)
    );
    assert_eq!(
        select_hls(&muxed_only, Quality::Mp3),
        Err(MediaError::NoAudioOnlyTrack)
    );

    // No CODECS at all: we cannot prove it is audio-only, so we refuse.
    let unknown = master("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nmaybe-audio.m3u8\n");
    assert_eq!(
        select_hls(&unknown, Quality::Audio),
        Err(MediaError::NoAudioOnlyTrack)
    );

    // A rendition group whose entries have no URI is muxed audio, not a track.
    let muxed_group = master(
        "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"m\",NAME=\"Main\",DEFAULT=YES
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"m\"
720.m3u8
",
    );
    assert_eq!(
        select_hls(&muxed_group, Quality::Audio),
        Err(MediaError::NoAudioOnlyTrack)
    );
    let sel = select_hls(&muxed_group, Quality::Best).unwrap();
    assert_eq!((sel.primary_kind, sel.audio), (TrackKind::Muxed, None));
}

#[test]
fn hls_separate_audio_produces_two_tracks_that_need_muxing() {
    let m = master(LADDER);
    let sel = select_hls(&m, Quality::P720).unwrap();
    let video = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"v-init.mp4\"\n#EXTINF:4,\nv0.m4s\n#EXTINF:4,\nv1.m4s\n#EXT-X-ENDLIST\n",
    );
    let audio = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"a-init.mp4\"\n#EXTINF:4,\na0.m4s\n#EXTINF:4,\na1.m4s\n#EXT-X-ENDLIST\n",
    );
    let plan = plan_hls_selected(&sel, &video, Some(&audio)).unwrap();
    assert!(plan.needs_mux);
    assert!(!plan.needs_transcode);
    assert_eq!(plan.container_hint, ContainerHint::Fmp4);
    let kinds: Vec<_> = plan.tracks.iter().map(|t| t.kind).collect();
    assert_eq!(kinds, [TrackKind::Video, TrackKind::Audio]);
    assert_eq!(
        plan.tracks[1].init.as_ref().map(|r| r.url.as_str()),
        Some("https://media.example.com/v/a-init.mp4")
    );
    assert_eq!(plan.tracks[1].segments.len(), 2);

    assert!(matches!(
        plan_hls_selected(&sel, &video, None),
        Err(MediaError::MismatchedInput(_))
    ));
    let muxed = HlsSelection {
        audio: None,
        primary_kind: TrackKind::Muxed,
        ..sel
    };
    assert!(matches!(
        plan_hls_selected(&muxed, &video, Some(&audio)),
        Err(MediaError::MismatchedInput(_))
    ));
}

#[test]
fn hls_media_playlist_plan() {
    let m = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:9\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4,\ns9.ts\n#EXTINF:4,\n#EXT-X-BYTERANGE:10@20\ns10.ts\n#EXT-X-ENDLIST\n",
    );
    let plan: StreamPlan = plan_hls(&m, Quality::P720).unwrap();
    assert_eq!(plan.container_hint, ContainerHint::Ts);
    assert!(!plan.needs_mux);
    let t = &plan.tracks[0];
    assert_eq!(t.kind, TrackKind::Muxed);
    assert_eq!(t.init, None);
    assert_eq!(t.init_encryption, Encryption::None);
    assert_eq!(t.segments[1].byte_range, Some((20, 29)));
    let ivs: Vec<[u8; 16]> = t
        .encryption
        .iter()
        .map(|e| match e {
            Encryption::Aes128 { iv, .. } => *iv,
            Encryption::None => panic!("expected encryption"),
        })
        .collect();
    assert_eq!(ivs[0][15], 9);
    assert_eq!(ivs[1][15], 10);
    assert_eq!(
        plan_hls(&m, Quality::Audio),
        Err(MediaError::NoAudioOnlyTrack)
    );
}

#[test]
fn hls_changing_init_section_is_refused() {
    let m = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"i1.mp4\"\n#EXTINF:4,\na.m4s\n#EXT-X-MAP:URI=\"i2.mp4\"\n#EXTINF:4,\nb.m4s\n#EXT-X-ENDLIST\n",
    );
    assert!(matches!(
        plan_hls(&m, Quality::Best),
        Err(MediaError::Unsupported(_))
    ));
}

fn dash_ladder(extra_sets: &str) -> String {
    let rep = |id: &str, h: u32, bw: u64| {
        format!(
            r#"<Representation id="{id}" bandwidth="{bw}" height="{h}"><BaseURL>{id}.mp4</BaseURL></Representation>"#
        )
    };
    format!(
        r#"<MPD type="static" mediaPresentationDuration="PT10S"><Period>
          <AdaptationSet contentType="video" mimeType="video/mp4">{}{}{}{}{}</AdaptationSet>
          {extra_sets}
        </Period></MPD>"#,
        rep("v720", 720, 2_500_000),
        rep("v2160", 2160, 16_000_000),
        rep("v1080hi", 1080, 6_000_000),
        rep("v360", 360, 800_000),
        rep("v1080lo", 1080, 5_000_000),
    )
}

const DASH_AUDIO: &str = r#"<AdaptationSet contentType="audio" mimeType="audio/mp4">
    <Representation id="a64" bandwidth="64000"><BaseURL>a64.mp4</BaseURL></Representation>
    <Representation id="a128" bandwidth="128000"><BaseURL>a128.mp4</BaseURL></Representation>
    <Representation id="a96" bandwidth="96000"><BaseURL>a96.mp4</BaseURL></Representation>
  </AdaptationSet>"#;

fn dash_plan(xml: &str, q: Quality) -> Result<StreamPlan, MediaError> {
    let mpd = parse_mpd(
        &Url::parse("https://d.example.com/x/m.mpd").unwrap(),
        xml,
        &Limits::default(),
    )?;
    plan_dash(&mpd, q)
}

fn names(plan: &StreamPlan) -> Vec<String> {
    plan.tracks
        .iter()
        .map(|t| {
            t.segments[0]
                .url
                .path()
                .trim_start_matches("/x/")
                .to_owned()
        })
        .collect()
}

#[test]
fn dash_quality_selection_table() {
    let xml = dash_ladder(DASH_AUDIO);
    let cases = [
        (Quality::Best, "v2160.mp4"),
        (Quality::P2160, "v2160.mp4"),
        (Quality::P1440, "v1080hi.mp4"),
        (Quality::P1080, "v1080hi.mp4"),
        (Quality::P720, "v720.mp4"),
        (Quality::P480, "v360.mp4"),
        (Quality::P360, "v360.mp4"),
    ];
    for (q, expected) in cases {
        let plan = dash_plan(&xml, q).unwrap();
        assert_eq!(names(&plan), [expected, "a128.mp4"], "{q:?}");
        assert!(plan.needs_mux);
        assert!(!plan.needs_transcode);
        assert_eq!(plan.tracks[0].kind, TrackKind::Video);
        assert_eq!(plan.tracks[1].kind, TrackKind::Audio);
    }
}

#[test]
fn dash_falls_back_to_lowest_video() {
    let xml = r#"<MPD mediaPresentationDuration="PT1S"><Period><AdaptationSet mimeType="video/mp4">
        <Representation id="v1080" bandwidth="5" height="1080"><BaseURL>v1080.mp4</BaseURL></Representation>
        <Representation id="v720" bandwidth="3" height="720"><BaseURL>v720.mp4</BaseURL></Representation>
      </AdaptationSet></Period></MPD>"#;
    let plan = dash_plan(xml, Quality::P360).unwrap();
    assert_eq!(names(&plan), ["v720.mp4"]);
    assert!(!plan.needs_mux);
}

#[test]
fn dash_audio_mp3_and_missing_audio() {
    let xml = dash_ladder(DASH_AUDIO);
    let audio = dash_plan(&xml, Quality::Audio).unwrap();
    assert_eq!(names(&audio), ["a128.mp4"]);
    assert_eq!(audio.tracks[0].kind, TrackKind::Audio);
    assert!(!audio.needs_mux && !audio.needs_transcode);

    let mp3 = dash_plan(&xml, Quality::Mp3).unwrap();
    assert_eq!(names(&mp3), ["a128.mp4"]);
    assert!(mp3.needs_transcode);
    assert!(!mp3.needs_mux);

    let video_only = dash_ladder("");
    assert_eq!(
        dash_plan(&video_only, Quality::Audio),
        Err(MediaError::NoAudioOnlyTrack)
    );
    assert_eq!(
        dash_plan(&video_only, Quality::Mp3),
        Err(MediaError::NoAudioOnlyTrack)
    );
    let plan = dash_plan(&video_only, Quality::P1080).unwrap();
    assert_eq!(names(&plan), ["v1080hi.mp4"]);
    assert!(!plan.needs_mux);

    // An audio-only MPD still downloads for video qualities.
    let audio_only =
        format!(r#"<MPD mediaPresentationDuration="PT1S"><Period>{DASH_AUDIO}</Period></MPD>"#);
    let plan = dash_plan(&audio_only, Quality::Best).unwrap();
    assert_eq!(names(&plan), ["a128.mp4"]);

    let empty = r#"<MPD mediaPresentationDuration="PT1S"><Period/></MPD>"#;
    assert_eq!(dash_plan(empty, Quality::Best), Err(MediaError::NoTrack));
}

/// `EXT-X-DISCONTINUITY` marks where a new sequence starts, and the plan
/// carries the indices: one before the first segment changes nothing, and
/// a playlist without any is one continuous stream.
#[test]
fn hls_discontinuities_reach_the_plan() {
    let m = media("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\nc.ts\n#EXTINF:2,\nd.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\ne.ts\n#EXT-X-ENDLIST\n");
    assert_eq!(m.segments.iter().map(|s| s.discontinuity).collect::<Vec<_>>(), [false, false, true, false, true]);
    let plan = plan_hls(&m, Quality::Best).unwrap();
    assert_eq!(plan.tracks[0].discontinuities, [2, 4]);
    let plain = media("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXT-X-ENDLIST\n");
    assert!(plan_hls(&plain, Quality::Best).unwrap().tracks[0].discontinuities.is_empty());
}
