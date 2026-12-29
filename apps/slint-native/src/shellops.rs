// SPDX-License-Identifier: AGPL-3.0-only
//! Opening files and folders and the clipboard, through Windows' own shell
//! (what tauri-plugin-opener did for the WebView2 shell, from Rust only).
//!
//! On Linux the desktop's own opener does the same: `xdg-open` for a file, a
//! folder or an address, the file manager's `ShowItems` (the
//! `org.freedesktop.FileManager1` service GNOME Files, Dolphin and the
//! others provide) for Show in folder, and the clipboard of X11 or Wayland.

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

#[cfg(windows)]
fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// A program of the system, by its full path: one of the system's own
/// folders, never the inherited `PATH` or the current folder, where a
/// download may have put a file of that name (as [`windows_program`]).
#[cfg(not(windows))]
pub fn system_program(name: &str) -> Option<std::path::PathBuf> {
    ["/usr/bin", "/bin", "/usr/local/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.is_file())
}

/// Hand a file, a folder or an address to the desktop's opener. Whether it
/// was started; what it opens with is the desktop's business.
#[cfg(not(windows))]
fn shell_open(target: &std::ffi::OsStr, _params: Option<&std::ffi::OsStr>) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command, Stdio};
    // Never an option: a path here is absolute and an address has a scheme.
    if target.is_empty() || target.as_bytes().starts_with(b"-") {
        return false;
    }
    let Some(opener) = system_program("xdg-open") else {
        tracing::warn!("xdg-open is not installed; nothing was opened");
        return false;
    };
    match Command::new(opener).arg(target).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(mut child) => {
            // Reaped when it ends, so it does not stay as a defunct process.
            let _ = std::thread::Builder::new().name("voltget-open".into()).spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "the desktop's opener could not be started");
            false
        }
    }
}

/// Ask the file manager to show a file selected in its folder. Whether one
/// answered: a desktop without the service has none, and the folder is
/// opened instead.
#[cfg(not(windows))]
fn show_item(path: &Path) -> bool {
    let Ok(uri) = url::Url::from_file_path(path) else { return false };
    let rt = crate::app::shared().rt.clone();
    let asked = rt.block_on(async move {
        let call = async {
            let conn = zbus::Connection::session().await?;
            conn.call_method(Some("org.freedesktop.FileManager1"), "/org/freedesktop/FileManager1", Some("org.freedesktop.FileManager1"), "ShowItems", &(vec![uri.as_str()], ""))
                .await
                .map(|_| ())
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), call).await
    });
    matches!(asked, Ok(Ok(())))
}

#[cfg(windows)]
fn shell_open(target: &std::ffi::OsStr, params: Option<&std::ffi::OsStr>) -> bool {
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb = wide(std::ffi::OsStr::new("open"));
    let t = wide(target);
    let p = params.map(wide);
    // SAFETY: a sized structure of NUL-terminated wide strings that outlive
    // the call. It is done when the call returns (NOASYNC): the thread it is
    // made on may end right after (`aside::run`).
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = t.as_ptr();
        info.lpParameters = p.as_ref().map_or(std::ptr::null(), |p| p.as_ptr());
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info) != 0
    }
}

/// What an Open that did not happen says, as the Tauri shell's own commands
/// (`native.rs` `openable`, `err("open", …)`): the sentence's key, `None`
/// when it opened. Round 98 (R3): a file that had been moved or deleted said
/// nothing at all, not even in the log.
fn open_outcome(exists: bool, open: impl FnOnce() -> bool) -> Option<&'static str> {
    if !exists {
        Some(crate::tools::command_error_key("missing_file"))
    } else if !open() {
        Some(crate::tools::command_error_key("open"))
    } else {
        None
    }
}

/// Say why an Open or a Show in folder did not happen: in the main window,
/// brought forward, as this module's other refusals (still scanning, a
/// threat). The path is not logged.
fn say(key: &'static str) {
    tracing::warn!(key, "not opened");
    crate::windows::show_main();
    crate::windows::in_app_toast(crate::app::lang().s(key), String::new(), crate::notice::NoticeKind::Warn, None, |_| {});
}

