// SPDX-License-Identifier: AGPL-3.0-only
//! The live HLS tracker on synthetic windows: limits, stalls, starts,
//! initialization changes and rotating tokens.

use std::time::Duration;

use url::Url;
use voltget_media::hls::{parse_playlist, MediaPlaylist, Playlist};
use voltget_media::live::{CaptureEnd, HlsLiveTracker, StartAt, MAX_RELOAD_WAIT, STALL_MIN};
use voltget_media::Limits;

fn base() -> Url {
    Url::parse("https://live.example.test/channel/index.m3u8").unwrap()
}

fn parse(text: &str) -> MediaPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Media(m)) => m,
        other => panic!("{other:?}"),
    }
}

/// A live window of `count` segments of `secs` seconds from `first`.
fn window(first: u64, count: u64, target: u64, secs: f64, extra: &str) -> MediaPlaylist {
    let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:{first}\n{extra}");
    for n in first..first + count {
        text.push_str(&format!("#EXTINF:{secs},\ns{n}.ts?tok={first}\n"));
    }
    parse(&text)
}

fn seqs(step: &voltget_media::live::LiveStep) -> Vec<u64> {
    step.segments.iter().map(|s| s.segment.sequence).collect()
}

#[test]
fn rotating_tokens_do_not_make_old_segments_new() {
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    assert_eq!(seqs(&t.observe(&window(10, 3, 2, 2.0, ""))), [10, 11, 12]);
    // Same segments, fresh tokens, one more at the end.
    assert_eq!(seqs(&t.observe(&window(11, 3, 2, 2.0, ""))), [13]);
    assert_eq!(t.record().segments, 4);
    assert!(t.record().is_contiguous());
}

#[test]
fn live_edge_start_falls_back_to_the_whole_window_when_it_is_short() {
    let mut t = HlsLiveTracker::new(StartAt::LiveEdge, &Limits::default());
    // Two segments of 4 s cannot cover three 6 s target durations.
    assert_eq!(seqs(&t.observe(&window(0, 2, 6, 4.0, ""))), [0, 1]);
    // An event playlist captured from its start.
    let mut e = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    let event = window(0, 5, 2, 2.0, "#EXT-X-PLAYLIST-TYPE:EVENT\n");
    assert_eq!(seqs(&e.observe(&event)), [0, 1, 2, 3, 4]);
}

#[test]
fn an_ended_playlist_on_first_sight_is_taken_whole_and_finishes() {
    let mut t = HlsLiveTracker::new(StartAt::LiveEdge, &Limits::default());
    let mut vod = window(0, 6, 2, 2.0, "");
    vod.end_list = true;
    let step = t.observe(&vod);
    assert_eq!(seqs(&step), [0, 1, 2, 3, 4, 5]);
    assert!(step.finished);
    assert_eq!(t.record().end, Some(CaptureEnd::EndList));
    // Nothing more after the end, whatever comes.
    let after = t.observe(&window(6, 2, 2, 2.0, ""));
    assert!(after.finished && after.segments.is_empty());
    assert_eq!(t.record().segments, 6);
}

#[test]
fn duration_and_segment_limits_end_the_capture_with_what_fits() {
    let limits = Limits {
        max_total_duration: Duration::from_secs(10),
        ..Limits::default()
    };
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &limits);
    let step = t.observe(&window(0, 4, 4, 4.0, ""));
    assert_eq!(seqs(&step), [0, 1], "a third 4 s segment would pass 10 s");
    assert!(step.finished);
    assert_eq!(t.record().end, Some(CaptureEnd::LimitReached));

    let limits = Limits {
        max_segments_per_track: 3,
        ..Limits::default()
    };
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &limits);
    assert_eq!(seqs(&t.observe(&window(0, 2, 2, 2.0, ""))), [0, 1]);
    let step = t.observe(&window(1, 3, 2, 2.0, ""));
    assert_eq!(seqs(&step), [2]);
    assert!(step.finished);
    assert_eq!(t.record().end, Some(CaptureEnd::LimitReached));
}

