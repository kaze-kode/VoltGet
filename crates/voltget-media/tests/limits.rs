// SPDX-License-Identifier: AGPL-3.0-only
//! Hostile-input limits, URL policy and error redaction.

use std::time::{Duration, Instant};

use voltget_media::dash::parse_mpd;
use voltget_media::hls::{parse_playlist, Playlist};
use voltget_media::plan::plan_dash;
use voltget_media::{Limits, MediaError, Quality};
use url::Url;

/// Signed-looking base URL: nothing after the host may appear in errors.
fn base() -> Url {
    Url::parse("https://cdn.example.com/private/path/manifest?token=SECRET&sig=SECRET").unwrap()
}

fn hls(text: &str) -> Result<Playlist, MediaError> {
    parse_playlist(&base(), text, &Limits::default())
}

fn dash(xml: &str) -> Result<voltget_media::dash::Mpd, MediaError> {
    parse_mpd(&base(), xml, &Limits::default())
}

fn assert_too_large<T: std::fmt::Debug>(r: Result<T, MediaError>) {
    assert!(
        matches!(r, Err(MediaError::TooLarge(_))),
        "expected TooLarge, got {r:?}"
    );
}

fn unsafe_reason<T: std::fmt::Debug>(r: Result<T, MediaError>) -> &'static str {
    match r {
        Err(MediaError::UnsafeUrl { reason, .. }) => reason,
        other => panic!("expected UnsafeUrl, got {other:?}"),
    }
}

fn with_segment(uri: &str) -> String {
    format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n{uri}\n#EXT-X-ENDLIST\n")
}

#[test]
fn oversized_manifests_are_rejected_before_parsing() {
    let limit = Limits::default().max_manifest_bytes;
    assert_eq!(limit, 8 * 1024 * 1024);
    // Garbage that would otherwise be Malformed: size is checked first.
    let big = "x".repeat(limit + 1);
    assert_too_large(hls(&big));
    assert_too_large(dash(&big));
    // Exactly at the limit is parsed (and then fails on content).
    let at_limit = "x".repeat(limit);
    assert!(matches!(hls(&at_limit), Err(MediaError::Malformed(_))));
}

#[test]
fn too_many_lines() {
    let limits = Limits {
        max_lines: 10,
        ..Limits::default()
    };
    let text = format!("#EXTM3U{}", "\n".repeat(10));
    assert_too_large(parse_playlist(&base(), &text, &limits));
    let text = format!("#EXTM3U{}", "\n".repeat(9));
    assert!(matches!(
        parse_playlist(&base(), &text, &limits),
        Err(MediaError::Malformed(_))
    ));
}

