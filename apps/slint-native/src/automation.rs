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
use voltget_app_api::{CompletionAction, CoreEvent};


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

    /// Call this countdown off and give its action back, to be armed again.
    /// Not recorded as carried out: it was not.
    pub fn put_off(&self, generation: u64) -> Option<CompletionAction> {
        let mut slot = self.pending.lock().unwrap();
        if slot.countdown.as_ref().is_some_and(|c| c.generation == generation) {
            return slot.countdown.take().map(|c| c.action);
        }
        None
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
/// Every download (or a queue, or one download) has finished with an action
/// armed: count down in the main window, then carry it out.
pub fn on_core_event(event: &CoreEvent) {
    let action = match event {
        CoreEvent::AllFinished { action } | CoreEvent::CompletionDue { action, .. } => action,
        _ => return,
    };
    let auto = automation();
    let Some(c) = auto.state.begin(action.clone(), now_ms()) else { return };
    tracing::info!(action = ?c.action, "downloads have finished; counting down");
    let everything = matches!(event, CoreEvent::AllFinished { .. });
    crate::windows::show_main();
    crate::windows::countdown_started(&c);
    let g = c.generation;
    crate::app::shared().rt.spawn(async move {
        tokio::time::sleep(COUNTDOWN).await;
        // A download started meanwhile: everything has not finished after
        // all. The action waits for it, as it waited for the others, unless
        // one was armed in its place. (One armed for a queue or a download
        // was for that one, whatever else runs.)
        let core = crate::app::core();
        if everything && core.list_downloads().await.iter().any(|d| d.state.is_active()) {
            if let Some(action) = auto.state.put_off(g) {
                tracing::info!(?action, "a download started during the countdown; the action waits for it");
                let _ = slint::invoke_from_event_loop(|| crate::windows::countdown_outcome(&Outcome::Cancelled));
                if core.completion_action() == CompletionAction::None {
                    if let Err(e) = core.set_completion_action(action).await {
                        tracing::warn!(error = %e, "the action could not be armed again");
                    }
                }
            }
            return;
        }
        perform(Some(g)).await;
    });
}

static AUTOMATION: std::sync::OnceLock<AppAutomation> = std::sync::OnceLock::new();

pub fn automation() -> &'static AppAutomation {
    AUTOMATION.get_or_init(|| AppAutomation { state: Automation::default(), exec: power::executor() })
}

/// Whether "when done" may offer `kind` (commands.rs `COMPLETION_KINDS`): on
/// Linux, sleep, hibernate and shut down only when logind answers "yes" to
/// asking for them unattended (no password prompt nobody is there to answer).
pub fn offered(kind: &str) -> bool {
    #[cfg(target_os = "linux")]
    let ok = power::offered(kind);
    #[cfg(not(target_os = "linux"))]
    let ok = {
        let _ = kind;
        true
    };
    ok
}

/// Whether this system can wake itself for a scheduled start (Options ›
/// Downloads): not on Linux, where the setting is hidden.
pub const WAKE_TIMER: bool = cfg!(windows);

