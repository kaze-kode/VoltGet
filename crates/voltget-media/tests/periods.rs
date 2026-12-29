// SPDX-License-Identifier: AGPL-3.0-only
//! Multi-period DASH (on demand): every period planned in order, refused
//! where a stream copy could not join them.

use std::path::PathBuf;
use std::time::Duration;

use url::Url;
use voltget_media::dash::{parse_mpd, parse_mpd_periods, Period, MAX_PERIODS};
use voltget_media::plan::{plan_dash, plan_dash_periods, plan_dash_with};
use voltget_media::{ContainerHint, Limits, MediaError, Quality, TrackKind, TrackPreferences};

fn base() -> Url {
    Url::parse("https://vod.example.test/show/manifest.mpd?token=SECRET").unwrap()
}

fn corpus(name: &str) -> String {
    let file: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "corpus", "dash", name].iter().collect();
    std::fs::read_to_string(file).unwrap()
}

fn periods(xml: &str) -> Vec<Period> {
    parse_mpd_periods(&base(), xml, &Limits::default()).unwrap_or_else(|e| panic!("{e:?}"))
}

fn files(plan: &voltget_media::StreamPlan, track: usize) -> Vec<String> {
    let t = &plan.tracks[track];
    t.init
        .iter()
        .chain(t.segments.iter())
        .map(|r| r.url.path().trim_start_matches("/show/").to_owned())
        .collect()
}

#[test]
fn periods_given_by_start_times_plan_in_order() {
    let p = periods(&corpus("multi-period-av-starts.mpd"));
    let ids: Vec<_> = p.iter().map(|p| p.id.as_deref()).collect();
    assert_eq!(ids, [Some("part1"), Some("break"), Some("part2")]);
    let timing: Vec<_> = p.iter().map(|p| (p.start, p.duration)).collect();
    assert_eq!(
        timing,
        [
            (Duration::ZERO, Some(Duration::from_secs(10))),
            (Duration::from_secs(10), Some(Duration::from_secs(5))),
            (Duration::from_secs(15), Some(Duration::from_secs(15))),
        ]
    );
    let plan = plan_dash_periods(&p, Quality::Best, &TrackPreferences::default()).unwrap();
    assert_eq!(plan.periods.len(), 3);
    assert!(plan.needs_mux);
    assert_eq!(plan.container_hint, ContainerHint::Fmp4);
    for period in &plan.periods {
        let kinds: Vec<_> = period.tracks.iter().map(|t| t.kind).collect();
        assert_eq!(kinds, [TrackKind::Video, TrackKind::Audio]);
    }
    // Each period keeps its own initialization section and numbering;
    // avc3/avc1 and AAC profiles are the same codec families.
    assert_eq!(files(&plan.periods[0], 0), ["p1/v-init.mp4", "p1/v-1.m4s", "p1/v-2.m4s"]);
    assert_eq!(files(&plan.periods[1], 0), ["ad/v-init.mp4", "ad/v-1.m4s"]);
    assert_eq!(files(&plan.periods[2], 0), ["p1/v-init.mp4", "p1/v-3.m4s", "p1/v-4.m4s", "p1/v-5.m4s"]);
    assert_eq!(files(&plan.periods[2], 1), ["p1/a-init.mp4", "p1/a-3.m4s", "p1/a-4.m4s", "p1/a-5.m4s"]);

    // The two-period corpus fixture (an absolute BaseURL in the break) too.
    let two = plan_dash_periods(&periods(&corpus("vod-multi-period.mpd")), Quality::Best, &TrackPreferences::default()).unwrap();
    assert_eq!(two.periods.len(), 2);
    assert_eq!(two.periods[0].tracks[0].segments[0].url.as_str(), "https://ads.example.test/clip/1.m4s");
}

/// The job downloads one plan: every period becomes a discontinuity
/// sequence of each track, opened by its own initialization section, with
/// no shared one (a joiner would put it before every sequence).
#[test]
fn joined_periods_are_one_plan_with_a_sequence_per_period() {
    let plan = plan_dash_periods(&periods(&corpus("multi-period-av-starts.mpd")), Quality::Best, &TrackPreferences::default())
        .unwrap()
        .joined();
    assert!(plan.needs_mux);
    assert_eq!(plan.container_hint, ContainerHint::Fmp4);
    let kinds: Vec<_> = plan.tracks.iter().map(|t| t.kind).collect();
    assert_eq!(kinds, [TrackKind::Video, TrackKind::Audio]);
    let video = &plan.tracks[0];
    assert_eq!(video.init, None);
    assert_eq!(
        files(&plan, 0),
        ["p1/v-init.mp4", "p1/v-1.m4s", "p1/v-2.m4s", "ad/v-init.mp4", "ad/v-1.m4s", "p1/v-init.mp4", "p1/v-3.m4s", "p1/v-4.m4s", "p1/v-5.m4s"]
    );
    assert_eq!(video.discontinuities, [3, 5]);
    assert_eq!(video.encryption.len(), video.segments.len());
    assert_eq!(plan.tracks[1].discontinuities, [3, 5]);
    assert_eq!(files(&plan, 1)[3], "ad/a-init.mp4");

    // One period: exactly the single-period plan.
    let xml = corpus("vod-template-number.mpd");
    let one = plan_dash_periods(&periods(&xml), Quality::Best, &TrackPreferences::default()).unwrap().joined();
    let mpd = parse_mpd(&base(), &xml, &Limits::default()).unwrap();
    assert_eq!(one, plan_dash(&mpd, Quality::Best).unwrap());
}