#[test]
fn too_many_variants_and_renditions() {
    let variants: String = (0..201)
        .map(|i| format!("#EXT-X-STREAM-INF:BANDWIDTH={i}\nv{i}.m3u8\n"))
        .collect();
    assert_too_large(hls(&format!("#EXTM3U\n{variants}")));
    let ok: String = (0..200)
        .map(|i| format!("#EXT-X-STREAM-INF:BANDWIDTH={i}\nv{i}.m3u8\n"))
        .collect();
    assert!(hls(&format!("#EXTM3U\n{ok}")).is_ok());

    let renditions: String = (0..201)
        .map(|i| format!("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"n{i}\"\n"))
        .collect();
    assert_too_large(hls(&format!(
        "#EXTM3U\n{renditions}#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n"
    )));

    let reps: String = (0..201)
        .map(|i| format!(r#"<Representation id="r{i}" bandwidth="1"><BaseURL>r{i}.mp4</BaseURL></Representation>"#))
        .collect();
    let xml = format!(
        r#"<MPD><Period><AdaptationSet mimeType="video/mp4">{reps}</AdaptationSet></Period></MPD>"#
    );
    assert_too_large(dash(&xml));
    let audio = xml.replace("video/mp4", "audio/mp4");
    assert_too_large(dash(&audio));
}

#[test]
fn too_many_hls_segments_and_too_long_duration() {
    let limits = Limits {
        max_segments_per_track: 10,
        ..Limits::default()
    };
    let segs: String = (0..11).map(|i| format!("#EXTINF:1,\ns{i}.ts\n")).collect();
    let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n{segs}#EXT-X-ENDLIST\n");
    assert_too_large(parse_playlist(&base(), &text, &limits));
    let ten: String = (0..10).map(|i| format!("#EXTINF:1,\ns{i}.ts\n")).collect();
    let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n{ten}#EXT-X-ENDLIST\n");
    assert!(parse_playlist(&base(), &text, &limits).is_ok());

    // Three 10-hour segments exceed 24 hours.
    let long = "#EXTM3U\n#EXT-X-TARGETDURATION:36000\n#EXTINF:36000,\na.ts\n#EXTINF:36000,\nb.ts\n#EXTINF:36000,\nc.ts\n#EXT-X-ENDLIST\n";
    assert_too_large(hls(long));
    assert_too_large(dash(
        r#"<MPD mediaPresentationDuration="PT25H"><Period/></MPD>"#,
    ));
    assert_too_large(dash(r#"<MPD><Period duration="P2D"/></MPD>"#));
}

fn template_mpd(duration_attr: &str, template: &str) -> String {
    format!(
        r#"<MPD type="static" {duration_attr}><Period><AdaptationSet mimeType="video/mp4">{template}<Representation id="v" bandwidth="1"/></AdaptationSet></Period></MPD>"#
    )
}

#[test]
fn billion_segment_template_fails_fast_without_expanding() {
    // 86,400 s × 11,574 ticks/s ÷ 1 tick ≈ 10^9 segments, all within 24 h.
    let xml = template_mpd(
        r#"mediaPresentationDuration="PT24H""#,
        r#"<SegmentTemplate timescale="11574" duration="1" media="$Number$.m4s"/>"#,
    );
    let start = Instant::now();
    assert_too_large(dash(&xml));
    // Expanding 10^9 URLs would take minutes and many gigabytes.
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );

    // The spec's example: one microsecond segments over a day.
    let xml = template_mpd(
        r#"mediaPresentationDuration="PT24H""#,
        r#"<SegmentTemplate timescale="1000000" duration="1" media="$Number$.m4s"/>"#,
    );
    assert_too_large(dash(&xml));

    // Just over the per-track cap fails; exactly at it is accepted.
    let at_cap = template_mpd(
        r#"mediaPresentationDuration="PT100000S""#,
        r#"<SegmentTemplate duration="1" media="$Number$.m4s"/>"#,
    );
    assert_too_large(dash(&at_cap)); // 100,000 s is over 24 h
    let limits = Limits {
        max_segments_per_track: 1000,
        ..Limits::default()
    };
    let over = template_mpd(
        r#"mediaPresentationDuration="PT1000.5S""#,
        r#"<SegmentTemplate duration="1" media="$Number$.m4s"/>"#,
    );
    assert_too_large(parse_mpd(&base(), &over, &limits));
    let exact = template_mpd(
        r#"mediaPresentationDuration="PT1000S""#,
        r#"<SegmentTemplate duration="1" media="$Number$.m4s"/>"#,
    );
    let mpd = parse_mpd(&base(), &exact, &limits).unwrap();
    assert_eq!(
        mpd.adaptation_sets[0].representations[0].segment_count(),
        1000
    );
    assert_eq!(
        plan_dash(&mpd, Quality::Best).unwrap().tracks[0]
            .segments
            .len(),
        1000
    );
}

#[test]
fn huge_timeline_repeat_fails_fast() {
    let start = Instant::now();
    let xml = template_mpd(
        "",
        r#"<SegmentTemplate media="$Time$.m4s"><SegmentTimeline><S t="0" d="1" r="9223372036854775806"/></SegmentTimeline></SegmentTemplate>"#,
    );
    assert_too_large(dash(&xml));

    // Many modest runs whose total crosses the cap.
    let runs: String = (0..20).map(|_| r#"<S d="1" r="9999"/>"#).collect();
    let xml = template_mpd(
        "",
        &format!(
            r#"<SegmentTemplate media="$Time$.m4s"><SegmentTimeline>{runs}</SegmentTimeline></SegmentTemplate>"#
        ),
    );
    assert_too_large(dash(&xml));

    // r=-1 to the end of a day at a one-tick duration.
    let xml = template_mpd(
        r#"mediaPresentationDuration="PT24H""#,
        r#"<SegmentTemplate timescale="1000000" media="$Time$.m4s"><SegmentTimeline><S t="0" d="1" r="-1"/></SegmentTimeline></SegmentTemplate>"#,
    );
    assert_too_large(dash(&xml));

    // Few segments, but each claims a year.
    let xml = template_mpd(
        "",
        r#"<SegmentTemplate media="$Time$.m4s"><SegmentTimeline><S d="31536000" r="2"/></SegmentTimeline></SegmentTemplate>"#,
    );
    assert_too_large(dash(&xml));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );
}

#[test]
fn deep_and_wide_xml_is_refused() {
    let deep = format!(
        r#"<MPD><Period><AdaptationSet mimeType="video/mp4">{}{}</AdaptationSet></Period></MPD>"#,
        "<x>".repeat(100),
        "</x>".repeat(100)
    );
    assert_too_large(dash(&deep));

    // Unclosed nesting of millions: still stops at the depth cap.
    let start = Instant::now();
    assert_too_large(dash(&"<a>".repeat(2_000_000)));
    assert!(start.elapsed() < Duration::from_secs(2));

    let limits = Limits {
        max_xml_elements: 1000,
        ..Limits::default()
    };
    let wide = format!("<MPD><Period>{}</Period></MPD>", "<Foo/>".repeat(1000));
    assert_too_large(parse_mpd(&base(), &wide, &limits));
}

#[test]
fn entity_expansion_is_impossible() {
    let billion_laughs = r#"<?xml version="1.0"?>
<!DOCTYPE MPD [
 <!ENTITY lol "lol">
 <!ENTITY lol2 "&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;">
]>
<MPD><Period><AdaptationSet mimeType="video/mp4"><Representation id="&lol2;" bandwidth="1"/></AdaptationSet></Period></MPD>"#;
    assert!(matches!(
        dash(billion_laughs),
        Err(MediaError::Unsupported(_))
    ));
    let no_dtd = r#"<MPD><Period><AdaptationSet mimeType="video/mp4"><Representation id="&lol2;" bandwidth="1"/></AdaptationSet></Period></MPD>"#;
    assert!(matches!(dash(no_dtd), Err(MediaError::Malformed(_))));
}

#[test]
fn hostile_attribute_lists_are_bounded() {
    let attrs: Vec<String> = (0..100_000).map(|i| format!("K{i}=1")).collect();
    let start = Instant::now();
    assert_too_large(hls(&format!(
        "#EXTM3U\n#EXT-X-STREAM-INF:{}\nv.m3u8\n",
        attrs.join(",")
    )));
    let xml_attrs: String = (0..100_000).map(|i| format!(" a{i}=\"1\"")).collect();
    assert_too_large(dash(&format!("<MPD{xml_attrs}/>")));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );
}

#[test]
fn unsafe_urls_are_rejected_everywhere() {
    let scheme = "only http and https are allowed";
    assert_eq!(
        unsafe_reason(hls(&with_segment("javascript:alert(document.cookie)"))),
        scheme
    );
    assert_eq!(
        unsafe_reason(hls(&with_segment("file:///C:/Users/victim/secret.txt"))),
        scheme
    );
    assert_eq!(
        unsafe_reason(hls(&with_segment("file://server/share/x.ts"))),
        scheme
    );
    assert_eq!(
        unsafe_reason(hls(&with_segment(
            "https://admin:hunter2@cdn.example.com/s.ts"
        ))),
        "credentials in URL"
    );
    assert_eq!(
        unsafe_reason(hls(&with_segment("s.ts#fragment"))),
        "fragment in URL"
    );
    let long = format!("https://cdn.example.com/{}.ts", "a".repeat(9000));
    assert_eq!(unsafe_reason(hls(&with_segment(&long))), "URL too long");

    // Variant, rendition, key and map URIs are all checked.
    assert_eq!(
        unsafe_reason(hls(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nfile:///etc/passwd\n"
        )),
        scheme
    );
    assert_eq!(
        unsafe_reason(hls("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"n\",URI=\"data:,x\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n")),
        scheme
    );
    assert_eq!(
        unsafe_reason(hls("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=AES-128,URI=\"file:///k\"\n#EXTINF:1,\ns.ts\n")),
        scheme
    );
    assert_eq!(
        unsafe_reason(hls("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"https://u:p@h.example/i.mp4\"\n#EXTINF:1,\ns.ts\n")),
        "credentials in URL"
    );

    // DASH BaseURL at any level, SegmentList URLs and rendered templates.
    assert_eq!(
        unsafe_reason(dash("<MPD><BaseURL>file:///C:/</BaseURL><Period/></MPD>")),
        scheme
    );
    assert_eq!(
        unsafe_reason(dash(
            r#"<MPD><Period><AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><BaseURL>javascript:alert(1)</BaseURL></Representation></AdaptationSet></Period></MPD>"#
        )),
        scheme
    );
    assert_eq!(
        unsafe_reason(dash(
            r#"<MPD><Period><AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><SegmentList><SegmentURL media="https://a:b@x.example/1"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#
        )),
        "credentials in URL"
    );
    let xml = template_mpd(
        r#"mediaPresentationDuration="PT2S""#,
        r#"<SegmentTemplate duration="1" media="$Number$.m4s#frag"/>"#,
    );
    let mpd = dash(&xml).unwrap();
    assert_eq!(
        unsafe_reason(plan_dash(&mpd, Quality::Best)),
        "fragment in URL"
    );

    // The base URL itself must pass the policy.
    for bad in [
        "file:///C:/m.m3u8",
        "https://u:p@h.example/m.m3u8",
        "https://h.example/m.m3u8#x",
    ] {
        let b = Url::parse(bad).unwrap();
        assert!(matches!(
            parse_playlist(&b, "#EXTM3U\n#EXT-X-TARGETDURATION:1\n", &Limits::default()),
            Err(MediaError::UnsafeUrl { .. })
        ));
        assert!(matches!(
            parse_mpd(&b, "<MPD><Period/></MPD>", &Limits::default()),
            Err(MediaError::UnsafeUrl { .. })
        ));
    }
}

#[test]
fn error_messages_never_contain_paths_or_query_strings() {
    let failures: Vec<MediaError> = vec![
        hls(&with_segment("https://user:pass@evil.example.com/very/secret/path.ts?token=SECRET")).unwrap_err(),
        hls(&with_segment("javascript:fetch('https://x/?token=SECRET')")).unwrap_err(),
        hls(&with_segment(&format!("https://cdn.example.com/{}?token=SECRET", "a".repeat(9000)))).unwrap_err(),
        hls(&with_segment(&format!("rel/{}?token=SECRET", "a".repeat(9000)))).unwrap_err(),
        hls(&with_segment("seg.ts?token=SECRET#frag")).unwrap_err(),
        hls("#EXTM3U\nhttps://cdn.example.com/private/path/seg.ts?token=SECRET\n").unwrap_err(),
        hls("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"https://k.example/private/path?token=SECRET\"\n").unwrap_err(),
        dash("<MPD><BaseURL>ftp://cdn.example.com/private/path/?token=SECRET</BaseURL><Period/></MPD>").unwrap_err(),
        dash("<MPD token=\"SECRET\" <Period/></MPD>").unwrap_err(),
    ];
    for e in &failures {
        let text = e.to_string();
        let debug = format!("{e:?}");
        for needle in ["SECRET", "private", "path", "user", "pass"] {
            assert!(!text.contains(needle), "{needle:?} leaked in {text:?}");
            assert!(!debug.contains(needle), "{needle:?} leaked in {debug:?}");
        }
    }
    // The origin is kept so the message is still useful.
    assert_eq!(
        failures[0],
        MediaError::UnsafeUrl {
            origin: "https://evil.example.com".into(),
            reason: "credentials in URL"
        }
    );
    assert_eq!(
        failures[0].to_string(),
        "unsafe URL https://evil.example.com: credentials in URL"
    );
    assert!(failures[3].to_string().contains("https://cdn.example.com"));
    assert_eq!(
        voltget_media::redact("https://a:b@h.example:99/p?q=1#f"),
        "https://h.example"
    );
}

#[test]
fn the_urls_a_playlist_holds_are_bounded_in_total() {
    // One long key URL ahead of many short segments: each segment holds a
    // copy of it, so the sum is bounded, not only each URL.
    let key = format!("https://keys.example.com/{}", "k".repeat(7000));
    let mut text = format!("#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI=\"{key}\"
");
    for i in 0..2000 {
        text.push_str(&format!("#EXTINF:4,
s{i}.ts
"));
    }
    text.push_str("#EXT-X-ENDLIST
");
    // 2,000 segments × ~7 KB is ~14 MB of URLs: over a 1 MiB budget, under the default.
    let small = Limits {
        max_playlist_url_bytes: 1024 * 1024,
        ..Limits::default()
    };
    assert_too_large(parse_playlist(&base(), &text, &small));
    assert!(hls(&text).is_ok(), "the default budget takes a real-sized playlist");
    assert_eq!(Limits::default().max_playlist_url_bytes, 128 * 1024 * 1024);
}
