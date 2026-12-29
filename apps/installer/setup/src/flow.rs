// SPDX-License-Identifier: AGPL-3.0-only
//! One install, start to finish, for either scope.
//!
//! * Just me: one transaction in this (unelevated) process.
//! * All users: the elevated helper runs the install side, stage by stage,
//!   over the private channel; this process runs the user's own side (Start
//!   with Windows, this user's browser hosts) between the helper's stages, so
//!   a stage is ticked only when both halves of it are done. Any failure or a
//!   cancel undoes both.
//!
//! Progress is the two sides' real units over the plan's total. Nothing here
//! reports success the engine has not reported.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use voltget_installer::existing::{self, Decision};
use voltget_installer::helper::{Reply, Request};
use voltget_installer::payload::Payload;
use voltget_installer::plan::{self, InstallRequest, Side};
use voltget_installer::scope::{self, FolderProblem, Scope};
use voltget_installer::sys::pipe::{Channel, Pipe};
use voltget_installer::sys::shell::{self, Elevation};
use voltget_installer::sys::{self as esys, System};
use voltget_installer::txn::{ErrorKind, Event, InstallError, Txn, Warning};
use voltget_installer::{lang, names, Stage};

use crate::log;

/// What the user chose (or the command line said).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub scope: Scope,
    pub dir: String,
    pub desktop: bool,
    pub launch: bool,
    pub autostart: bool,
    /// The installer language's tag, recorded for VoltGet's first launch;
    /// `None` records nothing.
    #[serde(default)]
    pub language: Option<String>,
}

/// Why an install did not happen, as facts the window words in the user's
/// language (`ui/locales`, `fail.*` and `folder.*`). The log keeps English.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Failure {
    /// Installing here would downgrade, or cross scopes.
    Conflict { decision: Decision },
    /// An update keeps the installed copy's folder.
    ElsewhereInstalled,
    Folder { problem: FolderProblem },
    /// The folder holds a VoltGet no install entry knows.
    Unregistered,
    /// The install never began; `why` says which part failed.
    NotStarted { why: &'static str },
    /// Windows could not start the elevated part (not a declined prompt).
    ElevationFailed { code: u32 },
    /// The engine's error, after rollback.
    Engine { error: ErrorKind },
}

/// A note on a successful install (`ui/locales`, `warning.*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Notice {
    BrowserLater,
    SystemPartial,
    NotLaunched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Done { warnings: Vec<Notice>, dir: PathBuf, launched: bool },
    Declined,
    InUse,
    /// `technical`: the engine's own words, English, for the details line
    /// and the log; `rollback`: what could not be undone.
    Failed { failure: Failure, retry: bool, technical: String, rollback: Vec<String> },
}

impl Outcome {
    /// A conflict with what is installed (the silent exit code 4).
    pub fn is_conflict(&self) -> bool {
        matches!(self, Outcome::Failed { failure: Failure::Conflict { .. } | Failure::ElsewhereInstalled | Failure::Engine { error: ErrorKind::Conflict }, .. })
    }
}

