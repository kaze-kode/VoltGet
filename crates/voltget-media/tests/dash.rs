// SPDX-License-Identifier: AGPL-3.0-only
//! DASH MPD parsing and segment expansion, with inline fixtures.

use voltget_media::dash::{parse_mpd, ContentKind, Mpd};
use voltget_media::plan::plan_dash;
use voltget_media::{ContainerHint, Limits, MediaError, Quality, Resource, StreamPlan, TrackKind};
use url::Url;

fn base() -> Url {
    Url::parse("https://vod.example.com/titles/42/manifest.mpd?token=SECRET").unwrap()
}

fn parse(xml: &str) -> Result<Mpd, MediaError> {
    parse_mpd(&base(), xml, &Limits::default())
}

fn plan(xml: &str, q: Quality) -> StreamPlan {
    let mpd = parse(xml).unwrap_or_else(|e| panic!("parse failed: {e}"));
    plan_dash(&mpd, q).unwrap_or_else(|e| panic!("plan failed: {e}"))
}

fn urls(resources: &[Resource]) -> Vec<&str> {
    resources.iter().map(|r| r.url.as_str()).collect()
}

/// A static single-period MPD around `sets`.
fn mpd(attrs: &str, sets: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" {attrs}>
  <Period id="p0">
    {sets}
  </Period>
</MPD>"#
    )
}

#[test]
fn segment_template_number_with_width_and_duration_count() {
    let xml = mpd(
        r#"mediaPresentationDuration="PT0H0M30.5S""#,
        r#"<AdaptationSet contentType="video" mimeType="video/mp4">
             <SegmentTemplate timescale="1000" duration="4000" startNumber="5"
                 media="$RepresentationID$/seg-$Number%05d$.m4s" initialization="$RepresentationID$/init-$Bandwidth$.mp4"/>
             <Representation id="v720" bandwidth="2500000" width="1280" height="720" codecs="avc1.64001f"/>
           </AdaptationSet>"#,
    );
    let mpd = parse(&xml).unwrap();
    assert_eq!(
        mpd.media_presentation_duration,
        Some(std::time::Duration::from_millis(30_500))
    );
    let rep = &mpd.adaptation_sets[0].representations[0];
    // ceil(30.5 s / 4 s) = 8 segments, numbered 5..=12.
    assert_eq!(rep.segment_count(), 8);
    assert_eq!((rep.width, rep.height), (Some(1280), Some(720)));
    assert_eq!(rep.codecs.as_deref(), Some("avc1.64001f"));

    let plan = plan_dash(&mpd, Quality::Best).unwrap();
    assert_eq!(plan.tracks.len(), 1);
    assert!(!plan.needs_mux);
    assert_eq!(plan.container_hint, ContainerHint::Fmp4);
    let track = &plan.tracks[0];
    assert_eq!(track.kind, TrackKind::Video);
    assert_eq!(
        track.init.as_ref().map(|r| r.url.as_str()),
        Some("https://vod.example.com/titles/42/v720/init-2500000.mp4")
    );
    let segs = urls(&track.segments);
    assert_eq!(segs.len(), 8);
    assert_eq!(
        segs[0],
        "https://vod.example.com/titles/42/v720/seg-00005.m4s"
    );
    assert_eq!(
        segs[1],
        "https://vod.example.com/titles/42/v720/seg-00006.m4s"
    );
    assert_eq!(
        segs[7],
        "https://vod.example.com/titles/42/v720/seg-00012.m4s"
    );
    assert_eq!(track.encryption.len(), 8);
}

#[test]
fn exact_multiple_duration_does_not_add_a_segment() {
    let xml = mpd(
        r#"mediaPresentationDuration="PT12S""#,
        r#"<AdaptationSet mimeType="video/mp4">
             <SegmentTemplate duration="4" media="s$Number$.m4s"/>
             <Representation id="v" bandwidth="1"/>
           </AdaptationSet>"#,
    );
    let p = plan(&xml, Quality::Best);
    assert_eq!(
        urls(&p.tracks[0].segments),
        [
            "https://vod.example.com/titles/42/s1.m4s",
            "https://vod.example.com/titles/42/s2.m4s",
            "https://vod.example.com/titles/42/s3.m4s"
        ]
    );
}

