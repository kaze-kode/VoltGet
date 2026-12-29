// SPDX-License-Identifier: AGPL-3.0-only
//! Live DASH: reading dynamic MPDs at a given moment (`parse_mpd_live`),
//! choosing what to follow (`plan_dash_live`) and following it across
//! readings (`DashLiveTracker`). Every clock is injected; nothing here
//! touches a network.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use url::Url;
use voltget_media::dash::{parse_mpd, parse_mpd_live, LiveMpd};
use voltget_media::live::{CaptureEnd, DashLiveStep, DashLiveTracker, StartAt, TimeGap, MAX_RELOAD_WAIT, STALL_MIN};
use voltget_media::plan::{plan_dash_live, plan_dash_live_subtitles, SubtitleFormat};
use voltget_media::{ContainerHint, Limits, MediaError, Quality, TrackKind, TrackPreferences};

/// 2026-10-03T12:00:00Z, the timeline fixtures' availabilityStartTime.
const AST_TIMELINE: u64 = 1_791_028_800;
/// 2026-10-03T00:00:00Z, the `$Number$` fixtures' availabilityStartTime.
const AST_NUMBER: u64 = 1_790_985_600;

fn corpus(path: &str) -> String {
    let file: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "corpus", path].iter().collect();
    std::fs::read_to_string(file).unwrap()
}

fn base() -> Url {
    Url::parse("https://live.example.test/ch/manifest.mpd?tok=SECRET").unwrap()
}

fn at(epoch: u64, secs: f64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(epoch) + Duration::from_secs_f64(secs)
}

fn read_text(text: &str, now: SystemTime) -> Result<LiveMpd, MediaError> {
    parse_mpd_live(&base(), text, now, &Limits::default())
}

fn read(path: &str, now: SystemTime) -> LiveMpd {
    read_text(&corpus(path), now).unwrap_or_else(|e| panic!("{path}: {e:?}"))
}

fn numbers(live: &LiveMpd, id: &str) -> Vec<u64> {
    let (rep, _) = live.representation(id).unwrap();
    rep.segment_window(&Limits::default())
        .unwrap()
        .segments
        .iter()
        .map(|s| s.number)
        .collect()
}

fn times(step: &DashLiveStep) -> Vec<u64> {
    step.segments.iter().map(|s| s.time).collect()
}

fn step_numbers(step: &DashLiveStep) -> Vec<u64> {
    step.segments.iter().map(|s| s.number).collect()
}

#[test]
fn a_number_window_follows_the_wall_clock_and_the_time_shift_depth() {
    let path = "dash/live-dynamic-number.mpd";
    // 100 s in, 2 s segments, 30 s depth: segments ending at 70..100 s.
    let live = read(path, at(AST_NUMBER, 100.0));
    assert!(live.dynamic);
    assert_eq!(live.minimum_update_period, Some(Duration::from_secs(10)));
    assert_eq!(live.time_shift_buffer_depth, Some(Duration::from_secs(30)));
    assert_eq!(live.availability_start_time, Some(at(AST_NUMBER, 0.0)));
    assert_eq!(numbers(&live, "v"), (35..=50).collect::<Vec<_>>());
    let (rep, protected) = live.representation("v").unwrap();
    assert!(!protected);
    let window = rep.segment_window(&Limits::default()).unwrap();
    assert_eq!(window.timescale, 1);
    assert_eq!(window.segments.first().map(|s| s.time), Some(68));
    assert_eq!(
        window.segments.last().map(|s| s.resource.url.as_str()),
        Some("https://live.example.test/ch/50.m4s")
    );
    assert_eq!(
        window.init.as_ref().map(|i| i.url.as_str()),
        Some("https://live.example.test/ch/init.mp4")
    );
    // A segment is offered only once it is complete.
    assert_eq!(numbers(&read(path, at(AST_NUMBER, 101.9)), "v").last(), Some(&50));
    assert_eq!(numbers(&read(path, at(AST_NUMBER, 102.0)), "v").last(), Some(&51));
    assert_eq!(numbers(&read(path, at(AST_NUMBER, 2.0)), "v"), [1]);
    assert!(numbers(&read(path, at(AST_NUMBER, 1.0)), "v").is_empty());
    // Before the stream starts the window is empty, but it plans.
    let early = read(path, at(AST_NUMBER, 0.0) - Duration::from_secs(10));
    assert!(numbers(&early, "v").is_empty());
    let plan = plan_dash_live(&early, Quality::Best, &TrackPreferences::default()).unwrap();
    assert_eq!(plan.tracks.len(), 1);
    let mut t = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    let step = t.observe(&early).unwrap();
    assert!(step.segments.is_empty() && !step.finished);
}