pub trait Sink: Send + Sync {
    fn progress(&self, percent: f64, states: &[(Stage, &'static str)], current: Option<Stage>);
}

pub struct NoSink;

impl Sink for NoSink {
    fn progress(&self, _: f64, _: &[(Stage, &'static str)], _: Option<Stage>) {}
}

/// What another thread may do to a running install: ask it to stop.
#[derive(Default)]
pub struct Control {
    pub cancel: AtomicBool,
    helper: Mutex<Option<Arc<Mutex<Pipe>>>>,
}

impl Control {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(p) = self.helper.lock().unwrap().clone() {
            let _ = send(&p, &Request::Cancel);
        }
    }
}

/// Stage ticks and one percentage over both sides.
struct Tracker<'a> {
    sink: &'a dyn Sink,
    total: u64,
    install: u64,
    me: u64,
    states: [(Stage, &'static str); 5],
    current: Option<Stage>,
}

impl<'a> Tracker<'a> {
    fn new(sink: &'a dyn Sink, total: u64) -> Tracker<'a> {
        Tracker { sink, total: total.max(1), install: 0, me: 0, states: Stage::ALL.map(|s| (s, "pending")), current: None }
    }

    fn emit(&self) {
        // Never 100% before the transaction is committed.
        let pct = ((self.install + self.me) as f64 / self.total as f64 * 100.0).min(99.0);
        self.sink.progress(pct, &self.states, self.current);
    }

    fn started(&mut self, s: Stage) {
        self.current = Some(s);
        self.states[s.index()].1 = "active";
        self.emit();
    }

    fn finished(&mut self, s: Stage) {
        self.states[s.index()].1 = "done";
        self.current = None;
        self.emit();
    }
}

fn send(p: &Arc<Mutex<Pipe>>, r: &Request) -> Result<(), String> {
    let mut line = serde_json::to_string(r).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut g = p.lock().unwrap();
    g.write_all(line.as_bytes()).and_then(|_| g.flush()).map_err(|e| format!("the elevated helper stopped answering: {e}"))
}

fn notice(w: &Warning) -> Notice {
    match w.stage {
        Stage::BrowserIntegration => Notice::BrowserLater,
        _ => Notice::SystemPartial,
    }
}

/// The failure for an engine error, with what rollback could not undo.
pub fn failed(e: &InstallError, rollback: &[String]) -> Outcome {
    let retry = !matches!(e.kind, ErrorKind::Folder { .. } | ErrorKind::Unsafe | ErrorKind::Payload | ErrorKind::Journal | ErrorKind::Conflict);
    Outcome::Failed { failure: Failure::Engine { error: e.kind.clone() }, retry, technical: e.message.clone(), rollback: rollback.to_vec() }
}

fn plain_failure(failure: Failure, technical: impl Into<String>, retry: bool) -> Outcome {
    Outcome::Failed { failure, retry, technical: technical.into(), rollback: Vec::new() }
}

fn not_started(why: &'static str, technical: impl Into<String>, retry: bool) -> Outcome {
    plain_failure(Failure::NotStarted { why }, technical, retry)
}

/// The checked request for a choice, or why it cannot be installed.
pub fn resolve(sys: &System, payload: &Payload, c: &Choice) -> Result<InstallRequest, Outcome> {
    let installed = existing::find(sys);
    let d = existing::decide(&installed, c.scope, &payload.manifest.version);
    if !d.allowed() {
        return Err(plain_failure(Failure::Conflict { decision: d.clone() }, d.message().unwrap_or_default(), false));
    }
    let max = scope::max_dir_len(payload.manifest.longest_path());
    let checked = scope::check(c.scope, &c.dir, &sys.places, &esys::fs::DiskProbe, max).map_err(|p| plain_failure(Failure::Folder { problem: p.clone() }, p.message(), false))?;
    if let Some(fixed) = d.fixed_dir() {
        if !scope::same_path(fixed, &checked.path) {
            return Err(plain_failure(Failure::ElsewhereInstalled, "VoltGet is already installed in another folder; updates keep that folder.", false));
        }
    } else if checked.has_voltget {
        return Err(plain_failure(Failure::Unregistered, "That folder holds a VoltGet that is not registered on this PC.", false));
    }
    let language = c.language.as_deref().and_then(lang::by_tag).map(|l| l.lcid);
    Ok(InstallRequest { scope: c.scope, dir: checked.path, desktop_shortcut: c.desktop, start_with_windows: c.autostart, language })
}

/// VoltGet's own executables in `dir`, which must not be running.
pub fn exes(dir: &Path) -> Vec<PathBuf> {
    vec![dir.join(names::APP_EXE), dir.join("voltget-cli.exe")]
}

/// Run one install. `wait_for_exit`: the in-app updater has just told
/// VoltGet to quit; give it time before calling it "running".
pub fn run(sys: &System, payload: &Payload, c: &Choice, ctl: &Control, sink: &dyn Sink, wait_for_exit: bool) -> Outcome {
    ctl.cancel.store(false, Ordering::SeqCst);
    let req = match resolve(sys, payload, c) {
        Ok(r) => r,
        Err(o) => return o,
    };
    log::line(&format!("install: scope {} version {} default folder {} language {:?}", req.scope.id(), payload.manifest.version, scope::same_path(&req.dir, &sys.places.default_dir(req.scope)), req.language));

    let deadline = Instant::now() + if wait_for_exit { Duration::from_secs(30) } else { Duration::ZERO };
    loop {
        match esys::rm::holders(&exes(&req.dir)) {
            Ok(h) if h.is_empty() => break,
            Ok(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(500)),
            Ok(_) => return Outcome::InUse,
            Err(e) => {
                log::line(&format!("restart manager: {e}"));
                break;
            }
        }
    }

    let result = if req.scope == Scope::Machine && !shell::is_elevated() { machine(sys, payload, &req, ctl, sink) } else { local(sys, payload, &req, ctl, sink) };
    match result {
        Ok(warnings) => {
            let mut w: Vec<Notice> = Vec::new();
            for x in &warnings {
                log::line(&format!("warning: {:?}: {}", x.stage, x.message));
                if !w.contains(&notice(x)) {
                    w.push(notice(x));
                }
            }
            let mut launched = false;
            if c.launch {
                match shell::launch_as_user(&plan::app_exe(&req.dir), "") {
                    Ok(()) => launched = true,
                    Err(e) => {
                        log::line(&format!("launch: {e}"));
                        w.push(Notice::NotLaunched);
                    }
                }
            }
            log::line("install: committed");
            Outcome::Done { warnings: w, dir: req.dir.clone(), launched }
        }
        Err(o) => {
            if let Outcome::Failed { failure, technical, rollback, .. } = &o {
                log::line(&format!("install failed: {failure:?}: {technical}; not undone: {rollback:?}"));
            }
            o
        }
    }
}

/// Just me (or an all-users install by an already elevated setup): one
/// transaction, here.
fn local(sys: &System, payload: &Payload, req: &InstallRequest, ctl: &Control, sink: &dyn Sink) -> Result<Vec<Warning>, Outcome> {
    let mut t = Txn::begin(sys, payload, req.clone(), None).map_err(|e| failed(&e, &[]))?;
    let mut tr = Tracker::new(sink, t.total_units());
    for s in Stage::ALL {
        tr.started(s);
        let r = t.run_stage(s, &ctl.cancel, &mut |e| {
            if let Event::Units { done, .. } = e {
                tr.install = done;
                tr.emit();
                #[cfg(feature = "sandbox")]
                qa_pace();
            }
        });
        if let Err(e) = r {
            let f = t.rollback();
            return Err(failed(&e, &f));
        }
        tr.finished(s);
    }
    t.commit().map_err(|e| failed(&e, &[]))
}

/// QA builds only: `VOLTGET_SETUP_TEST_STEP_MS` slows every step, so the
/// end-to-end run (`qa/native-e2e.ps1`) can stop an install part-way.
#[cfg(feature = "sandbox")]
fn qa_pace() {
    if let Some(ms) = std::env::var("VOLTGET_SETUP_TEST_STEP_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(Duration::from_millis(ms.min(2_000)));
    }
}

fn launch_helper(exe: &Path, params: &str) -> Elevation {
    #[cfg(feature = "sandbox")]
    {
        if std::env::var("VOLTGET_SETUP_TEST_UAC").as_deref() == Ok("decline") {
            return Elevation::Declined;
        }
        if std::env::var_os("VOLTGET_SETUP_SANDBOX").is_some() {
            return shell::run_as_invoker(exe, params);
        }
    }
    shell::run_elevated(exe, params)
}

/// All users from an unelevated setup: the elevated helper and this user's
/// own side, stage by stage.
fn machine(sys: &System, payload: &Payload, req: &InstallRequest, ctl: &Control, sink: &dyn Sink) -> Result<Vec<Warning>, Outcome> {
    let steps = plan::plan(&payload.manifest, req, &sys.places);
    let install_total = plan::units(&steps, Some(Side::Install));
    let mut tr = Tracker::new(sink, install_total + plan::units(&steps, Some(Side::Me)));

    let ch = Channel::create().map_err(|m| not_started("channel", m, true))?;
    let params = format!("--elevated-helper {}", ch.helper_args());
    let exe = std::env::current_exe().map_err(|e| not_started("channel", e.to_string(), true))?;
    let proc = match launch_helper(&exe, &params) {
        Elevation::Started(p) => p,
        Elevation::Declined => {
            log::line("elevation: declined");
            return Err(Outcome::Declined);
        }
        Elevation::Failed(code) => {
            log::line(&format!("elevation: failed {code}"));
            return Err(plain_failure(Failure::ElevationFailed { code }, format!("the elevated part could not be started: error {code}"), true));
        }
    };
    let (requests, events, mut ends) = ch.into_parts();
    let requests = Arc::new(Mutex::new(requests));
    let (tx, rx) = mpsc::channel::<Result<Reply, String>>();
    std::thread::spawn(move || {
        let mut r = BufReader::new(events);
        loop {
            let mut line = String::new();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(Err("the elevated helper ended".into()));
                    return;
                }
                Ok(_) => {
                    let _ = tx.send(serde_json::from_str::<Reply>(line.trim_end()).map_err(|e| format!("the elevated helper sent something unexpected: {e}")));
                }
            }
        }
    });

    // Hello, or the helper is gone.
    let hello_by = Instant::now() + Duration::from_secs(60);
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(Reply::Hello { protocol, version })) => {
                if protocol != voltget_installer::helper::PROTOCOL || version != payload.manifest.version {
                    return Err(not_started("helper_version", "the elevated part of Setup is a different version", false));
                }
                break;
            }
            Ok(Ok(_)) | Ok(Err(_)) => return Err(not_started("helper_start", "the elevated part of Setup did not start properly", true)),
            Err(_) => {
                if proc.wait(Some(0)).is_some() || Instant::now() > hello_by {
                    ends.release();
                    return Err(not_started("helper_gone", "the elevated part of Setup stopped before it began", true));
                }
            }
        }
    }
    // It holds its own copies now.
    ends.release();
    *ctl.helper.lock().unwrap() = Some(requests.clone());

    // Wait for the reply to the last request, forwarding progress.
    let wait = |tr: &mut Tracker, rx: &mpsc::Receiver<Result<Reply, String>>| -> Result<Reply, String> {
        loop {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(Ok(Reply::Progress { event })) => match event {
                    Event::Units { done, .. } => {
                        tr.install = done.min(install_total);
                        tr.emit();
                    }
                    Event::StageStarted { stage } => tr.started(stage),
                    Event::StageDone { .. } => {}
                },
                Ok(Ok(other)) => return Ok(other),
                Ok(Err(m)) => return Err(m),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if proc.wait(Some(0)).is_some() {
                        // Drain anything it wrote before ending.
                        if let Ok(Ok(r)) = rx.recv_timeout(Duration::from_millis(500)) {
                            if !matches!(r, Reply::Progress { .. }) {
                                return Ok(r);
                            }
                        }
                        return Err("the elevated helper ended".into());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the elevated helper ended".into()),
            }
        }
    };

    let abort = |me: Option<Txn>, tr: &mut Tracker, e: &InstallError| -> Outcome {
        let mut failures = me.map(|t| t.rollback()).unwrap_or_default();
        if send(&requests, &Request::Rollback).is_ok() {
            match wait(tr, &rx) {
                Ok(Reply::RolledBack { failures: f }) => failures.extend(f),
                Ok(_) => {}
                Err(m) => failures.push(m),
            }
        }
        failed(e, &failures)
    };

    let begin = Request::Begin { dir: req.dir.display().to_string(), desktop_shortcut: req.desktop_shortcut, language: req.language };
    send(&requests, &begin).map_err(|m| not_started("helper_gone", m, true))?;
    match wait(&mut tr, &rx) {
        Ok(Reply::Ok) => {}
        Ok(Reply::Error { error }) => return Err(failed(&error, &[])),
        other => return Err(not_started("helper_start", format!("{other:?}"), true)),
    }

    let mut me = match Txn::begin(sys, payload, req.clone(), Some(Side::Me)) {
        Ok(t) => t,
        Err(e) => return Err(abort(None, &mut tr, &e)),
    };
    for s in Stage::ALL {
        tr.started(s);
        if let Err(m) = send(&requests, &Request::RunStage { stage: s }) {
            return Err(abort(Some(me), &mut tr, &InstallError::new(ErrorKind::Elevation, Some(s), m)));
        }
        match wait(&mut tr, &rx) {
            Ok(Reply::Ok) => {}
            Ok(Reply::Error { error }) => return Err(abort(Some(me), &mut tr, &error)),
            Ok(other) => return Err(abort(Some(me), &mut tr, &InstallError::new(ErrorKind::Internal, Some(s), format!("unexpected reply {other:?}")))),
            Err(m) => return Err(abort(Some(me), &mut tr, &InstallError::new(ErrorKind::Elevation, Some(s), m))),
        }
        let base = tr.me;
        let r = me.run_stage(s, &ctl.cancel, &mut |e| {
            if let Event::Units { done, .. } = e {
                tr.me = base.max(done);
                tr.emit();
            }
        });
        if let Err(e) = r {
            return Err(abort(Some(me), &mut tr, &e));
        }
        tr.finished(s);
    }
    if let Err(m) = send(&requests, &Request::Commit) {
        return Err(abort(Some(me), &mut tr, &InstallError::new(ErrorKind::Elevation, None, m)));
    }
    let mut warnings = match wait(&mut tr, &rx) {
        Ok(Reply::Committed { warnings }) => warnings,
        Ok(Reply::Error { error }) => return Err(abort(Some(me), &mut tr, &error)),
        other => return Err(abort(Some(me), &mut tr, &InstallError::new(ErrorKind::Internal, None, format!("unexpected reply {other:?}")))),
    };
    *ctl.helper.lock().unwrap() = None;
    let _ = proc.wait(Some(10_000));
    warnings.extend(me.commit().map_err(|e| failed(&e, &[]))?);
    Ok(warnings)
}
