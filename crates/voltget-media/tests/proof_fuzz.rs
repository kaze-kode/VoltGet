// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase C: manifests are hostile input, fuzzed from the
//! real corpus in `tests/corpus` (`test-support/fuzz/mutate.rs`).
//!
//! HLS playlists, DASH MPDs (static, live, multi-period), Metalink documents,
//! the stream probe and WebVTT joining: malformed input is an error, never a
//! panic, a hang or a super-linear wait.

#[path = "../../../test-support/fuzz/mutate.rs"]
mod mutate;

use std::time::{Duration, SystemTime};

use url::Url;
use voltget_media::{dash, hls, metalink, probe, webvtt, Limits};

fn corpus(dir: &str) -> Vec<Vec<u8>> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("corpus").join(dir);
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .map(|p| (p.display().to_string(), std::fs::read(&p).unwrap()))
        .collect();
    v.sort();
    assert!(!v.is_empty(), "no corpus in {}", root.display());
    v.into_iter().map(|(_, b)| b).collect()
}

fn base() -> Url {
    Url::parse("https://media.example/path/master.m3u8").unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const HLS_DICT: &[&[u8]] = &[
    b"#EXTM3U\n", b"#EXT-X-STREAM-INF:BANDWIDTH=", b"#EXTINF:", b"#EXT-X-KEY:METHOD=AES-128,URI=\"", b"#EXT-X-MAP:URI=\"",
    b"#EXT-X-BYTERANGE:", b"#EXT-X-MEDIA:TYPE=SUBTITLES,", b"#EXT-X-DISCONTINUITY\n", b"#EXT-X-ENDLIST\n", b"#EXT-X-MEDIA-SEQUENCE:",
    b"#EXT-X-PART:", b"#EXT-X-GAP\n", b"#EXT-X-PROGRAM-DATE-TIME:", b"..\\", b"file:///C:/", b"http://127.0.0.1/", b"data:", b"\n",
];

const DASH_DICT: &[&[u8]] = &[
    b"<Period", b"</Period>", b"<AdaptationSet", b"<Representation", b"<SegmentTemplate media=\"$Number$\" ",
    b"<SegmentTimeline><S t=\"0\" d=\"", b" r=\"-1\"", b" duration=\"PT", b"availabilityStartTime=\"", b"type=\"dynamic\"",
    b"<BaseURL>", b"</BaseURL>", b"<!DOCTYPE x [<!ENTITY a \"aaaa\">]>", b"&a;", b"<ContentProtection", b"$RepresentationID$",
    b"$Time$", b"%05d", b"startNumber=\"", b"timescale=\"0\"", b"P1Y2M3DT4H5M6.7S",
];

#[test]
fn hls_playlists_never_panic_or_hang() {
    let seeds = corpus("hls");
    let mut all = seeds.clone();
    all.extend(corpus("hostile"));
    let refs: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
    mutate::fuzz("hls", &refs, HLS_DICT, 1 << 18, |b| {
        let t = text(b);
        let parsed = hls::parse_playlist(&base(), &t, &Limits::default()).is_ok();
        let _ = probe::probe(&base(), &t, &Limits::default());
        parsed
    });
}

#[test]
fn dash_manifests_never_panic_or_hang() {
    let mut all = corpus("dash");
    all.extend(corpus("hostile"));
    let refs: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
    mutate::fuzz("dash", &refs, DASH_DICT, 1 << 18, move |b| {
        let t = text(b);
        let limits = Limits::default();
        let a = dash::parse_mpd(&base(), &t, &limits).is_ok();
        let b2 = dash::parse_mpd_periods(&base(), &t, &limits).is_ok();
        let c = dash::parse_mpd_live(&base(), &t, now, &limits).is_ok();
        let _ = probe::probe(&base(), &t, &limits);
        a || b2 || c
    });
}

#[test]
fn metalink_documents_never_panic_or_hang() {
    let seeds: &[&[u8]] = &[
        br#"<?xml version="1.0" encoding="UTF-8"?><metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="a.iso"><size>1048576</size><hash type="sha-256">e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855</hash><url priority="1">https://m1.example/a.iso</url><url priority="2">https://m2.example/a.iso</url></file></metalink>"#,
        br#"<?xml version="1.0"?><metalink version="3.0" xmlns="http://www.metalinker.org/"><files><file name="b.bin"><size>10</size><verification><hash type="sha256">00</hash></verification><resources><url type="http" preference="100">http://x.example/b.bin</url></resources></file></files></metalink>"#,
    ];
    let dict: &[&[u8]] = &[b"<file name=\"", b"../", b"<url>", b"</url>", b"<size>", b"<hash type=\"sha-512\">", b"<!ENTITY", b"]]>", b"<![CDATA["];
    mutate::fuzz("metalink", seeds, dict, 1 << 16, |b| {
        match metalink::parse_metalink(&text(b)) {
            Ok(files) => {
                // What the module promises: bounded, plain names, four schemes only, best first.
                assert!(!files.is_empty() && files.len() <= metalink::MAX_FILES, "{} files", files.len());
                for f in &files {
                    assert!(!f.name.is_empty() && f.name != "." && f.name != "..", "name {:?}", f.name);
                    assert!(!f.name.contains(['/', '\\']), "name {:?} keeps a directory", f.name);
                    assert!(!f.addresses.is_empty() && f.addresses.len() <= metalink::MAX_URLS, "{} addresses", f.addresses.len());
                    for a in &f.addresses {
                        assert!(matches!(a.url.scheme(), "http" | "https" | "ftp" | "ftps"), "kept {}", a.url.scheme());
                    }
                    assert!(f.addresses.windows(2).all(|w| w[0].priority <= w[1].priority), "addresses not best first");
                }
                true
            }
            Err(_) => false,
        }
    });
}

#[test]
fn webvtt_joining_never_panics() {
    let seeds: &[&[u8]] = &[
        b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\n\x00WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00:00.500 --> 00:00:01.500\nWorld\n",
        b"WEBVTT\n\nNOTE x\n\n1\n00:01.000 --> 00:02.000 align:start\n<b>a</b>\n",
    ];
    let dict: &[&[u8]] = &[b" --> ", b"X-TIMESTAMP-MAP=MPEGTS:", b",LOCAL:", b"99:59:59.999", b"\x00", b"WEBVTT\n"];
    mutate::fuzz("webvtt", seeds, dict, 1 << 16, |b| {
        let segments: Vec<String> = b.split(|&x| x == 0).map(text).collect();
        let start = (b.len() % 7) as f64 * 1.5;
        let _ = webvtt::is_webvtt(&segments[0]);
        webvtt::join(&segments, start).is_ok()
    });
}
