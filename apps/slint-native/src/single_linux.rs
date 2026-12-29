// SPDX-License-Identifier: AGPL-3.0-only
//! One VoltGet per user on Linux (`single.rs` is Windows'): a second launch
//! hands its command line to the first and exits.
//!
//! The first VoltGet holds a lock (`flock`) on `instance.lock` in
//! `$XDG_RUNTIME_DIR/voltget`, for its whole life, and listens on
//! `instance.sock` beside it. The folder is the user's own (mode 0700, as
//! `voltget_browser::pipe` makes and checks it), so only this user's
//! launches reach the socket, and each one's user is still read from the
//! kernel before a byte of it is believed. What travels is what Windows'
//! `WM_COPYDATA` carries: `cwd\0arg\0arg…`.
//!
//! Without a runtime folder there is no per-user place for the lock, and
//! every launch is a first one (as a launch that cannot find the first
//! instance's window is on Windows).

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// The longest command line taken from a second launch.
const MAX: u64 = 256 * 1024;

pub enum Instance {
    /// This is the first VoltGet: it keeps the lock for its whole life.
    First,
    /// Another VoltGet took this launch's command line; exit now.
    Forwarded,
}

/// The lock (held open, never closed) and the socket to listen on.
static HELD: Mutex<Option<(std::fs::File, UnixListener)>> = Mutex::new(None);

fn my_uid() -> u32 {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::geteuid() }
}

/// `$XDG_RUNTIME_DIR/voltget`, made 0700 and checked to be this user's own
/// real folder.
fn dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute())?;
    // The runtime folder itself is this user's and no one else may write in it.
    let above = std::fs::symlink_metadata(&base).ok()?;
    if !(above.file_type().is_dir() && above.uid() == my_uid() && above.mode() & 0o022 == 0) {
        return None;
    }
    let dir = base.join("voltget");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    (meta.file_type().is_dir() && meta.uid() == my_uid() && meta.mode() & 0o077 == 0).then_some(dir)
}

