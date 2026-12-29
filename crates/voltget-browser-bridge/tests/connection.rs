// SPDX-License-Identifier: AGPL-3.0-only
//! The bridge's connection handler, driven frame by frame the way the native
//! host drives it, with nothing on the network: preface rules, hostile and
//! oversized frames, the rate limit, pairing replay and origin binding, and
//! handoff replay.
//!
//! Unlike `tests/bridge.rs` these need no LAN adapter: no download here ever
//! fetches anything (the one handoff is plain HTTP to a documentation address,
//! so it is held for the user's answer and never started).

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncWriteExt, DuplexStream};
use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_browser::frame::{read_frame, write_frame};
use voltget_browser::origin::{Allowlist, CallerOrigin, CHROMIUM_EXTENSION_ID, FIREFOX_EXTENSION_ID};
use voltget_browser::protocol::*;
use voltget_browser::MAX_FRAME_BYTES;
use voltget_browser_bridge::server::handle_connection;
use voltget_browser_bridge::BridgeService;

const INSTALL: &str = "0f1e2d3c-4b5a-4968-8778-695a4b3c2d1e";
const OTHER_INSTALL: &str = "1f1e2d3c-4b5a-4968-8778-695a4b3c2d1e";

struct Bridge {
    service: Arc<BridgeService>,
    core: Arc<VoltGetCore>,
    dir: std::path::PathBuf,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn bridge() -> Bridge {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "voltget-bridge-conn-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    tokio::fs::create_dir_all(dir.join("downloads")).await.unwrap();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    // No adapters: nothing in these tests may reach a network.
    cfg.interfaces = InterfaceSource::Fixed(vec![]);
    let core = Arc::new(VoltGetCore::start(cfg).await.unwrap());
    let service = Arc::new(BridgeService::new(core.clone(), &dir.join("state"), "3.0.0-test").unwrap());
    Bridge { service, core, dir }
}

fn chrome() -> CallerOrigin {
    CallerOrigin::Chromium(CHROMIUM_EXTENSION_ID.into())
}

fn firefox() -> CallerOrigin {
    CallerOrigin::Firefox(FIREFOX_EXTENSION_ID.into())
}

/// Open a connection to the handler; returns the host's end and the task.
fn connect(b: &Bridge) -> (DuplexStream, tokio::task::JoinHandle<Result<(), String>>) {
    let (host, app) = tokio::io::duplex(2 * MAX_FRAME_BYTES);
    let service = b.service.clone();
    let task = tokio::spawn(async move { handle_connection(app, &service, &Allowlist::builtin()).await });
    (host, task)
}

async fn preface(host: &mut DuplexStream, origin: CallerOrigin) {
    let p = HostPreface { host_v: 1, origin };
    write_frame(host, &serde_json::to_vec(&p).unwrap()).await.unwrap();
}

/// Send one raw frame and read the answer.
async fn ask_raw(host: &mut DuplexStream, frame: &[u8]) -> ResponseEnvelope {
    write_frame(host, frame).await.unwrap();
    let bytes = tokio::time::timeout(Duration::from_secs(10), read_frame(host))
        .await
        .expect("an answer within 10 s")
        .unwrap()
        .expect("an answer, not a closed connection");
    serde_json::from_slice(&bytes).unwrap()
}

async fn ask(host: &mut DuplexStream, id: &str, auth: Option<&Auth>, body: Request) -> Response {
    let env = RequestEnvelope {
        v: 1,
        id: id.into(),
        auth: auth.cloned(),
        launch: false,
        body,
    };
    let r = ask_raw(host, &serde_json::to_vec(&env).unwrap()).await;
    assert_eq!(r.id, id, "every answer carries its request's id");
    assert_eq!(r.v, 1);
    r.body
}

fn client(install_id: &str) -> ClientInfo {
    ClientInfo {
        browser: BrowserKind::Edge,
        browser_version: "153.0.4234.48".into(),
        extension_version: "0.1.0".into(),
        install_id: install_id.into(),
    }
}

/// The handler ended the connection: the task finished with an error and the
/// host's end reads end-of-stream.
async fn assert_closed(mut host: DuplexStream, task: tokio::task::JoinHandle<Result<(), String>>, why: &str) -> String {
    let result = tokio::time::timeout(Duration::from_secs(10), task).await.expect(why).unwrap();
    let err = result.expect_err(why);
    let next = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut host)).await.expect(why);
    assert!(matches!(next, Ok(None) | Err(_)), "{why}: the connection is still answering: {next:?}");
    err
}

