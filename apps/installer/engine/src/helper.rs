// SPDX-License-Identifier: AGPL-3.0-only
//! The elevated helper: what it accepts, and nothing more.
//!
//! The helper is `VoltGet-Setup.exe` started by UAC for an *All users*
//! install. It treats the setup that drives it as untrusted (any program
//! running as the user could be driving it) and accepts exactly:
//!
//! | Request | Meaning |
//! |---|---|
//! | `begin { dir, desktop_shortcut, language }` | install VoltGet for all users into `dir`; `language`: one of the installer's LCIDs, or none |
//! | `run_stage { stage }` | the next stage, in order |
//! | `commit` / `rollback` | finish or undo |
//! | `cancel` | stop at the next safe point (then the setup asks rollback) |
//!
//! There is no file, path-to-copy, registry, command or payload field. The
//! helper installs **its own** embedded payload (in its own image, which
//! Windows keeps from being modified while it runs) and verifies every hash
//! itself; it re-validates the folder for machine scope, refuses a second
//! machine copy, and computes every key and shortcut path from constants and
//! its own known folders. A line that is not exactly one of these requests —
//! an unknown request, an unknown field, a wrong type, a stage out of order,
//! a second begin — ends the session.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::existing;
use crate::lang;
use crate::payload::Payload;
use crate::plan::{InstallRequest, Side};
use crate::scope::{self, same_path, Scope};
use crate::sys::{self, System};
use crate::txn::{ErrorKind, Event, InstallError, Txn, Warning};
use crate::Stage;

pub const PROTOCOL: u32 = 1;
/// The longest request line accepted.
pub const MAX_LINE: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "req", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Begin {
        dir: String,
        desktop_shortcut: bool,
        /// An LCID of [`lang::LANGUAGES`]: only ever the data of the fixed
        /// `InstallerLanguage` value.
        #[serde(default)]
        language: Option<u32>,
    },
    RunStage { stage: Stage },
    Commit,
    Rollback,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Hello { protocol: u32, version: String },
    Progress { event: Event },
    Ok,
    Error { error: InstallError },
    Committed { warnings: Vec<Warning> },
    RolledBack { failures: Vec<String> },
}

/// Parse one request line strictly: exactly one known request with exactly
/// its fields.
pub fn parse(line: &str) -> Result<Request, String> {
    if line.len() > MAX_LINE {
        return Err("request too long".into());
    }
    let v: serde_json::Value = serde_json::from_str(line).map_err(|_| "not a request".to_string())?;
    let obj = v.as_object().ok_or("not a request")?;
    let kind = obj.get("req").and_then(|r| r.as_str()).ok_or("not a request")?;
    let allowed: &[&str] = match kind {
        "begin" => &["req", "dir", "desktop_shortcut", "language"],
        "run_stage" => &["req", "stage"],
        "commit" | "rollback" | "cancel" => &["req"],
        other => return Err(format!("unsupported request {other:?}")),
    };
    if let Some(k) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("unsupported field {k:?}"));
    }
    serde_json::from_value(v).map_err(|e| format!("malformed request: {e}"))
}

/// Validate `begin` inside the elevated process: a machine-scope folder by
/// every rule, and the machine's existing VoltGet folder if there is one.
pub fn validate_begin(sys: &System, payload: &Payload, dir: &str, desktop_shortcut: bool, language: Option<u32>) -> Result<InstallRequest, InstallError> {
    if let Some(l) = language {
        if lang::by_lcid(l).is_none() {
            return Err(InstallError::new(ErrorKind::Internal, None, format!("unsupported installer language {l}")));
        }
    }
    let max = scope::max_dir_len(payload.manifest.longest_path());
    let checked = scope::check(Scope::Machine, dir, &sys.places, &sys::fs::DiskProbe, max)
        .map_err(|p| InstallError::new(ErrorKind::Folder { problem: p.clone() }, None, p.message()))?;
    let installed = existing::find(sys);
    let decision = existing::decide(&installed, Scope::Machine, &payload.manifest.version);
    match &decision {
        d if !d.allowed() && !matches!(d, existing::Decision::OtherScope { .. }) => {
            return Err(InstallError::new(ErrorKind::Conflict, None, d.message().unwrap_or_default()));
        }
        _ => {}
    }
    if let Some(fixed) = decision.fixed_dir() {
        if !same_path(fixed, &checked.path) {
            return Err(InstallError::new(ErrorKind::Conflict, None, "VoltGet is already installed for all users in another folder; updates keep that folder."));
        }
    } else if checked.has_voltget {
        return Err(InstallError::new(ErrorKind::Conflict, None, "That folder holds a VoltGet that is not registered on this PC. Choose another folder."));
    }
    check_ancestors(sys, payload, &checked.path)?;
    Ok(InstallRequest { scope: Scope::Machine, dir: checked.path, desktop_shortcut, start_with_windows: false, language })
}

