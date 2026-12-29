// SPDX-License-Identifier: AGPL-3.0-only
//! HLS parsing and AES-128 behaviour, with inline fixtures.

use aes::Aes128;
use cbc::cipher::block_padding::{NoPadding, Pkcs7};
use cbc::cipher::{BlockEncryptMut, KeyIvInit};
use voltget_media::hls::{
    decrypt_aes128, iv_from_sequence, key_from_bytes, parse_playlist, InitMap, MasterPlaylist,
    MediaPlaylist, Playlist, SegmentKey,
};
use voltget_media::plan::plan_hls;
use voltget_media::{Encryption, Limits, MediaError, Quality};
use url::Url;

fn base() -> Url {
    Url::parse("https://media.example.com/show/ep1/master.m3u8?token=SECRET").unwrap()
}

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn master(text: &str) -> MasterPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Master(m)) => m,
        other => panic!("expected master playlist, got {other:?}"),
    }
}

fn media(text: &str) -> MediaPlaylist {
    match parse_playlist(&base(), text, &Limits::default()) {
        Ok(Playlist::Media(m)) => m,
        other => panic!("expected media playlist, got {other:?}"),
    }
}

fn parse_err(text: &str) -> MediaError {
    match parse_playlist(&base(), text, &Limits::default()) {
        Err(e) => e,
        Ok(p) => panic!("expected an error, got {p:?}"),
    }
}

const MASTER: &str = "#EXTM3U
#EXT-X-VERSION:6
# a comment
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/en/index.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"Deutsch\",LANGUAGE=\"de\",DEFAULT=NO,URI=\"https://alt.example.net/de.m3u8?sig=1\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"muxed\",NAME=\"Main\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",URI=\"subs/en.m3u8\"

#EXT-X-STREAM-INF:BANDWIDTH=800000,AVERAGE-BANDWIDTH=700000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",FRAME-RATE=29.970,AUDIO=\"aac\"
360p/index.m3u8
#EXT-X-FUTURE-TAG:WHATEVER=1
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\",AUDIO=\"aac\"
/abs/1080p.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.5\"
https://audio.example.org/only.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=90000,URI=\"iframes.m3u8\"
";

#[test]
fn master_playlist_variants_and_renditions() {
    let m = master(MASTER);
    assert_eq!(m.variants.len(), 3);

    let v = &m.variants[0];
    assert_eq!(
        v.uri,
        url("https://media.example.com/show/ep1/360p/index.m3u8")
    );
    assert_eq!(v.bandwidth, 800_000);
    assert_eq!(v.resolution, Some((640, 360)));
    assert_eq!(v.height(), Some(360));
    assert_eq!(v.codecs, vec!["avc1.4d401e", "mp4a.40.2"]);
    assert_eq!(v.frame_rate, Some(29.97));
    assert_eq!(v.audio_group.as_deref(), Some("aac"));
    assert!(!v.is_audio_only());

    assert_eq!(
        m.variants[1].uri,
        url("https://media.example.com/abs/1080p.m3u8")
    );
    assert_eq!(m.variants[1].resolution, Some((1920, 1080)));
    assert_eq!(m.variants[1].frame_rate, None);

    let audio = &m.variants[2];
    assert_eq!(audio.uri, url("https://audio.example.org/only.m3u8"));
    assert_eq!(audio.resolution, None);
    assert!(audio.is_audio_only());
    assert_eq!(audio.audio_group, None);

    // Subtitles are not audio renditions; I-frame playlists are not variants.
    assert_eq!(m.audio_renditions.len(), 3);
    let en = &m.audio_renditions[0];
    assert_eq!(en.group_id, "aac");
    assert_eq!(en.name, "English");
    assert_eq!(en.language.as_deref(), Some("en"));
    assert!(en.default);
    assert_eq!(
        en.uri,
        Some(url(
            "https://media.example.com/show/ep1/audio/en/index.m3u8"
        ))
    );
    let de = &m.audio_renditions[1];
    assert!(!de.default);
    assert_eq!(de.uri, Some(url("https://alt.example.net/de.m3u8?sig=1")));
    let muxed = &m.audio_renditions[2];
    assert_eq!(muxed.uri, None);
    assert_eq!(muxed.language, None);
}

const MEDIA: &str = "#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:10
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:9.009,
seg-7.ts

#EXTINF:10,title with, commas
../shared/seg-8.ts?x=1
#EXT-X-DISCONTINUITY
#EXTINF:3.5
https://other.example.com/seg-9.ts
#EXT-X-ENDLIST
";

