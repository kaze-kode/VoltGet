// SPDX-License-Identifier: AGPL-3.0-only
//! Audio language and subtitle choices, and the HLS tags they rest on:
//! subtitle renditions, playlist type, discontinuity sequence numbers, and
//! a FairPlay key behind an AES-128 tag.

use url::Url;
use voltget_media::dash::parse_mpd;
use voltget_media::hls::{parse_playlist, MasterPlaylist, MediaPlaylist, Playlist, PlaylistType};
use voltget_media::plan::{plan_dash, plan_dash_with, select_hls, select_hls_with};
use voltget_media::{Limits, MediaError, Quality, TrackPreferences};

fn base() -> Url {
    Url::parse("https://media.example.test/show/master.m3u8?sig=SECRET").unwrap()
}

fn master(text: &str) -> MasterPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Master(m)) => m,
        other => panic!("{other:?}"),
    }
}

fn media(text: &str) -> MediaPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Media(m)) => m,
        other => panic!("{other:?}"),
    }
}

fn prefs(audio: Option<&str>, subs: Option<&str>) -> TrackPreferences {
    TrackPreferences {
        audio_language: audio.map(str::to_owned),
        subtitle_language: subs.map(str::to_owned),
        video: None,
    }
}

fn file(u: &Url) -> &str {
    u.path().trim_start_matches("/show/")
}

const MASTER: &str = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="a/en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Portugues (BR)",LANGUAGE="pt-BR",URI="a/pt-br.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Portugues",LANGUAGE="pt",URI="a/pt.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Deutsch",LANGUAGE="de",URI="a/de.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="English (forced)",LANGUAGE="en",FORCED=YES,URI="s/en-forced.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="English",LANGUAGE="en",URI="s/en.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="Espanol",LANGUAGE="es-419",URI="s/es.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="No URI",LANGUAGE="it"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="Local",LANGUAGE="fr",URI="file:///C:/subs.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS="avc1.4d401e,mp4a.40.2",AUDIO="a",SUBTITLES="s"
v360.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2",AUDIO="a",SUBTITLES="s"
v1080.m3u8
"#;

#[test]
fn subtitle_renditions_are_recorded_leniently() {
    let m = master(MASTER);
    let subs: Vec<_> = m
        .subtitle_renditions
        .iter()
        .map(|s| (s.language.as_deref(), s.forced, file(&s.uri)))
        .collect();
    // The one without a URI and the local one are left out, not fatal.
    assert_eq!(
        subs,
        [
            (Some("en"), true, "s/en-forced.m3u8"),
            (Some("en"), false, "s/en.m3u8"),
            (Some("es-419"), false, "s/es.m3u8"),
        ]
    );
    assert_eq!(m.variants[0].subtitle_group.as_deref(), Some("s"));
    assert_eq!(m.audio_renditions.len(), 4, "subtitles are not audio");
}

#[test]
fn no_preference_chooses_exactly_as_before() {
    let m = master(MASTER);
    for q in [Quality::Best, Quality::P360, Quality::Audio, Quality::Mp3] {
        let plain = select_hls(&m, q).unwrap();
        let with = select_hls_with(&m, q, &TrackPreferences::default()).unwrap();
        assert_eq!(plain, with, "{q:?}");
        assert_eq!(plain.subtitles, None);
    }
    let best = select_hls(&m, Quality::Best).unwrap();
    assert_eq!(file(&best.primary), "v1080.m3u8");
    assert_eq!(best.audio.as_ref().map(file), Some("a/en.m3u8"));
    assert_eq!(best.audio_language.as_deref(), Some("en"));
}

#[test]
fn audio_language_prefers_an_exact_tag_then_the_primary_subtag() {
    let m = master(MASTER);
    let pick = |lang: &str, q: Quality| {
        let s = select_hls_with(&m, q, &prefs(Some(lang), None)).unwrap();
        let audio = if q.is_audio_only() { s.primary } else { s.audio.unwrap() };
        file(&audio).to_owned()
    };
    assert_eq!(pick("de", Quality::Best), "a/de.m3u8");
    assert_eq!(pick("DE", Quality::Best), "a/de.m3u8", "tags compare without case");
    assert_eq!(pick("pt-BR", Quality::Best), "a/pt-br.m3u8");
    assert_eq!(pick("pt", Quality::Best), "a/pt.m3u8", "exact beats primary subtag");
    assert_eq!(pick("pt-PT", Quality::Best), "a/pt-br.m3u8", "same primary subtag, first in order");
    assert_eq!(pick("de", Quality::Audio), "a/de.m3u8");
    assert_eq!(pick("de", Quality::Mp3), "a/de.m3u8");
    // A language nobody offers falls back to the default track.
    assert_eq!(pick("ja", Quality::Best), "a/en.m3u8");
    assert_eq!(pick("", Quality::Best), "a/en.m3u8");
}

