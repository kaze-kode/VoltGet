// SPDX-License-Identifier: AGPL-3.0-only
//! The parts of scheduling that belong to Windows rather than to downloads:
//! what happens once every download has finished, keeping the PC awake while
//! downloads run, and waking it for a scheduled start.
//!
//! The Core decides *when* everything has finished (and disarms the action
//! as it says so); this module decides *how*: a countdown the user can cancel
//! or skip, then the action itself. A program is started as a path and a list
//! of arguments — never through a shell, never as one command line.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use voltget_app_api::{CompletionAction, CoreEvent};

use crate::bridge::BridgeError;
use crate::AppCore;

/// A countdown began: `Countdown`.
pub const EV_COUNTDOWN: &str = "voltget://completion_countdown";
/// It ended: `Outcome`.
pub const EV_OUTCOME: &str = "voltget://completion_outcome";

/// How long the user has to cancel.
pub const COUNTDOWN: Duration = Duration::from_secs(60);

/// How often keep-awake and the wake timer look again.
const WATCH_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Countdown {
    pub action: CompletionAction,
    /// When it happens, in Unix milliseconds: every window counts down to
    /// the same moment, however late it opened.
    pub at_unix_ms: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Cancelled,
    Done,
    Failed { message: String },
}

/// What a cancel did (GUI-050). Only `Cancelled` means the action will not
/// happen: the shell removed the countdown before it was taken for
/// execution, under the same lock that takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelResult {
    Cancelled,
    /// The countdown the caller saw (or a later one) was already taken for
    /// execution: it cannot be called off any more.
    TooLate,
    /// Nothing was counting down, and nothing the caller saw was carried out:
    /// it had already been cancelled, or there never was one.
    NothingPending,
}

/// Carries the action out. The real one talks to Windows; tests record.
pub trait Executor: Send + Sync {
    fn run(&self, action: &CompletionAction) -> Result<(), String>;
}

#[derive(Default)]
pub struct Automation {
    pending: Mutex<Slot>,
    generation: AtomicU64,
}

/// The countdown, and the last one taken for execution, behind one lock:
/// a cancel and the dispatch never both win.
#[derive(Default)]
struct Slot {
    countdown: Option<Countdown>,
    dispatched: Option<u64>,
}

impl Automation {
    /// Start a countdown for `action`, replacing any other.
    pub fn begin(&self, action: CompletionAction, now_ms: u64) -> Option<Countdown> {
        if action == CompletionAction::None {
            return None;
        }
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let c = Countdown { action, at_unix_ms: now_ms + COUNTDOWN.as_millis() as u64, generation };
        self.pending.lock().unwrap().countdown = Some(c.clone());
        Some(c)
    }

    pub fn pending(&self) -> Option<Countdown> {
        self.pending.lock().unwrap().countdown.clone()
    }

    /// Cancel whatever is counting down, and say what that did (GUI-050).
    /// `seen` is the countdown the caller showed: if nothing is counting
    /// down, it was either carried out (`TooLate`, it or a later one was
    /// taken) or not (`NothingPending`). A caller that does not say is
    /// told `TooLate` once anything has been carried out: never a false
    /// "nothing happened".
    pub fn cancel(&self, seen: Option<u64>) -> CancelResult {
        let mut slot = self.pending.lock().unwrap();
        if slot.countdown.take().is_some() {
            return CancelResult::Cancelled;
        }
        match (slot.dispatched, seen) {
            (Some(d), Some(g)) if g <= d => CancelResult::TooLate,
            (Some(_), None) => CancelResult::TooLate,
            _ => CancelResult::NothingPending,
        }
    }

    /// Take the action if this countdown is still the pending one: a
    /// cancelled or replaced countdown's timer finds nothing, and a countdown
    /// both run early and timed out happens once. What is taken is recorded,
    /// so a cancel after it is answered `TooLate`.
    pub fn take(&self, generation: Option<u64>) -> Option<CompletionAction> {
        let mut slot = self.pending.lock().unwrap();
        match (&slot.countdown, generation) {
            (Some(c), Some(g)) if c.generation != g => None,
            (Some(_), _) => {
                let c = slot.countdown.take()?;
                slot.dispatched = Some(c.generation);
                Some(c.action)
            }
            (None, _) => None,
        }
    }
}