// ── preface ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_connection_without_a_valid_preface_is_closed_unanswered() {
    let b = bridge().await;

    // A request where the preface belongs.
    let (mut host, task) = connect(&b);
    write_frame(&mut host, br#"{"v":1,"id":"s","body":{"type":"status"}}"#).await.unwrap();
    assert_closed(host, task, "a request instead of a preface").await;

    // A preface from a newer host, or with anything extra in it.
    for raw in [
        format!(r#"{{"host_v":2,"origin":{{"family":"chromium","extension_id":"{CHROMIUM_EXTENSION_ID}"}}}}"#),
        format!(r#"{{"host_v":1,"origin":{{"family":"chromium","extension_id":"{CHROMIUM_EXTENSION_ID}"}},"trusted":true}}"#),
        format!(r#"{{"host_v":1,"origin":{{"family":"safari","extension_id":"{CHROMIUM_EXTENSION_ID}"}}}}"#),
        r#"{"host_v":1}"#.to_string(),
        "not json".to_string(),
    ] {
        let (mut host, task) = connect(&b);
        write_frame(&mut host, raw.as_bytes()).await.unwrap();
        assert_closed(host, task, &raw).await;
    }

    // An extension VoltGet does not ship, in either family, and a known id
    // under the wrong family.
    for origin in [
        CallerOrigin::Chromium("abcdefghijklmnopabcdefghijklmnop".into()),
        CallerOrigin::Firefox("other@example.com".into()),
        CallerOrigin::Firefox(CHROMIUM_EXTENSION_ID.into()),
    ] {
        let (mut host, task) = connect(&b);
        preface(&mut host, origin.clone()).await;
        let err = assert_closed(host, task, &format!("{origin:?}")).await;
        assert!(err.contains("allowlist"), "{err}");
    }

    // An oversized preface is refused from its length alone.
    let (mut host, task) = connect(&b);
    host.write_all(&((MAX_FRAME_BYTES as u32) + 1).to_ne_bytes()).await.unwrap();
    assert_closed(host, task, "an oversized preface").await;
}

#[tokio::test]
async fn a_host_that_never_sends_its_preface_is_dropped() {
    let b = bridge().await;
    let (host, task) = connect(&b);
    let started = Instant::now();
    let err = assert_closed(host, task, "a silent host").await;
    assert!(err.contains("preface"), "{err}");
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(4) && waited < Duration::from_secs(9), "dropped after {waited:?}");
}

// ── frames after the preface ─────────────────────────────────────────────

#[tokio::test]
async fn hostile_frames_are_answered_and_an_oversized_one_ends_the_connection() {
    let b = bridge().await;
    let (mut host, task) = connect(&b);
    preface(&mut host, chrome()).await;

    // Unreadable and unknown requests get an error, and the connection lives.
    for (frame, code, id) in [
        (&b"not json"[..], ErrorCode::BadRequest, ""),
        (&br#"{"v":1,"id":"x1","body":{"type":"run_command","data":{"cmd":"calc.exe"}}}"#[..], ErrorCode::BadRequest, "x1"),
        (&br#"{"v":2,"id":"x2","body":{"type":"status"}}"#[..], ErrorCode::UnsupportedVersion, "x2"),
        (&br#"{"v":1,"id":"bad id","body":{"type":"status"}}"#[..], ErrorCode::BadRequest, ""),
    ] {
        let r = ask_raw(&mut host, frame).await;
        assert!(matches!(r.body, Response::Error(ref e) if e.code == code), "{}: {:?}", String::from_utf8_lossy(frame), r.body);
        assert_eq!(r.id, id);
        if let Response::Error(e) = &r.body {
            assert!(!e.message.contains("calc.exe"), "an error repeats what was sent: {}", e.message);
        }
    }
    // Anything that needs pairing is refused without it.
    assert_eq!(ask(&mut host, "s", None, Request::Status).await, Response::Unauthorized);

    // A frame larger than the protocol allows ends the connection.
    host.write_all(&((MAX_FRAME_BYTES as u32) + 1).to_ne_bytes()).await.unwrap();
    assert_closed(host, task, "an oversized frame").await;
}

#[tokio::test]
async fn a_frame_cut_short_ends_the_connection() {
    let b = bridge().await;
    let (mut host, task) = connect(&b);
    preface(&mut host, chrome()).await;
    host.write_all(&100u32.to_ne_bytes()).await.unwrap();
    host.write_all(b"{\"v\":1").await.unwrap();
    host.shutdown().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
    assert!(result.is_err(), "a truncated frame is an error, not a clean close");
}

#[tokio::test]
async fn a_flood_is_rate_limited_per_connection_and_a_new_connection_starts_fresh() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    // The limit is 300 per 10 s window. Every request inside it is answered
    // normally; the next is refused with `rate_limited`, keeping its id.
    let started = Instant::now();
    for i in 0..300 {
        assert_eq!(ask(&mut host, &format!("q{i}"), None, Request::Status).await, Response::Unauthorized, "request {i}");
    }
    assert!(started.elapsed() < Duration::from_secs(9), "the flood took too long to stay in one window");
    let r = ask_raw(&mut host, br#"{"v":1,"id":"over","body":{"type":"status"}}"#).await;
    assert_eq!(r.id, "over");
    assert!(matches!(r.body, Response::Error(ref e) if e.code == ErrorCode::RateLimited), "{:?}", r.body);

    let (mut fresh, _t) = connect(&b);
    preface(&mut fresh, chrome()).await;
    assert_eq!(ask(&mut fresh, "f", None, Request::Status).await, Response::Unauthorized);
}

// ── pairing over the connection ──────────────────────────────────────────

async fn pair_over(b: &Bridge, host: &mut DuplexStream, install: &str) -> (Auth, String) {
    let Response::PairPending(p) = ask(host, "p1", None, Request::PairRequest(PairRequest { client: client(install) })).await else {
        panic!("no pairing request")
    };
    assert!(b.service.resolve_pairing(&p.pairing_id, true));
    let poll = || Request::PairPoll(PairPoll {
        install_id: install.into(),
        pairing_id: p.pairing_id.clone(),
    });
    let Response::Paired(Paired { token }) = ask(host, "p2", None, poll()).await else { panic!("not paired") };
    (
        Auth {
            install_id: install.into(),
            token,
        },
        p.pairing_id,
    )
}

#[tokio::test]
async fn a_pairing_token_is_delivered_once_and_works_only_for_its_origin() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, pairing_id) = pair_over(&b, &mut host, INSTALL).await;
    assert!(matches!(ask(&mut host, "s", Some(&auth), Request::Status).await, Response::Status(_)));

    // Replaying the poll that delivered the token gets nothing more.
    let poll = Request::PairPoll(PairPoll {
        install_id: INSTALL.into(),
        pairing_id: pairing_id.clone(),
    });
    assert_eq!(ask(&mut host, "p3", None, poll).await, Response::PairExpired);

    // The same token on a connection the browser opened for another
    // extension is worthless, and so is someone else's install id with it.
    let (mut other, _t) = connect(&b);
    preface(&mut other, firefox()).await;
    assert_eq!(ask(&mut other, "s", Some(&auth), Request::Status).await, Response::Unauthorized);
    let borrowed = Auth {
        install_id: OTHER_INSTALL.into(),
        token: auth.token.clone(),
    };
    assert_eq!(ask(&mut host, "s", Some(&borrowed), Request::Status).await, Response::Unauthorized);

    // Another install cannot collect a pending pairing it did not request.
    let Response::PairPending(p) = ask(&mut host, "p4", None, Request::PairRequest(PairRequest { client: client(OTHER_INSTALL) })).await else {
        panic!("no pairing request")
    };
    assert!(b.service.resolve_pairing(&p.pairing_id, true));
    let stolen = Request::PairPoll(PairPoll {
        install_id: INSTALL.into(),
        pairing_id: p.pairing_id.clone(),
    });
    assert_eq!(ask(&mut host, "p5", None, stolen).await, Response::PairExpired);
    // From the other extension's connection, not even the right install id
    // collects it.
    let wrong_origin = Request::PairPoll(PairPoll {
        install_id: OTHER_INSTALL.into(),
        pairing_id: p.pairing_id.clone(),
    });
    assert_eq!(ask(&mut other, "p6", None, wrong_origin).await, Response::PairExpired);

    // Unpairing revokes at once, on every connection.
    assert_eq!(ask(&mut host, "u", Some(&auth), Request::Unpair).await, Response::Unpaired);
    let (mut again, _t2) = connect(&b);
    preface(&mut again, chrome()).await;
    assert_eq!(ask(&mut again, "s", Some(&auth), Request::Status).await, Response::Unauthorized);
}

// ── handoff replay ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_replayed_handoff_returns_the_same_download_and_is_private_to_its_profile() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;

    let handoff_id = "2b2b2b2b-2b2b-4b2b-8b2b-2b2b2b2b2b2b";
    // Plain HTTP from a site nobody trusted: accepted durably, then held for
    // the user's answer, so nothing is fetched (192.0.2.0/24 is TEST-NET-1).
    let handoff = || {
        Request::from(Handoff {
            handoff_id: handoff_id.into(),
            url: "http://192.0.2.10/file.bin".into(),
            referrer: None,
            file_name: Some("file.bin".into()),
            mime: None,
            total_bytes: None,
            private: false,
            cookies: vec![],
            user_agent: None,
            observed: None,
        })
    };
    let Response::HandoffAccepted(first) = ask(&mut host, "h1", Some(&auth), handoff()).await else { panic!("not accepted") };
    assert!(!first.duplicate);
    // The same frame again — a retry after a timeout, or a replay — creates
    // nothing new.
    let Response::HandoffAccepted(second) = ask(&mut host, "h2", Some(&auth), handoff()).await else { panic!("not accepted") };
    assert!(second.duplicate);
    assert_eq!(second.download_id, first.download_id);
    assert_eq!(b.core.list_downloads().await.len(), 1);

    let status = |id: &str| Request::HandoffStatus(HandoffRef { handoff_id: id.into() });
    assert_eq!(
        ask(&mut host, "q1", Some(&auth), status(handoff_id)).await,
        Response::HandoffState(HandoffStateOk {
            handoff_id: handoff_id.into(),
            download_id: Some(first.download_id),
        })
    );

    // Another paired profile that learnt the id can neither see nor release it.
    let (other_auth, _) = pair_over(&b, &mut host, OTHER_INSTALL).await;
    assert_eq!(
        ask(&mut host, "q2", Some(&other_auth), status(handoff_id)).await,
        Response::HandoffState(HandoffStateOk {
            handoff_id: handoff_id.into(),
            download_id: None,
        })
    );
    let release = Request::HandoffRelease(HandoffRef { handoff_id: handoff_id.into() });
    assert!(matches!(ask(&mut host, "r1", Some(&other_auth), release).await, Response::HandoffReleased(ref r) if !r.released));
    assert_eq!(b.core.list_downloads().await.len(), 1, "another profile removed the download");
}

// ── browser evidence (`observed`) ────────────────────────────────────────

const SIGNATURE: &str = "SIGSECRET4242";
const COOKIE_SECRET: &str = "COOKIESECRET4242";
/// Where the bytes came from: another TEST-NET-1 host, signed.
const SIGNED_HOST: &str = "192.0.2.77";

fn observed_handoff(handoff_id: &str, method: ObservedMethod) -> Request {
    Request::from(Handoff {
        handoff_id: handoff_id.into(),
        // The address the browser was asked for, before any redirect.
        url: "http://192.0.2.10/get/report.bin?id=7".into(),
        referrer: Some("https://portal.example.com/reports".into()),
        file_name: Some("report.bin".into()),
        mime: None,
        total_bytes: Some(1234),
        private: false,
        cookies: vec![],
        user_agent: None,
        observed: Some(Observed {
            final_url: format!("http://{SIGNED_HOST}/cdn/report.bin?Expires=1790000000&Signature={SIGNATURE}"),
            method,
            relation: ObservedRelation::Download,
            mime: Some("application/octet-stream".into()),
            total_bytes: Some(1234),
            cookies: vec![voltget_browser::validate::BrowserCookie {
                name: "cdn".into(),
                value: COOKIE_SECRET.into(),
                domain: SIGNED_HOST.into(),
                path: "/".into(),
                secure: false,
                host_only: true, partition: None,
            }],
        }),
    })
}

/// Every file under `dir`, as text, with its path.
fn files_under(dir: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p) {
                out.push((p, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
    }
    out
}

#[tokio::test]
async fn an_extension_without_evidence_still_hands_off() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;
    // Exactly what an extension from before `observed` sends.
    let raw = format!(
        r#"{{"v":1,"id":"old","auth":{{"install_id":"{INSTALL}","token":"{}"}},"body":{{"type":"handoff","data":{{"handoff_id":"3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c3c","url":"http://192.0.2.10/old.bin","referrer":null,"file_name":"old.bin","mime":null,"total_bytes":null,"private":false,"cookies":[]}}}}}}"#,
        auth.token
    );
    let r = ask_raw(&mut host, raw.as_bytes()).await;
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    assert!(!a.duplicate);
    assert_eq!(b.service.evidence_held(), 0, "nothing was observed");
    // The app says it understands evidence, so a new extension may send it.
    let Response::HelloOk(h) = ask(&mut host, "h", Some(&auth), Request::Hello(Hello { client: client(INSTALL) })).await else {
        panic!("no hello_ok")
    };
    assert!(h.features.iter().any(|f| f == "observed"));
}

#[tokio::test]
async fn evidence_is_held_in_memory_only_and_the_canonical_address_is_what_is_stored() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;
    let hid = "4d4d4d4d-4d4d-4d4d-8d4d-4d4d4d4d4d4d";

    let env = RequestEnvelope {
        v: 1,
        id: "e1".into(),
        auth: Some(auth.clone()),
        launch: false,
        body: observed_handoff(hid, ObservedMethod::Get),
    };
    write_frame(&mut host, &serde_json::to_vec(&env).unwrap()).await.unwrap();
    let answer = read_frame(&mut host).await.unwrap().unwrap();
    let text = String::from_utf8_lossy(&answer);
    assert!(
        !text.contains(SIGNATURE) && !text.contains(COOKIE_SECRET) && !text.contains(SIGNED_HOST),
        "the answer repeats the evidence: {text}"
    );
    let r: ResponseEnvelope = serde_json::from_slice(&answer).unwrap();
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };

    // The download is known by the address the browser was asked for.
    let d = b.core.get_download(voltget_app_api::DownloadId(a.download_id)).await.unwrap();
    assert_eq!(d.summary.url, "http://192.0.2.10/get/report.bin?id=7");
    // The evidence went with the download request, in memory, for the
    // resolver. The bridge keeps no copy of it, its cookies included
    // (API-D5): before, it held one for ten minutes that nothing read, in
    // memory a crash dump would carry.
    assert_eq!(b.service.evidence_held(), 0, "the bridge holds a copy of the browser evidence");
    let Request::Handoff(sent) = observed_handoff(hid, ObservedMethod::Get) else { unreachable!() };
    assert!(!format!("{:?}", sent.observed.unwrap()).contains(SIGNATURE), "Debug shows the address");

    // A replay keeps the first evidence and creates nothing.
    let Response::HandoffAccepted(again) = ask(&mut host, "e2", Some(&auth), observed_handoff(hid, ObservedMethod::Get)).await else {
        panic!("not accepted")
    };
    assert!(again.duplicate);

    // Nothing VoltGet wrote anywhere holds it: job store, pairing list,
    // policy, trusted sites, anything else under the state folder.
    let state = b.dir.join("state");
    let files = files_under(&state);
    assert!(
        files.iter().any(|(p, _)| p.file_name().is_some_and(|n| n == "voltget-jobs.json")),
        "the job store was not written: {:?}",
        files.iter().map(|(p, _)| p).collect::<Vec<_>>()
    );
    for (path, text) in &files {
        for secret in [SIGNATURE, COOKIE_SECRET, SIGNED_HOST] {
            assert!(!text.contains(secret), "{} holds {secret}", path.display());
        }
    }
    // Nor does what the app and its API list.
    let listed = format!("{:?}", b.core.list_downloads().await);
    assert!(!listed.contains(SIGNATURE) && !listed.contains(SIGNED_HOST));

    // Nor does a service over the same state.
    let restarted = BridgeService::new(b.core.clone(), &state, "3.0.0-test").unwrap();
    assert_eq!(restarted.evidence_held(), 0);

    // Releasing the handoff drops it at once.
    let release = Request::HandoffRelease(HandoffRef { handoff_id: hid.into() });
    assert!(matches!(ask(&mut host, "e3", Some(&auth), release).await, Response::HandoffReleased(_)));
    assert_eq!(b.service.evidence_held(), 0);
}