#[test]
fn a_timeline_window_is_trimmed_to_the_depth_and_an_open_repeat_stops_at_now() {
    // Ten listed segments, a 10 s depth: the six newest stay, numbered as
    // the MPD numbers them.
    let text = corpus("dash/live-timeline-1.mpd").replace("PT20S", "PT10S");
    let live = read_text(&text, at(AST_TIMELINE, 120.0)).unwrap();
    assert_eq!(numbers(&live, "v720"), [5, 6, 7, 8, 9, 10]);
    let (rep, _) = live.representation("v720").unwrap();
    let window = rep.segment_window(&Limits::default()).unwrap();
    assert_eq!(
        window.segments.iter().map(|s| s.time).collect::<Vec<_>>(),
        [108_000, 110_000, 112_000, 114_000, 116_000, 118_000]
    );

    // An open r="-1" counts whole segments up to now: 11.5 s is five.
    let open = r#"<MPD type="dynamic" availabilityStartTime="2026-10-03T12:00:00Z" minimumUpdatePeriod="PT2S">
      <Period start="PT0S"><AdaptationSet mimeType="video/mp4">
        <SegmentTemplate timescale="1000" media="$Time$.m4s"><SegmentTimeline><S t="0" d="2000" r="-1"/></SegmentTimeline></SegmentTemplate>
        <Representation id="v" bandwidth="1" height="360"/>
      </AdaptationSet></Period></MPD>"#;
    let live = read_text(open, at(AST_TIMELINE, 11.5)).unwrap();
    let (rep, _) = live.representation("v").unwrap();
    let window = rep.segment_window(&Limits::default()).unwrap();
    assert_eq!(
        window.segments.iter().map(|s| s.time).collect::<Vec<_>>(),
        [0, 2000, 4000, 6000, 8000]
    );
}