/// Open a file with its default app, with no question asked. Private: a
/// download is opened only through [`open_download`], which asks the scan
/// first (SEC-05). A file, or a folder (a torrent of several files is saved
/// as one). `then` hears whether it opened; when not, it says why. Off the UI
/// thread: the file may be on a server that is switched off.
fn open_path_unchecked(path: &str, then: impl FnOnce(bool) + 'static) {
    let path = path.to_string();
    crate::aside::run(move || open_path(&path), move |key| then(said(key)));
}

/// What opening `path` came to (`open_outcome`).
fn open_path(path: &str) -> Option<&'static str> {
    let p = Path::new(path);
    open_outcome(!path.is_empty() && (p.is_file() || p.is_dir()), || shell_open(std::ffi::OsStr::new(path), None))
}

/// Whether it was done; when not, the reason is said.
fn said(key: Option<&'static str>) -> bool {
    if let Some(key) = key {
        say(key);
    }
    key.is_none()
}

/// What opening a download comes to, as the Tauri shell decides it
/// (`native.rs` `open_download`): only a completed download opens; a threat
/// never does, not even when the user says so; no verdict asks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gated {
    Open,
    /// Not finished, or still being scanned: nothing opens.
    Wait,
    Threat,
    Ask,
    /// Off Windows: the file is a program, a script or a launcher the
    /// desktop may run when it is opened (I5); asked first, as `Ask`.
    AskType,
}

/// After [`decide`]: a file the desktop may run when it is opened (`runs`,
/// consulted off Windows only) is asked about first, once, whatever its scan
/// said (I5). The scan's confirmation and this one are separate.
pub fn decide_type(gated: Gated, runs: bool, confirmed_type: bool) -> Gated {
    match gated {
        Gated::Open if runs && !confirmed_type => Gated::AskType,
        other => other,
    }
}

pub fn decide(state: voltget_app_api::DownloadState, gate: voltget_app_api::OpenGate, confirmed: bool) -> Gated {
    use voltget_app_api::OpenGate;
    if state != voltget_app_api::DownloadState::Completed {
        return Gated::Wait;
    }
    match gate {
        OpenGate::Allowed => Gated::Open,
        OpenGate::Scanning => Gated::Wait,
        OpenGate::Threat => Gated::Threat,
        OpenGate::Decide if confirmed => Gated::Open,
        OpenGate::Decide => Gated::Ask,
    }
}

/// Open a finished download with its default app — the one way any window
/// opens a download's file. The Core's scan gate decides, as in the Tauri
/// shell: still scanning says so, a threat is never opened, and a file with
/// no verdict asks first (`useOpenDownload.ts`).
pub fn open_download(id: u64) {
    open_download_then(id, |_| {});
}

/// [`open_download`], and `then` hears whether the file was opened: the
/// completion window closes only then, as the Tauri shell's does
/// (`ProgressWindow.tsx` `open`). It may hear `false` first and `true` later
/// (a file with no verdict, opened once the user says so).
pub fn open_download_then(id: u64, then: impl Fn(bool) + 'static) {
    open_download_as(id, false, false, std::rc::Rc::new(then));
}

