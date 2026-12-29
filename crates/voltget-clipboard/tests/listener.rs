// SPDX-License-Identifier: AGPL-3.0-only
//! The Windows listener, against the real clipboard.
//!
//! **Ignored by default, and deliberately.** There is one clipboard per
//! desktop session and it belongs to whoever is sitting there. A test that
//! writes to it destroys what the user had copied, which is not a thing a
//! test suite should do on the way past. So this runs only when asked:
//!
//! ```text
//! cargo test -p voltget-clipboard --test listener -- --ignored --nocapture
//! ```
//!
//! It puts back whatever it found, but "puts back" is not the same as "never
//! touched", and only text can be put back at all.
//!
//! What it proves is the part no unit test can: that the message-only window
//! is created, that `AddClipboardFormatListener` delivers, that
//! `CF_UNICODETEXT` is read correctly including non-Latin text, and that
//! stopping really does unregister — after `stop`, a further copy must
//! produce nothing.

#![cfg(windows)]

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use voltget_clipboard::{Kind, Monitor, Policy};

/// The clipboard, through PowerShell, so the test needs no unsafe of its own.
fn get_clipboard() -> String {
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Sta", "-Command", "Get-Clipboard -Raw"])
        .output()
        .expect("powershell runs");
    String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string()
}

/// Write once, and say whether that first attempt worked.
///
/// This is the whole of the contention test. .NET's `Clipboard.SetText` —
/// which every `Set-Clipboard` goes through — verifies its own write by
/// reading the clipboard straight back. A listener that opens the clipboard
/// the instant `WM_CLIPBOARDUPDATE` arrives lands in the middle of that and
/// makes the *writer* fail. That is not a theory: it is what happened, and
/// why `read_clipboard_text` waits before its first attempt.
fn try_set_clipboard(text: &str) -> bool {
    let quoted = text.replace('\'', "''");
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Sta", "-Command", &format!("Set-Clipboard -Value '{quoted}'")])
        .status()
        .expect("powershell runs")
        .success()
}

fn set_clipboard(text: &str) {
    // A single-quoted PowerShell literal, doubling any quote inside it. A
    // here-string would be tidier to read and does not survive being passed
    // as one `-Command` argument. `-Sta` because the clipboard is a
    // single-threaded-apartment API; the retry is for the ordinary case of
    // another application holding the clipboard for a moment.
    let quoted = text.replace('\'', "''");
    let script = format!("Set-Clipboard -Value '{quoted}'");
    for attempt in 0..5u64 {
        let ok = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Sta", "-Command", &script])
            .status()
            .expect("powershell runs")
            .success();
        if ok {
            return;
        }
        std::thread::sleep(Duration::from_millis(150 * (attempt + 1)));
    }
    panic!("could not set the clipboard");
}

/// Wait for a candidate, or give up.
fn wait(rx: &mpsc::Receiver<Vec<(String, Kind)>>) -> Option<Vec<(String, Kind)>> {
    rx.recv_timeout(Duration::from_secs(5)).ok()
}

/// How many handles this process holds. A window, a thread and a message
/// queue all cost some; a listener that does not clean up costs them
/// permanently.
fn handle_count() -> u32 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut n: u32 = 0;
    // SAFETY: a pseudo-handle to this process and a local out-parameter.
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) };
    assert!(ok != 0, "GetProcessHandleCount failed");
    n
}