#[test]
fn unjoinable_periods_are_refused_naming_them() {
    let refused = |name: &str| match plan_dash_periods(&periods(&corpus(name)), Quality::Best, &TrackPreferences::default()) {
        Err(MediaError::Unsupported(m)) => m,
        other => panic!("{name}: {other:?}"),
    };
    assert_eq!(refused("multi-period-codec-change.mpd"), "periods 1 and 2 cannot be joined: the video codec changes");
    assert_eq!(refused("multi-period-track-change.mpd"), "periods 1 and 2 cannot be joined: the set of tracks changes");
    assert_eq!(refused("multi-period-drm-break.mpd"), "DRM-protected");
    // Audio only: the missing audio in period 2 leaves nothing to download there.
    let audio = plan_dash_periods(&periods(&corpus("multi-period-track-change.mpd")), Quality::Audio, &TrackPreferences::default());
    assert_eq!(audio, Err(MediaError::NoAudioOnlyTrack));

    let webm_then_mp4 = r#"<MPD type="static" mediaPresentationDuration="PT4S">
        <Period duration="PT2S"><AdaptationSet mimeType="video/webm"><Representation id="a" bandwidth="1"><BaseURL>a.webm</BaseURL></Representation></AdaptationSet></Period>
        <Period duration="PT2S"><AdaptationSet mimeType="video/mp4"><Representation id="b" bandwidth="1"><BaseURL>b.mp4</BaseURL></Representation></AdaptationSet></Period>
      </MPD>"#;
    assert_eq!(
        plan_dash_periods(&periods(webm_then_mp4), Quality::Best, &TrackPreferences::default()),
        Err(MediaError::Unsupported("periods 1 and 2 cannot be joined: the container changes".into()))
    );
}

#[test]
fn one_period_plans_exactly_as_the_single_period_entry_point() {
    for name in ["vod-template-number.mpd", "vod-template-timeline.mpd", "vod-segment-base.mpd", "vod-segment-list.mpd", "vod-webm.mpd"] {
        let xml = corpus(name);
        let single = parse_mpd(&base(), &xml, &Limits::default()).unwrap();
        let p = periods(&xml);
        assert_eq!(p.len(), 1, "{name}");
        assert_eq!(p[0].mpd, single, "{name}");
        for q in [Quality::Best, Quality::P360, Quality::Audio] {
            let joined = plan_dash_periods(&p, q, &TrackPreferences::default());
            let plain = plan_dash(&single, q);
            assert_eq!(joined.as_ref().map(|j| j.periods.clone()), plain.as_ref().map(|p| vec![p.clone()]), "{name} {q:?}");
            assert_eq!(plain, plan_dash_with(&single, q, &TrackPreferences::default()));
        }
    }
    // The single-period entry point still refuses several periods.
    assert!(matches!(
        parse_mpd(&base(), &corpus("multi-period-av-starts.mpd"), &Limits::default()),
        Err(MediaError::Unsupported(m)) if m.contains("multi-period")
    ));
}

#[test]
fn hostile_period_layouts_are_bounded() {
    let parse = |xml: &str| parse_mpd_periods(&base(), xml, &Limits::default());
    let overlap = r#"<MPD type="static"><Period start="PT10S"/><Period start="PT5S"/></MPD>"#;
    assert!(matches!(parse(overlap), Err(MediaError::Malformed(_))));
    let dynamic = r#"<MPD type="dynamic"><Period/><Period/></MPD>"#;
    assert_eq!(parse(dynamic), Err(MediaError::Unsupported("live stream".into())));
    assert!(matches!(parse("<MPD type=\"static\"/>"), Err(MediaError::Malformed(_))));
    let many = format!(r#"<MPD type="static">{}</MPD>"#, r#"<Period duration="PT1S"/>"#.repeat(MAX_PERIODS + 1));
    assert!(matches!(parse(&many), Err(MediaError::TooLarge(_))));
    // Durations add up against the presentation limit.
    let long = format!(r#"<MPD type="static">{}</MPD>"#, r#"<Period duration="PT20H"/>"#.repeat(2));
    assert!(matches!(parse(&long), Err(MediaError::TooLarge(_))));
    // Segments add up against the per-track limit across periods.
    let limits = Limits { max_segments_per_track: 5, ..Limits::default() };
    let p = parse_mpd_periods(&base(), &corpus("multi-period-av-starts.mpd"), &limits).unwrap();
    assert!(matches!(
        plan_dash_periods(&p, Quality::Best, &TrackPreferences::default()),
        Err(MediaError::TooLarge(_))
    ));
}
