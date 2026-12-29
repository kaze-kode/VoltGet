// SPDX-License-Identifier: AGPL-3.0-only
//! The media corpus (`tests/corpus/`) as a classification matrix.
//!
//! Every fixture is probed and the answer compared with the row below: what
//! the manifest is, on demand or live, how it is protected, and what the
//! planner says. The rows are the contract the UI, the extension and the
//! media job read from: a change in any answer is a behaviour change and
//! must be deliberate.
//!
//! * `hls/` — multivariant and media playlists: languages and subtitles,
//!   byte ranges, fMP4, discontinuities, AES-128, DRM (FairPlay, Widevine,
//!   PlayReady, SAMPLE-AES), a live window across four reloads and a
//!   restart, EVENT, low-latency parts, EXT-X-GAP, WebVTT.
//! * `dash/` — SegmentTemplate with `$Number$` and with a SegmentTimeline,
//!   SegmentBase, SegmentList, multi-period, dynamic (live) MPDs, Common
//!   Encryption with Widevine/PlayReady, Clear Key, WebM.
//! * `hostile/` — local-file and script URLs, credentials, overflowing
//!   numbers, malformed attribute lists, entity expansion, XLink, billions of
//!   segments, deep nesting, an HTML page.

use std::path::PathBuf;
use std::time::Duration;

use url::Url;
use voltget_media::hls::{parse_playlist, MediaPlaylist, Playlist};
use voltget_media::live::{CaptureEnd, Gap, HlsLiveTracker, StartAt};
use voltget_media::probe::{probe, Format, KeySystem, Presentation, Protection, StreamReport, Verdict};
use voltget_media::{Limits, MediaError};

fn corpus(path: &str) -> String {
    let file: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "corpus", path].iter().collect();
    std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

fn base(path: &str) -> Url {
    Url::parse(&format!("https://media.example.test/corpus/{path}?token=SECRET")).unwrap()
}

fn report(path: &str) -> Result<StreamReport, MediaError> {
    probe(&base(path), &corpus(path), &Limits::default())
}