#[test]
fn subtitles_are_chosen_by_language_preferring_full_over_forced() {
    let m = master(MASTER);
    let subs = |lang: &str| {
        select_hls_with(&m, Quality::Best, &prefs(None, Some(lang)))
            .unwrap()
            .subtitles
            .map(|u| file(&u).to_owned())
    };
    assert_eq!(subs("en").as_deref(), Some("s/en.m3u8"));
    assert_eq!(subs("es").as_deref(), Some("s/es.m3u8"));
    assert_eq!(subs("it"), None, "listed without a URI");
    assert_eq!(subs("fr"), None, "refused by the URL policy");
    assert_eq!(subs("ja"), None);
}

#[test]
fn dash_audio_language_preference_falls_back_to_the_best_audio() {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period>
      <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1000" height="720"><BaseURL>v.mp4</BaseURL></Representation></AdaptationSet>
      <AdaptationSet mimeType="audio/mp4" lang="en"><Representation id="en" bandwidth="128000"><BaseURL>en.mp4</BaseURL></Representation></AdaptationSet>
      <AdaptationSet mimeType="audio/mp4" lang="fr-CA"><Representation id="fr-lo" bandwidth="64000"><BaseURL>fr-lo.mp4</BaseURL></Representation><Representation id="fr-hi" bandwidth="96000"><BaseURL>fr-hi.mp4</BaseURL></Representation></AdaptationSet>
    </Period></MPD>"#;
    let mpd = parse_mpd(&base(), xml, &Limits::default()).unwrap();
    let audio_file = |p: &voltget_media::StreamPlan| p.tracks.last().unwrap().segments[0].url.path().rsplit('/').next().unwrap().to_owned();
    assert_eq!(audio_file(&plan_dash(&mpd, Quality::Best).unwrap()), "en.mp4");
    assert_eq!(
        plan_dash(&mpd, Quality::Best).unwrap(),
        plan_dash_with(&mpd, Quality::Best, &TrackPreferences::default()).unwrap()
    );
    assert_eq!(audio_file(&plan_dash_with(&mpd, Quality::Best, &prefs(Some("fr"), None)).unwrap()), "fr-hi.mp4");
    assert_eq!(audio_file(&plan_dash_with(&mpd, Quality::Audio, &prefs(Some("fr-ca"), None)).unwrap()), "fr-hi.mp4");
    assert_eq!(audio_file(&plan_dash_with(&mpd, Quality::Best, &prefs(Some("ja"), None)).unwrap()), "en.mp4");
}

#[test]
fn playlist_type_and_discontinuity_sequence_numbers() {
    let m = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-MEDIA-SEQUENCE:40\n#EXT-X-DISCONTINUITY-SEQUENCE:3\n\
         #EXT-X-DISCONTINUITY\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\nc.ts\n",
    );
    assert_eq!(m.playlist_type, Some(PlaylistType::Event));
    assert_eq!(m.discontinuity_sequence, 3);
    let numbers: Vec<_> = m.segments.iter().map(|s| (s.discontinuity, s.discontinuity_sequence)).collect();
    // The tag before the first segment counts for the number (RFC 8216
    // 6.2.2) but not as a boundary inside this playlist; a doubled tag is
    // one boundary.
    assert_eq!(numbers, [(false, 4), (false, 4), (true, 5)]);

    assert_eq!(media("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n").playlist_type, Some(PlaylistType::Vod));
    assert_eq!(media("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:SOMETHING\n").playlist_type, None);
    let late = parse_playlist(
        &base(),
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na.ts\n#EXT-X-DISCONTINUITY-SEQUENCE:2\n",
        &Limits::default(),
    );
    assert!(matches!(late, Err(MediaError::Malformed(_))), "{late:?}");
}

#[test]
fn a_fairplay_key_behind_an_aes128_tag_is_refused_as_drm_before_any_fetch() {
    for uri in ["skd://key.example.test/asset", "SKD://x", " skd:abc"] {
        let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"{uri}\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n");
        let e = parse_playlist(&base(), &text, &Limits::default()).unwrap_err();
        assert!(matches!(&e, MediaError::Unsupported(m) if m.contains("FairPlay")), "{uri}: {e:?}");
        assert!(e.is_drm(), "{uri}");
    }
}
