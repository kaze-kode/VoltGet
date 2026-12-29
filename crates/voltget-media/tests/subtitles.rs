// SPDX-License-Identifier: AGPL-3.0-only
//! Subtitle plans: the planner lists what to fetch for a subtitle track;
//! fetching and keeping it is the media job's.

use std::path::PathBuf;

use url::Url;
use voltget_media::dash::parse_mpd;
use voltget_media::hls::{parse_playlist, MediaPlaylist, Playlist};
use voltget_media::plan::{plan_dash, plan_dash_subtitles, plan_hls_subtitles, SubtitleFormat};
use voltget_media::{Encryption, Limits, MediaError, Quality};

fn base() -> Url {
    Url::parse("https://media.example.test/show/manifest?token=SECRET").unwrap()
}

fn corpus(path: &str) -> String {
    let file: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "corpus", path].iter().collect();
    std::fs::read_to_string(file).unwrap()
}

fn media(text: &str) -> MediaPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Media(m)) => m,
        other => panic!("{other:?}"),
    }
}

fn paths(rs: &[voltget_media::Resource]) -> Vec<&str> {
    rs.iter().map(|r| r.url.path().trim_start_matches("/show/")).collect()
}

#[test]
fn hls_webvtt_and_fmp4_subtitle_playlists_plan() {
    let vtt = plan_hls_subtitles(&media(&corpus("hls/subtitles-webvtt.m3u8")), Some("en")).unwrap();
    assert_eq!(vtt.format, SubtitleFormat::WebVtt);
    assert_eq!(vtt.language.as_deref(), Some("en"));
    assert_eq!(vtt.init, None);
    assert_eq!(paths(&vtt.segments), ["en-0.vtt", "en-1.vtt"]);
    assert_eq!(vtt.encryption, [Encryption::None, Encryption::None]);

    let fmp4 = plan_hls_subtitles(&media(&corpus("hls/subtitles-fmp4-wvtt.m3u8")), None).unwrap();
    assert_eq!(fmp4.format, SubtitleFormat::Fmp4);
    assert_eq!(fmp4.init.as_ref().map(|r| r.url.path().trim_start_matches("/show/")), Some("subs/init.mp4"));
    assert_eq!(paths(&fmp4.segments), ["subs/0.m4s", "subs/1.m4s"]);
}

#[test]
fn hls_subtitle_playlists_follow_the_video_rules() {
    let live = media("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.vtt\n");
    assert_eq!(plan_hls_subtitles(&live, None), Err(MediaError::Unsupported("live stream".into())));
    let gap = media("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.vtt\n#EXT-X-GAP\n#EXTINF:6,\nb.vtt\n#EXTINF:6,\nc.vtt\n#EXT-X-ENDLIST\n");
    assert_eq!(paths(&plan_hls_subtitles(&gap, None).unwrap().segments), ["a.vtt", "c.vtt"]);
    let aes = media("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:6,\na.vtt\n#EXT-X-ENDLIST\n");
    assert!(matches!(plan_hls_subtitles(&aes, None).unwrap().encryption[0], Encryption::Aes128 { .. }));
}

#[test]
fn dash_text_sets_are_read_leniently_and_planned_by_language() {
    let mpd = parse_mpd(&base(), &corpus("dash/vod-subtitles-mixed.mpd"), &Limits::default()).unwrap();
    // The two unusable text sets are left out; the video plans as before.
    let langs: Vec<_> = mpd.text_sets.iter().map(|s| s.language.as_deref()).collect();
    assert_eq!(langs, [Some("en"), Some("de"), Some("fr-CA")]);
    assert_eq!(plan_dash(&mpd, Quality::Best).unwrap().tracks.len(), 1);

    let en = plan_dash_subtitles(&mpd, "en").unwrap().unwrap();
    assert_eq!((en.format, en.init.is_none()), (SubtitleFormat::WebVtt, true));
    assert_eq!(paths(&en.segments), ["subs/en.vtt"]);

    let de = plan_dash_subtitles(&mpd, "de-DE").unwrap().unwrap();
    assert_eq!(de.format, SubtitleFormat::Fmp4);
    assert_eq!(de.init.as_ref().map(|r| r.url.path().trim_start_matches("/show/")), Some("subs/de/init.mp4"));
    assert_eq!(paths(&de.segments), ["subs/de/1.m4s", "subs/de/2.m4s"]);

    let fr = plan_dash_subtitles(&mpd, "fr").unwrap().unwrap();
    assert_eq!((fr.format, fr.language.as_deref()), (SubtitleFormat::Ttml, Some("fr-CA")));

    assert_eq!(plan_dash_subtitles(&mpd, "it").unwrap(), None, "unreadable set left out");
    assert_eq!(plan_dash_subtitles(&mpd, "es").unwrap(), None, "local URL left out");
    assert_eq!(plan_dash_subtitles(&mpd, "ja").unwrap(), None);
}

#[test]
fn protected_or_broken_text_never_fails_the_video() {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period>
      <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><BaseURL>v.mp4</BaseURL></Representation></AdaptationSet>
      <AdaptationSet contentType="text" lang="en"><ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011"/><Representation id="t" bandwidth="1"><BaseURL>t.vtt</BaseURL></Representation></AdaptationSet>
      <AdaptationSet contentType="text" lang="de"><SegmentTemplate media="$Bogus$.vtt" duration="1"/><Representation id="t2" bandwidth="1"/></AdaptationSet>
    </Period></MPD>"#;
    let mpd = parse_mpd(&base(), xml, &Limits::default()).unwrap();
    assert!(mpd.text_sets.is_empty());
    assert!(plan_dash(&mpd, Quality::Best).is_ok());
    assert_eq!(plan_dash_subtitles(&mpd, "en").unwrap(), None);
}