pub struct AppAutomation {
    pub state: Automation,
    pub exec: Box<dyn Executor>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Called from the event pump for every Core event.
pub fn on_core_event<R: Runtime>(app: &AppHandle<R>, event: &CoreEvent) {
    // Everything, one queue or one download (ENG-069): the same countdown,
    // the same action. A second one due during a countdown replaces it.
    let action = match event {
        CoreEvent::AllFinished { action } | CoreEvent::CompletionDue { action, .. } => action,
        _ => return,
    };
    let Some(auto) = app.try_state::<AppAutomation>() else { return };
    let Some(c) = auto.state.begin(action.clone(), now_ms()) else { return };
    tracing::info!(action = ?c.action, "downloads have finished; counting down");
    // Whoever is at the PC should see what is about to happen.
    crate::tray::show_main(app);
    let _ = app.emit(EV_COUNTDOWN, &c);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(COUNTDOWN).await;
        perform(&app, Some(c.generation)).await;
    });
}

async fn perform<R: Runtime>(app: &AppHandle<R>, generation: Option<u64>) {
    let Some(auto) = app.try_state::<AppAutomation>() else { return };
    let Some(action) = auto.state.take(generation) else { return };
    tracing::info!(?action, "carrying out the action for when everything has finished");
    let outcome = match &action {
        CompletionAction::None => return,
        CompletionAction::Exit => {
            let _ = app.emit(EV_OUTCOME, Outcome::Done);
            crate::tray::app_exit(app.clone()).await;
            return;
        }
        other => match auto.exec.run(other) {
            Ok(()) => Outcome::Done,
            Err(message) => {
                tracing::warn!(?other, %message, "the action for when everything has finished failed");
                Outcome::Failed { message }
            }
        },
    };
    let _ = app.emit(EV_OUTCOME, &outcome);
    // Windows is shutting down: close cleanly before it asks.
    if outcome == Outcome::Done && action == CompletionAction::Shutdown {
        crate::tray::app_exit(app.clone()).await;
    }
}

#[tauri::command]
pub async fn set_completion_action(state: State<'_, AppCore>, action: CompletionAction) -> Result<(), BridgeError> {
    Ok(state.0.set_completion_action(action).await?)
}

/// Arm an action for when one queue has finished (ENG-069).
#[tauri::command]
pub async fn set_queue_completion_action(state: State<'_, AppCore>, queue: u32, action: CompletionAction) -> Result<(), BridgeError> {
    Ok(state.0.set_queue_completion_action(voltget_app_api::queues::QueueId(queue), action).await?)
}

/// Arm an action for when one download has finished (ENG-069).
#[tauri::command]
pub async fn set_download_completion_action(state: State<'_, AppCore>, id: u64, action: CompletionAction) -> Result<(), BridgeError> {
    Ok(state.0.set_download_completion_action(voltget_app_api::DownloadId(id), action).await?)
}

/// What is armed per queue and per download.
#[tauri::command]
pub fn scoped_completion_actions(state: State<'_, AppCore>) -> Vec<(voltget_app_api::CompletionScope, CompletionAction)> {
    state.0.scoped_completion_actions()
}

#[tauri::command]
pub fn completion_pending(auto: State<'_, AppAutomation>) -> Option<Countdown> {
    auto.state.pending()
}

/// Cancel the countdown the window shows (`generation`), and say what that
/// did: only `cancelled` means the action will not happen (GUI-050).
#[tauri::command]
pub fn completion_cancel<R: Runtime>(app: AppHandle<R>, auto: State<'_, AppAutomation>, generation: Option<u64>) -> CancelResult {
    let result = auto.state.cancel(generation);
    match result {
        CancelResult::Cancelled => {
            tracing::info!("the action for when everything has finished was cancelled");
            let _ = app.emit(EV_OUTCOME, Outcome::Cancelled);
        }
        CancelResult::TooLate => tracing::info!("a cancel came after the action for when everything has finished had started"),
        CancelResult::NothingPending => {}
    }
    result
}

#[tauri::command]
pub async fn completion_now<R: Runtime>(app: AppHandle<R>) -> Result<(), BridgeError> {
    perform(&app, None).await;
    Ok(())
}

// ── keeping awake, and waking for the schedule ──────────────────────────────

/// Preferences: absent means keep-awake on, wake timers off.
fn prefs<R: Runtime>(app: &AppHandle<R>) -> (bool, bool) {
    let Some(p) = app.try_state::<crate::prefs::AppPrefs>() else { return (true, false) };
    let v = p.0.get();
    (
        v.get("keepAwake").and_then(|v| v.as_bool()).unwrap_or(true),
        v.get("wakeForSchedule").and_then(|v| v.as_bool()).unwrap_or(false),
    )
}