/// The user at the other end of a connection, as the kernel knows it.
fn peer_uid(conn: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a live socket, a ucred of the size given, the result checked.
    let rc = unsafe { libc::getsockopt(conn.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (rc == 0).then_some(cred.uid)
}

/// `cwd\0arg\0arg…`, as `single.rs` sends it.
fn message() -> Vec<u8> {
    let mut data = std::env::current_dir().unwrap_or_default().to_string_lossy().into_owned();
    for a in std::env::args_os() {
        data.push('\0');
        data.push_str(&a.to_string_lossy());
    }
    data.into_bytes()
}

/// A second launch's command line (executable first), from its message.
fn arguments(bytes: &[u8]) -> Vec<String> {
    let mut parts: Vec<String> = String::from_utf8_lossy(bytes).split('\0').map(str::to_string).collect();
    if !parts.is_empty() {
        parts.remove(0); // the working directory
    }
    parts
}

/// Claim the instance, or hand this launch to the one that has it.
pub fn claim() -> Instance {
    let Some(dir) = dir() else {
        tracing::warn!("no runtime folder (XDG_RUNTIME_DIR): this VoltGet cannot tell whether another is running");
        return Instance::First;
    };
    let Ok(lock) = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(dir.join("instance.lock")) else {
        return Instance::First;
    };
    let sock = dir.join("instance.sock");
    // SAFETY: a valid descriptor; the result is checked.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // The lock is ours: a socket still there was left by one that died.
        let _ = std::fs::remove_file(&sock);
        match UnixListener::bind(&sock) {
            Ok(listener) => {
                let _ = std::fs::set_permissions(&sock, <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600));
                *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some((lock, listener));
            }
            Err(e) => {
                tracing::warn!(error = %e, "the single-instance socket could not be made; later launches will not reach this VoltGet");
                // The lock alone still keeps a second VoltGet off this data.
                std::mem::forget(lock);
            }
        }
        return Instance::First;
    }
    // Another VoltGet has it. One still starting has the lock before the
    // socket: wait for it briefly. If the hand-over still fails, this launch
    // ends: the lock says another VoltGet runs on this data, and two of them
    // would overwrite each other's store (N5). As `single.rs` does once the
    // other instance is known: it hands over and exits, whatever the answer.
    for _ in 0..HAND_OVER_TRIES {
        if let Ok(mut conn) = UnixStream::connect(&sock) {
            if peer_uid(&conn) != Some(my_uid()) {
                return not_handed_over("the single-instance socket is not this user's");
            }
            let _ = conn.set_write_timeout(Some(Duration::from_secs(10)));
            let sent = conn.write_all(&message()).and_then(|()| conn.shutdown(std::net::Shutdown::Write));
            if sent.is_ok() {
                // Its answer is one byte once the command line was taken.
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = conn.read(&mut [0u8; 1]);
                return Instance::Forwarded;
            }
            return not_handed_over("the command line could not be sent to it");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    not_handed_over("it did not answer")
}

/// Tries, 50 ms apart, to reach the VoltGet that holds the lock.
const HAND_OVER_TRIES: u32 = 100;

/// Another VoltGet holds the lock but this launch could not be handed to it:
/// say so and end this launch rather than run a second VoltGet on the same
/// data (N5).
fn not_handed_over(why: &str) -> Instance {
    tracing::error!(reason = why, "another VoltGet is running but this launch could not be handed to it; this launch ends");
    eprintln!("VoltGet is already running, but this launch could not be handed to it ({why}). Close the other VoltGet, or try again.");
    Instance::Forwarded
}

/// The first instance listens for later launches. The handler runs on the UI
/// thread, as Windows' message window calls it there.
pub fn listen(handler: impl Fn(Vec<String>) + Send + Sync + 'static) {
    let Some((lock, listener)) = HELD.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let handler = std::sync::Arc::new(handler);
    let spawned = std::thread::Builder::new().name("voltget-single".into()).spawn(move || {
        let _lock = lock; // held while the thread lives: the process's life
        let mut failed_in_a_row = 0u32;
        for conn in listener.incoming() {
            let mut conn = match conn {
                Ok(c) => {
                    failed_in_a_row = 0;
                    c
                }
                // An accept that fails for good (no descriptors left) must
                // not spin this thread (N3): wait, longer each time.
                Err(e) => {
                    failed_in_a_row = failed_in_a_row.saturating_add(1);
                    if failed_in_a_row == 1 {
                        tracing::warn!(error = %e, "the single-instance socket could not accept a launch; trying again");
                    }
                    std::thread::sleep(accept_backoff(failed_in_a_row));
                    continue;
                }
            };
            if peer_uid(&conn) != Some(my_uid()) {
                continue;
            }
            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
            let mut bytes = Vec::new();
            if (&mut conn).take(MAX).read_to_end(&mut bytes).is_err() {
                continue;
            }
            let args = arguments(&bytes);
            let h = handler.clone();
            let _ = slint::invoke_from_event_loop(move || h(args));
            let _ = conn.write_all(&[1]);
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "later launches will not reach this VoltGet");
    }
}

/// The wait after the `n`th failed accept in a row (n >= 1): 50 ms doubled
/// per failure, at most 5 s.
fn accept_backoff(n: u32) -> Duration {
    let ms = 50u64.saturating_mul(1u64 << n.saturating_sub(1).min(16));
    Duration::from_millis(ms.min(5_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_launchs_message_is_its_command_line_without_the_folder() {
        assert_eq!(arguments(b"/home/u\0/opt/voltget/voltget\0--from-browser\0https://a.example/f.zip"), vec!["/opt/voltget/voltget", "--from-browser", "https://a.example/f.zip"]);
        assert_eq!(arguments(b"/home/u"), Vec::<String>::new());
        assert_eq!(arguments(b""), Vec::<String>::new());
        // an argument that is not UTF-8 is still an argument
        assert_eq!(arguments(b"/\0a\xff"), vec!["a\u{fffd}"]);
    }

    #[test]
    fn this_launchs_message_starts_with_its_folder_and_its_executable() {
        let m = message();
        let parts: Vec<&[u8]> = m.split(|b| *b == 0).collect();
        assert!(parts.len() >= 2);
        assert_eq!(arguments(&m).first().map(String::as_str), std::env::args().next().as_deref());
    }

    /// N3: the listener never retries a failed accept without a wait, and
    /// the wait grows to a cap.
    #[test]
    fn a_failed_accept_is_waited_out_longer_each_time() {
        assert_eq!(accept_backoff(1), Duration::from_millis(50));
        assert_eq!(accept_backoff(2), Duration::from_millis(100));
        let waits: Vec<Duration> = (1..=40).map(accept_backoff).collect();
        assert!(waits.iter().all(|w| *w >= Duration::from_millis(50) && *w <= Duration::from_secs(5)));
        assert!(waits.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(accept_backoff(u32::MAX), Duration::from_secs(5));
    }

    /// N5: a launch that finds the lock held but cannot hand itself over
    /// ends; it is never a second first instance.
    #[test]
    fn a_launch_that_cannot_be_handed_over_is_not_a_first_instance() {
        assert!(matches!(not_handed_over("test"), Instance::Forwarded));
    }
}