fn open_download_as(id: u64, confirmed: bool, confirmed_type: bool, then: std::rc::Rc<dyn Fn(bool)>) {
    let core = crate::app::core();
    let did = voltget_app_api::DownloadId(id);
    crate::app::spawn(
        async move {
            let d = core.get_download(did).await.ok_or_else(|| crate::error::UiError { kind: "unknown_download", message: "no such download".into() })?;
            let gate = core.scan_gate(did).await.map_err(crate::error::UiError::from)?;
            // Off Windows: whether the desktop may run the file when it is
            // opened (I5). Its first bytes are read, so off the UI thread.
            let runs = if cfg!(windows) || confirmed_type {
                false
            } else {
                let dest = std::path::PathBuf::from(&d.summary.destination);
                tokio::task::spawn_blocking(move || voltget_app_api::security::runs_when_opened(&dest)).await.unwrap_or(true)
            };
            Ok((d.summary.state, d.summary.destination, d.summary.file_name, gate, runs))
        },
        move |r: Result<_, crate::error::UiError>| {
            let (state, path, name, gate, runs) = match r {
                Ok(x) => x,
                // a download that is gone, or a gate the Core could not read: said, never dropped (round 98, R3)
                Err(e) => {
                    crate::windows::show_main();
                    crate::tools::command_failed(&e);
                    then(false);
                    return;
                }
            };
            let t = crate::app::lang();
            match decide_type(decide(state, gate, confirmed), runs, confirmed_type) {
                Gated::Open => open_path_unchecked(&path, move |opened| then(opened)),
                Gated::AskType => {
                    then(false);
                    crate::windows::show_main();
                    crate::windows::dialog(
                        crate::Dialog {
                            shown: true,
                            kind: 2,
                            title: t.s("open.programTitle").into(),
                            body: t.s("open.programBody").into(),
                            detail: name.into(),
                            ok: t.s("scan.openAnyway").into(),
                            ok_kind: 3,
                            cancel: t.s("common.cancel").into(),
                            extra: "".into(),
                        },
                        move |a| {
                            if a == "ok" {
                                open_download_as(id, confirmed, true, then.clone());
                            }
                        },
                    );
                }
                Gated::Wait if state == voltget_app_api::DownloadState::Completed => {
                    crate::windows::show_main();
                    crate::windows::in_app_toast(t.s("scan.stillScanning"), String::new(), crate::notice::NoticeKind::Info, None, |_| {});
                    then(false);
                }
                Gated::Wait => then(false),
                Gated::Threat => {
                    crate::windows::show_main();
                    // Windows Security only: Linux has no built-in scanner app to open
                    let action = cfg!(windows).then(|| ("security".to_string(), t.s("scan.openSecurity")));
                    crate::windows::in_app_toast(t.s("scan.threatNoOpen"), String::new(), crate::notice::NoticeKind::Warn, action, |_| {
                        if !crate::hkcu::open_uri("windowsdefender://threat") {
                            tracing::warn!("Windows Security could not be opened");
                        }
                    });
                    then(false);
                }
                Gated::Ask => {
                    then(false);
                    crate::windows::show_main();
                    crate::windows::dialog(
                        crate::Dialog {
                            shown: true,
                            kind: 2,
                            title: t.s("scan.decideTitle").into(),
                            body: t.s("scan.decideBody").into(),
                            detail: name.into(),
                            ok: t.s("scan.openAnyway").into(),
                            ok_kind: 3,
                            cancel: t.s("common.cancel").into(),
                            extra: t.s("scan.scanAgain").into(),
                        },
                        move |a| match a {
                            "ok" => open_download_as(id, true, confirmed_type, then.clone()),
                            "extra" => {
                                let core = crate::app::core();
                                crate::app::run("rescan", async move { core.rescan(voltget_app_api::DownloadId(id)).await });
                            }
                            _ => {}
                        },
                    );
                }
            }
        },
    );
}

/// Open a preview the Core made (E7) with its default app. Only a file in the
/// Core's own `state\preview` folder opens, never the partial download itself
/// (the Tauri shell's `preview_download` check). Whether it opened.
pub fn open_preview(path: &str) -> bool {
    let p = Path::new(path);
    if !crate::tools::is_preview_path(p) || !p.is_file() {
        return false;
    }
    shell_open(p.as_os_str(), None)
}

/// A program in the Windows folder, by its full path: the folder Windows
/// reports for the system (`%WINDIR%`), never the inherited environment or a
/// bare name the shell could look up in the current folder first, where a
/// download may have put a file of that name (audit run 3). `None` when
/// Windows does not say.
#[cfg(windows)]
pub fn windows_program(name: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut buf = [0u16; 260];
    // SAFETY: the buffer and its length in characters.
    let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    use std::os::windows::ffi::OsStringExt;
    let dir = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
    dir.is_absolute().then(|| dir.join(name))
}

/// Where Show in folder goes, as the Tauri shell's `reveal_download`: the
/// file (or a torrent's folder) selected in the folder that holds it; while
/// it is not there (unfinished, moved, deleted), the nearest folder above it
/// that exists (a category folder is made only when the file arrives);
/// nothing when there is none (an unplugged drive).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reveal {
    Select(std::path::PathBuf),
    Folder(std::path::PathBuf),
    Missing,
}