#[tokio::test]
async fn a_download_a_form_posted_stays_with_the_browser() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;
    for (i, method) in [ObservedMethod::Post, ObservedMethod::Other].into_iter().enumerate() {
        let hid = format!("5e5e5e5e-5e5e-4e5e-8e5e-5e5e5e5e5e5{i}");
        let r = ask(&mut host, "p", Some(&auth), observed_handoff(&hid, method)).await;
        assert!(
            matches!(r, Response::HandoffRejected(ref x) if x.reason == RejectReason::NotRepeatable),
            "{method:?}: {r:?}"
        );
    }
    assert!(b.core.list_downloads().await.is_empty(), "a POST result must never become a repeatable download");
}

#[tokio::test]
async fn hostile_evidence_refuses_the_handoff_and_leaves_nothing() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;
    type Change = fn(&mut Observed);
    let cases: [(&str, Change, RejectReason); 5] = [
        ("6f6f6f6f-6f6f-4f6f-8f6f-6f6f6f6f6f61", |o| o.final_url = format!("https://cdn.example.net/{}", "a".repeat(4096)), RejectReason::InvalidRequest),
        (
            "6f6f6f6f-6f6f-4f6f-8f6f-6f6f6f6f6f62",
            |o| {
                o.final_url = "http://127.0.0.1:9222/json".into();
                o.cookies.clear();
            },
            RejectReason::BlockedAddress,
        ),
        ("6f6f6f6f-6f6f-4f6f-8f6f-6f6f6f6f6f63", |o| o.cookies[0].domain = "bank.example".into(), RejectReason::InvalidRequest),
        ("6f6f6f6f-6f6f-4f6f-8f6f-6f6f6f6f6f64", |o| o.mime = Some("text/html\r\nX-Injected: 1".into()), RejectReason::InvalidRequest),
        ("6f6f6f6f-6f6f-4f6f-8f6f-6f6f6f6f6f65", |o| o.cookies[0].value = "a; admin=1".into(), RejectReason::InvalidRequest),
    ];
    for (hid, change, reason) in cases {
        let Request::Handoff(mut h) = observed_handoff(hid, ObservedMethod::Get) else { unreachable!() };
        change(h.observed.as_mut().unwrap());
        let r = ask(&mut host, "x", Some(&auth), Request::Handoff(h)).await;
        assert!(matches!(r, Response::HandoffRejected(ref x) if x.reason == reason), "{hid}: {r:?}");
        if let Response::HandoffRejected(x) = &r {
            assert!(!x.message.contains(SIGNATURE) && !x.message.contains(COOKIE_SECRET), "{}", x.message);
        }
    }
    // Shapes the protocol does not know are refused before anything reads them.
    let raw = format!(
        r#"{{"v":1,"id":"y","auth":{{"install_id":"{INSTALL}","token":"{}"}},"body":{{"type":"handoff","data":{{"handoff_id":"7a7a7a7a-7a7a-4a7a-8a7a-7a7a7a7a7a7a","url":"http://192.0.2.10/f","private":false,"observed":{{"final_url":"http://192.0.2.10/f","method":"get","relation":"download","headers":{{"authorization":"Bearer t"}}}}}}}}}}"#,
        auth.token
    );
    let r = ask_raw(&mut host, raw.as_bytes()).await;
    assert!(matches!(r.body, Response::Error(ref e) if e.code == ErrorCode::BadRequest), "{:?}", r.body);
    assert!(b.core.list_downloads().await.is_empty());
}