#[test]
fn media_playlist_segments_resolve_relative_and_absolute() {
    let m = media(MEDIA);
    assert_eq!(m.target_duration, 10);
    assert_eq!(m.media_sequence, 7);
    assert!(m.end_list);
    let uris: Vec<&str> = m.segments.iter().map(|s| s.uri.as_str()).collect();
    assert_eq!(
        uris,
        [
            "https://media.example.com/show/ep1/seg-7.ts",
            "https://media.example.com/show/shared/seg-8.ts?x=1",
            "https://other.example.com/seg-9.ts",
        ]
    );
    let durations: Vec<f64> = m.segments.iter().map(|s| s.duration).collect();
    assert_eq!(durations, [9.009, 10.0, 3.5]);
    let sequences: Vec<u64> = m.segments.iter().map(|s| s.sequence).collect();
    assert_eq!(sequences, [7, 8, 9]);
    assert!(m
        .segments
        .iter()
        .all(|s| s.key == SegmentKey::None && s.map.is_none() && s.byte_range.is_none()));
    assert!(m.segments.iter().all(|s| s.iv().is_none()));
}

#[test]
fn byte_ranges_with_implicit_offsets() {
    let m = media(
        "#EXTM3U
#EXT-X-TARGETDURATION:4
#EXTINF:4,
#EXT-X-BYTERANGE:1000@0
all.ts
#EXTINF:4,
#EXT-X-BYTERANGE:500
all.ts
#EXTINF:4,
#EXT-X-BYTERANGE:250
all.ts
#EXTINF:4,
#EXT-X-BYTERANGE:10@5000
all.ts
#EXTINF:4,
other.ts
#EXT-X-ENDLIST
",
    );
    let ranges: Vec<_> = m.segments.iter().map(|s| s.byte_range).collect();
    assert_eq!(
        ranges,
        [
            Some((0, 999)),
            Some((1000, 1499)),
            Some((1500, 1749)),
            Some((5000, 5009)),
            None
        ]
    );
}

#[test]
fn implicit_byte_range_offset_needs_previous_subrange_of_same_resource() {
    let first = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n#EXT-X-BYTERANGE:100\na.ts\n#EXT-X-ENDLIST\n";
    assert!(matches!(parse_err(first), MediaError::Malformed(_)));

    let other_file = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n#EXT-X-BYTERANGE:100@0\na.ts\n#EXTINF:4,\n#EXT-X-BYTERANGE:100\nb.ts\n#EXT-X-ENDLIST\n";
    assert!(matches!(parse_err(other_file), MediaError::Malformed(_)));

    let after_whole = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n#EXT-X-BYTERANGE:100@0\na.ts\n#EXTINF:4,\na.ts\n#EXTINF:4,\n#EXT-X-BYTERANGE:100\na.ts\n#EXT-X-ENDLIST\n";
    assert!(matches!(parse_err(after_whole), MediaError::Malformed(_)));

    let zero = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n#EXT-X-BYTERANGE:0@0\na.ts\n#EXT-X-ENDLIST\n";
    assert!(matches!(parse_err(zero), MediaError::Malformed(_)));
}

fn encrypt(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    cbc::Encryptor::<Aes128>::new(key.into(), iv.into()).encrypt_padded_vec_mut::<Pkcs7>(plaintext)
}

