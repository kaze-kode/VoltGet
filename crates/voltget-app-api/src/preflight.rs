// SPDX-License-Identifier: AGPL-3.0-only
//! Preflight: what the Add dialog's probe of an address leaves for the
//! download it may become.
//!
//! The dialog probes an address as soon as one is typed, to show the file's
//! name and size, with the request a download of it would make: the
//! browser's cookie, referer and user agent when the link came from one
//! (GUI-006). What that probe leaves is kept for a short while:
//!
//! * its clients, with the connection it left open: a download of the
//!   address is prepared over them, without DNS, TCP or TLS;
//! * its answer, and the request it asked with: a download that asks the
//!   same is prepared from that answer, without asking again (ENG-019);
//! * the file's first bytes, fetched while the dialog is open (ENG-017,
//!   bounded, memory only, owner-approved): a download whose own probe finds
//!   the same file starts with them.
//!
//! Nothing is written and nothing counts as progress before the user
//! confirms. What is kept is let go, the prefetched bytes zeroed:
//! * when the dialog calls it off (its address changed, or it closed), which
//!   also stops a probe or a prefetch still running;
//! * when a download takes it;
//! * after the clients' idle timeout in any case, when the connection would
//!   be retired as idle anyway.
//!
//! A probe is registered before anything is awaited, so a dialog that calls
//! it off at once is never left holding a connection (GUI-017); and two
//! windows that probe one address each hold it, so one closing does not let
//! go of the other's.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::net::RequestContext;
use voltget_core::probe::{ProbeOutcome, Validator};
use voltget_core::session::Transport;

/// The most prefetched bytes held for all open dialogs together.
pub(crate) const PREFETCH_BUDGET: u64 = 16 * 1024 * 1024;

/// How long a download that takes a dialog's probe waits for its prefetch to
/// finish: about one handshake on a slow path, what stopping it mid-body
/// would cost (the connection it is on is closed with it).
pub(crate) const PREFETCH_SETTLE: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(crate) struct ProbeSlots {
    running: HashMap<String, Vec<Running>>,
    /// Probes of each address the dialogs still want: a release lets go of
    /// what is kept only when the last of them is called off.
    holders: HashMap<String, usize>,
    warm: HashMap<String, Warm>,
    generation: u64,
    next_probe: u64,
}

struct Running {
    id: u64,
    /// `None` until the probe's task exists.
    abort: Option<tokio::task::AbortHandle>,
}

struct Warm {
    transport: Transport,
    /// What the probe found, with the request it asked (ENG-019).
    answer: Option<(ProbeOutcome, RequestContext)>,
    prefetch: Option<Prefetch>,
    generation: u64,
    at: Instant,
}

/// The first bytes of a file, fetched while its dialog is open (ENG-017).
/// In memory only; zeroed when let go.
pub(crate) struct PrefetchBuf {
    pub(crate) data: Vec<u8>,
    /// The file the bytes are of, as the probe found it.
    pub(crate) size: u64,
    pub(crate) validator: Validator,
    /// How many bytes were planned.
    pub(crate) planned: u64,
    pub(crate) done: bool,
}

impl PrefetchBuf {
    pub(crate) fn new(size: u64, validator: Validator, planned: u64) -> Self {
        Self { data: Vec::with_capacity(planned as usize), size, validator, planned, done: false }
    }
}

