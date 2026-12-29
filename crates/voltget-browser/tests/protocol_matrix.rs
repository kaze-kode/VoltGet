// SPDX-License-Identifier: AGPL-3.0-only
//! The protocol test matrix: every frame in `fixtures/requests-v1.txt` and the
//! hostile frames that cannot be written on one line, against what the host
//! and the app must do with them; and the wire contract in
//! `fixtures/protocol-v1-wire.json`, against the Rust types.
//!
//! Nothing here needs a browser, a pipe or a running VoltGet: these are the
//! rules both the native host and the bridge apply to each frame
//! (`frame::read_frame`, then `protocol::parse_request`, then the request's
//! own `validate`).

use voltget_browser::frame::{read_frame, write_frame, FrameError};
use voltget_browser::origin::{CallerOrigin, CHROMIUM_EXTENSION_ID, FIREFOX_EXTENSION_ID};
use voltget_browser::protocol::*;
use voltget_browser::validate::ValidationError;
use voltget_browser::MAX_FRAME_BYTES;
use tokio::io::AsyncWriteExt;

const CORPUS: &str = include_str!("fixtures/requests-v1.txt");
const WIRE: &str = include_str!("fixtures/protocol-v1-wire.json");

const INSTALL: &str = "123e4567-e89b-42d3-a456-426614174000";

struct Case {
    line: usize,
    name: String,
    expect: String,
    id: String,
    semantic: String,
    frame: Vec<u8>,
}

fn corpus() -> Vec<Case> {
    let token = "a".repeat(64);
    let id65 = "a".repeat(65);
    let mut out = Vec::new();
    for (i, raw) in CORPUS.lines().enumerate() {
        // A checkout may turn line ends into CRLF.
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(5, " ;; ").collect();
        assert_eq!(parts.len(), 5, "requests-v1.txt:{}: expected five fields: {line}", i + 1);
        let frame = parts[4]
            .replace("$INSTALL", INSTALL)
            .replace("$TOKEN", &token)
            .replace("$ID65", &id65);
        out.push(Case {
            line: i + 1,
            name: parts[0].to_string(),
            expect: parts[1].to_string(),
            id: if parts[2] == "-" { String::new() } else { parts[2].to_string() },
            semantic: parts[3].to_string(),
            frame: frame.into_bytes(),
        });
    }
    out
}

fn code_name(c: ErrorCode) -> &'static str {
    match c {
        ErrorCode::BadFrame => "bad_frame",
        ErrorCode::BadRequest => "bad_request",
        ErrorCode::UnsupportedVersion => "unsupported_version",
        ErrorCode::Forbidden => "forbidden",
        ErrorCode::RateLimited => "rate_limited",
        ErrorCode::Internal => "internal",
        ErrorCode::Cancelled => "cancelled",
        ErrorCode::Busy => "busy",
    }
}

fn validation_name(e: &ValidationError) -> &'static str {
    match e {
        ValidationError::TooLong { .. } => "too_long",
        ValidationError::Empty { .. } => "empty",
        ValidationError::ControlCharacters { .. } => "control_characters",
        ValidationError::InvalidUrl { .. } => "invalid_url",
        ValidationError::UnsupportedScheme { .. } => "unsupported_scheme",
        ValidationError::EmbeddedCredentials { .. } => "embedded_credentials",
        ValidationError::BlockedAddress { .. } => "blocked_address",
        ValidationError::InvalidId { .. } => "invalid_id",
        ValidationError::Cookie { .. } => "cookie",
        ValidationError::TooMany { .. } => "too_many",
    }
}

/// The request's own validation, as the bridge runs it before acting.
fn semantic(body: &Request) -> Option<Result<(), ValidationError>> {
    Some(match body {
        Request::Hello(h) => h.client.validate(),
        Request::PairRequest(p) => p.client.validate(),
        Request::Handoff(h) => h.validate().map(|_| ()),
        Request::Add(a) => a.validate().and_then(|_| a.items.iter().try_for_each(|i| i.validate().map(|_| ()))),
        _ => return None,
    })
}

