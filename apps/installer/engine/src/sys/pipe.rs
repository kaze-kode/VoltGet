// SPDX-License-Identifier: AGPL-3.0-only
//! The private channel between the setup and its elevated helper.
//!
//! **No named endpoint.** The unelevated setup creates two anonymous pipes
//! (setup → helper requests, helper → setup events). Their handles exist only
//! in the setup's handle table; nothing else can open them by name, so there
//! is nothing to squat, hijack or reuse. The elevated helper is told the
//! setup's process id and the two handle values, opens the setup process, and
//! *duplicates* its ends out of it — only after checking that the process is
//! the setup ([`super::proc::check_parent`]): the same executable, the same
//! session, unelevated, the signed-in desktop user, started before the helper.
//!
//! The setup, for its part, knows its helper by the process handle Windows
//! returned from the elevation request — not by a process id it looked up.
//!
//! What crosses the channel is the typed schema of [`crate::helper`]; this
//! module moves bytes only.

use std::io::{Read, Write};

use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, GetLastError, DUPLICATE_SAME_ACCESS, ERROR_BROKEN_PIPE, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{FlushFileBuffers, GetFileType, ReadFile, WriteFile, FILE_TYPE_PIPE};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION};

use super::proc;

/// One end of an anonymous pipe, closed on drop.
pub struct Pipe(HANDLE);

unsafe impl Send for Pipe {}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut n = 0u32;
        let ok = unsafe { ReadFile(self.0, buf.as_mut_ptr(), buf.len().min(u32::MAX as usize) as u32, &mut n, std::ptr::null_mut()) };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            if e == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            return Err(std::io::Error::from_raw_os_error(e as i32));
        }
        Ok(n as usize)
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut n = 0u32;
        let ok = unsafe { WriteFile(self.0, buf.as_ptr(), buf.len().min(u32::MAX as usize) as u32, &mut n, std::ptr::null_mut()) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        unsafe { FlushFileBuffers(self.0) };
        Ok(())
    }
}

fn pair() -> Result<(Pipe, Pipe), String> {
    let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // Not inheritable: no child process gets them by accident.
    if unsafe { CreatePipe(&mut r, &mut w, std::ptr::null(), 64 * 1024) } == 0 {
        return Err(format!("could not create the setup's private channel: error {}", unsafe { GetLastError() }));
    }
    Ok((Pipe(r), Pipe(w)))
}

/// The setup's side.
pub struct Channel {
    /// Requests to the helper (our write end).
    pub requests: Pipe,
    /// Events from the helper (our read end).
    pub events: Pipe,
    /// The helper's ends, in our table until the helper has taken copies.
    helper_req: Option<Pipe>,
    helper_evt: Option<Pipe>,
}

impl Channel {
    pub fn create() -> Result<Channel, String> {
        let (req_r, req_w) = pair()?;
        let (evt_r, evt_w) = pair()?;
        Ok(Channel { requests: req_w, events: evt_r, helper_req: Some(req_r), helper_evt: Some(evt_w) })
    }

    /// The helper's arguments: our process id and the two handle values.
    /// Not secrets (nothing else can use them), and no user text.
    pub fn helper_args(&self) -> String {
        let h = |p: &Option<Pipe>| p.as_ref().map(|p| p.0 as usize).unwrap_or(0);
        format!("--parent {} --req {:x} --evt {:x}", std::process::id(), h(&self.helper_req), h(&self.helper_evt))
    }

    /// Close our copies of the helper's ends: once it said hello (it holds
    /// its own), or once it is gone (so a read of its events ends).
    pub fn release_helper_ends(&mut self) {
        self.helper_req = None;
        self.helper_evt = None;
    }

    /// (requests, events, the helper's ends) — so the events can be read on
    /// another thread while the ends are released at the right moment.
    pub fn into_parts(self) -> (Pipe, Pipe, HelperEnds) {
        (self.requests, self.events, HelperEnds(self.helper_req, self.helper_evt))
    }
}

/// The helper's ends, still in the setup's handle table.
pub struct HelperEnds(Option<Pipe>, Option<Pipe>);

impl HelperEnds {
    pub fn release(&mut self) {
        self.0 = None;
        self.1 = None;
    }
}

/// The helper's side: verify the process `parent_pid` is the setup, then take
/// copies of the two ends it created for us. Returns (requests, events).
pub fn attach(parent_pid: u32, req: usize, evt: usize) -> Result<(Pipe, Pipe), String> {
    let parent = unsafe { OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, 0, parent_pid) };
    if parent.is_null() {
        return Err("the setup that asked for elevation is gone".into());
    }
    let result = (|| {
        let facts = proc::facts(parent)?;
        let me = proc::facts(unsafe { GetCurrentProcess() })?;
        proc::check_parent(&facts, &me, proc::desktop_user().as_deref())?;
        let take = |value: usize| -> Result<Pipe, String> {
            let mut out: HANDLE = std::ptr::null_mut();
            let ok = unsafe { DuplicateHandle(parent, value as HANDLE, GetCurrentProcess(), &mut out, 0, 0, DUPLICATE_SAME_ACCESS) };
            if ok == 0 {
                return Err("could not take the setup's channel".into());
            }
            let p = Pipe(out);
            if unsafe { GetFileType(p.0) } != FILE_TYPE_PIPE {
                return Err("the setup's channel is not a pipe".into());
            }
            Ok(p)
        };
        Ok((take(req)?, take(evt)?))
    })();
    unsafe { CloseHandle(parent) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn the_channel_carries_lines_both_ways() {
        let mut c = Channel::create().unwrap();
        let mut to_me = c.helper_evt.take().unwrap();
        let from_me = c.helper_req.take().unwrap();
        writeln!(c.requests, "begin").unwrap();
        let mut line = String::new();
        BufReader::new(from_me).read_line(&mut line).unwrap();
        writeln!(to_me, "ack {}", line.trim()).unwrap();
        drop(to_me);
        let mut back = String::new();
        BufReader::new(&mut c.events).read_line(&mut back).unwrap();
        assert_eq!(back.trim(), "ack begin");
        // The writer is gone: the reader sees the end, never blocks forever.
        let mut rest = String::new();
        assert_eq!(BufReader::new(&mut c.events).read_line(&mut rest).unwrap(), 0);
    }

    #[test]
    fn a_process_that_is_not_the_setup_cannot_hand_over_a_channel() {
        // The parent named here is a different program (PING.EXE): its image is
        // not this executable, so nothing is duplicated out of it.
        let mut other = std::process::Command::new("ping").args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let err = attach(other.id(), 4, 8).err().unwrap();
        other.kill().ok();
        other.wait().ok();
        assert!(err.contains("not the setup") || err.contains("executable"), "{err}");
        assert!(attach(u32::MAX - 3, 4, 8).is_err(), "a process that does not exist");
    }
}
