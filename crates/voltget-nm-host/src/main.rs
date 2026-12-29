// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet Native Messaging host.
//!
//! The browser launches this process for `runtime.connectNative`, passing the
//! calling extension's identity on the command line, and talks to it over
//! stdio with 4-byte length-prefixed JSON frames. The host is a relay:
//!
//! ```text
//!  browser stdio ──► parse + validate envelope ──► per-user pipe ──► VoltGet
//!  browser stdio ◄────────────────────────────────  per-user pipe ◄── VoltGet
//! ```
//!
//! Rules this file enforces:
//!
//! * The caller must be an allowlisted extension, as asserted by the browser.
//!   Otherwise the host answers `forbidden` and exits without touching the pipe.
//! * Nothing is forwarded that does not parse as a protocol request. The app
//!   validates again; the host keeps malformed traffic from reaching it at all.
//! * No message content is ever logged. stdout carries frames only.
//! * The only process the host ever starts is VoltGet itself, from a fixed name
//!   in the host's own directory. No path, argument or command from a message
//!   is ever used.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use voltget_browser::frame::{read_frame, write_frame, FrameError};
use voltget_browser::origin::{Allowlist, CallerOrigin};
use voltget_browser::protocol::{
    parse_request, ErrorCode, HostPreface, ProtocolError, Response, ResponseEnvelope,
};
use voltget_browser::{pipe, PROTOCOL_VERSION};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

/// Executable names VoltGet may be installed under, next to the host.
#[cfg(windows)]
const APP_EXECUTABLES: &[&str] = &["VoltGet.exe"];
#[cfg(not(windows))]
const APP_EXECUTABLES: &[&str] = &["voltget"];

/// How long to wait for a freshly launched VoltGet to open its pipe.
const LAUNCH_WAIT: Duration = Duration::from_secs(15);

/// How long the first connection waits for a VoltGet that may already be
/// running. A request that may start VoltGet waits only briefly: no pipe means
/// VoltGet is not running, and every second spent retrying a missing pipe was
/// a second before its Progress window (round 93 E2E: 3.0 s of a 4.0 s
/// click → window on a cold start). Starting it while another host's launch
/// is still opening its pipe is harmless: the second launch is handed to the
/// running instance, and a `--from-browser` launch never shows its window
/// (`autostart::second_launch_shows`). A status check keeps the full wait.
fn first_connect_wait(launch: bool) -> Duration {
    if launch {
        Duration::from_millis(250)
    } else {
        pipe::DEFAULT_CONNECT_TIMEOUT
    }
}

fn log(msg: &str) {
    // stderr only: Chromium forwards it to its own log when logging is enabled,
    // and it can never corrupt the stdout frame stream.
    eprintln!("voltget-nm-host: {msg}");
}

/// DLLs from System32 only (audit run 3, F4; as VoltGet Setup, SEC-07): a
/// DLL beside voltget-nm-host.exe is never loaded, even if the folder it was
/// installed in held one it did not place. Static imports:
/// /DEPENDENTLOADFLAG:0x800 (build.rs).
#[cfg(windows)]
fn load_dlls_from_system32_only() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetDefaultDllDirectories(flags: u32) -> i32;
    }
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    // SAFETY: a process-wide setting with no pointers.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    #[cfg(windows)]
    load_dlls_from_system32_only();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Registration commands for installers and developers. A browser never
    // passes these: it passes an extension origin or a manifest path.
    if let Some(code) = registration_command(&args) {
        return code;
    }
    let mut stdout = tokio::io::stdout();
    let mut stdin = tokio::io::stdin();

    let Some(origin) = CallerOrigin::from_host_args(&args) else {
        log("launched without a recognisable browser caller");
        let _ = reply_error(&mut stdout, "", ErrorCode::Forbidden, "unrecognised caller").await;
        return ExitCode::from(2);
    };
    if !Allowlist::builtin().permits(&origin) {
        log("caller extension is not allowlisted");
        let _ = reply_error(&mut stdout, "", ErrorCode::Forbidden, "this extension is not allowed").await;
        return ExitCode::from(2);
    }

    let pipe_name = match pipe_name() {
        Ok(n) => n,
        Err(e) => {
            log(&format!("cannot determine the pipe name: {e}"));
            return ExitCode::from(1);
        }
    };

    let code = match run(origin, &pipe_name, &mut stdin, &mut stdout).await {
        Ok(()) => 0,
        Err(e) => {
            log(&e);
            1
        }
    };
    // Exit here rather than return: the runtime would wait for its blocking
    // read of stdin, which ends only when the browser next writes or closes
    // the port, so a host whose VoltGet went away would linger, connected,
    // relaying nothing. Every frame written has already been flushed.
    std::process::exit(code)
}