/// A new all-users install outside Program Files: no folder above it may be
/// one a standard user could rename (SEC-02). An existing install is updated
/// where it is. Every path that installs for all users runs this: the UAC
/// helper (`validate_begin`) and a setup that is already elevated
/// (`Txn::begin`), which never meets the helper.
pub(crate) fn check_ancestors(sys: &System, payload: &Payload, dir: &std::path::Path) -> Result<(), InstallError> {
    if !sys.protect_dirs || !sys.lock().ancestors || !crate::plan::needs_protection(Scope::Machine, dir, &sys.places) {
        return Ok(());
    }
    let installed = existing::find(sys);
    let decision = existing::decide(&installed, Scope::Machine, &payload.manifest.version);
    if decision.fixed_dir().is_some_and(|fixed| same_path(fixed, dir)) {
        return Ok(());
    }
    if let Some(a) = crate::sys::acl::unsafe_ancestor(dir) {
        let m = format!("Other users could rename or change the permissions of {}, so a program everyone runs cannot be installed below it. Choose a folder in Program Files, or one directly on a drive that only administrators control.", a.display());
        return Err(InstallError::new(ErrorKind::Unsafe, None, m));
    }
    Ok(())
}

/// Serve one session: hello, then requests until commit or rollback (or the
/// setup goes away, which rolls back). `version` is the payload's.
pub fn serve<R: Read + Send + 'static, W: Write>(sys: &System, payload: &Payload, requests: R, mut events: W) -> Result<(), String> {
    let send = |w: &mut W, r: &Reply| -> Result<(), String> {
        let mut line = serde_json::to_string(r).map_err(|e| e.to_string())?;
        line.push('\n');
        w.write_all(line.as_bytes()).and_then(|_| w.flush()).map_err(|e| e.to_string())
    };
    send(&mut events, &Reply::Hello { protocol: PROTOCOL, version: payload.manifest.version.clone() })?;

    // A reader thread: Cancel takes effect at once; everything else queues.
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<Result<Request, String>>();
    {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let mut r = BufReader::new(requests.take(64 * 1024 * 1024));
            loop {
                let mut line = String::new();
                match r.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(Err("the setup went away".into()));
                        return;
                    }
                    Ok(_) => {
                        let parsed = parse(line.trim_end());
                        if parsed == Ok(Request::Cancel) {
                            cancel.store(true, Ordering::SeqCst);
                            continue;
                        }
                        let stop = parsed.is_err();
                        let _ = tx.send(parsed);
                        if stop {
                            return;
                        }
                    }
                }
            }
        });
    }

    let mut txn: Option<Txn> = None;
    loop {
        let req = match rx.recv().unwrap_or_else(|_| Err("the setup went away".into())) {
            Ok(r) => r,
            // A bad request or a vanished setup: undo whatever was done.
            Err(m) => {
                if let Some(t) = txn.take() {
                    let failures = t.rollback();
                    let _ = send(&mut events, &Reply::RolledBack { failures });
                }
                let _ = send(&mut events, &Reply::Error { error: InstallError::new(ErrorKind::Internal, None, m.clone()) });
                return Err(m);
            }
        };
        let answer;
        match (req, txn.is_some()) {
            (Request::Begin { dir, desktop_shortcut, language }, false) => match validate_begin(sys, payload, &dir, desktop_shortcut, language).and_then(|r| Txn::begin(sys, payload, r, Some(Side::Install))) {
                Ok(t) => {
                    txn = Some(t);
                    answer = Reply::Ok;
                }
                Err(e) => {
                    send(&mut events, &Reply::Error { error: e })?;
                    return Ok(());
                }
            },
            (Request::RunStage { stage }, true) => {
                let t = txn.as_mut().unwrap();
                // Progress goes out as the work happens.
                let r = t.run_stage(stage, &cancel, &mut |e: Event| {
                    let _ = send(&mut events, &Reply::Progress { event: e });
                });
                answer = match r {
                    Ok(()) => Reply::Ok,
                    Err(e) => Reply::Error { error: e },
                };
            }
            (Request::Commit, true) => {
                let t = txn.take().unwrap();
                match t.commit() {
                    Ok(w) => send(&mut events, &Reply::Committed { warnings: w })?,
                    Err(e) => send(&mut events, &Reply::Error { error: e })?,
                }
                return Ok(());
            }
            (Request::Rollback, _) => {
                let failures = txn.take().map(|t| t.rollback()).unwrap_or_default();
                send(&mut events, &Reply::RolledBack { failures })?;
                return Ok(());
            }
            (other, _) => {
                if let Some(t) = txn.take() {
                    let failures = t.rollback();
                    let _ = send(&mut events, &Reply::RolledBack { failures });
                }
                let err = InstallError::new(ErrorKind::Internal, None, format!("request out of order: {other:?}"));
                let _ = send(&mut events, &Reply::Error { error: err });
                return Err("request out of order".into());
            }
        }
        // The setup ended while this ran, so nobody will ask for a rollback:
        // an all-users folder must not stay half old and half new (RC4).
        if let Err(m) = send(&mut events, &answer) {
            if let Some(t) = txn.take() {
                t.rollback();
            }
            return Err(m);
        }
    }
}

