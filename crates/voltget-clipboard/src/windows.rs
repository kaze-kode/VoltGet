// SPDX-License-Identifier: AGPL-3.0-only
//! The Windows half: a listener that costs nothing until the clipboard changes.
//!
//! `AddClipboardFormatListener` is the event-driven mechanism — Windows posts
//! `WM_CLIPBOARDUPDATE` to a window when the clipboard changes, and posts
//! nothing at all when it does not. There is no polling here and no timer: an
//! idle clipboard means an idle thread blocked in `GetMessageW`.
//!
//! The listener needs a window, and the obvious choice — VoltGet's main
//! window — is the wrong one. It is created by the webview, it can be hidden
//! to the notification area, and a window that is destroyed and recreated
//! takes its clipboard registration with it. So this owns a **message-only**
//! window (`HWND_MESSAGE`): it has no pixels, never appears anywhere, is not
//! enumerated, and lives exactly as long as monitoring is on.
//!
//! One thread owns the window, because Win32 requires the thread that created
//! a window to pump its messages. Stopping posts `WM_CLOSE` to it, which
//! unregisters the listener, destroys the window and ends the loop; `stop`
//! then joins, so by the time it returns nothing of this is left behind.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener,
};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowLongPtrW, PostMessageW,
    RegisterClassW, SetWindowLongPtrW, TranslateMessage, CW_USEDEFAULT, GWLP_USERDATA, HWND_MESSAGE, MSG, WM_CLIPBOARDUPDATE,
    WM_CLOSE, WM_DESTROY, WM_NCDESTROY, WNDCLASSW,
};

/// `CF_UNICODETEXT`. Only Unicode text is read: images, file drops and
/// application-specific formats are none of a download manager's business.
const CF_UNICODETEXT: u32 = 13;

/// The most clipboard text read in one go. A copied document is scanned up to
/// a limit anyway, and this stops a pathological paste from being copied into
/// this process in full.
const MAX_TEXT: usize = 256 * 1024;

/// What the listener hands back. Called on the listener thread.
type OnText = Arc<dyn Fn(String) + Send + Sync>;

struct Shared {
    on_text: OnText,
}

/// A running listener. Dropping it stops the thread.
pub struct Listener {
    hwnd: usize,
    thread: Option<std::thread::JoinHandle<()>>,
    running: Arc<AtomicBool>,
}

impl Listener {
    /// Start watching. `on_text` is called with the clipboard's text each
    /// time it changes, on the listener's own thread.
    pub fn start(on_text: OnText) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<usize>>();
        let running = Arc::new(AtomicBool::new(true));
        let flag = running.clone();
        let thread = std::thread::Builder::new()
            .name("voltget-clipboard".into())
            .spawn(move || pump(Shared { on_text }, tx, flag))?;
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self { hwnd, thread: Some(thread), running }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(std::io::Error::other("the clipboard listener thread ended before it started"))
            }
        }
    }

    /// Unregister, destroy the window and join the thread.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if !self.running.swap(false, Ordering::SeqCst) {
            return;
        }
        // SAFETY: `hwnd` is the window this listener created; posting to it
        // is safe whether or not it has already gone, and the loop treats
        // `WM_CLOSE` as its signal to unwind.
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Create the window, register, and pump until told to stop.
fn pump(shared: Shared, tx: std::sync::mpsc::Sender<std::io::Result<usize>>, running: Arc<AtomicBool>) {
    let class = wide("VoltGetClipboardListener");
    // SAFETY: a zeroed WNDCLASSW with a valid name and proc is what
    // RegisterClassW wants; registering the same class twice is tolerated
    // (the second call fails and the existing class is used).
    let atom = unsafe {
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(proc);
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc)
    };
    // A zero atom is fine when the class already exists from a previous run.
    let _ = atom;

    let boxed = Box::into_raw(Box::new(shared));
    // SAFETY: HWND_MESSAGE makes a message-only window: no pixels, no taskbar
    // entry, not enumerated. The pointer is handed to the window and taken
    // back in WM_NCDESTROY.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            wide("VoltGet clipboard").as_ptr(),
            0,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        // SAFETY: nothing took ownership of the box.
        drop(unsafe { Box::from_raw(boxed) });
        let _ = tx.send(Err(std::io::Error::last_os_error()));
        return;
    }
    // SAFETY: the window is ours and was just created.
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, boxed as isize) };

    // SAFETY: a live window of ours.
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        let e = std::io::Error::last_os_error();
        // SAFETY: undo what was built, in order.
        unsafe { DestroyWindow(hwnd) };
        let _ = tx.send(Err(e));
        return;
    }

    let _ = tx.send(Ok(hwnd as usize));

    // SAFETY: the standard message loop for a window this thread created.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if !running.load(Ordering::SeqCst) && msg.message == WM_DESTROY {
                break;
            }
        }
    }
}

