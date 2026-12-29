// SPDX-License-Identifier: AGPL-3.0-only
//! The real host binary, driven exactly as a browser drives it: command-line
//! origin, frames on stdin, frames on stdout, and a VoltGet stand-in on a
//! private test pipe.

#![cfg(any(windows, target_os = "linux"))]

use std::process::Stdio;
use std::time::Duration;

use voltget_browser::frame::{read_frame, write_frame};
use voltget_browser::origin::{CallerOrigin, CHROMIUM_EXTENSION_ID, FIREFOX_EXTENSION_ID};
use voltget_browser::pipe::{self, PipeListener};
use voltget_browser::protocol::{ErrorCode, HostPreface, Response, ResponseEnvelope};
use tokio::process::Command;

/// A pipe name unique to this test. The clock alone is not enough: Windows
/// time has 100 ns resolution, and parallel tests calling in the same tick got
/// the same name and connected to each other's listeners.
fn test_pipe() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-hosttest-{}-{seq}-{n:x}", pipe::pipe_name().unwrap(), std::process::id())
}

fn host(args: &[&str], pipe_name: &str) -> tokio::process::Child {
    Command::new(env!("CARGO_BIN_EXE_voltget-nm-host"))
        .args(args)
        .env("VOLTGET_BROWSER_PIPE_TEST", pipe_name)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

const STATUS: &[u8] = br#"{"v":1,"id":"s1","body":{"type":"status"}}"#;

#[tokio::test]
async fn relays_valid_frames_both_ways_and_stamps_the_browser_origin() {
    let name = test_pipe();
    let mut listener = PipeListener::bind(&name).unwrap();
    let origin = format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/");
    let mut child = host(&[&origin, "--parent-window=0"], &name);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    write_frame(&mut stdin, STATUS).await.unwrap();
    let mut app = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap();

    // The preface comes first, and the origin in it is the one from argv.
    let preface: HostPreface = serde_json::from_slice(&read_frame(&mut app).await.unwrap().unwrap()).unwrap();
    assert_eq!(preface.origin, CallerOrigin::Chromium(CHROMIUM_EXTENSION_ID.into()));
    assert_eq!(read_frame(&mut app).await.unwrap().unwrap(), STATUS);

    // A malformed frame is answered by the host itself and never reaches the app.
    write_frame(&mut stdin, br#"{"v":1,"id":"bad","body":{"type":"exec","data":{"cmd":"calc.exe"}}}"#)
        .await
        .unwrap();
    let local: ResponseEnvelope = serde_json::from_slice(&read_frame(&mut stdout).await.unwrap().unwrap()).unwrap();
    assert_eq!(local.id, "bad");
    assert!(matches!(local.body, Response::Error(ref e) if e.code == ErrorCode::BadRequest));

    // The app's response is relayed back verbatim.
    let reply = ResponseEnvelope::new("s1", Response::Unauthorized).to_bytes();
    write_frame(&mut app, &reply).await.unwrap();
    assert_eq!(read_frame(&mut stdout).await.unwrap().unwrap(), reply);

    // Only then does the next valid frame arrive at the app — the bad one was dropped.
    write_frame(&mut stdin, STATUS).await.unwrap();
    assert_eq!(read_frame(&mut app).await.unwrap().unwrap(), STATUS);

    // Closing the browser side ends the host.
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await.unwrap().unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn an_unlisted_extension_is_refused_before_the_pipe_is_touched() {
    let name = test_pipe();
    let mut listener = PipeListener::bind(&name).unwrap();
    let mut child = host(&["chrome-extension://abcdefghijklmnopabcdefghijklmnop/"], &name);
    let mut stdout = child.stdout.take().unwrap();

    let env: ResponseEnvelope = serde_json::from_slice(&read_frame(&mut stdout).await.unwrap().unwrap()).unwrap();
    assert!(matches!(env.body, Response::Error(ref e) if e.code == ErrorCode::Forbidden));
    let status = child.wait().await.unwrap();
    assert_eq!(status.code(), Some(2));
    let accepted = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
    assert!(accepted.is_err(), "a refused caller must never connect to the app: {accepted:?}");

    // Same for a Firefox caller with an id that is not ours, and for no caller.
    for args in [vec!["C:/m.json", "other@example.com"], vec![]] {
        let mut child = host(&args, &name);
        let mut stdout = child.stdout.take().unwrap();
        let env: ResponseEnvelope = serde_json::from_slice(&read_frame(&mut stdout).await.unwrap().unwrap()).unwrap();
        assert!(matches!(env.body, Response::Error(ref e) if e.code == ErrorCode::Forbidden), "{args:?}");
        assert_eq!(child.wait().await.unwrap().code(), Some(2));
    }
}

#[tokio::test]
async fn a_hostile_first_frame_ends_the_host_before_it_touches_the_pipe() {
    use tokio::io::AsyncWriteExt;
    let origin = format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/");
    // A length past the 1 MiB cap (refused from the length alone), a zero
    // length, and a frame cut short by the browser closing the port.
    let past_cap = ((voltget_browser::MAX_FRAME_BYTES as u32) + 1).to_ne_bytes().to_vec();
    let mut cut_short = 64u32.to_ne_bytes().to_vec();
    cut_short.extend_from_slice(br#"{"v":1"#);
    for (what, bytes) in [("oversized", past_cap), ("empty", 0u32.to_ne_bytes().to_vec()), ("truncated", cut_short)] {
        let name = test_pipe();
        let mut listener = PipeListener::bind(&name).unwrap();
        let mut child = host(&[&origin], &name);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&bytes).await.unwrap();
        drop(stdin);
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await.unwrap().unwrap();
        assert_eq!(status.code(), Some(1), "{what}: the host must fail, not carry on");
        let accepted = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        assert!(accepted.is_err(), "{what}: a broken first frame must never reach the app");
    }
}

#[tokio::test]
async fn an_oversized_frame_mid_session_ends_the_relay_without_forwarding_it() {
    use tokio::io::AsyncWriteExt;
    let name = test_pipe();
    let mut listener = PipeListener::bind(&name).unwrap();
    let origin = format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/");
    let mut child = host(&[&origin], &name);
    let mut stdin = child.stdin.take().unwrap();

    write_frame(&mut stdin, STATUS).await.unwrap();
    let mut app = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
    let _preface = read_frame(&mut app).await.unwrap().unwrap();
    assert_eq!(read_frame(&mut app).await.unwrap().unwrap(), STATUS);

    stdin.write_all(&((voltget_browser::MAX_FRAME_BYTES as u32) + 1).to_ne_bytes()).await.unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(1));
    // The app sees the session end, never a piece of the oversized frame.
    let next = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut app)).await.unwrap();
    assert!(matches!(next, Ok(None) | Err(_)), "{next:?}");
}