/// The class of an error, with what its message must contain.
#[derive(Debug, Clone, Copy)]
enum Class {
    Unsupported(&'static str),
    Malformed,
    TooLarge,
    UnsafeUrl(&'static str),
    NoTrack,
}

impl Class {
    fn check(self, e: &MediaError, path: &str) {
        let ok = match (self, e) {
            (Class::Unsupported(s), MediaError::Unsupported(m)) => m.contains(s),
            (Class::Malformed, MediaError::Malformed(_)) => true,
            (Class::TooLarge, MediaError::TooLarge(_)) => true,
            (Class::UnsafeUrl(r), MediaError::UnsafeUrl { reason, .. }) => *reason == r,
            (Class::NoTrack, MediaError::NoTrack) => true,
            _ => false,
        };
        assert!(ok, "{path}: expected {self:?}, got {e:?}");
        // No error ever carries the token from the manifest URL.
        assert!(!e.to_string().contains("SECRET"), "{path}: {e}");
    }
}

#[derive(Debug, Clone, Copy)]
enum Expect {
    Downloadable,
    NeedsMediaPlaylists,
    Refused(Class),
}

use Class::*;
use Expect::*;
use KeySystem::*;

fn clear() -> Protection {
    Protection::Clear
}

fn drm(systems: &[KeySystem]) -> Protection {
    Protection::Drm {
        systems: systems.to_vec(),
    }
}

/// `(fixture, format, presentation, protection, verdict)`.
fn rows() -> Vec<(&'static str, Format, Presentation, Protection, Expect)> {
    use Format::{Dash, HlsMaster, HlsMedia};
    use Presentation::{Event, Live, Unknown, Vod};
    let live = Refused(Unsupported("live stream"));
    vec![
        // HLS
        ("hls/master-av-languages-subtitles.m3u8", HlsMaster, Unknown, clear(), NeedsMediaPlaylists),
        ("hls/master-muxed-audio-only-variant.m3u8", HlsMaster, Unknown, clear(), NeedsMediaPlaylists),
        // The master parses; its media playlists will be refused.
        ("hls/master-session-key-fairplay.m3u8", HlsMaster, Unknown, drm(&[FairPlay]), NeedsMediaPlaylists),
        ("hls/media-vod-ts.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/media-vod-byterange.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/media-vod-fmp4.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/media-vod-discontinuity.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/media-vod-aes128.m3u8", HlsMedia, Vod, Protection::Aes128, Downloadable),
        ("hls/media-sample-aes-fairplay.m3u8", HlsMedia, Vod, drm(&[FairPlay]), Refused(Unsupported("SAMPLE-AES"))),
        ("hls/media-aes128-skd-uri.m3u8", HlsMedia, Vod, drm(&[FairPlay]), Refused(Unsupported("FairPlay"))),
        (
            "hls/media-cenc-widevine-playready.m3u8",
            HlsMedia,
            Vod,
            drm(&[Widevine, PlayReady]),
            Refused(Unsupported("SAMPLE-AES-CTR")),
        ),
        ("hls/media-sample-aes-identity.m3u8", HlsMedia, Vod, drm(&[SampleAes]), Refused(Unsupported("SAMPLE-AES"))),
        ("hls/media-live-1.m3u8", HlsMedia, Live, clear(), live),
        ("hls/media-live-2.m3u8", HlsMedia, Live, clear(), live),
        ("hls/media-live-3.m3u8", HlsMedia, Live, clear(), live),
        ("hls/media-live-4-ended.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/media-live-restarted.m3u8", HlsMedia, Live, clear(), live),
        ("hls/media-event.m3u8", HlsMedia, Event, clear(), live),
        ("hls/media-ll-hls.m3u8", HlsMedia, Live, clear(), live),
        // The gap segment is left out of the plan.
        ("hls/media-gap.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/media-gap-parts.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/media-gap-all.m3u8", HlsMedia, Vod, clear(), Refused(NoTrack)),
        ("hls/subtitles-webvtt.m3u8", HlsMedia, Vod, clear(), Downloadable),
        ("hls/subtitles-fmp4-wvtt.m3u8", HlsMedia, Vod, clear(), Downloadable),
        // DASH
        ("dash/vod-template-number.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/vod-template-timeline.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/vod-segment-base.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/vod-segment-list.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/vod-webm.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/vod-subtitles-mixed.mpd", Dash, Vod, clear(), Downloadable),
        // Multi-period MPDs are judged period by period (plan_dash_periods,
        // tests/periods.rs): joinable ones download, the rest are refused
        // naming why.
        ("dash/vod-multi-period.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/multi-period-av-starts.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/multi-period-codec-change.mpd", Dash, Vod, clear(), Refused(Unsupported("the video codec changes"))),
        ("dash/multi-period-track-change.mpd", Dash, Vod, clear(), Refused(Unsupported("the set of tracks changes"))),
        ("dash/multi-period-drm-break.mpd", Dash, Vod, drm(&[Widevine]), Refused(Unsupported("DRM-protected"))),
        ("dash/live-dynamic-timeline.mpd", Dash, Live, clear(), live),
        ("dash/live-dynamic-number.mpd", Dash, Live, clear(), live),
        // Live DASH readings: the one-shot planner still refuses them; they
        // are captured through parse_mpd_live and the DashLiveTracker
        // (tests/live_dash.rs). The last reading turned static.
        ("dash/live-timeline-1.mpd", Dash, Live, clear(), live),
        ("dash/live-timeline-2.mpd", Dash, Live, clear(), live),
        ("dash/live-timeline-3-gap.mpd", Dash, Live, clear(), live),
        ("dash/live-timeline-4-ended.mpd", Dash, Vod, clear(), Downloadable),
        ("dash/live-number-ending.mpd", Dash, Live, clear(), live),
        ("dash/live-drm-widevine.mpd", Dash, Live, drm(&[Widevine]), live),
        (
            "dash/drm-cenc-widevine-playready.mpd",
            Dash,
            Vod,
            drm(&[Widevine, PlayReady, CommonEncryption]),
            Refused(Unsupported("DRM-protected")),
        ),
        ("dash/drm-video-only.mpd", Dash, Vod, drm(&[Widevine]), Refused(Unsupported("DRM-protected"))),
        ("dash/drm-clearkey.mpd", Dash, Vod, drm(&[ClearKey]), Refused(Unsupported("DRM-protected"))),
        // Hostile, but readable enough to classify.
        ("hostile/hls-file-scheme-segment.m3u8", HlsMedia, Vod, clear(), Refused(UnsafeUrl("only http and https are allowed"))),
        ("hostile/hls-credentials-in-uri.m3u8", HlsMedia, Vod, clear(), Refused(UnsafeUrl("credentials in URL"))),
        (
            "hostile/hls-javascript-key.m3u8",
            HlsMedia,
            Vod,
            Protection::Aes128,
            Refused(UnsafeUrl("only http and https are allowed")),
        ),
        ("hostile/hls-nan-duration.m3u8", HlsMedia, Vod, clear(), Refused(Malformed)),
        ("hostile/hls-byterange-overflow.m3u8", HlsMedia, Vod, clear(), Refused(Malformed)),
        ("hostile/hls-sequence-overflow.m3u8", HlsMedia, Vod, clear(), Refused(Malformed)),
        ("hostile/hls-unterminated-quote.m3u8", HlsMaster, Unknown, clear(), Refused(Malformed)),
        ("hostile/hls-attribute-flood.m3u8", HlsMaster, Unknown, clear(), Refused(TooLarge)),
        ("hostile/hls-master-and-media-mixed.m3u8", HlsMaster, Unknown, clear(), Refused(Malformed)),
        ("hostile/dash-huge-repeat.mpd", Dash, Vod, clear(), Refused(TooLarge)),
        ("hostile/dash-billion-segments.mpd", Dash, Vod, clear(), Refused(TooLarge)),
        (
            "hostile/dash-unknown-template-identifier.mpd",
            Dash,
            Vod,
            clear(),
            Refused(Unsupported("SegmentTemplate identifier")),
        ),
        ("hostile/dash-overlapping-timeline.mpd", Dash, Vod, clear(), Refused(Malformed)),
        ("hostile/dash-file-base-url.mpd", Dash, Vod, clear(), Refused(UnsafeUrl("only http and https are allowed"))),
        ("hostile/dash-negative-duration.mpd", Dash, Vod, clear(), Refused(Malformed)),
        // Refused as live here; parse_mpd_live refuses it as too large.
        ("hostile/dash-live-open-repeat.mpd", Dash, Live, clear(), live),
    ]
}

#[test]
fn every_fixture_classifies_as_recorded() {
    let rows = rows();
    for (path, format, presentation, protection, expect) in &rows {
        let r = report(path).unwrap_or_else(|e| panic!("{path}: probe failed: {e:?}"));
        assert_eq!(r.format, *format, "{path}");
        assert_eq!(r.presentation, *presentation, "{path}");
        assert_eq!(r.protection, *protection, "{path}");
        match (expect, &r.verdict) {
            (Downloadable, Verdict::Downloadable) | (NeedsMediaPlaylists, Verdict::NeedsMediaPlaylists) => {}
            (Refused(class), Verdict::Refused(e)) => class.check(e, path),
            (want, got) => panic!("{path}: expected {want:?}, got {got:?}"),
        }
        // Live and event presentations always say how they are timed.
        let timed = matches!(r.presentation, Presentation::Live | Presentation::Event);
        assert_eq!(r.live.is_some(), timed, "{path}");
    }
    // Every fixture except the unreadable ones is in the table.
    let listed: Vec<&str> = rows.iter().map(|r| r.0).collect();
    for dir in ["hls", "dash", "hostile"] {
        let folder: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "corpus", dir].iter().collect();
        for entry in std::fs::read_dir(folder).unwrap() {
            let name = format!("{dir}/{}", entry.unwrap().file_name().to_string_lossy());
            assert!(
                listed.contains(&name.as_str()) || UNREADABLE.iter().any(|(p, _)| *p == name),
                "{name} is in the corpus but not in the matrix"
            );
        }
    }
}

/// Fixtures that cannot even be classified, and why.
const UNREADABLE: &[(&str, Class)] = &[
    ("hostile/html-landing-page.html", Class::Malformed),
    ("hostile/dash-doctype-entities.mpd", Class::Unsupported("DOCTYPE")),
    ("hostile/dash-xlink-period.mpd", Class::Unsupported("XLink")),
    ("hostile/dash-deep-nesting.mpd", Class::TooLarge),
];

#[test]
fn unreadable_fixtures_are_errors_not_reports() {
    for (path, class) in UNREADABLE {
        match report(path) {
            Err(e) => class.check(&e, path),
            Ok(r) => panic!("{path}: expected an error, got {r:?}"),
        }
    }
}

#[test]
fn inventories_name_tracks_languages_and_features() {
    let m = report("hls/master-av-languages-subtitles.m3u8").unwrap();
    let heights: Vec<_> = m.video.iter().map(|v| v.height).collect();
    assert_eq!(heights, [Some(360), Some(720), Some(1080)]);
    let audio: Vec<_> = m.audio.iter().map(|a| (a.language.as_deref(), a.default)).collect();
    assert_eq!(audio, [(Some("en"), true), (Some("de"), false)]);
    let subs: Vec<_> = m.subtitles.iter().map(|s| (s.language.as_deref(), s.forced)).collect();
    assert_eq!(subs, [(Some("en"), false), (Some("en"), true), (Some("fr-CA"), false)]);
    assert!(m.features.closed_captions && m.features.i_frame_playlists);

    let muxed = report("hls/master-muxed-audio-only-variant.m3u8").unwrap();
    assert_eq!(muxed.video.len(), 2, "the audio-only variant is not a video choice");

    let ts = report("hls/media-vod-ts.m3u8").unwrap();
    assert_eq!(ts.duration, Some(Duration::from_millis(20_500)));
    let fmp4 = report("hls/media-vod-fmp4.m3u8").unwrap();
    assert!(fmp4.features.fmp4 && fmp4.features.byte_ranges);
    assert!(report("hls/media-vod-byterange.m3u8").unwrap().features.byte_ranges);
    assert_eq!(report("hls/media-vod-discontinuity.m3u8").unwrap().features.discontinuities, 2);
    let ll = report("hls/media-ll-hls.m3u8").unwrap();
    assert!(ll.features.low_latency_parts && ll.features.program_date_time && ll.features.fmp4);
    assert_eq!(ll.live.unwrap().target_duration, Some(Duration::from_secs(4)));
    assert!(report("hls/media-gap.m3u8").unwrap().features.gaps);
    assert!(report("hls/media-gap-parts.m3u8").unwrap().features.gaps);

    let dash = report("dash/vod-template-number.mpd").unwrap();
    assert_eq!(dash.video.len(), 3);
    let langs: Vec<_> = dash.audio.iter().map(|a| a.language.as_deref()).collect();
    assert_eq!(langs, [Some("en"), Some("de")]);
    assert_eq!(dash.subtitles.len(), 1);
    assert_eq!(dash.duration, Some(Duration::from_secs(30)));
    assert!(dash.features.segment_template && dash.features.fmp4);
    assert!(report("dash/vod-template-timeline.mpd").unwrap().features.segment_timeline);
    assert!(report("dash/vod-segment-base.mpd").unwrap().features.segment_base);
    let list = report("dash/vod-segment-list.mpd").unwrap();
    assert!(list.features.segment_list && list.features.byte_ranges);
    assert_eq!(report("dash/vod-multi-period.mpd").unwrap().features.periods, 2);

    let live = report("dash/live-dynamic-timeline.mpd").unwrap();
    let timing = live.live.unwrap();
    assert_eq!(timing.minimum_update_period, Some(Duration::from_secs(2)));
    assert_eq!(timing.time_shift_buffer_depth, Some(Duration::from_secs(120)));
    assert!(timing.has_availability_start_time);
    assert_eq!(live.duration, None);
}

fn media(path: &str) -> MediaPlaylist {
    match parse_playlist(&base(path), &corpus(path), &Limits::default()) {
        Ok(Playlist::Media(m)) => m,
        other => panic!("{path}: {other:?}"),
    }
}

#[test]
fn the_live_window_fixtures_capture_exactly_what_was_offered() {
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    let names = |step: &voltget_media::live::LiveStep| -> Vec<(String, bool)> {
        step.segments
            .iter()
            .map(|s| {
                let path = s.segment.uri.path();
                (path.rsplit('/').next().unwrap_or("").to_owned(), s.discontinuity)
            })
            .collect()
    };

    let one = t.observe(&media("hls/media-live-1.m3u8"));
    assert_eq!(
        names(&one),
        [("live-100.ts", false), ("live-101.ts", false), ("live-102.ts", false), ("live-103.ts", false), ("live-104.ts", false)]
            .map(|(n, d)| (n.to_owned(), d))
    );
    assert!(!one.finished);
    assert_eq!(one.reload_after, Duration::from_secs(4));

    // The same window again: nothing new, reload sooner.
    let again = t.observe(&media("hls/media-live-1.m3u8"));
    assert!(again.segments.is_empty());
    assert_eq!(again.reload_after, Duration::from_secs(2));

    let two = t.observe(&media("hls/media-live-2.m3u8"));
    assert_eq!(names(&two), [("clip-105.ts", true), ("clip-106.ts", false)].map(|(n, d)| (n.to_owned(), d)));

    let three = t.observe(&media("hls/media-live-3.m3u8"));
    assert_eq!(
        names(&three),
        [("clip-109.ts", true), ("live-110.ts", true), ("live-111.ts", false)].map(|(n, d)| (n.to_owned(), d))
    );

    let four = t.observe(&media("hls/media-live-4-ended.m3u8"));
    assert_eq!(names(&four), [("live-112.ts", false)].map(|(n, d)| (n.to_owned(), d)));
    assert!(four.finished);

    let r = t.record();
    assert_eq!(r.end, Some(CaptureEnd::EndList));
    assert_eq!((r.first_sequence, r.last_sequence), (Some(100), Some(112)));
    assert_eq!(r.segments, 11);
    assert_eq!(r.gaps, [Gap { first_sequence: 107, last_sequence: 108 }]);
    assert_eq!(r.missed_segments, 2);
    assert_eq!(r.discontinuities, 3);
    assert_eq!(r.duration(), Duration::from_secs(42));
    assert!(!r.is_contiguous());
    assert_eq!(r.reloads, 5);
    assert_eq!(r.idle_reloads, 1);
}

#[test]
fn a_restarted_stream_is_followed_and_a_stale_copy_is_not() {
    let mut t = HlsLiveTracker::new(StartAt::LiveEdge, &Limits::default());
    // Live edge: the newest segments covering three target durations (12 s).
    let first = t.observe(&media("hls/media-live-1.m3u8"));
    let seqs: Vec<u64> = first.segments.iter().map(|s| s.segment.sequence).collect();
    assert_eq!(seqs, [102, 103, 104]);
    // An older copy of an earlier window (a lagging CDN edge): ignored.
    let mut stale = media("hls/media-live-1.m3u8");
    stale.segments.truncate(2);
    assert!(t.observe(&stale).segments.is_empty());
    assert_eq!(t.record().restarts, 0);
    // Lower numbers, names never seen: the encoder restarted.
    let restarted = t.observe(&media("hls/media-live-restarted.m3u8"));
    let got: Vec<(u64, bool)> = restarted.segments.iter().map(|s| (s.segment.sequence, s.discontinuity)).collect();
    assert_eq!(got, [(0, true), (1, false)]);
    assert_eq!(t.record().restarts, 1);
    assert!(!t.record().is_contiguous());
    assert_eq!(t.stop().end, Some(CaptureEnd::Stopped));
}