// ── a host that dies, and many handoffs (N-BRW-01) ───────────────────────

/// Plain HTTP to TEST-NET-1: accepted, then held for the user, never fetched.
fn held_handoff(n: u64) -> Request {
    Request::from(Handoff {
        handoff_id: format!("{n:08x}-0000-4000-8000-{n:012x}"),
        url: format!("http://192.0.2.10/file-{n}.bin"),
        referrer: None,
        file_name: Some(format!("file-{n}.bin")),
        mime: None,
        total_bytes: None,
        private: false,
        cookies: vec![],
        user_agent: None,
        observed: None,
    })
}

fn envelope(id: &str, auth: &Auth, body: Request) -> Vec<u8> {
    serde_json::to_vec(&RequestEnvelope {
        v: 1,
        id: id.into(),
        auth: Some(auth.clone()),
        launch: false,
        body,
    })
    .unwrap()
}

#[tokio::test]
async fn a_host_that_dies_mid_handoff_leaves_nothing_half_done_and_its_resend_counts_once() {
    let b = bridge().await;
    let (mut host, task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;

    // The host dies after the length and half the handoff.
    let frame = envelope("c1", &auth, held_handoff(1));
    host.write_all(&(frame.len() as u32).to_ne_bytes()).await.unwrap();
    host.write_all(&frame[..frame.len() / 2]).await.unwrap();
    drop(host);
    let ended = tokio::time::timeout(Duration::from_secs(10), task).await.expect("the handler ends").unwrap();
    assert!(ended.is_err(), "half a frame is an error, not a clean close");
    assert!(b.core.list_downloads().await.is_empty(), "half a handoff made a download");

    // The browser's resend on a new connection is the one that counts.
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let Response::HandoffAccepted(first) = ask(&mut host, "c2", Some(&auth), held_handoff(1)).await else { panic!("not accepted") };
    assert!(!first.duplicate);

    // The host dies after a whole handoff, before reading the answer: the
    // handoff stands, and its resend is recognised as the same one.
    let (mut host, task) = connect(&b);
    preface(&mut host, chrome()).await;
    write_frame(&mut host, &envelope("c3", &auth, held_handoff(2))).await.unwrap();
    drop(host);
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await.expect("the handler ends");
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let Response::HandoffAccepted(again) = ask(&mut host, "c4", Some(&auth), held_handoff(2)).await else { panic!("not accepted") };
    assert!(again.duplicate, "the resend made a second download");
    assert_eq!(b.core.list_downloads().await.len(), 2);
}

#[tokio::test]
async fn a_frame_exactly_at_the_cap_is_answered_and_the_connection_lives() {
    let b = bridge().await;
    let (mut host, _task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;
    let Request::Handoff(mut h) = held_handoff(3) else { unreachable!() };
    let bare = envelope("big", &auth, Request::Handoff(h.clone())).len();
    // A referrer long enough to make the frame exactly the cap.
    h.referrer = Some(format!("https://example.com/{}", "a".repeat(MAX_FRAME_BYTES - bare - r#""https://example.com/""#.len() + "null".len())));
    let frame = envelope("big", &auth, Request::Handoff(h));
    assert_eq!(frame.len(), MAX_FRAME_BYTES);
    let r = ask_raw(&mut host, &frame).await;
    assert!(matches!(r.body, Response::HandoffRejected(_) | Response::Error(_)), "{:?}", r.body);
    assert!(b.core.list_downloads().await.is_empty(), "an oversized field made a download");
    assert!(matches!(ask(&mut host, "s", Some(&auth), Request::Status).await, Response::Status(_)), "the connection still answers");
}

/// `VOLTGET_HANDOFF_ROUNDS` handoffs (1,000), a fresh connection every 250
/// as a browser's host would make, every tenth sent twice. Each is answered
/// within 10 s, each makes exactly one download, the resends make none, and
/// memory is sampled every 100.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-BRW-01 soak: VOLTGET_HANDOFF_ROUNDS (1000)"]
async fn a_thousand_handoffs_make_a_thousand_downloads_and_no_more() {
    let rounds: u64 = std::env::var("VOLTGET_HANDOFF_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1000);
    let private = || -> u64 {
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &format!("(Get-Process -Id {}).PrivateMemorySize64", std::process::id())])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0)
    };
    let b = bridge().await;
    let (mut host, mut task) = connect(&b);
    preface(&mut host, chrome()).await;
    let (auth, _) = pair_over(&b, &mut host, INSTALL).await;
    let mut ids = std::collections::BTreeSet::new();
    let mut slowest = Duration::ZERO;
    let mut batch = Instant::now();
    let base = private();
    for n in 0..rounds {
        if n > 0 && n % 250 == 0 {
            drop(host);
            let _ = tokio::time::timeout(Duration::from_secs(10), task).await.expect("the old connection ends");
            (host, task) = connect(&b);
            preface(&mut host, chrome()).await;
        }
        let asked = Instant::now();
        let Response::HandoffAccepted(a) = ask(&mut host, &format!("h{n}"), Some(&auth), held_handoff(1000 + n)).await else { panic!("handoff {n} not accepted") };
        slowest = slowest.max(asked.elapsed());
        assert!(!a.duplicate, "handoff {n}");
        assert!(ids.insert(a.download_id), "handoff {n} reused a download");
        if n % 10 == 0 {
            let Response::HandoffAccepted(r) = ask(&mut host, &format!("r{n}"), Some(&auth), held_handoff(1000 + n)).await else { panic!("resend {n} not accepted") };
            assert!(r.duplicate && r.download_id == a.download_id, "resend {n}");
        }
        if (n + 1) % 100 == 0 {
            eprintln!("N-BRW-01: {} handoffs, last 100 in {:?}, private {} MiB (+{} MiB)", n + 1, batch.elapsed(), private() >> 20, private().saturating_sub(base) >> 20);
            batch = Instant::now();
        }
    }
    assert_eq!(b.core.list_downloads().await.len() as u64, rounds);
    eprintln!("N-BRW-01: slowest answer {slowest:?}");
}