#[test]
fn the_live_timeline_fixtures_capture_exactly_what_was_offered() {
    let r1 = read("dash/live-timeline-1.mpd", at(AST_TIMELINE, 120.0));
    let plan = plan_dash_live(&r1, Quality::Best, &TrackPreferences::default()).unwrap();
    let ids: Vec<(&str, TrackKind)> = plan
        .tracks
        .iter()
        .map(|t| (t.representation_id.as_str(), t.kind))
        .collect();
    assert_eq!(ids, [("v720", TrackKind::Video), ("a", TrackKind::Audio)]);
    assert!(plan.needs_mux && !plan.needs_transcode);
    assert_eq!(plan.container_hint, ContainerHint::Fmp4);

    let mut t = DashLiveTracker::new("v720", StartAt::Earliest, &Limits::default());
    let s1 = t.observe(&r1).unwrap();
    assert_eq!(times(&s1), (0..10).map(|k| 100_000 + k * 2000).collect::<Vec<_>>());
    assert_eq!(step_numbers(&s1), (1..=10).collect::<Vec<_>>());
    assert_eq!(s1.segments[0].resource.url.as_str(), "https://live.example.test/ch/v/v720/100000.m4s");
    assert_eq!(
        s1.segments[0].init.as_ref().map(|i| i.url.as_str()),
        Some("https://live.example.test/ch/v/v720/init.mp4")
    );
    assert!(s1.segments[0].new_init && !s1.segments[1].new_init);
    assert!(s1.segments.iter().all(|s| !s.discontinuity));
    assert_eq!(s1.reload_after, Duration::from_secs(2), "minimumUpdatePeriod");

    let s2 = t.observe(&read("dash/live-timeline-2.mpd", at(AST_TIMELINE, 124.0))).unwrap();
    assert_eq!(times(&s2), [120_000, 122_000]);
    assert!(!s2.segments[0].discontinuity && !s2.segments[0].new_init);

    // A stale copy of reading 1 brings nothing; a failed refresh is retried.
    let stale = t.observe(&read("dash/live-timeline-1.mpd", at(AST_TIMELINE, 125.0))).unwrap();
    assert!(stale.segments.is_empty() && !stale.finished);
    assert_eq!(stale.reload_after, Duration::from_secs(1), "half the update period");
    let failed = t.refresh_failed();
    assert!(!failed.finished);
    assert_eq!(failed.reload_after, Duration::from_secs(1));

    // After the outage: 124..130 s left the buffer unseen.
    let s3 = t.observe(&read("dash/live-timeline-3-gap.mpd", at(AST_TIMELINE, 150.0))).unwrap();
    assert_eq!(times(&s3), (0..10).map(|k| 130_000 + k * 2000).collect::<Vec<_>>());
    assert!(s3.segments[0].discontinuity);
    assert!(s3.segments[1..].iter().all(|s| !s.discontinuity));

    // The MPD turned static: the rest is taken and the capture ends.
    let s4 = t.observe(&read("dash/live-timeline-4-ended.mpd", at(AST_TIMELINE, 156.0))).unwrap();
    assert_eq!(times(&s4), [150_000, 152_000]);
    assert!(s4.finished);

    let r = t.record();
    assert_eq!(r.representation_id, "v720");
    assert_eq!(r.timescale, 1000);
    assert_eq!(r.segments, 24);
    assert_eq!(r.duration_secs, 48.0);
    assert_eq!(r.first_time, Some(100_000));
    assert_eq!(r.end_time, Some(154_000));
    assert_eq!(r.gaps, [TimeGap { start: 124_000, end: 130_000 }]);
    assert_eq!(r.missed_secs, 6.0);
    assert_eq!(r.discontinuities, 1);
    assert_eq!(r.restarts, 0);
    assert_eq!((r.reloads, r.idle_reloads, r.failed_reloads), (5, 1, 1));
    assert_eq!(r.end, Some(CaptureEnd::EndList));
    assert!(!r.is_contiguous());
    // Nothing more after the end.
    let after = t.observe(&read("dash/live-timeline-4-ended.mpd", at(AST_TIMELINE, 160.0))).unwrap();
    assert!(after.finished && after.segments.is_empty());
    assert_eq!(t.record().segments, 24);
}

#[test]
fn live_edge_starts_at_the_suggested_presentation_delay() {
    let live = read("dash/live-dynamic-timeline.mpd", at(AST_TIMELINE, 600.0));
    // 60 listed segments, a two-minute depth: all of them are in the window.
    let mut whole = DashLiveTracker::new("v", StartAt::Earliest, &Limits::default());
    assert_eq!(whole.observe(&live).unwrap().segments.len(), 60);
    // suggestedPresentationDelay is 6 s: the three newest 2 s segments.
    let mut edge = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    assert_eq!(times(&edge.observe(&live).unwrap()), [594_000, 596_000, 598_000]);
    // Without it, three of the longest segments.
    let mut number = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    let step = number.observe(&read("dash/live-dynamic-number.mpd", at(AST_NUMBER, 100.0))).unwrap();
    assert_eq!(step_numbers(&step), [48, 49, 50]);
    assert_eq!(step.reload_after, Duration::from_secs(10));
}