/// The path a `begin` named, normalised, for the setup's own display.
pub fn normal_dir(dir: &str) -> Option<PathBuf> {
    scope::check_syntax(dir, 240).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::tests::fixture_payload;
    use crate::txn::tests::Sandbox;
    use crate::{names, Hive};

    #[test]
    fn only_the_typed_requests_parse() {
        assert_eq!(
            parse(r#"{"req":"begin","dir":"C:\\Program Files\\VoltGet","desktop_shortcut":true}"#).unwrap(),
            Request::Begin { dir: r"C:\Program Files\VoltGet".into(), desktop_shortcut: true, language: None }
        );
        assert_eq!(
            parse(r#"{"req":"begin","dir":"C:\\Program Files\\VoltGet","desktop_shortcut":true,"language":1025}"#).unwrap(),
            Request::Begin { dir: r"C:\Program Files\VoltGet".into(), desktop_shortcut: true, language: Some(1025) }
        );
        assert_eq!(parse(r#"{"req":"run_stage","stage":"core_engine"}"#).unwrap(), Request::RunStage { stage: Stage::CoreEngine });
        for bad in [
            r#"{"req":"copy_file","from":"a","to":"b"}"#,
            r#"{"req":"delete_path","path":"C:\\Windows"}"#,
            r#"{"req":"write_registry","key":"HKLM\\x","value":"y"}"#,
            r#"{"req":"run_command","cmd":"calc"}"#,
            r#"{"req":"begin","dir":"C:\\VoltGet","desktop_shortcut":true,"source":"C:\\evil\\payload.bin"}"#,
            r#"{"req":"begin","dir":"C:\\VoltGet","desktop_shortcut":"yes"}"#,
            r#"{"req":"begin","dir":"C:\\VoltGet","desktop_shortcut":true,"language":"..\\..\\Run"}"#,
            r#"{"req":"begin","dir":"C:\\VoltGet","desktop_shortcut":true,"language":-1}"#,
            r#"{"req":"run_stage","stage":"install_service"}"#,
            r#"{"req":"commit","force":true}"#,
            r#"["begin"]"#,
            "not json",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(parse(&format!(r#"{{"req":"begin","dir":"{}","desktop_shortcut":true}}"#, "a".repeat(5000))).is_err(), "length limit");
    }

    fn session(sys: &System, payload: &Payload, lines: &[&str]) -> Vec<Reply> {
        let input = lines.iter().map(|l| format!("{l}\n")).collect::<String>().into_bytes();
        let mut out = Vec::new();
        let _ = serve(sys, payload, std::io::Cursor::new(input), &mut out);
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn begin(dir: &std::path::Path) -> String {
        serde_json::to_string(&Request::Begin { dir: dir.display().to_string(), desktop_shortcut: true, language: Some(1041) }).unwrap()
    }

    #[test]
    fn a_malicious_destination_is_refused_inside_the_helper() {
        let sb = Sandbox::new("helper-dest");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-dest", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let places = &sys.places;
        for dir in [
            places.windows.join("System32"),
            places.profile.join("VoltGet"),
            places.program_data.join("VoltGet"),
            places.program_files.join(r"VoltGet\..\..\Windows"),
            places.program_files.clone(),
            PathBuf::from(r"\\attacker\share\VoltGet"),
            PathBuf::from(r"C:\CON\VoltGet"),
        ] {
            let replies = session(sys, &p, &[&begin(&dir)]);
            assert!(matches!(replies.last(), Some(Reply::Error { .. })), "{}: {replies:?}", dir.display());
            assert!(!dir.join("VoltGet.exe").exists());
        }
    }

    #[test]
    fn a_junction_in_the_destination_is_refused() {
        let sb = Sandbox::new("helper-junction");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-junction", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        // A standard user prepares D:\Apps\link -> somewhere it should never
        // write, then asks for D:\Apps\link\VoltGet.
        let apps = sb.root.join("Apps");
        let target = sb.root.join("Protected");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let ok = std::process::Command::new("cmd").args(["/d", "/c", "mklink", "/J"]).arg(apps.join("link")).arg(&target).stdout(std::process::Stdio::null()).status().unwrap().success();
        assert!(ok);
        let dir = apps.join(r"link\VoltGet");
        let replies = session(sys, &p, &[&begin(&dir), r#"{"req":"run_stage","stage":"core_engine"}"#]);
        assert!(replies.iter().any(|r| matches!(r, Reply::Error { error } if error.kind == ErrorKind::Unsafe)), "{replies:?}");
        assert!(!target.join("VoltGet").exists(), "nothing created through the link");
        std::fs::remove_dir(apps.join("link")).unwrap();
    }

    #[test]
    fn an_unsupported_or_out_of_order_request_ends_the_session_and_undoes_it() {
        let sb = Sandbox::new("helper-order");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-order", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let dir = sb.root.join(r"Apps\VoltGet");
        let replies = session(sys, &p, &[&begin(&dir), r#"{"req":"run_stage","stage":"core_engine"}"#, r#"{"req":"write_registry","key":"x"}"#]);
        assert!(matches!(replies.last(), Some(Reply::Error { .. })));
        assert!(replies.iter().any(|r| matches!(r, Reply::RolledBack { failures } if failures.is_empty())));
        assert!(!dir.join("VoltGet.exe").exists(), "the stage that ran was undone");
        // Skipping a stage, or beginning twice.
        let replies = session(sys, &p, &[&begin(&dir), r#"{"req":"run_stage","stage":"network_layer"}"#]);
        assert!(replies.iter().any(|r| matches!(r, Reply::Error { .. })));
        let replies = session(sys, &p, &[&begin(&dir), &begin(&dir)]);
        assert!(matches!(replies.last(), Some(Reply::Error { .. })));
        assert!(!dir.join("VoltGet.exe").exists());
    }

    #[test]
    fn a_whole_machine_install_through_the_helper_protocol() {
        let sb = Sandbox::new("helper-full");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-full", "3.1.0");
        let p = Payload::parse(&bytes).unwrap();
        let dir = sys.places.default_dir(Scope::Machine);
        let mut lines = vec![begin(&dir)];
        for s in Stage::ALL {
            lines.push(serde_json::to_string(&Request::RunStage { stage: s }).unwrap());
        }
        lines.push(r#"{"req":"commit"}"#.into());
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let replies = session(sys, &p, &refs);
        assert!(matches!(replies.first(), Some(Reply::Hello { version, .. }) if version == "3.1.0"));
        assert!(matches!(replies.last(), Some(Reply::Committed { .. })), "{replies:?}");
        assert!(dir.join("VoltGet.exe").is_file());
        assert_eq!(sys.reg.get(Hive::Machine, names::UNINSTALL_KEY, "VoltGetScope"), Some(crate::RegValue::Sz("machine".into())));
        assert!(sys.places.start_menu_common.join("VoltGet.lnk").is_file() && sys.places.desktop_public.join("VoltGet.lnk").is_file());
        // The chosen language, machine-wide (as SHCTX was for NSIS).
        assert_eq!(sys.reg.get(Hive::Machine, names::VOLTGET_KEY, "InstallerLanguage"), Some(crate::RegValue::Sz("1041".into())));
        // The helper writes nothing for "the user": no Run value, no HKCU entry.
        assert!(sys.reg.get(Hive::User, names::RUN_KEY, "VoltGet").is_none());
        assert!(sys.reg.values(Hive::User, names::UNINSTALL_KEY).is_none());
        assert!(sys.reg.values(Hive::User, names::VOLTGET_KEY).is_none());
        // A second machine copy in another folder is refused.
        let other = sb.root.join(r"Apps\VoltGet2");
        let replies = session(sys, &p, &[&begin(&other)]);
        assert!(matches!(replies.last(), Some(Reply::Error { error }) if error.kind == ErrorKind::Conflict));
    }

    #[test]
    fn a_language_outside_the_installers_is_refused_before_anything_happens() {
        let sb = Sandbox::new("helper-lang");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-lang", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let dir = sys.places.default_dir(Scope::Machine);
        for l in [0u32, 1045, 0x7fff_ffff] {
            let line = serde_json::to_string(&Request::Begin { dir: dir.display().to_string(), desktop_shortcut: true, language: Some(l) }).unwrap();
            let replies = session(sys, &p, &[&line, r#"{"req":"run_stage","stage":"core_engine"}"#]);
            assert!(matches!(replies.get(1), Some(Reply::Error { .. })), "{l}: {replies:?}");
            assert!(!dir.exists(), "{l}: nothing created");
            assert!(sys.reg.values(Hive::Machine, names::VOLTGET_KEY).is_none());
        }
    }

    #[test]
    fn a_setup_that_vanishes_mid_install_leaves_nothing() {
        let sb = Sandbox::new("helper-vanish");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-vanish", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let dir = sys.places.default_dir(Scope::Machine);
        let replies = session(sys, &p, &[&begin(&dir), r#"{"req":"run_stage","stage":"core_engine"}"#]);
        assert!(replies.iter().any(|r| matches!(r, Reply::RolledBack { .. })), "{replies:?}");
        assert!(!dir.join("VoltGet.exe").exists());
    }

    /// RC4: the setup ends while a stage runs. The answer cannot be sent, and
    /// no one is left to ask for a rollback: the helper does it unasked.
    #[test]
    fn a_setup_that_ends_while_a_stage_runs_leaves_nothing() {
        /// Takes `left` lines, then is a pipe whose other end has gone.
        struct Broken(usize);
        impl Write for Broken {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.0 -= b.iter().filter(|c| **c == b'\n').count();
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sb = Sandbox::new("helper-broken");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-broken", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let dir = sys.places.default_dir(Scope::Machine);
        let input = format!("{}\n{}\n{}\n", begin(&dir), r#"{"req":"run_stage","stage":"core_engine"}"#, r#"{"req":"run_stage","stage":"network_layer"}"#);
        // Hello and the answer to `begin` still arrive.
        assert!(serve(sys, &p, std::io::Cursor::new(input.into_bytes()), Broken(2)).is_err());
        assert!(!dir.exists(), "half an installation stayed");
    }

    /// RC4: what an all-users install that was cut off left is undone by the
    /// next one, through the same checks setup makes.
    #[test]
    fn an_interrupted_all_users_install_can_be_run_again() {
        let sb = Sandbox::new("helper-again");
        let sys = sb.sys();
        let bytes = fixture_payload("helper-again", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let dir = sys.places.default_dir(Scope::Machine);
        let r = validate_begin(sys, &p, &dir.display().to_string(), true, None).unwrap();
        let mut t = Txn::begin(sys, &p, r, Some(Side::Install)).unwrap();
        for s in &Stage::ALL[..2] {
            t.run_stage(*s, &AtomicBool::new(false), &mut |_| {}).unwrap();
        }
        crate::txn::tests::die(t);
        let mut lines = vec![begin(&dir)];
        lines.extend(Stage::ALL.map(|s| serde_json::to_string(&Request::RunStage { stage: s }).unwrap()));
        lines.push(r#"{"req":"commit"}"#.into());
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let replies = session(sys, &p, &refs);
        assert!(matches!(replies.last(), Some(Reply::Committed { .. })), "{replies:?}");
        assert!(dir.join("VoltGet.exe").is_file());
    }
}