/// `--register chrome,edge,brave,firefox`, `--unregister …`, `--registration-status`.
/// Registers *this* executable. Per-user only; prints a line per browser.
fn registration_command(args: &[String]) -> Option<ExitCode> {
    use voltget_browser::registration::{default_manifest_dir, Registrar, TargetBrowser};

    let cmd = args.first()?.as_str();
    if !matches!(cmd, "--register" | "--unregister" | "--registration-status") {
        return None;
    }
    let Some(dir) = default_manifest_dir() else {
        #[cfg(not(target_os = "linux"))]
        eprintln!("LOCALAPPDATA is not set");
        #[cfg(target_os = "linux")]
        eprintln!("HOME is not set, or not an absolute path");
        return Some(ExitCode::from(1));
    };
    let registrar = Registrar::user(dir);
    // `all` registers every browser this user has set up; one named on the
    // command line that is not set up is a failure.
    let every = matches!(args.get(1).map(String::as_str), None | Some("all"));
    let browsers: Vec<TargetBrowser> = match args.get(1).map(String::as_str) {
        None | Some("all") => TargetBrowser::ALL.to_vec(),
        Some(list) => {
            let mut out = Vec::new();
            for name in list.split(',') {
                let b = match TargetBrowser::from_id(name.trim()) {
                    Some(b) => b,
                    None => {
                        let other = name.trim();
                        eprintln!("unknown browser: {other}");
                        return Some(ExitCode::from(2));
                    }
                };
                out.push(b);
            }
            out
        }
    };
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cannot locate this executable: {e}");
            return Some(ExitCode::from(1));
        }
    };
    // A layout from a build that shared one manifest between Chromium browsers
    // becomes per-browser first, exactly as the app does, so the two never
    // leave different layouts behind or disagree about what is set up.
    if let Err(e) = registrar.adopt_family_manifests() {
        eprintln!("could not move the shared native messaging manifest: {e}");
    }

    let mut failed = false;
    for b in browsers {
        let result = match cmd {
            "--register" => registrar
                .register(b, &exe, &Allowlist::builtin())
                .map(|p| format!("registered -> {}", p.display())),
            "--unregister" => registrar.unregister(b).map(|_| "unregistered".to_string()),
            // The browser's own state, as Options shows it: a key another
            // browser also reads does not make this one set up.
            _ => Ok(match (registrar.is_registered(b), registrar.registered_manifest(b)) {
                (true, Some(p)) => format!("registered -> {}", p.display()),
                _ => "not registered".to_string(),
            }),
        };
        match result {
            Ok(line) => println!("{b:?}: {line}"),
            Err(voltget_browser::registration::RegistrationError::NotSetUp(_, root)) if every => {
                println!("{b:?}: skipped, not set up for this user ({} is not there)", root.display());
            }
            Err(e) => {
                failed = true;
                eprintln!("{b:?}: {e}");
            }
        }
    }
    // Snap and Flatpak browsers cannot start a host outside their sandbox.
    if cmd == "--register" {
        for s in voltget_browser::registration::sandboxed_browsers_found() {
            println!(
                "{} ({:?}): not registered, a sandboxed browser cannot start VoltGet's host; install the distribution's own package to use the extension",
                s.id, s.packaging
            );
        }
    }
    Some(if failed { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

/// The pipe name. Debug builds accept an override so integration tests can
/// point the host at a private test pipe; release builds never read it.
fn pipe_name() -> std::io::Result<String> {
    #[cfg(debug_assertions)]
    if let Ok(name) = std::env::var("VOLTGET_BROWSER_PIPE_TEST") {
        return Ok(name);
    }
    pipe::pipe_name()
}

async fn reply_error<W: AsyncWrite + Unpin>(
    out: &mut W,
    id: &str,
    code: ErrorCode,
    message: &str,
) -> Result<(), FrameError> {
    let env = ResponseEnvelope::new(
        id,
        Response::Error(ProtocolError {
            code,
            message: message.to_string(),
        }),
    );
    write_frame(out, &env.to_bytes()).await
}

async fn run<R, W>(origin: CallerOrigin, pipe_name: &str, stdin: &mut R, stdout: &mut W) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send,
{
    // Wait for the extension's first message before touching the pipe or
    // launching anything: a port that opens and closes costs nothing.
    let first = match read_frame(stdin).await {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(()),
        Err(e) => return Err(format!("reading from the browser: {e}")),
    };

    // Launch VoltGet only when the request asks for it: a popup opening and
    // checking status must not start the app.
    let mut first = first;
    loop {
        let launch = parse_request(&first).map(|e| e.launch).unwrap_or(false);
        if let Some(conn) = connect_or_launch(pipe_name, launch).await {
            return relay(origin, conn, first, stdin, stdout).await;
        }
        // Answer the request so the extension can tell "VoltGet is not
        // running" from "the host is broken".
        let id = parse_request(&first).map(|e| e.id).unwrap_or_else(|(id, _)| id);
        let env = ResponseEnvelope::new(id, Response::AppUnavailable);
        let _ = write_frame(stdout, &env.to_bytes()).await;
        // Round 97 (B8): the extension sends every request on one port. A
        // request that may start VoltGet (a menu's Download with VoltGet)
        // queued behind one that may not (a status check) was never read: the
        // host ended here, and the browser downloaded the link itself. Each
        // later request is now taken as a first one, by its own `launch`.
        first = match read_frame(stdin).await {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(()),
            Err(e) => return Err(format!("reading from the browser: {e}")),
        };
    }
}

type PipeConn = pipe::Client;

async fn connect_or_launch(name: &str, launch: bool) -> Option<PipeConn> {
    if let Ok(c) = pipe::connect(name, first_connect_wait(launch)).await {
        return Some(c);
    }
    if !launch {
        return None;
    }
    let app = app_executable()?;
    log("VoltGet is not running; starting it");
    if let Err(e) = std::process::Command::new(&app)
        .arg("--from-browser")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        log(&format!("could not start VoltGet: {e}"));
        return None;
    }
    pipe::connect(name, LAUNCH_WAIT).await.ok()
}

/// VoltGet's executable, from a fixed list of names in the host's directory.
fn app_executable() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    APP_EXECUTABLES.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

async fn relay<R, W, P>(origin: CallerOrigin, conn: P, first: Vec<u8>, stdin: &mut R, stdout: &mut W) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send,
    P: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (mut pipe_rd, pipe_wr) = tokio::io::split(conn);
    let pipe_wr = Mutex::new(pipe_wr);
    let stdout = Mutex::new(stdout);

    let preface = HostPreface {
        host_v: PROTOCOL_VERSION,
        origin,
    };
    let preface = serde_json::to_vec(&preface).expect("preface serialises");
    write_frame(&mut *pipe_wr.lock().await, &preface)
        .await
        .map_err(|e| format!("writing the preface: {e}"))?;

    // Browser → app. Invalid frames are answered locally and never forwarded.
    let upstream = async {
        let mut next = Some(first);
        loop {
            let frame = match next.take() {
                Some(f) => f,
                None => match read_frame(stdin).await {
                    Ok(Some(f)) => f,
                    Ok(None) => return Ok::<(), String>(()),
                    Err(e) => return Err(format!("reading from the browser: {e}")),
                },
            };
            match parse_request(&frame) {
                Ok(_) => write_frame(&mut *pipe_wr.lock().await, &frame)
                    .await
                    .map_err(|e| format!("writing to VoltGet: {e}"))?,
                Err((id, err)) => {
                    let env = ResponseEnvelope::new(id, Response::Error(err));
                    write_frame(&mut **stdout.lock().await, &env.to_bytes())
                        .await
                        .map_err(|e| format!("writing to the browser: {e}"))?;
                }
            }
        }
    };

    // App → browser. The app's frames are its own responses; relayed as-is.
    let downstream = async {
        loop {
            match read_frame(&mut pipe_rd).await {
                Ok(Some(f)) => write_frame(&mut **stdout.lock().await, &f)
                    .await
                    .map_err(|e| format!("writing to the browser: {e}"))?,
                Ok(None) => return Ok::<(), String>(()),
                Err(e) => return Err(format!("reading from VoltGet: {e}")),
            }
        }
    };

    // Whichever side closes first ends the session; the browser reconnects.
    tokio::select! {
        r = upstream => r,
        r = downstream => r,
    }
}

#[cfg(test)]
mod round93_tests {
    use super::*;

    #[test]
    fn a_request_that_may_start_voltget_does_not_wait_out_a_missing_pipe() {
        assert!(first_connect_wait(true) <= Duration::from_millis(500));
        assert_eq!(first_connect_wait(false), pipe::DEFAULT_CONNECT_TIMEOUT);
        assert!(LAUNCH_WAIT >= Duration::from_secs(10), "a launched VoltGet still gets its time to open the pipe");
    }
}
