// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase C: the native-messaging frame parser, fuzzed from
//! the protocol corpus (`tests/fixtures/requests-v1.txt`) with
//! `test-support/fuzz/mutate.rs`.
//!
//! Anything a browser, or something pretending to be one, sends is answered:
//! parsed and valid, or refused, never a panic or a hang. A refusal never
//! echoes the frame (it may carry cookies): a canary value planted in frames
//! never appears in an error message.

#[path = "../../../test-support/fuzz/mutate.rs"]
mod mutate;

use voltget_browser::protocol::parse_request;

const CANARY: &str = "C4N4RY7SECRET";

fn corpus() -> Vec<Vec<u8>> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/requests-v1.txt");
    let text = std::fs::read_to_string(path).unwrap();
    let mut frames: Vec<Vec<u8>> = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| l.splitn(5, ";;").nth(4).map(|f| f.trim().as_bytes().to_vec()))
        .collect();
    assert!(frames.len() > 20, "the corpus shrank to {} frames", frames.len());
    // Frames carrying a secret where a browser would put one.
    frames.push(format!(r#"{{"v":1,"id":"r1","kind":"handoff","url":"https://x.example/f.zip","cookies":[{{"name":"sid","value":"{CANARY}"}}]}}"#).into_bytes());
    frames.push(format!(r#"{{"v":1,"id":"r2","kind":"handoff","url":"https://x.example/f.zip","headers":{{"Authorization":"Bearer {CANARY}"}}}}"#).into_bytes());
    frames
}

#[test]
fn every_frame_is_parsed_or_refused_without_echoing_it() {
    let seeds = corpus();
    let refs: Vec<&[u8]> = seeds.iter().map(Vec::as_slice).collect();
    let canary_value = format!("\"{CANARY}\"");
    let dict: &[&[u8]] = &[
        canary_value.as_bytes(), b"\"v\":", b"\"id\":", b"\"kind\":", b"\"url\":", b"\"cookies\":[", b"\"observed\":{", b"\"final_url\":",
        b"\"method\":\"POST\"", b"\"body\":", b"null", b"true", b"{}", b"[]", b"\\u0000", b"\\ud800", b"javascript:", b"file:///C:/",
    ];
    mutate::fuzz("browser-frame", &refs, dict, 1 << 16, |b| match parse_request(b) {
        Ok(env) => {
            let _ = format!("{env:?}");
            true
        }
        Err((id, err)) => {
            assert!(!err.message.contains(CANARY), "a refusal echoed the frame's secret: {:?}", err.message);
            assert!(!id.contains(CANARY) || std::str::from_utf8(b).is_ok_and(|s| s.contains(&format!("\"id\":\"{id}\""))), "id {id:?} not taken from the id field");
            false
        }
    });
}