/// Keep the PC from sleeping while downloads transfer, and hold a wake timer
/// for the next scheduled Start or Resume. Both follow their preferences and
/// the Core on a short beat.
pub fn start_watch<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    let awake = power::KeepAwake::spawn();
    let timer = power::WakeTimer::new();
    tauri::async_runtime::spawn(async move {
        let mut armed: Option<i64> = None;
        loop {
            let Some(core) = app.try_state::<AppCore>().map(|c| c.0.clone()) else { return };
            let (keep_awake, wake) = prefs(&app);
            let busy = core.list_downloads().await.iter().any(|d| d.state.is_active());
            awake.set(keep_awake && busy);
            let want = if wake { core.next_scheduled_wake().await } else { None };
            if want != armed {
                match timer.as_ref().map(|t| t.set(want)) {
                    Some(Ok(())) => {
                        tracing::info!(at = ?want, "wake timer for the schedule");
                        armed = want;
                    }
                    Some(Err(e)) => tracing::warn!(error = %e, "could not set the wake timer"),
                    None => {}
                }
            }
            tokio::time::sleep(WATCH_EVERY).await;
        }
    });
}

#[cfg(windows)]
pub mod power {
    //! The Windows calls, each with the least it needs.

    use std::path::Path;
    use std::sync::mpsc;

    use voltget_app_api::CompletionAction;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Power::{SetSuspendState, SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
    use windows_sys::Win32::System::Shutdown::{
        ExitWindowsEx, EWX_POWEROFF, EWX_SHUTDOWN, SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_APPLICATION,
    };
    use windows_sys::Win32::System::Threading::{
        CancelWaitableTimer, CreateWaitableTimerW, GetCurrentProcess, OpenProcessToken, SetWaitableTimer,
    };

    pub struct WindowsExecutor;

    impl super::Executor for WindowsExecutor {
        fn run(&self, action: &CompletionAction) -> Result<(), String> {
            match action {
                CompletionAction::None | CompletionAction::Exit => Ok(()),
                CompletionAction::Sleep => suspend(false),
                CompletionAction::Hibernate => suspend(true),
                CompletionAction::Shutdown => shutdown(),
                CompletionAction::LaunchProgram { path, args } => launch(path, args),
            }
        }
    }

    /// A program by its full path, arguments as a list: `Command` quotes
    /// each one for the program's own parser, and no shell ever sees them.
    /// Checked again here, not only when armed: the file may have changed.
    pub fn launch(path: &str, args: &[String]) -> Result<(), String> {
        let p = Path::new(path);
        let exe = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if !p.is_absolute() || !exe || !p.is_file() {
            return Err("the program is no longer there".into());
        }
        std::process::Command::new(p)
            .args(args)
            .current_dir(p.parent().unwrap_or(p))
            .spawn()
            .map(drop)
            .map_err(|e| format!("could not start the program: {e}"))
    }

    fn enable_shutdown_privilege() -> Result<(), String> {
        // SAFETY: plain Win32 calls on this process's own token; every out
        // parameter is a local that outlives the call, and the token handle
        // is closed on every path.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
                return Err(format!("could not open the process token ({})", GetLastError()));
            }
            let mut luid = LUID { LowPart: 0, HighPart: 0 };
            let ok = LookupPrivilegeValueW(std::ptr::null(), SE_SHUTDOWN_NAME, &mut luid) != 0 && {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
                };
                AdjustTokenPrivileges(token, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut()) != 0
                    // Succeeds without granting when the account may not.
                    && GetLastError() == 0
            };
            let err = GetLastError();
            CloseHandle(token);
            if ok {
                Ok(())
            } else {
                Err(format!("this account may not shut down or suspend the PC ({err})"))
            }
        }
    }

    fn suspend(hibernate: bool) -> Result<(), String> {
        enable_shutdown_privilege()?;
        // SAFETY: no pointers; wake events stay enabled so scheduled work
        // can still wake the PC.
        if unsafe { SetSuspendState(hibernate as u8, 0, 0) } == 0 {
            let e = unsafe { GetLastError() };
            return Err(if hibernate { format!("Windows did not hibernate ({e}); is hibernation turned on?") } else { format!("Windows did not sleep ({e})") });
        }
        Ok(())
    }

    fn shutdown() -> Result<(), String> {
        enable_shutdown_privilege()?;
        // Not forced: an app with unsaved work may still ask the user.
        // SAFETY: no pointers.
        if unsafe { ExitWindowsEx(EWX_SHUTDOWN | EWX_POWEROFF, SHTDN_REASON_MAJOR_APPLICATION | SHTDN_REASON_FLAG_PLANNED) } == 0 {
            return Err(format!("Windows did not shut down ({})", unsafe { GetLastError() }));
        }
        Ok(())
    }

    /// Keep-awake lives on a thread of its own: Windows ties the request to
    /// the thread that made it, and a pooled async thread comes and goes.
    pub struct KeepAwake(mpsc::Sender<bool>);

    impl KeepAwake {
        pub fn spawn() -> Self {
            let (tx, rx) = mpsc::channel::<bool>();
            let _ = std::thread::Builder::new().name("voltget-keep-awake".into()).spawn(move || {
                let mut on = false;
                for want in rx {
                    if want != on {
                        let flags = if want { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
                        // SAFETY: no pointers.
                        unsafe { SetThreadExecutionState(flags) };
                        tracing::debug!(awake = want, "keep-awake");
                        on = want;
                    }
                }
                // The app is closing: let the PC sleep again.
                unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
            });
            Self(tx)
        }

        pub fn set(&self, awake: bool) {
            let _ = self.0.send(awake);
        }
    }

    /// One waitable timer that can wake the PC. Windows honours it only when
    /// "Allow wake timers" is on in the power plan; the setting says so.
    pub struct WakeTimer(usize);

    impl WakeTimer {
        pub fn new() -> Option<Self> {
            // SAFETY: no attributes, no name.
            let h = unsafe { CreateWaitableTimerW(std::ptr::null(), 1, std::ptr::null()) };
            (!h.is_null()).then(|| Self(h as usize))
        }

        pub fn set(&self, at_unix: Option<i64>) -> Result<(), String> {
            let h = self.0 as HANDLE;
            // SAFETY: the handle is ours and open for our lifetime; the due
            // time is a local read during the call.
            unsafe {
                match at_unix {
                    None => {
                        CancelWaitableTimer(h);
                        Ok(())
                    }
                    Some(at) => {
                        // Absolute UTC in 100 ns ticks since 1601.
                        let due: i64 = (at + 11_644_473_600) * 10_000_000;
                        if SetWaitableTimer(h, &due, 0, None, std::ptr::null(), 1) == 0 {
                            Err(format!("{}", GetLastError()))
                        } else {
                            Ok(())
                        }
                    }
                }
            }
        }
    }

    impl Drop for WakeTimer {
        fn drop(&mut self) {
            // SAFETY: closing our own handle once.
            unsafe { CloseHandle(self.0 as HANDLE) };
        }
    }
}