#[test]
fn segment_timeline_with_repeats() {
    let xml = mpd(
        r#"mediaPresentationDuration="PT7S""#,
        r#"<AdaptationSet contentType="audio" mimeType="audio/mp4">
             <SegmentTemplate timescale="1000" startNumber="0" media="a/$Time$-$Number$.m4s" initialization="a/init.mp4">
               <SegmentTimeline>
                 <S t="0" d="2000" r="2"/>
                 <S d="1000"/>
               </SegmentTimeline>
             </SegmentTemplate>
             <Representation id="a1" bandwidth="128000"/>
           </AdaptationSet>"#,
    );
    let p = plan(&xml, Quality::Audio);
    let t = &p.tracks[0];
    assert_eq!(t.kind, TrackKind::Audio);
    assert_eq!(
        urls(&t.segments),
        [
            "https://vod.example.com/titles/42/a/0-0.m4s",
            "https://vod.example.com/titles/42/a/2000-1.m4s",
            "https://vod.example.com/titles/42/a/4000-2.m4s",
            "https://vod.example.com/titles/42/a/6000-3.m4s",
        ]
    );
}

#[test]
fn segment_timeline_r_minus_one_runs_to_period_end_or_next_t() {
    let to_end = mpd(
        r#"mediaPresentationDuration="PT10S""#,
        r#"<AdaptationSet mimeType="video/mp4">
             <SegmentTemplate timescale="1000" media="$Time$.m4s">
               <SegmentTimeline><S t="0" d="4000" r="-1"/></SegmentTimeline>
             </SegmentTemplate>
             <Representation id="v" bandwidth="1"/>
           </AdaptationSet>"#,
    );
    // ceil(10000 / 4000) = 3: the last segment is partial.
    let p = plan(&to_end, Quality::Best);
    assert_eq!(
        urls(&p.tracks[0].segments),
        [
            "https://vod.example.com/titles/42/0.m4s",
            "https://vod.example.com/titles/42/4000.m4s",
            "https://vod.example.com/titles/42/8000.m4s"
        ]
    );

    let to_next = mpd(
        r#"mediaPresentationDuration="PT10S""#,
        r#"<AdaptationSet mimeType="video/mp4">
             <SegmentTemplate timescale="1000" media="$Time$.m4s">
               <SegmentTimeline><S t="0" d="1000" r="-1"/><S t="3000" d="500"/></SegmentTimeline>
             </SegmentTemplate>
             <Representation id="v" bandwidth="1"/>
           </AdaptationSet>"#,
    );
    let p = plan(&to_next, Quality::Best);
    let names: Vec<_> = p.tracks[0]
        .segments
        .iter()
        .map(|r| r.url.path().rsplit('/').next().unwrap_or("").to_owned())
        .collect();
    assert_eq!(names, ["0.m4s", "1000.m4s", "2000.m4s", "3000.m4s"]);

    // r=-1 with no following t and no known duration cannot be counted.
    let unknown_end = mpd(
        "",
        r#"<AdaptationSet mimeType="video/mp4">
             <SegmentTemplate media="$Time$.m4s"><SegmentTimeline><S t="0" d="1" r="-1"/></SegmentTimeline></SegmentTemplate>
             <Representation id="v" bandwidth="1"/>
           </AdaptationSet>"#,
    );
    assert!(matches!(parse(&unknown_end), Err(MediaError::Malformed(_))));
}