#[test]
fn a_playlist_that_stops_changing_stalls_after_a_bounded_wait() {
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    let w = window(0, 3, 2, 2.0, "");
    t.observe(&w);
    let mut waited = Duration::ZERO;
    let mut reloads = 0;
    loop {
        let step = t.observe(&w);
        reloads += 1;
        if step.finished {
            break;
        }
        assert_eq!(step.reload_after, Duration::from_secs(1), "half the target duration");
        waited += step.reload_after;
        assert!(reloads < 1000, "never stalled");
    }
    assert_eq!(t.record().end, Some(CaptureEnd::Stalled));
    // Six 2 s target durations is less than the floor, so the floor holds.
    assert!(waited + Duration::from_secs(1) >= STALL_MIN, "{waited:?}");
    assert!(waited < STALL_MIN + Duration::from_secs(2), "{waited:?}");

    // New segments reset the stall clock.
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    t.observe(&window(0, 3, 2, 2.0, ""));
    for _ in 0..50 {
        assert!(!t.observe(&window(0, 3, 2, 2.0, "")).finished);
    }
    assert!(!t.observe(&window(1, 3, 2, 2.0, "")).finished);
    for _ in 0..50 {
        assert!(!t.observe(&window(1, 3, 2, 2.0, "")).finished);
    }
}

#[test]
fn hostile_target_durations_cannot_park_or_spin_a_capture() {
    let huge = parse(&format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:{}\n#EXTINF:1,\na.ts\n",
        u64::MAX
    ));
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    assert_eq!(t.observe(&huge).reload_after, MAX_RELOAD_WAIT);
    // And never stalls on an arithmetic overflow either.
    assert_eq!(t.observe(&huge).reload_after, MAX_RELOAD_WAIT);

    let zero = parse("#EXTM3U\n#EXT-X-TARGETDURATION:0\n#EXTINF:0.1,\na.ts\n");
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    assert!(t.observe(&zero).reload_after >= Duration::from_millis(500));
}

#[test]
fn a_changed_initialization_section_is_flagged_once() {
    let text = |first: u64, init: &str| {
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-MAP:URI=\"{init}?tok={first}\"\n#EXTINF:2,\nf{first}.m4s\n#EXTINF:2,\nf{}.m4s\n",
            first + 1
        )
    };
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    let one = t.observe(&parse(&text(0, "init-a.mp4")));
    let flags: Vec<bool> = one.segments.iter().map(|s| s.new_init).collect();
    assert_eq!(flags, [true, false], "the first init is new; a rotating token is not");
    let two = t.observe(&parse(&text(1, "init-a.mp4")));
    assert_eq!(two.segments.iter().map(|s| s.new_init).collect::<Vec<_>>(), [false]);
    // Sequence 3 is the first taken under init-b.
    let three = t.observe(&parse(&text(2, "init-b.mp4")));
    assert_eq!(three.segments.iter().map(|s| s.new_init).collect::<Vec<_>>(), [true]);
    let four = t.observe(&parse(&text(3, "init-b.mp4")));
    assert_eq!(four.segments.iter().map(|s| s.new_init).collect::<Vec<_>>(), [false]);
}

#[test]
fn stop_and_fail_keep_what_was_captured() {
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    t.observe(&window(5, 2, 2, 2.0, ""));
    let r = t.stop().clone();
    assert_eq!(r.end, Some(CaptureEnd::Stopped));
    assert_eq!((r.first_sequence, r.last_sequence, r.segments), (Some(5), Some(6), 2));
    // The first reason stands.
    assert_eq!(t.fail().end, Some(CaptureEnd::Stopped));
    assert!(t.is_finished());
    assert!(t.observe(&window(7, 2, 2, 2.0, "")).segments.is_empty());

    let mut f = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    assert_eq!(f.fail().end, Some(CaptureEnd::Failed));
    assert_eq!(f.record().segments, 0);
}

#[test]
fn an_empty_live_window_waits_without_starting() {
    let mut t = HlsLiveTracker::new(StartAt::LiveEdge, &Limits::default());
    let empty = parse("#EXTM3U\n#EXT-X-TARGETDURATION:4\n");
    let step = t.observe(&empty);
    assert!(step.segments.is_empty() && !step.finished);
    assert_eq!(step.reload_after, Duration::from_secs(2));
    assert_eq!(seqs(&t.observe(&window(0, 1, 4, 4.0, ""))), [0]);
    assert_eq!(t.record().first_sequence, Some(0));
}

