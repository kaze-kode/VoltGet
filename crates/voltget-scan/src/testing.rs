// SPDX-License-Identifier: AGPL-3.0-only
//! A scripted stand-in scanner, for tests and for QA of the states a real
//! scanner will not produce on demand (unavailable, failed, timed out).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{Availability, Fault, Fut, MalwareScanner, ScanRequest, Verdict};

/// What the next scan does.
#[derive(Debug, Clone)]
pub struct Step {
    pub verdict: Verdict,
    /// How long the scan takes; cancellation and the timeout apply to it.
    pub takes: Duration,
}

impl Step {
    pub fn now(verdict: Verdict) -> Self {
        Self { verdict, takes: Duration::ZERO }
    }
    pub fn after(verdict: Verdict, takes: Duration) -> Self {
        Self { verdict, takes }
    }
}

#[derive(Default)]
struct State {
    script: VecDeque<Step>,
    /// Used when the script has run out.
    otherwise: Option<Step>,
    calls: Vec<PathBuf>,
    /// What `was_removed` answers.
    removed: bool,
    running: usize,
    most_running: usize,
}

/// A scanner that answers from a script, and remembers what it was asked.
pub struct FakeScanner {
    state: Mutex<State>,
    availability: Mutex<Availability>,
}

impl Default for FakeScanner {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            availability: Mutex::new(Availability { name: "Test scanner".into(), available: true, problem: None }),
        }
    }
}

impl FakeScanner {
    /// Every scan answers `verdict` at once.
    pub fn always(verdict: Verdict) -> Self {
        let s = Self::default();
        s.state.lock().unwrap().otherwise = Some(Step::now(verdict));
        s
    }

    pub fn then(&self, step: Step) -> &Self {
        self.state.lock().unwrap().script.push_back(step);
        self
    }

    pub fn otherwise(&self, step: Step) {
        self.state.lock().unwrap().otherwise = Some(step);
    }

    pub fn set_available(&self, available: bool) {
        let mut a = self.availability.lock().unwrap();
        a.available = available;
        a.problem = (!available).then(|| "Turned off for this test.".into());
    }

    /// From now on, report that the scanner removed what it found.
    pub fn set_removed(&self, removed: bool) {
        self.state.lock().unwrap().removed = removed;
    }

    /// The paths scanned, in order.
    pub fn calls(&self) -> Vec<PathBuf> {
        self.state.lock().unwrap().calls.clone()
    }

    /// The most scans that ran at the same time.
    pub fn most_running(&self) -> usize {
        self.state.lock().unwrap().most_running
    }
}

impl MalwareScanner for FakeScanner {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn availability(&self) -> Availability {
        self.availability.lock().unwrap().clone()
    }

    fn scan<'a>(&'a self, req: ScanRequest<'a>) -> Fut<'a, Verdict> {
        Box::pin(async move {
            if !self.availability().available {
                return Verdict::Failed(Fault::Unavailable);
            }
            let step = {
                let mut s = self.state.lock().unwrap();
                s.calls.push(req.path.to_path_buf());
                s.running += 1;
                s.most_running = s.most_running.max(s.running);
                s.script.pop_front().or_else(|| s.otherwise.clone()).unwrap_or(Step::now(Verdict::Clean))
            };
            let started = tokio::time::Instant::now();
            let verdict = loop {
                if req.cancel.load(Ordering::SeqCst) {
                    break Verdict::Cancelled;
                }
                let spent = started.elapsed();
                if spent >= req.timeout && step.takes > req.timeout {
                    break Verdict::Failed(Fault::Timeout);
                }
                if spent >= step.takes {
                    break step.verdict.clone();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            self.state.lock().unwrap().running -= 1;
            verdict
        })
    }

    fn was_removed<'a>(&'a self, _path: &'a std::path::Path) -> Fut<'a, bool> {
        let removed = self.state.lock().unwrap().removed;
        Box::pin(async move { removed })
    }
}

/// A scanner behind the trait object the Core takes.
pub fn shared(scanner: Arc<FakeScanner>) -> Arc<dyn MalwareScanner> {
    scanner
}