fn reveal_plan(path: &str) -> Reveal {
    let p = Path::new(path);
    if path.is_empty() {
        return Reveal::Missing;
    }
    if p.is_file() || p.is_dir() {
        return Reveal::Select(p.to_path_buf());
    }
    match p.ancestors().skip(1).find(|d| d.is_dir()) {
        Some(dir) => Reveal::Folder(dir.to_path_buf()),
        None => Reveal::Missing,
    }
}

/// Explorer, with the file selected.
pub fn show_in_folder(path: &str) {
    reveal_then(path, |_| {});
}

/// [`show_in_folder`], and `then` hears whether Explorer was given something
/// to show; when not, it says why (round 98, R3: it said nothing). Off the UI
/// thread, as [`open_path_unchecked`].
pub fn reveal_then(path: &str, then: impl FnOnce(bool) + 'static) {
    let path = path.to_string();
    crate::aside::run(move || reveal(&path), move |key| then(said(key)));
}

/// What showing `path` in its folder came to (`open_outcome`).
fn reveal(path: &str) -> Option<&'static str> {
    match reveal_plan(path) {
        #[cfg(windows)]
        Reveal::Select(p) => match windows_program("explorer.exe") {
            Some(explorer) => {
                let arg = format!("/select,\"{}\"", p.display());
                open_outcome(true, || shell_open(explorer.as_os_str(), Some(std::ffi::OsStr::new(&arg))))
            }
            None => {
                tracing::warn!("the Windows folder is unknown; Show in folder is not done");
                Some(crate::tools::command_error_key("open"))
            }
        },
        // The file manager, with the file selected; without one that can,
        // the folder that holds it.
        #[cfg(not(windows))]
        Reveal::Select(p) => open_outcome(true, || show_item(&p) || p.parent().is_some_and(|dir| shell_open(dir.as_os_str(), None))),
        Reveal::Folder(dir) => open_outcome(true, || shell_open(dir.as_os_str(), None)),
        Reveal::Missing => open_outcome(false, || false),
    }
}

pub fn open_folder(dir: &str) {
    let dir = dir.to_string();
    crate::aside::run(move || !dir.is_empty() && Path::new(&dir).is_dir() && shell_open(std::ffi::OsStr::new(&dir), None), |_| {});
}

/// Whether a web address may be handed to the shell as it is: printable
/// ASCII only, none of the characters an address never holds unescaped (a
/// space, a quote, a control character), so nothing in it can end it on the
/// browser's command line (audit run 3). A real address is percent-escaped.
pub fn shell_safe_address(url: &str) -> bool {
    url.len() <= 4096 && url.chars().all(|c| c.is_ascii_graphic() && !"\"<>\\^`{|}".contains(c))
}

/// Open a web address in the default browser (https only).
pub fn open_url(url: &str) {
    if (url.starts_with("https://") || url.starts_with("mailto:")) && shell_safe_address(url) {
        shell_open(std::ffi::OsStr::new(url), None);
    }
}

/// Open a download's own recorded page (its referrer) in the default
/// browser, for Refresh's "Get It from the Browser": http or https only.
/// Whether Windows opened it.
pub fn open_web_page(page: &str) -> bool {
    (page.starts_with("https://") || page.starts_with("http://")) && shell_safe_address(page) && shell_open(std::ffi::OsStr::new(page), None)
}

/// Put text on the clipboard (CF_UNICODETEXT). Whether it is there now
/// (round 98, R14): another program may hold the clipboard for a moment (a
/// clipboard manager, a remote desktop session), so opening it is tried a few
/// times, and a copy that did not happen is not reported as done.
#[cfg(windows)]
pub fn copy_text(text: &str) -> bool {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;
    let w: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the documented clipboard sequence; the global block is owned by
    // the clipboard once SetClipboardData succeeds.
    unsafe {
        let mut open = OpenClipboard(std::ptr::null_mut()) != 0;
        for _ in 0..3 {
            if open {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
            open = OpenClipboard(std::ptr::null_mut()) != 0;
        }
        if !open {
            tracing::warn!("the clipboard could not be opened; nothing was copied");
            return false;
        }
        EmptyClipboard();
        let mut set = false;
        let h = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        if !h.is_null() {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                GlobalUnlock(h);
                set = SetClipboardData(CF_UNICODETEXT, h as _) as usize != 0;
            }
        }
        CloseClipboard();
        set
    }
}

