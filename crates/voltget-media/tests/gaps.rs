// SPDX-License-Identifier: AGPL-3.0-only
//! `EXT-X-GAP` and `GAP=YES` parts: segments the server says are missing
//! are never fetched, in on-demand plans and in live captures.

use url::Url;
use voltget_media::hls::{iv_from_sequence, parse_playlist, MediaPlaylist, Playlist};
use voltget_media::live::{HlsLiveTracker, StartAt};
use voltget_media::plan::plan_hls;
use voltget_media::{Encryption, Limits, MediaError, Quality};

fn base() -> Url {
    Url::parse("https://media.example.test/v/index.m3u8").unwrap()
}

fn media(text: &str) -> MediaPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Media(m)) => m,
        other => panic!("{other:?}"),
    }
}

fn names(plan: &voltget_media::StreamPlan) -> Vec<&str> {
    plan.tracks[0]
        .segments
        .iter()
        .map(|r| r.url.path().rsplit('/').next().unwrap())
        .collect()
}

#[test]
fn gap_segments_are_left_out_and_keep_their_neighbours_ivs() {
    let m = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\"\n\
         #EXTINF:4,\na.ts\n#EXT-X-GAP\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n#EXT-X-ENDLIST\n",
    );
    let gaps: Vec<bool> = m.segments.iter().map(|s| s.gap).collect();
    assert_eq!(gaps, [false, true, false], "the tag marks only the next segment");
    let plan = plan_hls(&m, Quality::Best).unwrap();
    assert_eq!(names(&plan), ["a.ts", "c.ts"]);
    let ivs: Vec<[u8; 16]> = plan.tracks[0]
        .encryption
        .iter()
        .map(|e| match e {
            Encryption::Aes128 { iv, .. } => *iv,
            Encryption::None => panic!("encrypted"),
        })
        .collect();
    assert_eq!(ivs, [iv_from_sequence(10), iv_from_sequence(12)]);
    // A gap is not a discontinuity: the timestamps after it are where they are.
    assert!(plan.tracks[0].discontinuities.is_empty());
}

#[test]
fn a_discontinuity_in_front_of_a_gap_moves_to_the_next_kept_segment() {
    let m = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-GAP\n#EXTINF:4,\nad.ts\n\
         #EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n",
    );
    let plan = plan_hls(&m, Quality::Best).unwrap();
    assert_eq!(names(&plan), ["a.ts", "b.ts"]);
    assert_eq!(plan.tracks[0].discontinuities, [1]);

    // Leading gaps: the first kept segment starts the track, no boundary.
    let lead = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-GAP\n#EXTINF:4,\nx.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\ny.ts\n#EXT-X-ENDLIST\n",
    );
    let plan = plan_hls(&lead, Quality::Best).unwrap();
    assert_eq!(names(&plan), ["y.ts"]);
    assert!(plan.tracks[0].discontinuities.is_empty());
}

#[test]
fn a_playlist_of_gaps_has_no_track() {
    let m = media("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-GAP\n#EXTINF:4,\na.ts\n#EXT-X-GAP\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n");
    assert_eq!(plan_hls(&m, Quality::Best), Err(MediaError::NoTrack));
}

#[test]
fn a_missing_part_makes_its_parent_segment_a_gap() {
    let m = media(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PART-INF:PART-TARGET=1.0\n\
         #EXT-X-PART:DURATION=2.0,URI=\"s0.p0.ts\"\n#EXT-X-PART:DURATION=2.0,URI=\"s0.p1.ts\"\n#EXTINF:4,\ns0.ts\n\
         #EXT-X-PART:DURATION=2.0,URI=\"s1.p0.ts\",GAP=YES\n#EXT-X-PART:DURATION=2.0,URI=\"s1.p1.ts\"\n#EXTINF:4,\ns1.ts\n\
         #EXT-X-PART:DURATION=2.0,URI=\"s2.p0.ts\"\n#EXTINF:4,\ns2.ts\n\
         #EXT-X-PART:DURATION=1.0,URI=\"s3.p0.ts\",GAP=YES\n",
    );
    let gaps: Vec<bool> = m.segments.iter().map(|s| s.gap).collect();
    // The trailing gap part belongs to a segment not listed yet: no effect.
    assert_eq!(gaps, [false, true, false]);
    // An unreadable part list is ignored, as the tag was before.
    let odd = media("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PART:GAP=\"YES\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n");
    assert!(!odd.segments[0].gap);
}

#[test]
fn a_live_capture_passes_over_gaps_and_records_them() {
    let window = |first: u64, gap_at: Option<u64>| {
        let mut t = format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        for n in first..first + 3 {
            if Some(n) == gap_at {
                t.push_str("#EXT-X-GAP\n");
            }
            t.push_str(&format!("#EXTINF:2,\ns{n}.ts\n"));
        }
        media(&t)
    };
    let mut t = HlsLiveTracker::new(StartAt::Earliest, &Limits::default());
    let seqs = |s: voltget_media::live::LiveStep| s.segments.iter().map(|x| x.segment.sequence).collect::<Vec<_>>();
    assert_eq!(seqs(t.observe(&window(0, Some(1)))), [0, 2]);
    // The gap segment is not offered again once the server fills it in.
    assert_eq!(seqs(t.observe(&window(1, None))), [3]);
    let r = t.record();
    assert_eq!(r.gap_segments, 1);
    assert_eq!(r.segments, 3);
    assert_eq!(r.missed_segments, 0, "a declared gap is not a missed reload");
    assert_eq!(r.discontinuities, 0);
}
