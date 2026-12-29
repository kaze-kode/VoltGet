// SPDX-License-Identifier: AGPL-3.0-only
//! One VoltGet per user: a second launch hands its command line to the first
//! and exits. The same contract as `tauri-plugin-single-instance` 2.5 (mutex
//! `com.voltget.desktop-sim`, message window `com.voltget.desktop-sic` /
//! `-siw`, `WM_COPYDATA` 1543 carrying `cwd\0arg\0arg…`), so this build and the
//! WebView2 build also refuse to run beside each other on the same data.

use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{GetLastError, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_TIMEOUT, HANDLE, HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, FindWindowW, GetWindowThreadProcessId, RegisterClassExW, SendMessageTimeoutW,
    SMTO_NORMAL, WM_COPYDATA, WM_ENDSESSION, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_OVERLAPPED,
};

use crate::known::IDENTIFIER;

const DATA: usize = 1542;
const DATA_NUL: usize = 1543;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A second launch's command line (executable first), on the UI thread.
type Handler = Box<dyn Fn(Vec<String>) + Send + Sync>;
static HANDLER: OnceLock<Handler> = OnceLock::new();

pub enum Instance {
    /// This is the first VoltGet: it keeps the mutex for its whole life.
    First,
    /// Another VoltGet took this launch's command line; exit now.
    Forwarded,
    /// Another VoltGet runs and never took it: exit, and say so. Two on the
    /// same data would write over each other's list of downloads.
    Busy,
}

/// How long a launch waits for a VoltGet that is still starting or ending: it
/// has the mutex, and no window to send to yet (or any more). Ending saves
/// each running download, which takes up to 10 s and then some.
const WAITS: std::time::Duration = std::time::Duration::from_secs(30);

/// What sending the command line to the other VoltGet came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// It took it, or has it waiting: sent again, its link would be added twice.
    Taken,
    /// It has no window now.
    NoWindow,
}

/// What a launch does next, one try at a time: `owned` is whether the mutex
/// became this process's (the other one ended, or crashed), `sent` what
/// sending came to.
fn next(owned: bool, send: impl FnOnce() -> Sent, waited: std::time::Duration) -> Option<Instance> {
    if owned {
        return Some(Instance::First);
    }
    match send() {
        Sent::Taken => Some(Instance::Forwarded),
        Sent::NoWindow if waited >= WAITS => Some(Instance::Busy),
        Sent::NoWindow => None,
    }
}

/// Claim the instance, or hand this launch to the one that has it.
pub fn claim() -> Instance {
    claim_as(IDENTIFIER, WAITS)
}

fn claim_as(id: &str, waits: std::time::Duration) -> Instance {
    let mutex = wide(&format!("{id}-sim"));
    // SAFETY: a named mutex owned for the process's life (never closed: the
    // process ending releases it).
    let h = unsafe { CreateMutexW(std::ptr::null(), 1, mutex.as_ptr()) };
    let why = unsafe { GetLastError() };
    // Refused: it exists, made by a VoltGet run as administrator.
    if why != ERROR_ALREADY_EXISTS && !(h.is_null() && why == ERROR_ACCESS_DENIED) {
        return Instance::First;
    }
    let began = std::time::Instant::now();
    loop {
        // The wait is also the pause between tries.
        let owned = wait_for(h, 200);
        // `waits` is the whole of `WAITS` but in a test.
        let waited = if began.elapsed() >= waits { WAITS } else { std::time::Duration::ZERO };
        if let Some(i) = next(owned, || send(id), waited) {
            return i;
        }
    }
}

/// Whether the mutex is this process's now: its owner let it go or ended.
fn wait_for(h: HANDLE, ms: u32) -> bool {
    if h.is_null() {
        std::thread::sleep(std::time::Duration::from_millis(ms.into()));
        return false;
    }
    // SAFETY: a mutex handle this process holds open.
    matches!(unsafe { WaitForSingleObject(h, ms) }, WAIT_OBJECT_0 | WAIT_ABANDONED)
}