/// The clipboard VoltGet holds on Linux. Kept for the process's life: on X11
/// and Wayland the text is served by the program that copied it, so letting
/// go of it would empty the clipboard where no clipboard manager runs.
#[cfg(not(windows))]
fn with_clipboard<T>(f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>) -> Option<T> {
    static HELD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_none() {
        match arboard::Clipboard::new() {
            Ok(c) => *held = Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "the clipboard is not available");
                return None;
            }
        }
    }
    f(held.as_mut()?).ok()
}

/// Put text on the clipboard. Whether it is there now.
#[cfg(not(windows))]
pub fn copy_text(text: &str) -> bool {
    let done = with_clipboard(|c| c.set_text(text.to_string())).is_some();
    if !done {
        tracing::warn!("nothing was copied to the clipboard");
    }
    done
}

/// The clipboard's text (at most 8192 characters of it, as on Windows).
#[cfg(not(windows))]
fn clipboard_text() -> Option<String> {
    with_clipboard(|c| c.get_text()).map(|t| t.chars().take(8192).collect())
}

/// The clipboard's text, when it is one web link (Add opens with it).
#[cfg(not(windows))]
pub fn clipboard_link() -> Option<String> {
    one_link(&clipboard_text()?)
}

/// `text` when it is one link VoltGet takes, with nothing else around it.
fn one_link(text: &str) -> Option<String> {
    let t = text.trim();
    let l = t.to_ascii_lowercase();
    ((l.starts_with("http://") || l.starts_with("https://") || l.starts_with("ftp://") || l.starts_with("magnet:")) && !t.contains(char::is_whitespace)).then(|| t.to_string())
}