#[cfg(not(windows))]
pub mod power {
    use voltget_app_api::CompletionAction;
    pub struct WindowsExecutor;
    impl super::Executor for WindowsExecutor {
        fn run(&self, _: &CompletionAction) -> Result<(), String> {
            Err("not supported on this system".into())
        }
    }
    pub struct KeepAwake;
    impl KeepAwake {
        pub fn spawn() -> Self {
            Self
        }
        pub fn set(&self, _: bool) {}
    }
    pub struct WakeTimer;
    impl WakeTimer {
        pub fn new() -> Option<Self> {
            None
        }
        pub fn set(&self, _: Option<i64>) -> Result<(), String> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_countdown_happens_once_and_a_cancelled_one_never() {
        let a = Automation::default();
        assert!(a.begin(CompletionAction::None, 0).is_none(), "nothing to count down to");
        let c = a.begin(CompletionAction::Shutdown, 1_000).unwrap();
        assert_eq!(c.at_unix_ms, 1_000 + COUNTDOWN.as_millis() as u64);
        assert_eq!(a.pending(), Some(c.clone()));
        // "Now" and the timer: whichever comes first, it happens once.
        assert_eq!(a.take(None), Some(CompletionAction::Shutdown));
        assert_eq!(a.take(Some(c.generation)), None);

        // Cancelled: the timer finds nothing.
        let c = a.begin(CompletionAction::Sleep, 0).unwrap();
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::Cancelled);
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::NothingPending);
        assert_eq!(a.take(Some(c.generation)), None);