#[test]
fn aes128_keys_ivs_and_decryption_round_trip() {
    let m = media(
        "#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:258
#EXT-X-KEY:METHOD=AES-128,URI=\"keys/k1.bin?auth=SECRET\",IV=0x00112233445566778899AABBCCDDEEFF
#EXTINF:6,
s0.ts
#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example.com/k2\",KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"1\"
#EXTINF:6,
s1.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:6,
s2.ts
#EXT-X-ENDLIST
",
    );
    let explicit_iv = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
        0xFF,
    ];
    assert_eq!(
        m.segments[0].key,
        SegmentKey::Aes128 {
            key_uri: url("https://media.example.com/show/ep1/keys/k1.bin?auth=SECRET"),
            iv: Some(explicit_iv),
        }
    );
    assert_eq!(m.segments[0].iv(), Some(explicit_iv));

    // No IV attribute: the media sequence number (258 = 0x0102), big-endian.
    let seq_iv = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0x03];
    assert_eq!(m.segments[1].sequence, 259);
    assert_eq!(m.segments[1].iv(), Some(seq_iv));
    assert_eq!(iv_from_sequence(259), seq_iv);
    assert_eq!(m.segments[2].key, SegmentKey::None);

    // The plan carries the derived IV, one entry per segment.
    let plan = plan_hls(&m, Quality::Best).unwrap();
    let track = &plan.tracks[0];
    assert_eq!(track.encryption.len(), track.segments.len());
    assert_eq!(
        track.encryption[1],
        Encryption::Aes128 {
            key_uri: url("https://keys.example.com/k2"),
            iv: seq_iv
        }
    );
    assert_eq!(track.encryption[2], Encryption::None);

    // Encrypt a known plaintext with the derived IV, decrypt through the API.
    let key = key_from_bytes(b"0123456789abcdef").unwrap();
    let plaintext = b"\x47\x40\x00\x10 this is not a multiple of sixteen bytes";
    let ciphertext = encrypt(&key, &seq_iv, plaintext);
    assert_ne!(&ciphertext[..], &plaintext[..]);
    assert_eq!(
        decrypt_aes128(&key, &seq_iv, &ciphertext).unwrap(),
        plaintext
    );

    // An exact multiple of 16 still gains (and loses) a full padding block.
    let block = [7u8; 32];
    let ct = encrypt(&key, &explicit_iv, &block);
    assert_eq!(ct.len(), 48);
    assert_eq!(decrypt_aes128(&key, &explicit_iv, &ct).unwrap(), block);

    // A wrong IV corrupts the first block but leaves the padding intact, so
    // decryption "succeeds" with the wrong bytes: the IV rule matters.
    let wrong = decrypt_aes128(&key, &iv_from_sequence(258), &ciphertext).unwrap();
    assert_ne!(wrong, plaintext);
}

#[test]
fn aes128_bad_padding_and_length_are_clean_errors() {
    let key = [1u8; 16];
    let iv = [2u8; 16];
    // A final block whose last byte is 0 can never be valid PKCS#7.
    let mut block = [5u8; 16];
    block[15] = 0;
    let ct = cbc::Encryptor::<Aes128>::new((&key).into(), (&iv).into())
        .encrypt_padded_vec_mut::<NoPadding>(&block);
    assert_eq!(
        decrypt_aes128(&key, &iv, &ct),
        Err(MediaError::Decrypt("invalid PKCS#7 padding"))
    );

    // Inconsistent padding bytes: ends in 0x03 but the byte before is not 0x03.
    let mut block = [9u8; 16];
    block[15] = 3;
    let ct = cbc::Encryptor::<Aes128>::new((&key).into(), (&iv).into())
        .encrypt_padded_vec_mut::<NoPadding>(&block);
    assert_eq!(
        decrypt_aes128(&key, &iv, &ct),
        Err(MediaError::Decrypt("invalid PKCS#7 padding"))
    );

    for len in [0usize, 1, 15, 17, 31] {
        assert!(
            matches!(
                decrypt_aes128(&key, &iv, &vec![0u8; len]),
                Err(MediaError::Decrypt(_))
            ),
            "length {len}"
        );
    }
    assert!(key_from_bytes(&[0u8; 15]).is_err());
    assert!(key_from_bytes(&[0u8; 17]).is_err());
}

#[test]
fn sample_aes_and_other_methods_are_refused() {
    let with_key = |key: &str| {
        format!("#EXTM3U\n#EXT-X-TARGETDURATION:6\n{key}\n#EXTINF:6,\ns.ts\n#EXT-X-ENDLIST\n")
    };
    assert_eq!(
        parse_err(&with_key("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\",KEYFORMAT=\"com.apple.streamingkeydelivery\"")),
        MediaError::Unsupported("SAMPLE-AES".into())
    );
    assert_eq!(
        parse_err(&with_key("#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"k\"")),
        MediaError::Unsupported("SAMPLE-AES-CTR".into())
    );
    assert!(matches!(
        parse_err(&with_key("#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"com.widevine\"")),
        MediaError::Unsupported(s) if s.contains("KEYFORMAT")
    ));
    assert!(matches!(
        parse_err(&with_key("#EXT-X-KEY:URI=\"k\"")),
        MediaError::Malformed(_)
    ));
    assert!(matches!(
        parse_err(&with_key("#EXT-X-KEY:METHOD=AES-128")),
        MediaError::Malformed(_)
    ));
    assert!(matches!(
        parse_err(&with_key("#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=12")),
        MediaError::Malformed(_)
    ));
    // An unsupported method named by a URL-like token is not echoed.
    let e = parse_err(&with_key(
        "#EXT-X-KEY:METHOD=https://x.example/?token=SECRET",
    ));
    assert!(matches!(&e, MediaError::Unsupported(_)));
    assert!(!e.to_string().contains("SECRET"));
    // SAMPLE-AES and a key system are DRM; an unknown method or a broken
    // key tag is not.
    for (key, drm) in [
        ("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\"", true),
        ("#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"k\"", true),
        ("#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"com.widevine\"", true),
        ("#EXT-X-KEY:METHOD=https://x.example/?token=SECRET", false),
        ("#EXT-X-KEY:METHOD=AES-128", false),
    ] {
        assert_eq!(parse_err(&with_key(key)).is_drm(), drm, "{key}");
    }
}