#[test]
fn segment_list_with_byte_ranges() {
    let xml = mpd(
        r#"mediaPresentationDuration="PT6S""#,
        r#"<AdaptationSet mimeType="video/mp4">
             <Representation id="v" bandwidth="1000">
               <BaseURL>media/video.mp4</BaseURL>
               <SegmentList timescale="1" duration="2">
                 <Initialization sourceURL="init.mp4" range="0-799"/>
                 <SegmentURL media="part1.m4s"/>
                 <SegmentURL mediaRange="800-1999" indexRange="800-859"/>
                 <SegmentURL media="https://edge.example.net/p3.m4s?e=1" mediaRange="2000-2999"/>
               </SegmentList>
             </Representation>
           </AdaptationSet>"#,
    );
    let p = plan(&xml, Quality::Best);
    let t = &p.tracks[0];
    assert_eq!(
        t.init,
        Some(Resource {
            url: Url::parse("https://vod.example.com/titles/42/media/init.mp4").unwrap(),
            byte_range: Some((0, 799)),
        })
    );
    assert_eq!(
        t.segments,
        [
            Resource {
                url: Url::parse("https://vod.example.com/titles/42/media/part1.m4s").unwrap(),
                byte_range: None
            },
            Resource {
                url: Url::parse("https://vod.example.com/titles/42/media/video.mp4").unwrap(),
                byte_range: Some((800, 1999))
            },
            Resource {
                url: Url::parse("https://edge.example.net/p3.m4s?e=1").unwrap(),
                byte_range: Some((2000, 2999))
            },
        ]
    );

    let bad_range = xml.replace("800-1999", "1999-800");
    assert!(matches!(parse(&bad_range), Err(MediaError::Malformed(_))));
}

#[test]
fn segment_base_is_one_whole_file() {
    let xml = mpd(
        r#"mediaPresentationDuration="PT1H""#,
        r#"<AdaptationSet mimeType="video/webm" codecs="vp9">
             <Representation id="v" bandwidth="1000" height="1080">
               <BaseURL>1080.webm</BaseURL>
               <SegmentBase indexRange="4000-4999"><Initialization range="0-3999"/></SegmentBase>
             </Representation>
           </AdaptationSet>"#,
    );
    let mpd = parse(&xml).unwrap();
    assert_eq!(mpd.adaptation_sets[0].representations[0].segment_count(), 1);
    assert_eq!(
        mpd.adaptation_sets[0].representations[0].codecs.as_deref(),
        Some("vp9")
    );
    let p = plan_dash(&mpd, Quality::Best).unwrap();
    assert_eq!(p.container_hint, ContainerHint::Webm);
    let t = &p.tracks[0];
    // The init bytes are part of the file we fetch whole; listing them again
    // would duplicate them in the output.
    assert_eq!(t.init, None);
    assert_eq!(
        t.segments,
        [Resource {
            url: Url::parse("https://vod.example.com/titles/42/1080.webm").unwrap(),
            byte_range: None
        }]
    );

    // Plain BaseURL without any SegmentBase behaves the same.
    let plain = mpd_plain();
    let p = plan(&plain, Quality::Best);
    assert_eq!(
        urls(&p.tracks[0].segments),
        ["https://vod.example.com/titles/42/plain.mp4"]
    );
}

fn mpd_plain() -> String {
    mpd(
        "",
        r#"<AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><BaseURL>plain.mp4</BaseURL></Representation></AdaptationSet>"#,
    )
}

#[test]
fn base_urls_resolve_through_every_level() {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT4S">
      <BaseURL>https://cdn.example.com/root/</BaseURL>
      <Period>
        <BaseURL>period/</BaseURL>
        <AdaptationSet mimeType="video/mp4">
          <BaseURL>set/</BaseURL>
          <SegmentTemplate duration="2" media="seg-$Number$.m4s"/>
          <Representation id="hi" bandwidth="2" height="720"><BaseURL>rep/</BaseURL></Representation>
          <Representation id="lo" bandwidth="1" height="360"/>
        </AdaptationSet>
        <AdaptationSet mimeType="audio/mp4">
          <BaseURL>https://audio.example.org/a/</BaseURL>
          <SegmentTemplate duration="2" media="$RepresentationID$_$Number$.m4a"/>
          <Representation id="en" bandwidth="1"><BaseURL>../b/</BaseURL></Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let p = plan(xml, Quality::Best);
    assert!(p.needs_mux);
    assert_eq!(
        urls(&p.tracks[0].segments),
        [
            "https://cdn.example.com/root/period/set/rep/seg-1.m4s",
            "https://cdn.example.com/root/period/set/rep/seg-2.m4s"
        ]
    );
    assert_eq!(
        urls(&p.tracks[1].segments),
        [
            "https://audio.example.org/b/en_1.m4a",
            "https://audio.example.org/b/en_2.m4a"
        ]
    );
    let p = plan(xml, Quality::P360);
    assert_eq!(
        p.tracks[0].segments[0].url.as_str(),
        "https://cdn.example.com/root/period/set/seg-1.m4s"
    );
}

