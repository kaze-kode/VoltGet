// SPDX-License-Identifier: AGPL-3.0-only
//! The person's exact choice of a quality is that quality or an error:
//! never another one in its place (audit finding VC-09).

use url::Url;
use voltget_media::dash::{parse_mpd, parse_mpd_periods};
use voltget_media::hls::{parse_playlist, MasterPlaylist, Playlist};
use voltget_media::plan::{plan_dash_periods, plan_dash_with, select_hls_with, variant_mark, TrackPreferences, VideoPick};
use voltget_media::{Limits, MediaError, Quality};

fn master(body: &str) -> MasterPlaylist {
    let base = Url::parse("https://cdn.example/v/master.m3u8").unwrap();
    match parse_playlist(&base, &format!("#EXTM3U\n{body}"), &Limits::default()).unwrap() {
        Playlist::Master(m) => m,
        _ => panic!("a master"),
    }
}

fn want(pick: VideoPick) -> TrackPreferences {
    TrackPreferences { video: Some(pick), ..Default::default() }
}

fn hls(m: &MasterPlaylist, i: usize) -> VideoPick {
    let v = &m.variants[i];
    VideoPick { id: None, height: v.height(), bandwidth: v.bandwidth, codecs: Some(v.codecs.join(",")), mark: Some(variant_mark(v)) }
}

const A: &str = "#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"\n";
const B: &str = "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\n";

#[test]
fn a_quality_that_is_gone_is_an_error_and_never_another_one() {
    let before = master(&format!("{A}hi.m3u8?t=1\n{B}lo.m3u8?t=1\n"));
    let pick = hls(&before, 0);
    let again = master(&format!("{B}lo.m3u8?t=2\n{A}hi.m3u8?t=2\n"));
    assert_eq!(select_hls_with(&again, Quality::Best, &want(pick.clone())).unwrap().primary.path(), "/v/hi.m3u8", "found again under a new token and place");
    let gone = master(&format!("{B}lo.m3u8\n"));
    assert_eq!(select_hls_with(&gone, Quality::Best, &want(pick)), Err(MediaError::ChoiceGone));
}

#[test]
fn entries_with_the_same_numbers_are_told_apart_or_refused() {
    let m = master(&format!("{A}camera-1/hi.m3u8?t=1\n{A}camera-2/hi.m3u8?t=1\n"));
    let again = master(&format!("{A}camera-1/hi.m3u8?t=2\n{A}camera-2/hi.m3u8?t=2\n"));
    for (i, path) in [(0, "/v/camera-1/hi.m3u8"), (1, "/v/camera-2/hi.m3u8")] {
        assert_eq!(select_hls_with(&again, Quality::Best, &want(hls(&m, i))).unwrap().primary.path(), path);
    }
    // Without a mark (an older choice), or with one of neither: not guessed.
    let old = VideoPick { mark: None, ..hls(&m, 0) };
    assert_eq!(select_hls_with(&again, Quality::Best, &want(old)), Err(MediaError::ChoiceGone));
    let moved = master(&format!("{A}x/hi.m3u8\n{A}y/hi.m3u8\n"));
    assert_eq!(select_hls_with(&moved, Quality::Best, &want(hls(&m, 0))), Err(MediaError::ChoiceGone));
    // One listed twice is one.
    let twice = master(&format!("{A}hi.m3u8\n{A}hi.m3u8\n"));
    assert!(select_hls_with(&twice, Quality::Best, &want(VideoPick { mark: None, ..hls(&twice, 0) })).is_ok());
}

fn period(id: &str, reps: &[(&str, u32, u64)]) -> String {
    let reps: String = reps.iter().map(|(id, h, b)| format!("<Representation id=\"{id}\" height=\"{h}\" bandwidth=\"{b}\" codecs=\"avc1.640028\"/>")).collect();
    format!("<Period id=\"{id}\" duration=\"PT8S\"><AdaptationSet contentType=\"video\" mimeType=\"video/mp4\"><SegmentTemplate initialization=\"{id}/$RepresentationID$/i.mp4\" media=\"{id}/$RepresentationID$/$Number$.m4s\" duration=\"4\" startNumber=\"1\"/>{reps}</AdaptationSet></Period>")
}

fn mpd(periods: &[String]) -> String {
    format!("<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\" mediaPresentationDuration=\"PT{}S\">{}</MPD>", 8 * periods.len(), periods.concat())
}

fn dash(id: &str, h: u32, b: u64) -> TrackPreferences {
    want(VideoPick { id: Some(id.into()), height: Some(h), bandwidth: b, codecs: Some("avc1.640028".into()), mark: None })
}

#[test]
fn a_dash_id_that_now_means_another_quality_is_not_the_choice() {
    let base = Url::parse("https://cdn.example/d/x.mpd").unwrap();
    let m = parse_mpd(&base, &mpd(&[period("p", &[("1", 1080, 5_000_000), ("2", 360, 800_000)])]), &Limits::default()).unwrap();
    assert!(plan_dash_with(&m, Quality::Best, &dash("2", 360, 800_000)).is_ok());
    assert_eq!(plan_dash_with(&m, Quality::Best, &dash("1", 720, 2_500_000)), Err(MediaError::ChoiceGone));
    assert_eq!(plan_dash_with(&m, Quality::Best, &dash("9", 1080, 5_000_000)), Err(MediaError::ChoiceGone));
    // A choice saved by an earlier VoltGet has the id alone.
    assert!(plan_dash_with(&m, Quality::Best, &want(VideoPick { id: Some("1".into()), ..Default::default() })).is_ok());
}

#[test]
fn later_periods_keep_the_chosen_height_under_other_ids() {
    let base = Url::parse("https://cdn.example/d/x.mpd").unwrap();
    let film = period("film", &[("f1080", 1080, 5_000_000), ("f360", 360, 800_000)]);
    let ad = period("ad", &[("a1080", 1080, 4_000_000), ("a360", 360, 700_000)]);
    let p = parse_mpd_periods(&base, &mpd(&[film.clone(), ad]), &Limits::default()).unwrap();
    let plan = plan_dash_periods(&p, Quality::Best, &dash("f360", 360, 800_000)).unwrap();
    assert!(plan.periods[1].tracks[0].segments[0].url.path().contains("/a360/"), "the ad in the chosen height, not the best one");
    let small_ad = period("ad", &[("a240", 240, 300_000)]);
    let p = parse_mpd_periods(&base, &mpd(&[film, small_ad]), &Limits::default()).unwrap();
    assert_eq!(plan_dash_periods(&p, Quality::Best, &dash("f360", 360, 800_000)).unwrap_err(), MediaError::ChoiceGone);
}