#[test]
fn an_outage_longer_than_the_window_is_a_time_gap_and_transient_failures_are_tolerated() {
    let path = "dash/live-dynamic-number.mpd";
    let mut t = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    assert_eq!(step_numbers(&t.observe(&read(path, at(AST_NUMBER, 100.0))).unwrap()), [48, 49, 50]);
    // Two failed refreshes back off and the capture continues.
    assert_eq!(t.refresh_failed().reload_after, Duration::from_secs(1));
    assert_eq!(t.refresh_failed().reload_after, Duration::from_secs(2));
    let step = t.observe(&read(path, at(AST_NUMBER, 104.0))).unwrap();
    assert_eq!(step_numbers(&step), [51, 52]);
    assert!(!step.segments[0].discontinuity);
    // A long outage: the window is now 85..=100.
    let step = t.observe(&read(path, at(AST_NUMBER, 200.0))).unwrap();
    assert_eq!(step_numbers(&step), (85..=100).collect::<Vec<_>>());
    assert!(step.segments[0].discontinuity);
    let r = t.record();
    assert_eq!(r.segments, 21);
    assert_eq!(r.duration_secs, 42.0);
    assert_eq!(r.gaps, [TimeGap { start: 104, end: 168 }]);
    assert_eq!(r.missed_secs, 64.0);
    assert_eq!((r.first_number, r.last_number), (Some(48), Some(100)));
    assert_eq!((r.first_time, r.end_time), (Some(94), Some(200)));
    assert_eq!(r.failed_reloads, 2);
    assert_eq!(r.end, None);
    // Stopping keeps everything and says so.
    assert_eq!(t.stop().end, Some(CaptureEnd::Stopped));
    assert!(t.is_finished());
    assert!(t.observe(&read(path, at(AST_NUMBER, 210.0))).unwrap().segments.is_empty());
    assert_eq!(t.record().segments, 21);
}

#[test]
fn persistent_refresh_failures_end_the_capture_once_the_stall_budget_is_spent() {
    let mut t = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    t.observe(&read("dash/live-dynamic-number.mpd", at(AST_NUMBER, 100.0))).unwrap();
    let mut waits = Vec::new();
    loop {
        let step = t.refresh_failed();
        if step.finished {
            break;
        }
        waits.push(step.reload_after.as_secs());
        assert!(waits.len() < 100, "never gave up");
    }
    // 1 + 2 + 4 + 8 + 16 = 31 s; the next 30 s wait passes the 60 s floor.
    assert_eq!(waits, [1, 2, 4, 8, 16]);
    let r = t.record();
    assert_eq!(r.end, Some(CaptureEnd::Failed));
    assert_eq!(r.failed_reloads, 6);
    assert_eq!(r.segments, 3, "what was captured stands");
}

#[test]
fn an_unchanging_reading_stalls_after_a_bounded_wait() {
    let live = read("dash/live-timeline-1.mpd", at(AST_TIMELINE, 120.0));
    let mut t = DashLiveTracker::new("a", StartAt::Earliest, &Limits::default());
    assert_eq!(t.observe(&live).unwrap().segments.len(), 10);
    let mut waited = Duration::ZERO;
    loop {
        let step = t.observe(&live).unwrap();
        if step.finished {
            break;
        }
        waited += step.reload_after;
        assert!(waited < Duration::from_secs(600), "never stalled");
    }
    assert_eq!(t.record().end, Some(CaptureEnd::Stalled));
    assert!(waited + Duration::from_secs(1) >= STALL_MIN, "{waited:?}");
    assert!(waited < STALL_MIN + Duration::from_secs(2), "{waited:?}");
}