fn send(id: &str) -> Sent {
    let class = wide(&format!("{id}-sic"));
    let name = wide(&format!("{id}-siw"));
    // SAFETY: FindWindowW/SendMessageTimeoutW with valid NUL-terminated
    // strings; the COPYDATASTRUCT and its bytes outlive the synchronous send.
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), name.as_ptr());
        if hwnd.is_null() {
            return Sent::NoWindow;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != 0 {
            AllowSetForegroundWindow(pid);
        }
        let mut data = std::env::current_dir().unwrap_or_default().to_string_lossy().into_owned();
        for a in std::env::args_os() {
            data.push('\0');
            data.push_str(&a.to_string_lossy());
        }
        let bytes = data.as_bytes();
        let cds = COPYDATASTRUCT { dwData: DATA_NUL, cbData: bytes.len() as u32, lpData: bytes.as_ptr() as _ };
        SetLastError(0);
        let ok = SendMessageTimeoutW(hwnd, WM_COPYDATA, 0, &cds as *const _ as LPARAM, SMTO_NORMAL, 10_000, std::ptr::null_mut());
        // Busy for longer than that: it has the message and reads it when it
        // can. Any other failure is a window that went away meanwhile.
        if ok != 0 || GetLastError() == ERROR_TIMEOUT {
            Sent::Taken
        } else {
            Sent::NoWindow
        }
    }
}

/// The first instance listens for later launches (on the UI thread: the
/// window is created there and its messages come through the event loop).
pub fn listen(handler: impl Fn(Vec<String>) + Send + Sync + 'static) {
    let _ = HANDLER.set(Box::new(handler));
    listen_as(IDENTIFIER);
}

fn listen_as(id: &str) {
    let class = wide(&format!("{id}-sic"));
    let name = wide(&format!("{id}-siw"));
    // SAFETY: registering a class with a static window procedure and creating
    // one invisible, non-activating, click-through window of it.
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(proc_),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            name.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
    }
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        let cds = &*(lparam as *const COPYDATASTRUCT);
        let sep = match cds.dwData {
            DATA_NUL => '\0',
            DATA => '|',
            _ => return 1,
        };
        let bytes = if cds.lpData.is_null() { &[][..] } else { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
        let text = String::from_utf8_lossy(if sep == '|' { bytes.split(|b| *b == 0).next().unwrap_or_default() } else { bytes });
        let mut parts: Vec<String> = text.split(sep).map(str::to_string).collect();
        if !parts.is_empty() {
            parts.remove(0); // the working directory
        }
        if let Some(h) = HANDLER.get() {
            h(parts);
        }
        return 1;
    }
    // Signing out, restarting or shutting down: Windows ends the process once
    // this returns, so the downloads are saved here, as Exit saves them.
    if msg == WM_ENDSESSION && wparam != 0 {
        crate::app::session_ends();
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The mutex of another launch, held by a thread of its own (a mutex is a
    /// thread's) until told to let go.
    fn held(id: &str) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (up, is_up) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let name = wide(&format!("{id}-sim"));
        let t = std::thread::spawn(move || {
            // SAFETY: a named mutex, let go when this thread ends.
            let h = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
            assert!(!h.is_null());
            up.send(()).unwrap();
            let _ = gone.recv();
        });
        is_up.recv().unwrap();
        (go, t)
    }

    /// Round 105: a launch while another VoltGet starts or ends (the mutex,
    /// no window) became a second VoltGet on the same data at once.
    #[test]
    fn a_launch_waits_for_one_that_is_starting_or_ending() {
        let id = "com.voltget.test.single.ending";
        let (go, t) = held(id);
        let began = Instant::now();
        let end = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            drop(go);
            t.join().unwrap();
        });
        assert!(matches!(claim_as(id, Duration::from_secs(20)), Instance::First), "the other one ended: this is the VoltGet now");
        assert!(began.elapsed() >= Duration::from_millis(600), "not before the other one let go");
        end.join().unwrap();
    }

    #[test]
    fn two_never_run_on_the_same_data() {
        let id = "com.voltget.test.single.busy";
        let (go, t) = held(id);
        assert!(matches!(claim_as(id, Duration::from_millis(500)), Instance::Busy), "it neither ended nor answered");
        drop(go);
        t.join().unwrap();
    }

    #[test]
    fn a_launch_is_given_to_the_one_that_listens() {
        let id = "com.voltget.test.single.listens";
        let (go, t) = held(id);
        let (tell, told) = std::sync::mpsc::channel::<()>();
        // the other VoltGet's window appears while the launch waits
        let ui = std::thread::spawn(move || {
            use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, MSG, PM_REMOVE};
            std::thread::sleep(Duration::from_millis(400));
            listen_as(id);
            loop {
                // SAFETY: an ordinary message loop on this thread.
                unsafe {
                    let mut m: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut m, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&m);
                    }
                }
                if told.recv_timeout(Duration::from_millis(5)) != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        assert!(matches!(claim_as(id, Duration::from_secs(20)), Instance::Forwarded));
        drop(tell);
        ui.join().unwrap();
        drop(go);
        t.join().unwrap();
    }
}