#[test]
fn every_corpus_frame_gets_the_documented_answer() {
    let cases = corpus();
    assert!(cases.len() >= 60, "the corpus shrank: {} cases", cases.len());
    let mut failures = Vec::new();
    for c in &cases {
        let what = format!("requests-v1.txt:{} {:?}", c.line, c.name);
        match (parse_request(&c.frame), c.expect.strip_prefix("ok:")) {
            (Ok(env), Some(kind)) => {
                if env.body.kind() != kind {
                    failures.push(format!("{what}: parsed as {}, expected {kind}", env.body.kind()));
                    continue;
                }
                if env.id != c.id {
                    failures.push(format!("{what}: id {:?}, expected {:?}", env.id, c.id));
                }
                let got = match semantic(&env.body) {
                    None => "-".to_string(),
                    Some(Ok(())) => "ok".to_string(),
                    Some(Err(e)) => validation_name(&e).to_string(),
                };
                if !c.semantic.split('|').any(|s| s == got) {
                    failures.push(format!("{what}: validation gave {got}, expected {}", c.semantic));
                }
                // A request that parses survives a round trip unchanged: the
                // host relays the bytes it validated, and the app reads the
                // same value.
                let again = serde_json::to_vec(&env).unwrap();
                if parse_request(&again).as_ref().ok() != Some(&env) {
                    failures.push(format!("{what}: does not round-trip"));
                }
            }
            (Ok(env), None) => failures.push(format!("{what}: accepted as {}, expected {}", env.body.kind(), c.expect)),
            (Err((id, err)), None) => {
                if code_name(err.code) != c.expect {
                    failures.push(format!("{what}: {} ({}), expected {}", code_name(err.code), err.message, c.expect));
                }
                if id != c.id {
                    failures.push(format!("{what}: echoed id {id:?}, expected {:?}", c.id));
                }
                // An error never repeats what was sent: frames carry cookies.
                let frame = String::from_utf8_lossy(&c.frame);
                for secret in ["hunter2", "cookie_secret", "calc.exe", INSTALL, "aaaaaaaaaaaaaaaaaaaaaaaa"] {
                    if frame.contains(secret) && err.message.contains(secret) {
                        failures.push(format!("{what}: error message repeats {secret:?}"));
                    }
                }
            }
            (Err((_, err)), Some(kind)) => failures.push(format!("{what}: refused ({}: {}), expected {kind}", code_name(err.code), err.message)),
        }
    }
    assert!(failures.is_empty(), "{} of {} cases differ:\n{}", failures.len(), cases.len(), failures.join("\n"));
}

