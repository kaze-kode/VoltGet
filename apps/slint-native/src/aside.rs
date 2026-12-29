// SPDX-License-Identifier: AGPL-3.0-only
//! Work that may take long, off the UI thread: the disk and the shell.
//!
//! A path may name a server that is switched off. Asking Windows whether such
//! a file is there takes up to 42 s the first time, and opening it as long;
//! asked on the UI thread, every window stood still meanwhile (round 105).
//! The system's file dialogs too: shown from the UI thread they kept every
//! window from drawing until they closed, and stood behind the window that
//! asked, with nothing to say why it took no clicks.

use std::path::PathBuf;

/// `work` on a thread of its own, then `then` with its answer on the UI
/// thread (where this is called). Work that ends in a panic answers nothing.
pub fn run<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static, then: impl FnOnce(R) + 'static) {
    let (tell, told) = tokio::sync::oneshot::channel();
    let started = std::thread::Builder::new().name("voltget-aside".into()).spawn(move || {
        // The shell's own calls (opening a file, the dialogs) ask for a
        // single-threaded apartment.
        #[cfg(windows)]
        let _com = Apartment::enter();
        // The session bus (the desktop's dialogs, its file manager) is
        // reached on the app's runtime.
        #[cfg(not(windows))]
        let rt = crate::app::runtime();
        #[cfg(not(windows))]
        let _in = rt.as_ref().map(|rt| rt.enter());
        let _ = tell.send(work());
    });
    if let Err(e) = started {
        tracing::warn!(error = %e, "no thread could be started");
        return;
    }
    let _ = slint::spawn_local(async move {
        if let Ok(r) = told.await {
            then(r);
        }
    });
}

#[cfg(windows)]
struct Apartment(bool);

#[cfg(windows)]
impl Apartment {
    fn enter() -> Self {
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
        // SAFETY: this thread's own apartment, left again in `drop`.
        Self(unsafe { CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) } >= 0)
    }
}

#[cfg(windows)]
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: paired with the successful CoInitializeEx above.
            unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// Which of the system's file dialogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    File,
    Folder,
    Save,
}

/// The system's file dialog over the window that asks; `then` with what was
/// picked, nothing when it was cancelled. That window takes no input until it
/// is answered; every window goes on drawing.
pub fn pick(over: &slint::Window, dialog: rfd::FileDialog, ask: Ask, then: impl FnOnce(PathBuf) + 'static) {
    let show = move |d: rfd::FileDialog| match ask {
        Ask::File => d.pick_file(),
        Ask::Folder => d.pick_folder(),
        Ask::Save => d.save_file(),
    };
    #[cfg(windows)]
    {
        use slint::winit_030::WinitWindowAccessor;
        let dialog = over.with_winit_window(|w| dialog.clone().set_parent(w)).unwrap_or(dialog);
        run(move || show(dialog), move |p| {
            if let Some(p) = p {
                then(p);
            }
        });
    }
    // The desktop's own dialog, through its portal. It knows nothing of the
    // window that asks, which goes on taking clicks: one dialog at a time.
    #[cfg(not(windows))]
    {
        let _ = over;
        let Some(turn) = Turn::take() else { return };
        run(move || show(dialog), move |p| {
            drop(turn);
            if let Some(p) = p {
                then(p);
            }
        });
    }
}

#[cfg(not(windows))]
static ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The one file dialog that may be open; given back however it ends.
#[cfg(not(windows))]
struct Turn;

#[cfg(not(windows))]
impl Turn {
    fn take() -> Option<Self> {
        (!ASKING.swap(true, std::sync::atomic::Ordering::AcqRel)).then_some(Self)
    }
}

#[cfg(not(windows))]
impl Drop for Turn {
    fn drop(&mut self) {
        ASKING.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(windows))]
    #[test]
    fn one_file_dialog_is_open_at_a_time() {
        let first = super::Turn::take().expect("none is open");
        assert!(super::Turn::take().is_none());
        drop(first);
        assert!(super::Turn::take().is_some(), "answered or cancelled: the next one opens");
    }

    /// A dialog shown from the UI thread keeps every window from drawing
    /// until it is answered: all of them go through [`super::pick`].
    #[test]
    fn no_window_shows_a_file_dialog_itself() {
        fn look(dir: &std::path::Path, found: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    look(&p, found);
                } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("aside.rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    found.extend(["pick_file", "pick_folder", "save_file"].iter().filter(|f| text.contains(&format!(".{f}()"))).map(|f| format!("{}: {f}", p.display())));
                }
            }
        }
        let mut found = Vec::new();
        look(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut found);
        assert!(found.is_empty(), "{found:?}");
    }
}