#[test]
fn template_attributes_inherit_and_override() {
    let xml = mpd(
        r#"mediaPresentationDuration="PT4S""#,
        r#"<AdaptationSet mimeType="video/mp4">
             <SegmentTemplate timescale="10" duration="20" startNumber="100" media="set-$Number$.m4s" initialization="init.mp4"/>
             <Representation id="v" bandwidth="1">
               <SegmentTemplate media="rep-$Number$.m4s"/>
             </Representation>
           </AdaptationSet>"#,
    );
    let p = plan(&xml, Quality::Best);
    let t = &p.tracks[0];
    assert_eq!(
        t.init.as_ref().map(|r| r.url.as_str()),
        Some("https://vod.example.com/titles/42/init.mp4")
    );
    assert_eq!(
        urls(&t.segments),
        [
            "https://vod.example.com/titles/42/rep-100.m4s",
            "https://vod.example.com/titles/42/rep-101.m4s"
        ]
    );
}

#[test]
fn content_protection_is_refused_when_chosen() {
    let on_set = mpd(
        r#"mediaPresentationDuration="PT4S""#,
        r#"<AdaptationSet mimeType="video/mp4">
             <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>
             <Representation id="v" bandwidth="1"><BaseURL>v.mp4</BaseURL></Representation>
           </AdaptationSet>"#,
    );
    let parsed = parse(&on_set).unwrap();
    assert!(parsed.adaptation_sets[0].protected);
    assert_eq!(
        plan_dash(&parsed, Quality::Best),
        Err(MediaError::Unsupported("DRM-protected".into()))
    );
    assert!(plan_dash(&parsed, Quality::Best).unwrap_err().is_drm());

    let on_rep = mpd(
        "",
        r#"<AdaptationSet mimeType="video/mp4">
             <Representation id="v" bandwidth="1"><ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/><BaseURL>v.mp4</BaseURL></Representation>
           </AdaptationSet>
           <AdaptationSet mimeType="audio/mp4">
             <Representation id="a" bandwidth="1"><BaseURL>a.mp4</BaseURL></Representation>
           </AdaptationSet>"#,
    );
    let parsed = parse(&on_rep).unwrap();
    assert!(parsed.adaptation_sets[0].representations[0].protected);
    assert_eq!(
        plan_dash(&parsed, Quality::Best),
        Err(MediaError::Unsupported("DRM-protected".into()))
    );
    // The unprotected audio track alone is still downloadable.
    assert!(plan_dash(&parsed, Quality::Audio).is_ok());
}