        // Replaced: the old timer does not fire the new action early.
        let old = a.begin(CompletionAction::Hibernate, 0).unwrap();
        let new = a.begin(CompletionAction::Exit, 0).unwrap();
        assert_eq!(a.take(Some(old.generation)), None);
        assert_eq!(a.take(Some(new.generation)), Some(CompletionAction::Exit));
    }

    /// GUI-050 v2, clauses 1, 5, 6: what a cancel is told.
    #[test]
    fn a_cancel_is_told_what_it_did() {
        let a = Automation::default();
        assert_eq!(a.cancel(None), CancelResult::NothingPending, "never anything");
        assert_eq!(a.cancel(Some(7)), CancelResult::NothingPending);

        // Acknowledged before dispatch: the timer then finds nothing.
        let c = a.begin(CompletionAction::Shutdown, 0).unwrap();
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::Cancelled);
        assert_eq!(a.take(Some(c.generation)), None, "an acknowledged cancel never runs");

        // The timer first: too late, never "cancelled", however often asked.
        let c = a.begin(CompletionAction::Hibernate, 0).unwrap();
        assert_eq!(a.take(Some(c.generation)), Some(CompletionAction::Hibernate));
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::TooLate);
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::TooLate);
        assert_eq!(a.cancel(None), CancelResult::TooLate);

        // "Do it now" first: the same.
        let c = a.begin(CompletionAction::Sleep, 0).unwrap();
        assert_eq!(a.take(None), Some(CompletionAction::Sleep));
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::TooLate);

        // A countdown shown, then replaced and the replacement carried out:
        // what was shown has happened in its place, so too late.
        let old = a.begin(CompletionAction::Exit, 0).unwrap();
        let new = a.begin(CompletionAction::Shutdown, 0).unwrap();
        assert_eq!(a.take(Some(new.generation)), Some(CompletionAction::Shutdown));
        assert_eq!(a.cancel(Some(old.generation)), CancelResult::TooLate);
        // A countdown cancelled elsewhere, newer than anything carried out.
        let c = a.begin(CompletionAction::Exit, 0).unwrap();
        assert_eq!(a.cancel(None), CancelResult::Cancelled);
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::NothingPending);
        assert_eq!(serde_json::to_value(CancelResult::TooLate).unwrap(), "too_late");
    }

    /// GUI-050 v2, clause 5: a cancel racing the timer, or "Do it now", on
    /// two threads: exactly one wins, and what the cancel is told matches.
    #[test]
    fn a_cancel_racing_the_dispatch_is_told_the_truth() {
        use std::sync::{Arc, Barrier};
        for round in 0..500 {
            let a = Arc::new(Automation::default());
            let c = a.begin(CompletionAction::Shutdown, 0).unwrap();
            let gate = Arc::new(Barrier::new(2));
            let timer_gen = if round % 2 == 0 { Some(c.generation) } else { None };
            let dispatch = {
                let (a, gate) = (a.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    a.take(timer_gen)
                })
            };
            gate.wait();
            let told = a.cancel(Some(c.generation));
            let ran = dispatch.join().unwrap();
            match told {
                CancelResult::Cancelled => assert_eq!(ran, None, "round {round}: told cancelled, but it ran"),
                CancelResult::TooLate => assert_eq!(ran, Some(CompletionAction::Shutdown), "round {round}: told too late, but it did not run"),
                CancelResult::NothingPending => panic!("round {round}: a countdown was there"),
            }
        }
    }

    #[test]
    fn the_countdown_reads_as_the_ui_expects() {
        let a = Automation::default();
        let c = a.begin(CompletionAction::LaunchProgram { path: r"C:\Tools\a.exe".into(), args: vec!["x".into()] }, 5).unwrap();
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["action"]["kind"], "launch_program");
        assert_eq!(json["at_unix_ms"], 60_005);
        assert_eq!(serde_json::to_value(Outcome::Failed { message: "m".into() }).unwrap(), serde_json::json!({ "outcome": "failed", "message": "m" }));
    }

    #[cfg(windows)]
    #[test]
    fn a_program_is_started_as_argv_and_only_an_exe_by_full_path() {
        assert!(power::launch("notepad.exe", &[]).is_err());
        assert!(power::launch(r"C:\Windows\System32\no-such.exe", &[]).is_err());
        let script = std::env::temp_dir().join(format!("voltget-launch-{}.bat", std::process::id()));
        std::fs::write(&script, "exit 0").unwrap();
        assert!(power::launch(&script.to_string_lossy(), &[]).is_err(), "a batch file needs a shell: refused");
        let _ = std::fs::remove_file(&script);
        // This test binary, told only to list its tests: harmless, and it
        // proves an argument with a space and shell metacharacters arrives as
        // data (`--list` ignores the filter it cannot match).
        let me = std::env::current_exe().unwrap();
        assert!(power::launch(&me.to_string_lossy(), &["--list".into(), "no such & test".into()]).is_ok());
    }
}