#[test]
fn failed_reloads_back_off_the_capture_continues_and_persistent_failure_ends_it() {
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    assert_eq!(seqs(&t.observe(&window(0, 3, 2, 2.0, ""))), [0, 1, 2]);
    // Two failed reloads: one second, then two.
    let first = t.reload_failed();
    assert!(!first.finished && first.segments.is_empty());
    assert_eq!(first.reload_after, Duration::from_secs(1));
    assert_eq!(t.reload_failed().reload_after, Duration::from_secs(2));
    // The next good reload: 3 and 4 left meanwhile and are a recorded gap.
    let step = t.observe(&window(5, 3, 2, 2.0, ""));
    assert_eq!(seqs(&step), [5, 6, 7]);
    assert!(step.segments[0].discontinuity);
    let r = t.record();
    assert_eq!(r.failed_reloads, 2);
    assert_eq!(r.missed_segments, 2);
    assert_eq!(r.end, None);

    // Failing for good: 1 + 2 + 4 + 8 + 16 s, then the 60 s floor is passed.
    let mut waits = Vec::new();
    loop {
        let step = t.reload_failed();
        if step.finished {
            break;
        }
        waits.push(step.reload_after.as_secs());
        assert!(waits.len() < 100, "never gave up");
    }
    assert_eq!(waits, [1, 2, 4, 8, 16]);
    assert_eq!(t.record().end, Some(CaptureEnd::Failed));
    assert_eq!(t.record().failed_reloads, 8);
    assert_eq!(t.record().segments, 6, "what was captured stands");
    assert!(t.reload_failed().finished);
}

#[test]
fn a_resumed_capture_continues_after_its_position_and_records_what_it_missed() {
    let mut first = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    assert_eq!(seqs(&first.observe(&window(10, 3, 2, 2.0, ""))), [10, 11, 12]);
    let at = first.position().expect("a position once something was taken");
    assert_eq!(at.next_sequence, 13);
    assert!(HlsLiveTracker::new(StartAt::Earliest, &Limits::default()).position().is_none());

    // Back soon: the window still holds 11..14; only 13 and 14 are new.
    let mut soon = HlsLiveTracker::resume(at, &Limits::default());
    assert_eq!(seqs(&soon.observe(&window(11, 4, 2, 2.0, ""))), [13, 14]);
    assert!(soon.record().is_contiguous());

    // Back late: 13..19 left the window unseen, a gap, never invented.
    let mut late = HlsLiveTracker::resume(at, &Limits::default());
    assert_eq!(seqs(&late.observe(&window(20, 2, 2, 2.0, ""))), [20, 21]);
    assert_eq!(late.record().missed_segments, 7);
    assert_eq!(late.record().gaps.first().map(|g| (g.first_sequence, g.last_sequence)), Some((13, 19)));

    // The stream ended meanwhile: what is left after the position, then the end.
    let mut ended = HlsLiveTracker::resume(at, &Limits::default());
    let mut vod = window(10, 6, 2, 2.0, "");
    vod.end_list = true;
    let step = ended.observe(&vod);
    assert_eq!(seqs(&step), [13, 14, 15]);
    assert!(step.finished);
    assert_eq!(ended.record().end, Some(CaptureEnd::EndList));
}

#[test]
fn a_live_segment_names_what_to_fetch_and_how_to_decrypt_it() {
    use voltget_media::plan::hls_live_fetch;
    use voltget_media::Encryption;
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\"\n#EXTINF:2,\ns7.m4s?tok=a\n";
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    let step = t.observe(&parse(text));
    let fetch = hls_live_fetch(&step.segments[0].segment).unwrap();
    assert_eq!(fetch.segment.0.url.as_str(), "https://live.example.test/channel/s7.m4s?tok=a");
    match &fetch.segment.1 {
        Encryption::Aes128 { key_uri, iv } => {
            assert_eq!(key_uri.as_str(), "https://live.example.test/channel/k.bin");
            // No IV given: the media sequence number is the IV (RFC 8216 5.2).
            assert_eq!(iv[15], 7);
        }
        other => panic!("{other:?}"),
    }
    let (init, enc) = fetch.init.expect("its initialization section");
    assert_eq!(init.url.as_str(), "https://live.example.test/channel/init.mp4");
    assert_eq!(enc, Encryption::None, "the map came before the key");
}
