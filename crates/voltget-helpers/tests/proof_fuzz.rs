// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase C: what yt-dlp prints is untrusted (it repeats what
//! a site served), fuzzed with `test-support/fuzz/mutate.rs`. Its JSON is read
//! or refused, never a panic or a hang.

#[path = "../../../test-support/fuzz/mutate.rs"]
mod mutate;

use voltget_helpers::ytdlp;

#[test]
fn ytdlp_output_is_read_or_refused() {
    let seeds: &[&[u8]] = &[
        br#"{"id":"abc","title":"A video","duration":12.5,"is_live":false,"webpage_url":"https://v.example/watch?v=abc","formats":[{"format_id":"18","url":"https://cdn.example/18.mp4","ext":"mp4","vcodec":"avc1","acodec":"mp4a","width":640,"height":360,"tbr":500.0},{"format_id":"140","url":"https://cdn.example/a.m4a","ext":"m4a","vcodec":"none","acodec":"mp4a","abr":128}],"subtitles":{"en":[{"ext":"vtt","url":"https://cdn.example/en.vtt"}]}}"#,
        br#"{"_type":"playlist","entries":[{"id":"1"},{"id":"2"}]}"#,
        br#"{"id":"live","is_live":true,"formats":[{"format_id":"hls","url":"https://cdn.example/m.m3u8","protocol":"m3u8_native"}]}"#,
    ];
    let dict: &[&[u8]] = &[b"\"formats\":[", b"\"url\":\"", b"file:///", b"\"http_headers\":{", b"\"Cookie\":", b"NaN", b"1e400", b"-1", b"null", b"\"requested_formats\":[", b"\"fragments\":["];
    mutate::fuzz("ytdlp-json", seeds, dict, 1 << 18, |b| ytdlp::parse(b).is_ok());
}