#[test]
fn ext_x_map_is_recorded_per_segment() {
    let m = media(
        "#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXTINF:4,
a.m4s
#EXTINF:4,
b.m4s
#EXT-X-ENDLIST
",
    );
    let expected = InitMap {
        uri: url("https://media.example.com/show/ep1/init.mp4"),
        byte_range: Some((0, 719)),
        key: SegmentKey::None,
    };
    assert!(m.segments.iter().all(|s| s.map.as_ref() == Some(&expected)));

    let encrypted_without_iv = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\na.m4s\n#EXT-X-ENDLIST\n";
    assert!(matches!(
        parse_err(encrypted_without_iv),
        MediaError::Malformed(_)
    ));
    let range_without_offset = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720\"\n#EXTINF:4,\na.m4s\n#EXT-X-ENDLIST\n";
    assert!(matches!(
        parse_err(range_without_offset),
        MediaError::Malformed(_)
    ));
}

#[test]
fn live_playlist_parses_but_cannot_be_planned() {
    let m = media("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:6,\na.ts\n#EXTINF:6,\nb.ts\n");
    assert!(!m.end_list);
    assert_eq!(m.segments.len(), 2);
    assert_eq!(
        plan_hls(&m, Quality::Best),
        Err(MediaError::Unsupported("live stream".into()))
    );
    // Recognised as live, to be captured instead; never taken for DRM.
    let e = plan_hls(&m, Quality::Best).unwrap_err();
    assert!(e.is_live() && !e.is_drm());
    assert!(!MediaError::Unsupported("DRM-protected".into()).is_live());
    assert!(!MediaError::Unsupported("multi-period live MPD".into()).is_live());
}

#[test]
fn crlf_bom_and_blank_lines_are_tolerated() {
    let crlf = format!("\u{feff}{}", MEDIA.replace('\n', "\r\n"));
    let parsed = media(&crlf);
    assert_eq!(parsed, media(MEDIA));
    let spaced = MEDIA.replace('\n', "\n\n   \n");
    assert_eq!(media(&spaced), media(MEDIA));
    assert_eq!(master(&MASTER.replace('\n', "\r\n")), master(MASTER));
}

#[test]
fn header_is_required() {
    assert!(matches!(parse_err(""), MediaError::Malformed(_)));
    assert!(matches!(
        parse_err("\n#EXTM3U\n#EXT-X-TARGETDURATION:1\n"),
        MediaError::Malformed(_)
    ));
    assert!(matches!(
        parse_err("#EXT-X-TARGETDURATION:1\n#EXTM3U\n"),
        MediaError::Malformed(_)
    ));
    assert!(matches!(
        parse_err("<html>#EXTM3U</html>"),
        MediaError::Malformed(_)
    ));
}

#[test]
fn structural_errors_are_malformed() {
    let cases = [
        // URI with no EXTINF.
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\nseg.ts\n",
        // EXTINF with no URI.
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n#EXT-X-ENDLIST\n",
        // Two EXTINF in a row.
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n#EXTINF:4,\na.ts\n",
        // Missing target duration.
        "#EXTM3U\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n",
        // Non-numeric durations.
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:NaN,\na.ts\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:-1,\na.ts\n",
        // Stream without BANDWIDTH, or without URI.
        "#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=1x1\nv.m3u8\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n#EXT-X-STREAM-INF:BANDWIDTH=2\nv.m3u8\n",
        // Bad resolution.
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=1920\nv.m3u8\n",
        // Master and media tags mixed.
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n",
        // Media sequence after the first segment.
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-MEDIA-SEQUENCE:3\n",
        // Rendition without GROUP-ID.
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,NAME=\"x\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n",
    ];
    for text in cases {
        let e = parse_err(text);
        assert!(matches!(e, MediaError::Malformed(_)), "{text:?} gave {e:?}");
    }
}

#[test]
fn empty_vod_playlist_parses_but_has_no_track() {
    let m = media("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-ENDLIST\n");
    assert!(m.segments.is_empty());
    assert_eq!(plan_hls(&m, Quality::Best), Err(MediaError::NoTrack));
}