/// The clipboard's text, when it is one web link (Add opens with it).
#[cfg(windows)]
pub fn clipboard_link() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    // SAFETY: the documented read sequence; the handle stays the clipboard's.
    let text = unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 || OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let h = GetClipboardData(CF_UNICODETEXT);
        let mut out = None;
        if !h.is_null() {
            let p = GlobalLock(h as _) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while *p.add(n) != 0 && n < 8192 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                GlobalUnlock(h as _);
            }
        }
        CloseClipboard();
        out
    }?;
    one_link(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_app_api::{DownloadState, OpenGate};

    /// SEC-05: every window opens a download through one gate, and it says
    /// what the Tauri shell says (`apps/desktop/src-tauri/tests/scan_gate.rs`).
    #[test]
    fn a_download_opens_only_as_the_scan_allows() {
        let done = DownloadState::Completed;
        assert_eq!(decide(done, OpenGate::Allowed, false), Gated::Open);
        assert_eq!(decide(done, OpenGate::Scanning, false), Gated::Wait);
        assert_eq!(decide(done, OpenGate::Scanning, true), Gated::Wait);
        // A threat is never opened, even when the user says so.
        assert_eq!(decide(done, OpenGate::Threat, false), Gated::Threat);
        assert_eq!(decide(done, OpenGate::Threat, true), Gated::Threat);
        // No verdict: asked first, opened only once the user says so.
        assert_eq!(decide(done, OpenGate::Decide, false), Gated::Ask);
        assert_eq!(decide(done, OpenGate::Decide, true), Gated::Open);
        // Nothing unfinished opens, whatever the gate says.
        for state in [DownloadState::Downloading, DownloadState::Paused, DownloadState::Failed, DownloadState::Queued] {
            assert_eq!(decide(state, OpenGate::Allowed, true), Gated::Wait, "{state:?}");
        }
    }

    /// I5: a file the desktop may run is asked about before it opens, once,
    /// whatever its scan said; the scan's own question comes first and is
    /// answered separately; nothing else changes.
    #[test]
    fn a_program_is_asked_about_before_it_opens() {
        let done = DownloadState::Completed;
        // A clean (or unscanned) program: asked, then opened once confirmed.
        assert_eq!(decide_type(decide(done, OpenGate::Allowed, false), true, false), Gated::AskType);
        assert_eq!(decide_type(decide(done, OpenGate::Allowed, false), true, true), Gated::Open);
        // Not a program: as before.
        assert_eq!(decide_type(decide(done, OpenGate::Allowed, false), false, false), Gated::Open);
        // No verdict: the scan's question first; once answered, the type's.
        assert_eq!(decide_type(decide(done, OpenGate::Decide, false), true, false), Gated::Ask);
        assert_eq!(decide_type(decide(done, OpenGate::Decide, true), true, false), Gated::AskType);
        assert_eq!(decide_type(decide(done, OpenGate::Decide, true), true, true), Gated::Open);
        // Confirming the type never opens a threat, a file being scanned or
        // an unfinished download.
        assert_eq!(decide_type(decide(done, OpenGate::Threat, true), true, true), Gated::Threat);
        assert_eq!(decide_type(decide(done, OpenGate::Scanning, true), true, true), Gated::Wait);
        assert_eq!(decide_type(decide(DownloadState::Paused, OpenGate::Allowed, true), true, true), Gated::Wait);
    }

    /// Round 98 (R3): an Open that does not happen says why, in the Tauri
    /// shell's words (`native.rs`): the file is gone, or Windows could not
    /// open it. It said nothing, and the window closed as if it had opened.
    #[test]
    fn an_open_that_does_not_happen_says_why() {
        assert_eq!(open_outcome(false, || unreachable!("a file that is gone is not handed to the shell")), Some("error.command.missingFile"));
        assert_eq!(open_outcome(true, || false), Some("error.command.open"));
        assert_eq!(open_outcome(true, || true), None);
        // the sentences exist in the app's own language file, so the toast is never a bare key
        let en = crate::i18n::I18n::new("en");
        for key in ["error.command.missingFile", "error.command.open", "error.command.unknownDownload"] {
            assert!(en.has(key), "{key}");
        }
        // the one private opener reports it (no window in a test: nothing is shown, nothing is opened)
        let gone = std::env::temp_dir().join("voltget-r3-no-such-folder").join("gone.bin");
        assert!(!gone.exists());
        assert_eq!(open_path(&gone.to_string_lossy()), Some("error.command.missingFile"));
        assert_eq!(open_path(""), Some("error.command.missingFile"));
        // the completion window stays when nothing was opened or shown, so what was said can be read and the
        // button tried again (it closed in any case)
        let progress = include_str!("progress.rs").replace("\r\n", "\n");
        assert!(progress.contains("crate::shellops::open_download_then(id, move |opened| {\n            if opened {\n                close_done(id);"), "Open File closes the window only once the file opened");
        assert!(progress.contains("crate::shellops::reveal_then(&pp, move |shown| {\n            if shown {\n                close_done(id);"), "Open Folder closes it only once a folder was shown");
    }

    /// Round 98 (R3): Show in folder selects the file while it is there; when
    /// it is not, the nearest folder above it that exists opens (not only its
    /// own folder: a category folder is made when the file arrives); with no
    /// folder at all it is reported, never silent.
    #[test]
    fn show_in_folder_falls_back_to_the_nearest_folder_and_reports_none() {
        let root = std::env::temp_dir().join(format!("voltget-r3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("have")).unwrap();
        let file = root.join("have").join("a.bin");
        std::fs::write(&file, b"x").unwrap();
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        assert_eq!(reveal_plan(&s(&file)), Reveal::Select(file.clone()));
        // a torrent's folder is selected in the folder that holds it
        assert_eq!(reveal_plan(&s(&root.join("have"))), Reveal::Select(root.join("have")));
        // the file is gone: its folder
        assert_eq!(reveal_plan(&s(&root.join("have").join("gone.bin"))), Reveal::Folder(root.join("have")));
        // its own folder is not made yet: the nearest one above it
        assert_eq!(reveal_plan(&s(&root.join("later").join("deeper").join("b.bin"))), Reveal::Folder(root.clone()));
        assert_eq!(reveal_plan(""), Reveal::Missing);
        // a path with no folder above it that exists (no such drive letter is guessed: a relative name)
        assert_eq!(reveal_plan("voltget-r3-no-such-folder/x.bin"), Reveal::Missing);
        // and what is said then is the missing file's sentence
        assert_eq!(open_outcome(false, || false), Some("error.command.missingFile"));
        assert_eq!(reveal(""), Some("error.command.missingFile"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Round 98 (R14): a copy reports whether the text reached the clipboard,
    /// and Properties says "copied" only when it did.
    #[test]
    fn a_copy_that_failed_is_not_reported_as_done() {
        let src = include_str!("shellops.rs").replace("\r\n", "\n");
        assert!(src.contains("pub fn copy_text(text: &str) -> bool {"), "copy_text says whether it copied");
        let props = include_str!("props.rs").replace("\r\n", "\n");
        assert_eq!(props.matches("crate::shellops::copy_text(").count(), 3, "Copy path, Copy hash, Copy magnet link");
        assert_eq!(props.matches("if crate::shellops::copy_text(").count() + props.matches("if !crate::shellops::copy_text(").count(), 3, "each one's answer is read");
    }

    /// Explorer is the Windows folder's own: an absolute path to a file that
    /// is there, in the folder Windows reports (`%WINDIR%` on a normal system).
    #[cfg(windows)]
    #[test]
    fn explorer_is_named_by_its_full_path() {
        let e = windows_program("explorer.exe").expect("Windows names its folder");
        assert!(e.is_absolute() && e.is_file(), "{e:?}");
        assert!(e.file_name().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe")), "{e:?}");
        if let Some(windir) = std::env::var_os("WINDIR") {
            assert!(e.parent().is_some_and(|d| d.as_os_str().eq_ignore_ascii_case(&windir)), "{e:?} is not in {windir:?}");
        }
    }

    /// Audit run 3 (lead slint-shellops-open_url-raw-server-login-url), in
    /// depth: what a server names is opened only if nothing in it could end
    /// the address on the browser's command line.
    #[test]
    fn an_address_that_could_break_a_command_line_never_reaches_the_shell() {
        assert!(shell_safe_address("https://nc.example/index.php/login/v2/flow/abc?user=a%20b#x"));
        assert!(shell_safe_address("mailto:support@voltget.example"));
        for bad in ["https://a.example/x\" --new-window", "https://a.example/x y", "https://a.example/x\t-y", "https://a.example/x\r\n", "https://a.example/\u{0}", "https://a.example/\u{202E}x", "https://a.example/<x>"] {
            assert!(!shell_safe_address(bad), "{bad:?}");
        }
    }

    // Audit run 3 (lead slint-shellops-show_in_folder-relative-explorer). Written to fail on 88384489 and pass once fixed.
    /// A Windows program the app starts is named by its full path in the
    /// Windows folder, never by a bare name the shell may look up in the
    /// current folder first (where a download could have put one). Every
    /// line of the app's source that hands a literal `name.exe`
    /// to a launcher is checked.
    #[test]
    fn no_windows_program_is_started_by_a_bare_name() {
        fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    rs_files(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        rs_files(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        assert!(files.len() > 20, "the app's sources were not found: {}", files.len());
        let launchers = ["shell_open(", "ShellExecute", "Command::new(", "CreateProcess"];
        let mut bare = Vec::new();
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap();
            for (n, line) in text.lines().enumerate() {
                if !launchers.iter().any(|l| line.contains(l)) || line.trim_start().starts_with("//") {
                    continue;
                }
                for lit in line.split('"').skip(1).step_by(2) {
                    let l = lit.to_ascii_lowercase();
                    if l.ends_with(".exe") && !l.contains('\\') && !l.contains('/') {
                        bare.push(format!("{}:{}: {lit}", f.file_name().unwrap().to_string_lossy(), n + 1));
                    }
                }
            }
        }
        assert!(bare.is_empty(), "started by a bare name: {bare:?}");
    }
}