#[tokio::test]
async fn reports_app_unavailable_when_voltget_is_not_running() {
    let name = test_pipe(); // nobody listens on it
    let mut child = host(&["C:/m.json", FIREFOX_EXTENSION_ID], &name);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    write_frame(&mut stdin, STATUS).await.unwrap();
    let env: ResponseEnvelope = tokio::time::timeout(Duration::from_secs(20), read_frame(&mut stdout))
        .await
        .unwrap()
        .unwrap()
        .map(|f| serde_json::from_slice(&f).unwrap())
        .unwrap();
    assert_eq!(env.id, "s1");
    assert_eq!(env.body, Response::AppUnavailable);
}

/// Round 97 (B8): after answering "VoltGet is not running", the host keeps
/// reading the port: a later request (a menu's, which may start VoltGet) is
/// taken as a first one and reaches VoltGet once it is there.
#[tokio::test]
async fn a_request_after_app_unavailable_on_the_same_port_still_reaches_voltget() {
    let name = test_pipe(); // nobody listens on it yet
    let mut child = host(&["C:/m.json", FIREFOX_EXTENSION_ID], &name);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    write_frame(&mut stdin, STATUS).await.unwrap();
    let env: ResponseEnvelope = tokio::time::timeout(Duration::from_secs(20), read_frame(&mut stdout))
        .await
        .unwrap()
        .unwrap()
        .map(|f| serde_json::from_slice(&f).unwrap())
        .unwrap();
    assert_eq!(env.id, "s1");
    assert_eq!(env.body, Response::AppUnavailable);
    // VoltGet is up now; the next request on the same port goes through
    let mut listener = PipeListener::bind(&name).unwrap();
    const LATER: &[u8] = br#"{"v":1,"id":"a1","launch":true,"body":{"type":"status"}}"#;
    write_frame(&mut stdin, LATER).await.unwrap();
    let mut app = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await.expect("the host never came back for the later request").unwrap();
    let _preface = read_frame(&mut app).await.unwrap().unwrap();
    let got = read_frame(&mut app).await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&got).contains("\"a1\""), "{}", String::from_utf8_lossy(&got));
}