#[test]
fn dynamic_multi_period_and_non_mpd_are_refused() {
    let dynamic =
        r#"<MPD type="dynamic" availabilityStartTime="2026-01-01T00:00:00Z"><Period/></MPD>"#;
    assert_eq!(
        parse(dynamic),
        Err(MediaError::Unsupported("live stream".into()))
    );

    let two = r#"<MPD mediaPresentationDuration="PT10S"><Period duration="PT5S"/><Period duration="PT5S"/></MPD>"#;
    assert!(matches!(parse(two), Err(MediaError::Unsupported(s)) if s.contains("multi-period")));
    assert!(!parse(two).unwrap_err().is_drm() && !parse(dynamic).unwrap_err().is_drm(), "unsupported, not DRM");
    assert!(parse(dynamic).unwrap_err().is_live() && !parse(two).unwrap_err().is_live());

    assert!(matches!(parse(r#"<MPD/>"#), Err(MediaError::Malformed(_))));
    assert!(matches!(
        parse(r#"<html><Period/></html>"#),
        Err(MediaError::Malformed(_))
    ));
    assert!(matches!(
        parse("not xml at all <"),
        Err(MediaError::Malformed(_))
    ));
}

#[test]
fn text_sets_are_skipped_and_kinds_detected() {
    let xml = mpd(
        r#"mediaPresentationDuration="PT2S""#,
        r#"<AdaptationSet contentType="text" mimeType="text/vtt"><Representation id="t" bandwidth="1"><BaseURL>s.vtt</BaseURL></Representation></AdaptationSet>
           <AdaptationSet mimeType="application/mp4"><Representation id="x" bandwidth="1"><BaseURL>x.mp4</BaseURL></Representation></AdaptationSet>
           <AdaptationSet><Representation id="a" mimeType="audio/mp4" bandwidth="1"><BaseURL>a.mp4</BaseURL></Representation></AdaptationSet>
           <AdaptationSet contentType="video"><Representation id="v" mimeType="video/mp4" bandwidth="1"><BaseURL>v.mp4</BaseURL></Representation></AdaptationSet>"#,
    );
    let parsed = parse(&xml).unwrap();
    let kinds: Vec<_> = parsed.adaptation_sets.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [ContentKind::Audio, ContentKind::Video]);
}

#[test]
fn template_errors() {
    let with_template = |t: &str| {
        mpd(
            r#"mediaPresentationDuration="PT4S""#,
            &format!(
                r#"<AdaptationSet mimeType="video/mp4">{t}<Representation id="v" bandwidth="1"/></AdaptationSet>"#
            ),
        )
    };
    let unsupported = with_template(r#"<SegmentTemplate duration="1" media="$SubNumber$.m4s"/>"#);
    assert!(matches!(
        parse(&unsupported),
        Err(MediaError::Unsupported(_))
    ));
    for t in [
        r#"<SegmentTemplate duration="1" media="$Number.m4s"/>"#,
        r#"<SegmentTemplate duration="1" media="static.m4s"/>"#,
        r#"<SegmentTemplate duration="1" media="$Number$.m4s" initialization="init-$Number$.mp4"/>"#,
        r#"<SegmentTemplate media="$Number$.m4s"/>"#,
        r#"<SegmentTemplate duration="0" media="$Number$.m4s"/>"#,
        r#"<SegmentTemplate duration="1" timescale="0" media="$Number$.m4s"/>"#,
        r#"<SegmentTemplate duration="1"/>"#,
        r#"<SegmentTemplate media="$Time$"><SegmentTimeline><S t="5" d="1"/><S t="2" d="1"/></SegmentTimeline></SegmentTemplate>"#,
        r#"<SegmentTemplate media="$Time$"><SegmentTimeline><S d="0"/></SegmentTimeline></SegmentTemplate>"#,
        r#"<SegmentTemplate media="$Time$"><SegmentTimeline><S r="1"/></SegmentTimeline></SegmentTemplate>"#,
        r#"<SegmentTemplate media="$Time$"><SegmentTimeline><S d="1" r="-2"/></SegmentTimeline></SegmentTemplate>"#,
    ] {
        let r = parse(&with_template(t));
        assert!(matches!(r, Err(MediaError::Malformed(_))), "{t}: {r:?}");
    }

    let missing_id = mpd(
        "",
        r#"<AdaptationSet mimeType="video/mp4"><Representation bandwidth="1"/></AdaptationSet>"#,
    );
    assert!(matches!(parse(&missing_id), Err(MediaError::Malformed(_))));
    let missing_bw = mpd(
        "",
        r#"<AdaptationSet mimeType="video/mp4"><Representation id="v"/></AdaptationSet>"#,
    );
    assert!(matches!(parse(&missing_bw), Err(MediaError::Malformed(_))));
}

#[test]
fn duration_count_needs_a_known_duration() {
    let xml = mpd(
        "",
        r#"<AdaptationSet mimeType="video/mp4"><SegmentTemplate duration="2" media="$Number$.m4s"/><Representation id="v" bandwidth="1"/></AdaptationSet>"#,
    );
    assert!(matches!(parse(&xml), Err(MediaError::Malformed(_))));
    // Period@duration alone is enough.
    let with_period = xml.replace(r#"<Period id="p0">"#, r#"<Period id="p0" duration="PT6S">"#);
    let parsed = parse(&with_period).unwrap();
    assert_eq!(
        parsed.adaptation_sets[0].representations[0].segment_count(),
        3
    );
}