#[test]
fn a_restarted_stream_is_followed_and_recorded() {
    let path = "dash/live-dynamic-number.mpd";
    let mut t = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    t.observe(&read(path, at(AST_NUMBER, 100.0))).unwrap();
    // The encoder restarted: a new availabilityStartTime, numbers from 1.
    let restarted = corpus(path).replace("2026-10-03T00:00:00Z", "2026-10-03T00:01:30Z");
    let step = t.observe(&read_text(&restarted, at(AST_NUMBER, 104.0)).unwrap()).unwrap();
    assert_eq!(step_numbers(&step), [1, 2, 3, 4, 5, 6, 7]);
    assert!(step.segments[0].discontinuity);
    let r = t.record();
    assert_eq!((r.restarts, r.discontinuities, r.segments), (1, 1, 10));
    assert_eq!(r.missed_secs, 0.0);
    assert!(!r.is_contiguous());
}

#[test]
fn an_ending_number_stream_finishes_with_its_last_segment() {
    let path = "dash/live-number-ending.mpd";
    let live = read(path, at(AST_NUMBER, 30.0));
    assert_eq!(live.period_duration, Some(Duration::from_secs(60)));
    assert_eq!(numbers(&live, "a"), [4, 5, 6, 7]);
    let plan = plan_dash_live(&live, Quality::Audio, &TrackPreferences::default()).unwrap();
    assert_eq!(plan.tracks.len(), 1);
    assert_eq!(plan.tracks[0].kind, TrackKind::Audio);
    let mut t = DashLiveTracker::new("a", StartAt::Earliest, &Limits::default());
    let step = t.observe(&live).unwrap();
    assert_eq!(step_numbers(&step), [4, 5, 6, 7]);
    assert_eq!(step.segments[0].resource.url.as_str(), "https://live.example.test/ch/a/00004.m4s");
    assert_eq!(step.reload_after, Duration::from_secs(4));
    assert!(!step.finished);
    // Read after the announced end: the last window, then done.
    let step = t.observe(&read(path, at(AST_NUMBER, 61.0))).unwrap();
    assert_eq!(step_numbers(&step), [12, 13, 14, 15]);
    assert!(step.finished);
    let r = t.record();
    assert_eq!(r.end, Some(CaptureEnd::EndList));
    assert_eq!((r.segments, r.duration_secs, r.missed_secs), (8, 32.0, 16.0));
    assert_eq!(r.gaps, [TimeGap { start: 7 * 192_000, end: 11 * 192_000 }]);
    assert_eq!(r.end_time, Some(60 * 48_000));
}