async fn perform(generation: Option<u64>) {
    let auto = automation();
    let Some(action) = auto.state.take(generation) else { return };
    tracing::info!(?action, "carrying out the action for when everything has finished");
    let outcome = match &action {
        CompletionAction::None => return,
        CompletionAction::Exit => {
            let _ = slint::invoke_from_event_loop(|| crate::windows::countdown_outcome(&Outcome::Done));
            let _ = slint::invoke_from_event_loop(crate::app::exit);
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
    let shut = outcome == Outcome::Done && action == CompletionAction::Shutdown;
    let _ = slint::invoke_from_event_loop(move || crate::windows::countdown_outcome(&outcome));
    if shut {
        let _ = slint::invoke_from_event_loop(crate::app::exit);
    }
}

/// "Do it now" in the countdown.
pub fn now() {
    crate::app::shared().rt.spawn(perform(None));
}

/// "Cancel" in the countdown.
pub fn cancel(generation: Option<u64>) -> CancelResult {
    automation().state.cancel(generation)
}

fn prefs() -> (bool, bool) {
    let v = crate::app::shared().prefs.get();
    (v.get("keepAwake").and_then(|v| v.as_bool()).unwrap_or(true), v.get("wakeForSchedule").and_then(|v| v.as_bool()).unwrap_or(false))
}

/// Keep the PC awake while downloads run, and arm the schedule's wake timer.
pub fn start_watch() {
    let awake = power::KeepAwake::spawn();
    let timer = power::WakeTimer::new();
    let core = crate::app::core();
    crate::app::shared().rt.spawn(async move {
        // What logind offers unattended, for the "when done" menu.
        #[cfg(target_os = "linux")]
        power::refresh().await;
        let mut armed: Option<i64> = None;
        loop {
            let (keep_awake, wake) = prefs();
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

    pub fn executor() -> Box<dyn super::Executor> {
        Box::new(WindowsExecutor)
    }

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

#[cfg(target_os = "linux")]
pub mod power {
    //! Linux: logind (`org.freedesktop.login1` on the system bus) sleeps,
    //! hibernates and powers off, and holds the keep-awake inhibitor; the
    //! desktop's `org.freedesktop.ScreenSaver` is the fallback for keeping
    //! awake. An action is asked for only when logind answers "yes" to doing
    //! it unattended: "challenge" (a password), "no" and "na" mean it is not
    //! offered, and the request itself never allows a password prompt. There
    //! is no wake timer: the setting is hidden.

    use std::path::Path;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use voltget_app_api::CompletionAction;

    const LOGIN1: &str = "org.freedesktop.login1";
    const LOGIN1_PATH: &str = "/org/freedesktop/login1";
    const MANAGER: &str = "org.freedesktop.login1.Manager";
    const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
    const SCREENSAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
    /// How long any one question to the system may take.
    const ASK: Duration = Duration::from_secs(5);
    /// Why VoltGet holds the inhibitor, as `systemd-inhibit --list` shows it.
    const WHY: &str = "Downloads are running";

    /// The menu's kind, logind's question, logind's action.
    const ACTIONS: [(&str, &str, &str); 3] = [("sleep", "CanSuspend", "Suspend"), ("hibernate", "CanHibernate", "Hibernate"), ("shutdown", "CanPowerOff", "PowerOff")];

    const UNKNOWN: u8 = 0;
    const YES: u8 = 1;
    const NO: u8 = 2;
    /// logind's last answers, in the order of [`ACTIONS`].
    static CAN: [AtomicU8; 3] = [AtomicU8::new(UNKNOWN), AtomicU8::new(UNKNOWN), AtomicU8::new(UNKNOWN)];

    /// Only "yes" offers an action: "challenge" would need a password that
    /// nobody may be there to type, "no" and "na" are refusals.
    pub fn answer_offers(answer: &str) -> bool {
        answer == "yes"
    }

    async fn ask_can(conn: &zbus::Connection, method: &str) -> Option<String> {
        let reply = tokio::time::timeout(ASK, conn.call_method(Some(LOGIN1), LOGIN1_PATH, Some(MANAGER), method, &())).await.ok()?.ok()?;
        reply.body().deserialize::<String>().ok()
    }

    /// Ask logind once what it offers (at start-up, on the app's runtime).
    pub async fn refresh() {
        let conn = match tokio::time::timeout(ASK, zbus::Connection::system()).await {
            Ok(Ok(c)) => Some(c),
            _ => {
                tracing::info!("no logind on the system bus: sleep, hibernate and shut down are not offered");
                None
            }
        };
        for (i, (_, can, _)) in ACTIONS.iter().enumerate() {
            let yes = match &conn {
                Some(c) => ask_can(c, can).await.is_some_and(|a| answer_offers(&a)),
                None => false,
            };
            CAN[i].store(if yes { YES } else { NO }, Ordering::Relaxed);
        }
    }

    /// Whether the "when done" menu offers `kind`.
    pub fn offered(kind: &str) -> bool {
        match ACTIONS.iter().position(|(k, _, _)| *k == kind) {
            Some(i) => CAN[i].load(Ordering::Relaxed) == YES,
            None => true,
        }
    }

    /// Run `f` on a small runtime of its own, on a thread of its own: the
    /// executor is called from a task of the app's runtime, which must not
    /// wait on itself.
    fn on_own_runtime<T, F>(f: F) -> Result<T, String>
    where
        F: std::future::Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        let worker = std::thread::Builder::new()
            .name("voltget-logind".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
                rt.block_on(f)
            })
            .map_err(|e| e.to_string())?;
        worker.join().map_err(|_| "the request to the system stopped".to_string())?
    }

    pub struct LogindExecutor;

    pub fn executor() -> Box<dyn super::Executor> {
        Box::new(LogindExecutor)
    }

    impl super::Executor for LogindExecutor {
        fn run(&self, action: &CompletionAction) -> Result<(), String> {
            match action {
                CompletionAction::None | CompletionAction::Exit => Ok(()),
                CompletionAction::Sleep => power_action(0),
                CompletionAction::Hibernate => power_action(1),
                CompletionAction::Shutdown => power_action(2),
                CompletionAction::LaunchProgram { path, args } => launch(path, args),
            }
        }
    }

    /// Asked again at the moment itself (the answer may have changed since
    /// the menu offered it), then done with `interactive` false.
    fn power_action(i: usize) -> Result<(), String> {
        let (_, can, method) = ACTIONS[i];
        on_own_runtime(async move {
            let conn = match tokio::time::timeout(ASK, zbus::Connection::system()).await {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => return Err(format!("no system bus ({e})")),
                Err(_) => return Err("the system bus did not answer".to_string()),
            };
            let answer = ask_can(&conn, can).await.unwrap_or_default();
            if !answer_offers(&answer) {
                let said = if answer.is_empty() { "no answer" } else { answer.as_str() };
                return Err(format!("the system does not allow it unattended ({can}: {said})"));
            }
            match tokio::time::timeout(ASK, conn.call_method(Some(LOGIN1), LOGIN1_PATH, Some(MANAGER), method, &(false,))).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(format!("{method}: {e}")),
                Err(_) => Err(format!("{method}: no answer")),
            }
        })
    }

    /// A program by its full path, arguments as a list, never a shell: the
    /// rule the Core arms it under (app-api `checked_completion`), checked
    /// again here, as the file may have changed since.
    pub fn launch(path: &str, args: &[String]) -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        let p = Path::new(path.trim());
        let program = std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        if !p.is_absolute() || !program {
            return Err("the program is no longer there".into());
        }
        if args.len() > 32 || args.iter().any(|a| a.len() > 1024 || a.contains('\0')) {
            return Err("too many arguments, or one too long".into());
        }
        let mut child = std::process::Command::new(p)
            .args(args)
            .current_dir(p.parent().unwrap_or(Path::new("/")))
            .stdin(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("could not start the program: {e}"))?;
        // Reaped when it ends, so it does not stay as a defunct process.
        let _ = std::thread::Builder::new().name("voltget-program".into()).spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    /// What keeps the system awake while it is held.
    enum Held {
        /// logind's inhibitor: released when the descriptor is closed.
        Logind(zbus::zvariant::OwnedFd),
        /// The desktop's: released by `UnInhibit`, or when the connection ends.
        ScreenSaver(zbus::Connection, u32),
    }

    async fn inhibit() -> Option<Held> {
        if let Ok(Ok(conn)) = tokio::time::timeout(ASK, zbus::Connection::system()).await {
            let asked = tokio::time::timeout(ASK, conn.call_method(Some(LOGIN1), LOGIN1_PATH, Some(MANAGER), "Inhibit", &("sleep:idle", "VoltGet", WHY, "block"))).await;
            match asked {
                Ok(Ok(reply)) => match reply.body().deserialize::<zbus::zvariant::OwnedFd>() {
                    Ok(fd) => return Some(Held::Logind(fd)),
                    Err(e) => tracing::info!(error = %e, "logind's inhibitor came back unreadable"),
                },
                Ok(Err(e)) => tracing::info!(error = %e, "logind did not take the keep-awake request"),
                Err(_) => tracing::info!("logind did not answer the keep-awake request"),
            }
        }
        let conn = tokio::time::timeout(ASK, zbus::Connection::session()).await.ok()?.ok()?;
        let reply = tokio::time::timeout(ASK, conn.call_method(Some(SCREENSAVER), SCREENSAVER_PATH, Some(SCREENSAVER), "Inhibit", &("VoltGet", WHY))).await.ok()?.ok()?;
        let cookie: u32 = reply.body().deserialize().ok()?;
        Some(Held::ScreenSaver(conn, cookie))
    }

    async fn release(held: Held) {
        match held {
            Held::Logind(fd) => drop(fd),
            Held::ScreenSaver(conn, cookie) => {
                let _ = tokio::time::timeout(ASK, conn.call_method(Some(SCREENSAVER), SCREENSAVER_PATH, Some(SCREENSAVER), "UnInhibit", &(cookie,))).await;
            }
        }
    }

    /// Keep-awake on a thread of its own, with a small runtime of its own:
    /// the inhibitor is held while downloads run and let go when they stop.
    pub struct KeepAwake(mpsc::Sender<bool>);

    impl KeepAwake {
        pub fn spawn() -> Self {
            let (tx, rx) = mpsc::channel::<bool>();
            let _ = std::thread::Builder::new().name("voltget-keep-awake".into()).spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::warn!(error = %e, "keep-awake could not start");
                        return;
                    }
                };
                let mut held: Option<Held> = None;
                // Asked once per busy stretch: a refusal is not asked again every 10 s.
                let mut refused = false;
                for want in rx {
                    if want && held.is_none() && !refused {
                        held = rt.block_on(inhibit());
                        refused = held.is_none();
                        if refused {
                            tracing::warn!("nothing on this system took the keep-awake request");
                        } else {
                            tracing::debug!(awake = true, "keep-awake");
                        }
                    } else if !want {
                        refused = false;
                        if let Some(h) = held.take() {
                            rt.block_on(release(h));
                            tracing::debug!(awake = false, "keep-awake");
                        }
                    }
                }
                // The app is closing: let the system sleep again.
                if let Some(h) = held.take() {
                    rt.block_on(release(h));
                }
            });
            Self(tx)
        }

        pub fn set(&self, awake: bool) {
            let _ = self.0.send(awake);
        }
    }

    /// No wake timer on Linux (the setting is hidden).
    pub struct WakeTimer;
    impl WakeTimer {
        pub fn new() -> Option<Self> {
            None
        }
        pub fn set(&self, _: Option<i64>) -> Result<(), String> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_yes_offers_an_action() {
            assert!(answer_offers("yes"));
            for a in ["challenge", "no", "na", "", "YES"] {
                assert!(!answer_offers(a), "{a}");
            }
            // before logind has answered, nothing is offered but the app's own choices
            assert!(offered("none") && offered("exit"));
        }

        #[test]
        fn a_program_is_an_executable_file_by_its_full_path() {
            use std::os::unix::fs::PermissionsExt;
            assert!(launch("relative/prog", &[]).is_err());
            let dir = std::env::temp_dir().join(format!("voltget-launch-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let f = dir.join("not-executable");
            std::fs::write(&f, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(launch(f.to_str().unwrap(), &[]).is_err(), "no execute bit");
            assert!(launch(dir.to_str().unwrap(), &[]).is_err(), "a folder");
            let many: Vec<String> = (0..33).map(|i| i.to_string()).collect();
            if Path::new("/bin/true").is_file() {
                assert!(launch("/bin/true", &many).is_err(), "too many arguments");
                assert!(launch("/bin/true", &["x\0y".to_string()]).is_err(), "a NUL");
                assert!(launch("/bin/true", &[]).is_ok());
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub mod power {
    use voltget_app_api::CompletionAction;
    pub struct WindowsExecutor;
    pub fn executor() -> Box<dyn super::Executor> {
        Box::new(WindowsExecutor)
    }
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
mod tests105 {
    use super::*;

    /// A countdown that "everything has finished" began, and a download that
    /// started during it: the action is given back to be armed again, once,
    /// and it never counts as carried out.
    #[test]
    fn a_countdown_put_off_gives_its_action_back() {
        let a = Automation::default();
        let c = a.begin(CompletionAction::Shutdown, 0).unwrap();
        assert_eq!(a.put_off(c.generation), Some(CompletionAction::Shutdown));
        assert_eq!(a.take(Some(c.generation)), None, "its own timer finds nothing to do");
        assert_eq!(a.put_off(c.generation), None);
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::NothingPending, "it was not carried out");
        // another took its place: that one stays
        let old = a.begin(CompletionAction::Sleep, 0).unwrap();
        let new = a.begin(CompletionAction::Exit, 0).unwrap();
        assert_eq!(a.put_off(old.generation), None);
        assert_eq!(a.take(Some(new.generation)), Some(CompletionAction::Exit));
        // cancelled by the user first: nothing to arm again
        let c = a.begin(CompletionAction::Hibernate, 0).unwrap();
        assert_eq!(a.cancel(Some(c.generation)), CancelResult::Cancelled);
        assert_eq!(a.put_off(c.generation), None);
    }
}