/// The window procedure. Only three messages matter.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            // SAFETY: set in `pump` before any message can arrive.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Shared;
            if let Some(shared) = unsafe { ptr.as_ref() } {
                if let Some(text) = read_clipboard_text(hwnd) {
                    (shared.on_text)(text);
                }
            }
            0
        }
        WM_CLOSE => {
            // Unregister before the window goes, so Windows is never left
            // posting updates at a window that no longer exists.
            unsafe {
                RemoveClipboardFormatListener(hwnd);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_NCDESTROY => {
            // SAFETY: take the box back exactly once, as the window dies.
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut Shared;
            if !ptr.is_null() {
                drop(unsafe { Box::from_raw(ptr) });
            }
            // Ending the loop this thread is pumping.
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) };
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

/// Whether the writer asked clipboard monitors to leave this copy alone.
///
/// These are the documented signals, set by password managers (KeePass,
/// Bitwarden, 1Password) and by Windows' own private copies:
///
/// * `ExcludeClipboardContentFromMonitorProcessing` present: do not process;
/// * `Clipboard Viewer Ignore` present: the older name for the same wish;
/// * `CanIncludeInClipboardHistory` holding the DWORD `0`: private.
///
/// # Safety
///
/// The clipboard must be open.
unsafe fn marked_private() -> bool {
    let format = |name: &str| {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        RegisterClipboardFormatW(wide.as_ptr())
    };
    for name in ["ExcludeClipboardContentFromMonitorProcessing", "Clipboard Viewer Ignore"] {
        let f = format(name);
        if f != 0 && IsClipboardFormatAvailable(f) != 0 {
            return true;
        }
    }
    let history = format("CanIncludeInClipboardHistory");
    if history != 0 && IsClipboardFormatAvailable(history) != 0 {
        let handle = GetClipboardData(history);
        if !handle.is_null() {
            let ptr = GlobalLock(handle as _) as *const u32;
            if !ptr.is_null() {
                let allowed = *ptr;
                GlobalUnlock(handle as _);
                return allowed == 0;
            }
        }
    }
    false
}

/// Read `CF_UNICODETEXT`, bounded, or `None` if the clipboard holds no text.
///
/// # Why this waits its turn
///
/// `WM_CLIPBOARDUPDATE` arrives while the application that caused it may
/// still have the clipboard open — a write is `EmptyClipboard`, then
/// `SetClipboardData`, then `CloseClipboard`, and the notification can be
/// posted before the last of those. Opening the instant the message arrives
/// therefore does two bad things: it usually fails, so the copy is missed;
/// and when it succeeds it does so *in the middle of somebody else's write*,
/// which makes their write fail. That was observed, not theorised — an
/// unconditional open here broke PowerShell's `Set-Clipboard` outright.
///
/// So it backs off instead. Failing every attempt is still fine and still
/// silent: another application may hold the clipboard indefinitely, that is
/// its right, and the next copy will post another message.
fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    read_clipboard_text_after(hwnd, SETTLE)
}

/// One read for an explicit request (Add Download opened by hand, W2): no
/// notification brought it, nobody is mid-write, so no settle; the clipboard
/// is opened by no window of ours. The same bounds and the same respect for a
/// copy marked private.
pub(crate) fn read_text_now() -> Option<String> {
    read_clipboard_text_after(std::ptr::null_mut(), 0)
}

const SETTLE: u64 = 120;

fn read_clipboard_text_after(hwnd: HWND, settle: u64) -> Option<String> {
    const ATTEMPTS: u32 = 8;
    // The first wait is not a retry, it is manners. A writer that verifies
    // its own write — which .NET's `Clipboard.SetText` does, and therefore
    // every PowerShell `Set-Clipboard` — reopens the clipboard immediately
    // after setting it. Opening the moment the notification arrives lands in
    // the middle of that and makes *their* write report failure. Reading a
    // moment later costs a user nothing and costs other applications
    // nothing either.
    let mut opened = false;
    for attempt in 0..ATTEMPTS {
        std::thread::sleep(std::time::Duration::from_millis(if attempt == 0 { settle } else { 20 * u64::from(attempt) }));
        // SAFETY: a live window of ours, or null (the clipboard opened for
        // this task, `read_text_now`).
        if unsafe { OpenClipboard(hwnd) } != 0 {
            opened = true;
            break;
        }
    }
    if !opened {
        return None;
    }
    // SAFETY: the clipboard is open; read under the lock and always close.
    // The handle is owned by the clipboard and is never freed here.
    unsafe {
        // A copy its writer marked private (a password manager, a private
        // window) is left alone entirely: not read, not offered.
        if marked_private() {
            CloseClipboard();
            return None;
        }
        let text = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let ptr = GlobalLock(handle as _) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < MAX_TEXT && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            GlobalUnlock(handle as _);
            Some(s)
        })();
        CloseClipboard();
        text
    }
}