#[test]
fn drm_is_refused_when_planning_and_when_it_appears_mid_capture() {
    let drm = read("dash/live-drm-widevine.mpd", at(AST_NUMBER, 104.0));
    match plan_dash_live(&drm, Quality::Best, &TrackPreferences::default()) {
        Err(MediaError::Unsupported(m)) => assert!(m.contains("DRM-protected"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Following "v" in the clear, then the same representation turns protected.
    let mut t = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    t.observe(&read("dash/live-dynamic-number.mpd", at(AST_NUMBER, 100.0))).unwrap();
    match t.observe(&drm) {
        Err(MediaError::Unsupported(m)) => assert!(m.contains("DRM-protected"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(t.record().end, Some(CaptureEnd::Failed));
    assert_eq!(t.record().segments, 3);
    assert!(t.observe(&drm).unwrap().finished);
}

#[test]
fn limits_end_a_live_capture_with_what_fits() {
    let live = read("dash/live-timeline-1.mpd", at(AST_TIMELINE, 120.0));
    let few = Limits {
        max_segments_per_track: 5,
        ..Limits::default()
    };
    let mut t = DashLiveTracker::new("v720", StartAt::Earliest, &few);
    let step = t.observe(&live).unwrap();
    assert_eq!(step.segments.len(), 5);
    assert!(step.finished);
    assert_eq!(t.record().end, Some(CaptureEnd::LimitReached));

    let short = Limits {
        max_total_duration: Duration::from_secs(7),
        ..Limits::default()
    };
    let mut t = DashLiveTracker::new("v720", StartAt::Earliest, &short);
    let step = t.observe(&live).unwrap();
    assert_eq!(step.segments.len(), 3, "a fourth 2 s segment would pass 7 s");
    assert_eq!(t.record().end, Some(CaptureEnd::LimitReached));
}

#[test]
fn reload_pacing_follows_the_minimum_update_period_within_bounds() {
    let text = corpus("dash/live-dynamic-number.mpd");
    let pace = |text: &str| {
        let mut t = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
        let changed = t.observe(&read_text(text, at(AST_NUMBER, 100.0)).unwrap()).unwrap();
        let unchanged = t.observe(&read_text(text, at(AST_NUMBER, 100.5)).unwrap()).unwrap();
        (changed.reload_after, unchanged.reload_after)
    };
    let secs = Duration::from_secs;
    assert_eq!(pace(&text), (secs(10), secs(5)));
    // No update period, or zero: the segment duration paces the readings.
    let none = text.replace(r#" minimumUpdatePeriod="PT10S""#, "");
    assert_eq!(pace(&none), (secs(2), secs(1)));
    assert_eq!(pace(&text.replace("PT10S", "PT0S")), (secs(2), secs(1)));
    // A hostile hour-long period cannot park the capture.
    assert_eq!(pace(&text.replace("PT10S", "PT1H")), (MAX_RELOAD_WAIT, MAX_RELOAD_WAIT));
}

#[test]
fn live_subtitles_are_planned_and_followed() {
    let r1 = read("dash/live-timeline-1.mpd", at(AST_TIMELINE, 120.0));
    assert_eq!(
        plan_dash_live_subtitles(&r1, "en"),
        Some(("t-en".to_owned(), SubtitleFormat::Fmp4))
    );
    assert_eq!(plan_dash_live_subtitles(&r1, "de"), None);
    let mut t = DashLiveTracker::new("t-en", StartAt::Earliest, &Limits::default());
    assert_eq!(t.observe(&r1).unwrap().segments.len(), 10);
    let step = t.observe(&read("dash/live-timeline-2.mpd", at(AST_TIMELINE, 124.0))).unwrap();
    assert_eq!(
        step.segments.iter().map(|s| s.resource.url.as_str()).collect::<Vec<_>>(),
        [
            "https://live.example.test/ch/t/120000.m4s",
            "https://live.example.test/ch/t/122000.m4s"
        ]
    );
    // Track preferences reach live planning too.
    let low = plan_dash_live(&r1, Quality::P360, &TrackPreferences::default()).unwrap();
    assert_eq!(low.tracks[0].representation_id, "v360");
}

#[test]
fn hostile_and_unsupported_live_mpds_are_refused() {
    let now = at(AST_TIMELINE, 0.0);
    let class = |r: Result<LiveMpd, MediaError>| -> MediaError {
        let e = r.expect_err("must be refused");
        assert!(!e.to_string().contains("SECRET"), "{e}");
        e
    };
    // An open one-tick repeat since 2000: refused before allocation.
    let e = class(read_text(&corpus("hostile/dash-live-open-repeat.mpd"), now));
    assert!(matches!(e, MediaError::TooLarge(_)), "{e:?}");
    // $Number$ with a duration needs availabilityStartTime.
    let no_ast = corpus("dash/live-dynamic-number.mpd")
        .replace(r#" availabilityStartTime="2026-10-03T00:00:00Z""#, "");
    assert!(matches!(class(read_text(&no_ast, now)), MediaError::Malformed(_)));
    let bad_ast = corpus("dash/live-dynamic-number.mpd").replace("2026-10-03T00:00:00Z", "yesterday");
    assert!(matches!(class(read_text(&bad_ast, now)), MediaError::Malformed(_)));
    // Several periods in a live MPD.
    let two = corpus("dash/live-dynamic-number.mpd").replace("</Period>", "</Period><Period id=\"p1\"/>");
    match class(read_text(&two, now)) {
        MediaError::Unsupported(m) => assert!(m.contains("multi-period live MPD"), "{m}"),
        other => panic!("{other:?}"),
    }
    // A live representation without a SegmentTemplate cannot be followed.
    let base_only = r#"<MPD type="dynamic" availabilityStartTime="2026-10-03T12:00:00Z">
      <Period><AdaptationSet mimeType="video/mp4">
        <Representation id="v" bandwidth="1" height="360"><BaseURL>v.mp4</BaseURL></Representation>
      </AdaptationSet></Period></MPD>"#;
    let live = read_text(base_only, now).unwrap();
    match plan_dash_live(&live, Quality::Best, &TrackPreferences::default()) {
        Err(MediaError::Unsupported(m)) => assert!(m.contains("SegmentTemplate"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn static_mpds_read_by_the_live_reader_are_exactly_the_vod_reading() {
    let now = at(AST_TIMELINE, 0.0);
    for path in [
        "dash/vod-template-number.mpd",
        "dash/vod-template-timeline.mpd",
        "dash/vod-segment-base.mpd",
        "dash/vod-segment-list.mpd",
        "dash/vod-webm.mpd",
        "dash/vod-subtitles-mixed.mpd",
        "dash/vod-multi-period.mpd",
        "dash/drm-cenc-widevine-playready.mpd",
        "dash/drm-video-only.mpd",
        "dash/drm-clearkey.mpd",
        "dash/live-timeline-4-ended.mpd",
    ] {
        let text = corpus(path);
        let vod = parse_mpd(&base(), &text, &Limits::default());
        match (read_text(&text, now), vod) {
            (Ok(live), Ok(vod)) => {
                assert!(!live.dynamic, "{path}");
                assert_eq!(live.mpd, vod, "{path}");
            }
            (Err(a), Err(b)) => assert_eq!(a, b, "{path}"),
            (a, b) => panic!("{path}: {a:?} vs {b:?}"),
        }
    }
}

#[test]
fn a_resumed_capture_continues_after_its_position_and_a_new_clock_is_a_restart() {
    use voltget_media::live::DashPosition;
    let path = "dash/live-dynamic-number.mpd";
    let mut first = DashLiveTracker::new("v", StartAt::LiveEdge, &Limits::default());
    assert!(first.position().is_none());
    assert_eq!(step_numbers(&first.observe(&read(path, at(AST_NUMBER, 100.0))).unwrap()), [48, 49, 50]);
    let pos = first.position().unwrap();
    assert_eq!(pos, DashPosition { next_time: 100, timescale: 1, availability_start: Some(at(AST_NUMBER, 0.0)) });

    // Back soon: only what follows.
    let mut soon = DashLiveTracker::resume("v", pos, &Limits::default());
    assert_eq!(step_numbers(&soon.observe(&read(path, at(AST_NUMBER, 104.0))).unwrap()), [51, 52]);
    assert!(soon.record().is_contiguous());

    // Back late: what left the window is a time gap.
    let mut late = DashLiveTracker::resume("v", pos, &Limits::default());
    let step = late.observe(&read(path, at(AST_NUMBER, 200.0))).unwrap();
    assert_eq!(step_numbers(&step), (85..=100).collect::<Vec<_>>());
    assert_eq!(late.record().gaps, [TimeGap { start: 100, end: 168 }]);
    assert_eq!(late.record().missed_secs, 68.0);

    // The stream started again with another availability start: followed as a restart.
    let moved = DashPosition { availability_start: Some(at(AST_NUMBER, 0.0) - Duration::from_secs(60)), ..pos };
    let mut restarted = DashLiveTracker::resume("v", moved, &Limits::default());
    let step = restarted.observe(&read(path, at(AST_NUMBER, 100.0))).unwrap();
    assert!(!step.segments.is_empty());
    assert_eq!(restarted.record().restarts, 1);
}