/// A session under way, with the preface and one frame through.
async fn session(name: &str) -> (tokio::process::Child, tokio::process::ChildStdin, tokio::process::ChildStdout, pipe::Server) {
    let mut listener = PipeListener::bind(name).unwrap();
    let origin = format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/");
    let mut child = host(&[&origin], name);
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    write_frame(&mut stdin, STATUS).await.unwrap();
    let mut app = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
    let _preface = read_frame(&mut app).await.unwrap().unwrap();
    assert_eq!(read_frame(&mut app).await.unwrap().unwrap(), STATUS);
    (child, stdin, stdout, app)
}

#[tokio::test]
async fn a_browser_gone_mid_frame_ends_the_host_and_the_app_sees_no_piece_of_it() {
    use tokio::io::AsyncWriteExt;
    let name = test_pipe();
    let (mut child, mut stdin, _stdout, mut app) = session(&name).await;
    stdin.write_all(&200u32.to_ne_bytes()).await.unwrap();
    stdin.write_all(&br#"{"v":1,"id":"h1","body":{"type":"handoff","data":{"#[..]).await.unwrap();
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(1), "a cut-off frame is a failure");
    let next = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut app)).await.unwrap();
    assert!(matches!(next, Ok(None) | Err(_)), "{next:?}");
}

#[tokio::test]
async fn a_host_killed_mid_frame_leaves_the_app_only_whole_frames() {
    use tokio::io::AsyncWriteExt;
    let name = test_pipe();
    let (mut child, mut stdin, _stdout, mut app) = session(&name).await;
    stdin.write_all(&200u32.to_ne_bytes()).await.unwrap();
    stdin.write_all(&br#"{"v":1,"id":"h1","body":{"type":"handoff","data":{"#[..]).await.unwrap();
    child.kill().await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut app)).await.unwrap();
    assert!(matches!(next, Ok(None) | Err(_)), "{next:?}");
}

/// VoltGet going away ends the host while the browser's port is still open,
/// so the extension sees the port close and reconnects, rather than talking
/// to a host that no longer relays anything.
#[tokio::test]
async fn the_app_going_away_ends_the_host_while_the_browser_is_still_connected() {
    use tokio::io::AsyncWriteExt;
    // Between answers (VoltGet quit), and half way through one (it crashed).
    for (what, cut) in [("between answers", false), ("mid-answer", true)] {
        let name = test_pipe();
        let (mut child, stdin, mut stdout, mut app) = session(&name).await;
        if cut {
            let reply = ResponseEnvelope::new("s1", Response::Unauthorized).to_bytes();
            app.write_all(&(reply.len() as u32).to_ne_bytes()).await.unwrap();
            app.write_all(&reply[..reply.len() / 2]).await.unwrap();
        }
        drop(app);
        let ended = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        drop(stdin);
        let Ok(status) = ended else {
            let after = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            panic!("{what}: the host was still running 10 s after VoltGet went away; once the browser closed its side: {after:?}");
        };
        let status = status.unwrap();
        assert_eq!(status.code(), Some(if cut { 1 } else { 0 }), "{what}");
        let next = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut stdout)).await.unwrap();
        assert!(matches!(next, Ok(None) | Err(_)), "{what}: {next:?}");
    }
}