/// Overwrite `v` with zeros the compiler cannot drop as dead stores.
fn zero(v: &mut [u8]) {
    for b in v.iter_mut() {
        // SAFETY: a valid, exclusive reference to a byte of `v`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

impl Drop for PrefetchBuf {
    fn drop(&mut self) {
        zero(&mut self.data);
    }
}

pub(crate) struct Prefetch {
    pub(crate) buf: Arc<Mutex<PrefetchBuf>>,
    pub(crate) task: tokio::task::AbortHandle,
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Prefetched bytes a download took, with the file they are of. Zeroed
/// when dropped, written or not.
pub(crate) struct Prefix {
    pub(crate) data: Vec<u8>,
    pub(crate) size: u64,
    pub(crate) validator: Validator,
}

impl Drop for Prefix {
    fn drop(&mut self) {
        zero(&mut self.data);
    }
}

/// What a download takes from the dialog's probe.
pub(crate) struct Taken {
    pub(crate) transport: Transport,
    pub(crate) answer: Option<(ProbeOutcome, RequestContext)>,
    /// The prefetched bytes: all of them, or as many as had come when the
    /// download took them.
    pub(crate) prefix: Option<Prefix>,
}

impl ProbeSlots {
    /// A probe of `url` begins: registered before anything is awaited, so a
    /// call-off that comes while it sets up is not missed (GUI-017).
    pub(crate) fn begin(&mut self, url: &str) -> u64 {
        self.next_probe += 1;
        let id = self.next_probe;
        self.running.entry(url.to_string()).or_default().push(Running { id, abort: None });
        *self.holders.entry(url.to_string()).or_default() += 1;
        id
    }

    /// The probe `id`'s task exists. `false`: the dialog called it off in
    /// the meantime, and the task is stopped.
    pub(crate) fn started(&mut self, url: &str, id: u64, probe: tokio::task::AbortHandle) -> bool {
        match self.running.get_mut(url).and_then(|l| l.iter_mut().find(|r| r.id == id)) {
            Some(r) => {
                r.abort = Some(probe);
                true
            }
            None => {
                probe.abort();
                false
            }
        }
    }

    /// The probe `id` of `url` ended. `false` when the dialog had called it
    /// off in the meantime: then nothing it found is kept.
    pub(crate) fn finished(&mut self, url: &str, id: u64) -> bool {
        let Some(list) = self.running.get_mut(url) else { return false };
        let before = list.len();
        list.retain(|p| p.id != id);
        let was_running = list.len() < before;
        if list.is_empty() {
            self.running.remove(url);
        }
        was_running
    }

    /// Keep `transport`, and what the probe found, for a download of `url`,
    /// in place of anything kept for it before. Returns what
    /// [`Self::expire`] is given.
    pub(crate) fn keep(&mut self, url: &str, transport: Transport, answer: Option<(ProbeOutcome, RequestContext)>) -> u64 {
        self.generation += 1;
        self.warm.insert(url.to_string(), Warm { transport, answer, prefetch: None, generation: self.generation, at: Instant::now() });
        self.generation
    }

    /// The prefetch for what was kept at `generation`; dropped (stopped) at
    /// once if that was replaced or let go in the meantime.
    pub(crate) fn prefetching(&mut self, url: &str, generation: u64, prefetch: Prefetch) {
        if let Some(w) = self.warm.get_mut(url).filter(|w| w.generation == generation) {
            w.prefetch = Some(prefetch);
        }
    }

    /// Bytes prefetched or being prefetched for every dialog, as planned:
    /// what the budget is spent on.
    pub(crate) fn prefetch_planned(&self) -> u64 {
        self.warm.values().filter_map(|w| w.prefetch.as_ref()).map(|p| p.buf.lock().unwrap().planned).sum()
    }

    /// Whether a prefetch for `url` is still fetching.
    pub(crate) fn prefetch_in_flight(&self, url: &str) -> bool {
        self.warm
            .get(url)
            .and_then(|w| w.prefetch.as_ref())
            .is_some_and(|p| !p.task.is_finished() && !p.buf.lock().unwrap().done)
    }

    /// Prefetched bytes held in memory now. Diagnostics, and how a test sees
    /// that nothing is left behind.
    pub(crate) fn prefetched_bytes(&self) -> u64 {
        self.warm.values().filter_map(|w| w.prefetch.as_ref()).map(|p| p.buf.lock().unwrap().data.len() as u64).sum()
    }

    /// The time to keep `url`'s clients has run out, unless they were
    /// replaced since.
    pub(crate) fn expire(&mut self, url: &str, generation: u64) {
        if self.warm.get(url).is_some_and(|w| w.generation == generation) {
            self.warm.remove(url);
            // Nothing left to hold: a dialog that never called its probe
            // off leaves no count behind either.
            if !self.running.contains_key(url) {
                self.holders.remove(url);
            }
        }
    }

    /// What a download of `url` may be prepared over, if it is younger than
    /// `fresh`. Taken: it carries one download only. A prefetch still
    /// running is stopped, and what had come is taken with the rest.
    pub(crate) fn take(&mut self, url: &str, fresh: Duration) -> Option<Taken> {
        let warm = self.warm.remove(url)?;
        if warm.at.elapsed() >= fresh {
            return None;
        }
        let Warm { transport, answer, prefetch, .. } = warm;
        let prefix = prefetch.and_then(|p| {
            p.task.abort();
            let mut b = p.buf.lock().unwrap();
            let data = std::mem::take(&mut b.data);
            (!data.is_empty()).then(|| Prefix { data, size: b.size, validator: b.validator.clone() })
        });
        Some(Taken { transport, answer, prefix })
    }

    /// The dialog called off its probe of `url`: stop it if it is still
    /// running, and, when no other probe of `url` is wanted, let go of the
    /// connections and the bytes it kept.
    pub(crate) fn release(&mut self, url: &str) {
        let left = match self.holders.get_mut(url) {
            Some(n) => {
                *n = n.saturating_sub(1);
                *n
            }
            None => 0,
        };
        if left > 0 {
            return;
        }
        self.holders.remove(url);
        for probe in self.running.remove(url).unwrap_or_default() {
            if let Some(a) = probe.abort {
                a.abort();
            }
        }
        self.warm.remove(url);
    }

    /// Addresses whose probes are holding connections open for a download.
    pub(crate) fn kept(&self) -> usize {
        self.warm.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefetch_buffer_is_zeroed_when_let_go() {
        let mut b = PrefetchBuf::new(10, Validator::None, 4);
        b.data.extend_from_slice(&[7, 7, 7, 7]);
        let ptr = b.data.as_ptr();
        let len = b.data.len();
        zero(&mut b.data);
        // SAFETY: still the live buffer of `b`.
        let after = unsafe { std::slice::from_raw_parts(ptr, len) };
        assert_eq!(after, &[0, 0, 0, 0]);
    }

    #[test]
    fn a_call_off_before_the_task_exists_is_not_missed() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let mut s = ProbeSlots::default();
            let id = s.begin("https://a.example/f");
            s.release("https://a.example/f");
            let task = tokio::spawn(std::future::pending::<()>());
            assert!(!s.started("https://a.example/f", id, task.abort_handle()), "called off before it started");
            assert!(task.await.unwrap_err().is_cancelled());
            assert!(!s.finished("https://a.example/f", id));
        });
    }

    #[test]
    fn two_holders_of_one_address_each_keep_it_until_both_let_go() {
        let mut s = ProbeSlots::default();
        let a = s.begin("https://a.example/f");
        let b = s.begin("https://a.example/f");
        assert!(s.finished("https://a.example/f", a) && s.finished("https://a.example/f", b));
        s.release("https://a.example/f");
        assert_eq!(s.holders.get("https://a.example/f"), Some(&1), "one dialog still wants it");
        s.release("https://a.example/f");
        assert!(s.holders.is_empty());
        // A release for an address nobody holds is harmless.
        s.release("https://a.example/f");
    }
}