#[test]
fn hostile_frames_that_do_not_fit_on_a_line() {
    // Not UTF-8.
    let (id, e) = parse_request(b"{\"v\":1,\"id\":\"r\",\"body\":{\"type\":\"st\xffatus\"}}").unwrap_err();
    assert_eq!((id.as_str(), e.code), ("", ErrorCode::BadRequest));

    // Nesting far past serde_json's recursion limit is refused, not a stack
    // overflow that would take the host (and with it the browser port) down.
    for depth in [200usize, 100_000] {
        let deep = format!(r#"{{"v":1,"id":"deep","body":{}{}}}"#, "[".repeat(depth), "]".repeat(depth));
        let (id, e) = parse_request(deep.as_bytes()).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest, "depth {depth}");
        // The id is recovered from a shallow read only when that read
        // succeeds; it never makes the refusal fail.
        assert!(id.is_empty() || id == "deep");
        let deep_obj = format!(r#"{{"v":1,"id":"deep","body":{}1{}}}"#, r#"{"a":"#.repeat(depth), "}".repeat(depth));
        assert_eq!(parse_request(deep_obj.as_bytes()).unwrap_err().1.code, ErrorCode::BadRequest);
    }

    // A batch one past the limit parses, and is refused by its validation.
    let item = r#"{"url":"https://example.com/f","kind":"file"}"#;
    let items = vec![item; 201].join(",");
    let raw = format!(r#"{{"v":1,"id":"big","body":{{"type":"add","data":{{"items":[{items}],"private":false,"start":true}}}}}}"#);
    let Request::Add(add) = parse_request(raw.as_bytes()).unwrap().body else { panic!("not an add") };
    assert!(matches!(add.validate(), Err(ValidationError::TooMany { .. })));
    let items = vec![item; 200].join(",");
    let raw = format!(r#"{{"v":1,"id":"max","body":{{"type":"add","data":{{"items":[{items}],"private":false,"start":true}}}}}}"#);
    let Request::Add(add) = parse_request(raw.as_bytes()).unwrap().body else { panic!("not an add") };
    add.validate().unwrap();

    // 65 cookies is one too many, even when each is valid.
    let cookie = r#"{"name":"c","value":"v","domain":"example.com","path":"/","secure":true,"host_only":true}"#;
    for (n, ok) in [(64usize, true), (65, false)] {
        let cookies = vec![cookie; n].join(",");
        let raw = format!(
            r#"{{"v":1,"id":"ck","body":{{"type":"handoff","data":{{"handoff_id":"{INSTALL}","url":"https://example.com/f","private":false,"cookies":[{cookies}]}}}}}}"#
        );
        let Request::Handoff(h) = parse_request(raw.as_bytes()).unwrap().body else { panic!("not a handoff") };
        assert_eq!(h.validate().is_ok(), ok, "{n} cookies");
    }

    // Evidence: a final URL at the resolver's 4096-byte bound is taken, one
    // byte more is refused (the whole handoff, so the browser keeps it).
    for (len, ok) in [(4096usize, true), (4097, false)] {
        let base = "https://cdn.example.net/f?x=";
        let final_url = format!("{base}{}", "a".repeat(len - base.len()));
        let raw = format!(
            r#"{{"v":1,"id":"ev","body":{{"type":"handoff","data":{{"handoff_id":"{INSTALL}","url":"https://example.com/f","private":false,"observed":{{"final_url":"{final_url}","method":"get","relation":"download"}}}}}}}}"#
        );
        let Request::Handoff(h) = parse_request(raw.as_bytes()).unwrap().body else { panic!("not a handoff") };
        match h.validate() {
            Ok(_) => assert!(ok, "{len}-byte evidence URL accepted"),
            Err(e) => assert!(!ok && matches!(e, ValidationError::TooLong { .. }), "{len}: {e:?}"),
        }
    }
    // 65 evidence cookies, like the handoff's own, are too many.
    let cookies = vec![r#"{"name":"c","value":"v","domain":"cdn.example.net","path":"/","secure":true,"host_only":true}"#; 65].join(",");
    let raw = format!(
        r#"{{"v":1,"id":"ec","body":{{"type":"handoff","data":{{"handoff_id":"{INSTALL}","url":"https://example.com/f","private":false,"observed":{{"final_url":"https://cdn.example.net/f","method":"get","relation":"download","cookies":[{cookies}]}}}}}}}}"#
    );
    let Request::Handoff(h) = parse_request(raw.as_bytes()).unwrap().body else { panic!("not a handoff") };
    assert!(matches!(h.validate(), Err(ValidationError::TooMany { .. })));

    // A URL one byte over the cap.
    let long = format!("https://example.com/{}", "a".repeat(voltget_browser::validate::MAX_URL_BYTES));
    let raw = format!(r#"{{"v":1,"id":"u","body":{{"type":"handoff","data":{{"handoff_id":"{INSTALL}","url":"{long}","private":false}}}}}}"#);
    let Request::Handoff(h) = parse_request(raw.as_bytes()).unwrap().body else { panic!("not a handoff") };
    assert!(matches!(h.validate(), Err(ValidationError::TooLong { .. })));
}

#[tokio::test]
async fn frame_size_limits_hold_at_the_boundary() {
    // Exactly the cap is accepted.
    let body = vec![b' '; MAX_FRAME_BYTES];
    let (mut a, mut b) = tokio::io::duplex(MAX_FRAME_BYTES + 16);
    write_frame(&mut a, &body).await.unwrap();
    assert_eq!(read_frame(&mut b).await.unwrap().unwrap().len(), MAX_FRAME_BYTES);

    // One byte more is refused both ways, from the length alone.
    let (mut a, mut b) = tokio::io::duplex(64);
    assert!(matches!(write_frame(&mut a, &vec![b' '; MAX_FRAME_BYTES + 1]).await, Err(FrameError::TooLarge(_))));
    a.write_all(&((MAX_FRAME_BYTES as u32) + 1).to_ne_bytes()).await.unwrap();
    assert!(matches!(read_frame(&mut b).await, Err(FrameError::TooLarge(n)) if n == MAX_FRAME_BYTES + 1));

    // A length prefix cut short is truncation, not a clean end.
    for cut in 1..4 {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&7u32.to_ne_bytes()[..cut]).await.unwrap();
        drop(a);
        assert!(matches!(read_frame(&mut b).await, Err(FrameError::Truncated)), "{cut} length bytes");
    }

    // Frames arriving split into single bytes still reassemble.
    let (mut a, mut b) = tokio::io::duplex(1);
    let frame = br#"{"v":1,"id":"s","body":{"type":"status"}}"#;
    let writer = tokio::spawn(async move {
        let mut bytes = (frame.len() as u32).to_ne_bytes().to_vec();
        bytes.extend_from_slice(frame);
        for byte in bytes {
            a.write_all(&[byte]).await.unwrap();
        }
    });
    assert_eq!(read_frame(&mut b).await.unwrap().unwrap(), frame);
    writer.await.unwrap();
}

// ── the wire contract ────────────────────────────────────────────────────

fn wire() -> serde_json::Value {
    serde_json::from_str(WIRE).expect("protocol-v1-wire.json is JSON")
}

fn hid() -> String {
    INSTALL.to_string()
}

/// The Rust value for each named response in the wire file.
fn response_examples() -> Vec<(&'static str, ResponseEnvelope)> {
    let e = |id: &str, body| ResponseEnvelope::new(id, body);
    vec![
        (
            "hello_ok",
            e(
                "h1",
                Response::HelloOk(HelloOk {
                    app_name: "VoltGet".into(),
                    app_version: "3.0.0".into(),
                    protocol: 1,
                    paired: true,
                    features: vec!["client_state".into(), "user_agent".into(), "more_browsers".into(), "ffmpeg".into()],
                }),
            ),
        ),
        (
            "hello_ok_older_app",
            e(
                "h2",
                Response::HelloOk(HelloOk {
                    app_name: "VoltGet".into(),
                    app_version: "2.0.0".into(),
                    protocol: 1,
                    paired: false,
                    features: vec![],
                }),
            ),
        ),
        (
            "pair_pending",
            e(
                "p1",
                Response::PairPending(PairPending {
                    pairing_id: "0123456789abcdef0123456789abcdef".into(),
                    code: "K7Q-2MX".into(),
                    expires_in_secs: 120,
                }),
            ),
        ),
        ("paired", e("p2", Response::Paired(Paired { token: "a".repeat(64) }))),
        ("pair_denied", e("p3", Response::PairDenied)),
        ("pair_expired", e("p4", Response::PairExpired)),
        ("unpaired", e("u1", Response::Unpaired)),
        ("unauthorized", e("s0", Response::Unauthorized)),
        (
            "status",
            e(
                "s1",
                Response::Status(StatusOk {
                    app_version: "3.0.0".into(),
                    active: 2,
                    queued: 5,
                }),
            ),
        ),
        (
            "handoff_accepted",
            e(
                "d1",
                Response::HandoffAccepted(HandoffAccepted {
                    handoff_id: hid(),
                    download_id: 42,
                    duplicate: false,
                }),
            ),
        ),
        (
            "handoff_rejected",
            e(
                "d2",
                Response::HandoffRejected(HandoffRejected {
                    handoff_id: hid(),
                    reason: RejectReason::BlockedAddress,
                    message: "url points at a loopback or link-local address".into(),
                }),
            ),
        ),
        (
            "handoff_state_unknown",
            e(
                "d3",
                Response::HandoffState(HandoffStateOk {
                    handoff_id: hid(),
                    download_id: None,
                }),
            ),
        ),
        (
            "handoff_released",
            e(
                "d4",
                Response::HandoffReleased(HandoffReleased {
                    handoff_id: hid(),
                    released: true,
                }),
            ),
        ),
        (
            "added",
            e(
                "a1",
                Response::Added(Added {
                    results: vec![
                        AddResult {
                            index: 0,
                            download_id: Some(7),
                            error: None,
                        },
                        AddResult {
                            index: 1,
                            download_id: None,
                            error: Some("url is not a valid URL".into()),
                        },
                    ],
                }),
            ),
        ),
        ("client_state_ok", e("c1", Response::ClientStateOk)),
        (
            "media_analysis",
            e(
                "m1",
                Response::MediaAnalysis(MediaAnalysisOk {
                    analysis: serde_json::json!({
                        "analysis_id": "k3F9qA2mZx7Lw0bT",
                        "state": "ready",
                        "title": "Example talk",
                        "duration_secs": 754.2,
                        "engine": "native",
                        "video": [],
                        "audio": [],
                        "audio_languages": ["en"],
                        "subtitles": [],
                        "can_process": true,
                        "existing": []
                    }),
                }),
            ),
        ),
        (
            "media_progress",
            e(
                "m1",
                Response::MediaProgress(MediaAnalysisOk {
                    analysis: serde_json::json!({ "analysis_id": "k3F9qA2mZx7Lw0bT", "state": "ready", "video": [], "audio": [] }),
                }),
            ),
        ),
        ("media_cancelled", e("m4", Response::MediaCancelled)),
        (
            "media_queued_shown",
            e("m2", Response::MediaQueued(MediaQueued { download_id: None, confirmation: "shown".into() })),
        ),
        (
            "media_queued_started",
            e("m3", Response::MediaQueued(MediaQueued { download_id: Some(12), confirmation: "started".into() })),
        ),
        ("app_unavailable", e("s2", Response::AppUnavailable)),
        (
            "error_rate_limited",
            e(
                "s3",
                Response::Error(ProtocolError {
                    code: ErrorCode::RateLimited,
                    message: "too many requests".into(),
                }),
            ),
        ),
        (
            "error_unreadable",
            e(
                "",
                Response::Error(ProtocolError {
                    code: ErrorCode::BadRequest,
                    message: "malformed request: invalid JSON".into(),
                }),
            ),
        ),
    ]
}

#[test]
fn responses_match_the_wire_contract_exactly() {
    let wire = wire();
    let documented = wire["responses"].as_object().expect("responses");
    let examples = response_examples();
    for (name, env) in &examples {
        let expected = documented.get(*name).unwrap_or_else(|| panic!("{name} is not in protocol-v1-wire.json"));
        assert_eq!(&serde_json::to_value(env).unwrap(), expected, "{name}: the Rust value no longer serialises as documented");
        // And what is documented reads back as the same value.
        let back: ResponseEnvelope = serde_json::from_value(expected.clone()).unwrap();
        assert_eq!(&back, env, "{name}");
    }
    assert_eq!(documented.len(), examples.len(), "every documented response has a Rust example");
    // The error message for unreadable input is the one parse_request makes.
    let (_, err) = parse_request(b"not json").unwrap_err();
    assert_eq!(err.message, "malformed request: invalid JSON");
}

#[test]
fn every_response_variant_is_in_the_contract() {
    // Exhaustive: a new variant fails to compile here until it is added to
    // this list, and then fails the test until it is in the wire file.
    fn name(r: &Response) -> &'static str {
        match r {
            Response::HelloOk(_) => "hello_ok",
            Response::PairPending(_) => "pair_pending",
            Response::Paired(_) => "paired",
            Response::PairDenied => "pair_denied",
            Response::PairExpired => "pair_expired",
            Response::Unpaired => "unpaired",
            Response::Unauthorized => "unauthorized",
            Response::Status(_) => "status",
            Response::HandoffAccepted(_) => "handoff_accepted",
            Response::HandoffRejected(_) => "handoff_rejected",
            Response::HandoffState(_) => "handoff_state",
            Response::HandoffReleased(_) => "handoff_released",
            Response::Added(_) => "added",
            Response::ClientStateOk => "client_state_ok",
            Response::MediaAnalysis(_) => "media_analysis",
            Response::MediaQueued(_) => "media_queued",
            Response::MediaProgress(_) => "media_progress",
            Response::MediaCancelled => "media_cancelled",
            Response::AppUnavailable => "app_unavailable",
            Response::Error(_) => "error",
        }
    }
    let covered: std::collections::BTreeSet<&str> = response_examples().iter().map(|(_, e)| name(&e.body)).collect();
    for t in [
        "hello_ok", "pair_pending", "paired", "pair_denied", "pair_expired", "unpaired", "unauthorized", "status",
        "handoff_accepted", "handoff_rejected", "handoff_state", "handoff_released", "added", "client_state_ok",
        "media_analysis", "media_progress", "media_cancelled", "media_queued", "app_unavailable", "error",
    ] {
        assert!(covered.contains(t), "{t} has no example in the wire contract");
    }
}

#[test]
fn enumerations_and_preface_match_the_wire_contract() {
    let wire = wire();
    let names = |v: &serde_json::Value| -> Vec<String> { v.as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect() };
    let ser = |v: serde_json::Value| v.as_str().unwrap().to_string();

    let reasons = [
        RejectReason::InvalidRequest,
        RejectReason::BlockedAddress,
        RejectReason::PrivateNotAllowed,
        RejectReason::StoreFailure,
        RejectReason::BrowserNotAccepted,
        RejectReason::Internal,
        RejectReason::NotRepeatable,
    ];
    assert_eq!(reasons.iter().map(|r| ser(serde_json::to_value(r).unwrap())).collect::<Vec<_>>(), names(&wire["reject_reasons"]));
    let codes = [
        ErrorCode::BadFrame,
        ErrorCode::BadRequest,
        ErrorCode::UnsupportedVersion,
        ErrorCode::Forbidden,
        ErrorCode::RateLimited,
        ErrorCode::Internal,
        ErrorCode::Cancelled,
        ErrorCode::Busy,
    ];
    assert_eq!(codes.iter().map(|c| ser(serde_json::to_value(c).unwrap())).collect::<Vec<_>>(), names(&wire["error_codes"]));
    let browsers = [
        BrowserKind::Chrome,
        BrowserKind::Edge,
        BrowserKind::Brave,
        BrowserKind::Firefox,
        BrowserKind::Opera,
        BrowserKind::Vivaldi,
        BrowserKind::OtherChromium,
    ];
    assert_eq!(browsers.iter().map(|b| ser(serde_json::to_value(b).unwrap())).collect::<Vec<_>>(), names(&wire["browsers"]));
    let qualities = [
        Quality::Best,
        Quality::P2160,
        Quality::P1440,
        Quality::P1080,
        Quality::P720,
        Quality::P480,
        Quality::P360,
        Quality::Audio,
        Quality::Mp3,
    ];
    assert_eq!(qualities.iter().map(|q| ser(serde_json::to_value(q).unwrap())).collect::<Vec<_>>(), names(&wire["qualities"]));
    let kinds = [AddKind::File, AddKind::MediaPage, AddKind::Stream];
    assert_eq!(kinds.iter().map(|k| ser(serde_json::to_value(k).unwrap())).collect::<Vec<_>>(), names(&wire["add_kinds"]));
    assert_eq!(FEATURES.iter().map(|f| f.to_string()).collect::<Vec<_>>(), names(&wire["features"]));
    let methods = [ObservedMethod::Get, ObservedMethod::Post, ObservedMethod::Other];
    assert_eq!(methods.iter().map(|m| ser(serde_json::to_value(m).unwrap())).collect::<Vec<_>>(), names(&wire["observed_methods"]));
    let relations = [ObservedRelation::Download, ObservedRelation::Navigation, ObservedRelation::Subresource, ObservedRelation::Manifest];
    assert_eq!(relations.iter().map(|r| ser(serde_json::to_value(r).unwrap())).collect::<Vec<_>>(), names(&wire["observed_relations"]));

    // A handoff carrying evidence parses, validates, and round-trips exactly.
    let raw = serde_json::to_vec(&wire["handoff_with_observed"]).unwrap();
    let env = parse_request(&raw).unwrap();
    let Request::Handoff(h) = &env.body else { panic!("not a handoff") };
    h.validate().unwrap();
    let o = h.observed.as_ref().unwrap();
    assert!(o.repeatable());
    assert_eq!((o.method, o.relation), (ObservedMethod::Get, ObservedRelation::Download));
    assert_eq!(serde_json::to_value(&env).unwrap(), wire["handoff_with_observed"]);
    // Its Debug never shows the signed address or a cookie value.
    let dbg = format!("{o:?}");
    assert!(!dbg.contains("Signature") && !dbg.contains("cdn.example.net") && !dbg.contains("\"v\""), "{dbg}");

    for (key, origin) in [
        ("host_preface_chromium", CallerOrigin::Chromium(CHROMIUM_EXTENSION_ID.into())),
        ("host_preface_firefox", CallerOrigin::Firefox(FIREFOX_EXTENSION_ID.into())),
    ] {
        let p = HostPreface { host_v: 1, origin };
        assert_eq!(serde_json::to_value(&p).unwrap(), wire[key], "{key}");
        assert_eq!(serde_json::from_value::<HostPreface>(wire[key].clone()).unwrap(), p);
    }
    // A preface carries nothing else.
    let mut extra = wire["host_preface_chromium"].clone();
    extra["token"] = "x".into();
    assert!(serde_json::from_value::<HostPreface>(extra).is_err());
}