/// Turning it on and off twenty times must leave nothing running.
///
/// This is the observable half of "do not leak listener threads, windows or
/// handles": each cycle creates a message-only window on its own thread, and
/// each stop must unregister it, destroy it and join the thread. A leak of
/// even one handle per cycle shows up here.
#[test]
fn turning_it_on_and_off_many_times_leaves_nothing_behind() {
    let mut monitor = Monitor::new(Policy::default(), Arc::new(|_| {}));
    // One warm-up cycle first: the very first window registers a window
    // class and the thread pool may grow once, and neither is a leak.
    monitor.set_enabled(true).expect("registers");
    monitor.set_enabled(false).expect("unregisters");

    let before = handle_count();
    for i in 0..20 {
        monitor.set_enabled(true).unwrap_or_else(|e| panic!("cycle {i} could not register: {e}"));
        assert!(monitor.enabled());
        monitor.set_enabled(false).unwrap_or_else(|e| panic!("cycle {i} could not unregister: {e}"));
        assert!(!monitor.enabled());
    }
    let after = handle_count();
    assert!(
        after <= before + 8,
        "twenty cycles left handles behind: {before} before, {after} after"
    );
}

#[test]
#[ignore = "writes to the real clipboard; run with --ignored"]
fn the_listener_sees_a_copy_reads_it_correctly_and_stops_when_told() {
    let restore = get_clipboard();
    let result = std::panic::catch_unwind(|| {
        let (tx, rx) = mpsc::channel();
        let tx = Arc::new(Mutex::new(tx));
        let mut monitor = Monitor::new(
            Policy::default(),
            Arc::new(move |c| {
                let links = c.links.into_iter().map(|l| (l.url, l.kind)).collect();
                let _ = tx.lock().unwrap().send(links);
            }),
        );

        monitor.set_enabled(true).expect("the listener registers");
        assert!(monitor.enabled());

        // 1. An ordinary link inside a sentence.
        set_clipboard("Download here: https://example.com/file.zip please");
        let got = wait(&rx).expect("a candidate arrived");
        assert_eq!(got, vec![("https://example.com/file.zip".to_string(), Kind::Direct)]);

        // 2. Non-Latin text around a link: CF_UNICODETEXT read as UTF-16.
        set_clipboard("\u{062d}\u{0645}\u{0644}: https://example.com/\u{0645}\u{0644}\u{0641}.zip");
        let got = wait(&rx).expect("a candidate arrived");
        assert_eq!(got[0].0, "https://example.com/\u{0645}\u{0644}\u{0641}.zip");

        // 3. A magnet routes to the torrent flow.
        let magnet = format!("magnet:?xt=urn:btih:{}&dn=Thing", "a".repeat(40));
        set_clipboard(&magnet);
        let got = wait(&rx).expect("a candidate arrived");
        assert_eq!(got[0].1, Kind::Magnet);

        // 4. Text with no link produces nothing at all.
        set_clipboard("just some copied words, nothing to download");
        assert!(wait(&rx).is_none(), "prose must not become a candidate");

        // 5. VoltGet's own copy is not offered back to the user.
        let ours = "https://example.com/our-own-copy.zip";
        monitor.note_own_copy(ours);
        set_clipboard(ours);
        assert!(wait(&rx).is_none(), "our own write came back as a prompt");

        // 6. Watching must cost other applications nothing. Several
        //    writes in a row, each of which verifies itself, all succeed at
        //    the first attempt while the listener is registered.
        for i in 0..4 {
            let ok = try_set_clipboard(&format!("https://example.com/contention-{i}.zip"));
            assert!(ok, "the listener broke another application's clipboard write (attempt {i})");
            let _ = wait(&rx);
        }

        // 7. Off means off: after stopping, a copy produces nothing.
        monitor.set_enabled(false).expect("unregisters");
        assert!(!monitor.enabled());
        set_clipboard("https://example.com/after-stop.zip");
        assert!(wait(&rx).is_none(), "the listener was still registered after stop");

        // 8. And it can be started again, which is what toggling the
        //    setting twice does.
        monitor.set_enabled(true).expect("registers again");
        set_clipboard("https://example.com/after-restart.zip");
        let got = wait(&rx).expect("a candidate after restarting");
        assert_eq!(got[0].0, "https://example.com/after-restart.zip");
        monitor.set_enabled(false).expect("and stops again");
    });

    // Put the user's clipboard back before failing, whatever happened.
    if !restore.is_empty() {
        set_clipboard(&restore);
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
