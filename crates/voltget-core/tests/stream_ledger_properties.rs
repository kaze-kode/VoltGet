// SPDX-License-Identifier: AGPL-3.0-only
//! Property tests for continuous streams' ownership rules.
//!
//! Workers are simulated the way the engine drives them: a request is placed
//! ([`ChunkLedger::acquire_stream`]), every write is first cleared
//! ([`ChunkLedger::claim`]) and committed only after it would have reached
//! the disk, and meanwhile any other worker may place, take over, split or
//! give work back, and any request judged a straggler may have its future
//! freed ([`ChunkLedger::release_stragglers`]). Whatever the interleaving:
//!
//! * no two live requests own a byte;
//! * a write cleared and still in flight never lies in bytes another live
//!   request owns: there are never two valid writers for one range;
//! * a request taken over or cut short can commit nothing it no longer owns;
//! * every byte is written exactly once, and the download can always finish.

use std::time::{Duration, Instant};

use proptest::prelude::*;
use voltget_core::interfaces::InterfaceId;
use voltget_core::scheduler::ledger::{ChunkLedger, CommitOutcome, JobId, Lease, NoWork, WorkerId};
use voltget_core::scheduler::{ByteRange, RangeSet};

const IFACES: [InterfaceId; 2] = [InterfaceId::new(3), InterfaceId::new(12)];
const WORKERS: usize = 4;
const IDLE: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
enum Op {
    /// Worker places its next request, asking for this much.
    Place(usize, u64),
    /// Worker clears this many bytes of its request for writing.
    Claim(usize, u64),
    /// Worker's cleared write reached the disk: commit it.
    Commit(usize),
    /// Worker gives its request back (an error, a stand-down).
    Release(usize),
    /// Worker with nothing free splits a live request or takes a silent one.
    Reclaim(usize, u64),
    /// Time passes, so untouched neighbours may be taken over.
    Wait(u64),
    /// Every live request's own delivery rate is measured.
    Observe,
    /// Requests that would finish long after the download is due (in this
    /// many ms) give back their future, keeping this many bytes.
    Straggle(u64, u64),
}

fn arb_op() -> impl Strategy<Value = Op> {
    let w = 0..WORKERS;
    prop_oneof![
        3 => (w.clone(), 1u64..300).prop_map(|(w, n)| Op::Place(w, n)),
        4 => (w.clone(), 1u64..120).prop_map(|(w, n)| Op::Claim(w, n)),
        4 => w.clone().prop_map(Op::Commit),
        1 => w.clone().prop_map(Op::Release),
        1 => (w.clone(), 2u64..40).prop_map(|(w, n)| Op::Reclaim(w, n)),
        1 => (0u64..3).prop_map(Op::Wait),
        1 => Just(Op::Observe),
        1 => (1u64..5000, 0u64..40).prop_map(|(eta, keep)| Op::Straggle(eta, keep)),
    ]
}

#[derive(Debug, Default, Clone)]
struct Worker {
    lease: Option<Lease>,
    /// Absolute offset the worker writes next.
    cursor: u64,
    /// A write cleared and not yet committed: [start, end).
    in_flight: Option<ByteRange>,
    /// Where its last request ended exactly, to continue from.
    after: Option<u64>,
}

struct Sim {
    l: ChunkLedger,
    w: Vec<Worker>,
    now: Instant,
    /// Bytes committed, each counted once per commit that wrote it.
    committed: Vec<u8>,
}

impl Sim {
    fn new(total: u64) -> Self {
        let mut l = ChunkLedger::new(JobId(9), total);
        l.set_stream_mode(true);
        Self { l, w: vec![Worker::default(); WORKERS], now: Instant::now(), committed: vec![0; total as usize] }
    }

    fn iface(w: usize) -> InterfaceId {
        IFACES[w % IFACES.len()]
    }

    fn place(&mut self, w: usize, want: u64) {
        if self.w[w].lease.is_some() {
            return;
        }
        let grace = |_: InterfaceId| Duration::from_secs(1);
        let got = self.l.acquire_stream(Self::iface(w), WorkerId(w as u64), want, self.w[w].after, 256, 8, &grace, self.now);
        if let Ok((lease, _)) = got {
            self.w[w].cursor = lease.range.start;
            self.w[w].lease = Some(lease);
            self.w[w].in_flight = None;
        }
    }

    fn claim(&mut self, w: usize, n: u64) {
        let Some(lease) = self.w[w].lease.clone() else { return };
        if self.w[w].in_flight.is_some() {
            return;
        }
        let at = self.w[w].cursor;
        let got = self.l.claim(lease.id, lease.generation, lease.worker, at, n);
        if got == 0 {
            // Its request is no longer its own: it stops.
            self.w[w].lease = None;
            self.w[w].after = None;
        } else {
            self.w[w].in_flight = Some(ByteRange::new(at, at + got));
        }
    }

    fn commit(&mut self, w: usize) {
        let Some(lease) = self.w[w].lease.clone() else { return };
        let Some(write) = self.w[w].in_flight.take() else { return };
        match self.l.commit(lease.id, lease.generation, lease.worker, write.len()) {
            CommitOutcome::Rejected(_) => {
                self.w[w].lease = None;
                self.w[w].after = None;
            }
            out => {
                let n = out.newly_written();
                for b in write.start..write.start + n {
                    self.committed[b as usize] += 1;
                }
                self.w[w].cursor += n;
                if matches!(out, CommitOutcome::LeaseComplete { .. }) {
                    self.w[w].after = Some(self.w[w].cursor);
                    self.w[w].lease = None;
                } else if n < write.len() {
                    // Cut short between clear and commit: it stops.
                    self.w[w].lease = None;
                    self.w[w].after = None;
                }
            }
        }
    }

    fn release(&mut self, w: usize) {
        // Only between writes, as the engine does after its fetch returns.
        if self.w[w].in_flight.is_some() {
            return;
        }
        if let Some(lease) = self.w[w].lease.take() {
            self.l.release(lease.id);
            self.w[w].after = None;
        }
    }

    fn reclaim(&mut self, w: usize, min_tail: u64) {
        if self.w[w].lease.is_some() {
            return;
        }
        if let Some((lease, _)) = self.l.reclaim(Self::iface(w), WorkerId(w as u64), min_tail, IDLE, true, self.now) {
            self.w[w].cursor = lease.range.start;
            self.w[w].lease = Some(lease);
            self.w[w].after = None;
        }
    }

    fn apply(&mut self, op: &Op) {
        match *op {
            Op::Place(w, n) => self.place(w, n),
            Op::Claim(w, n) => self.claim(w, n),
            Op::Commit(w) => self.commit(w),
            Op::Release(w) => self.release(w),
            Op::Reclaim(w, n) => self.reclaim(w, n),
            Op::Wait(s) => self.now += Duration::from_secs(s),
            Op::Observe => self.l.observe_rates(self.now, Duration::from_secs(1)),
            Op::Straggle(eta, keep) => {
                let silent = |_: InterfaceId| Some(Duration::from_secs(1));
                for r in self.l.release_stragglers(self.now, Some(Duration::from_millis(eta)), &|_| keep, &|_| 1, &silent) {
                    // Freed bytes were neither received nor cleared for a write.
                    assert!(!self.l.written().intersects(&r.range), "released written bytes {}", r.range);
                    for w in &self.w {
                        if let Some(write) = w.in_flight {
                            assert!(!write.intersects(&r.range), "released {} under a write in flight {write}", r.range);
                        }
                    }
                }
            }
        }
    }

    fn check(&self) -> Result<(), TestCaseError> {
        let live: Vec<&Lease> = self.l.leases().collect();
        for (i, a) in live.iter().enumerate() {
            prop_assert!(a.claimed <= a.range.len(), "lease {} cut below a cleared write", a.id);
            for b in &live[i + 1..] {
                prop_assert!(!a.range.intersects(&b.range), "live requests {} and {} overlap", a.range, b.range);
            }
        }
        // No write in flight lies in bytes another live request owns.
        for (i, w) in self.w.iter().enumerate() {
            let Some(write) = w.in_flight else { continue };
            let mine = w.lease.as_ref().map(|l| l.id);
            for other in &live {
                if Some(other.id) == mine {
                    continue;
                }
                prop_assert!(
                    !other.range.intersects(&write),
                    "worker {i} is writing {write} while request {} owns {}",
                    other.id,
                    other.range
                );
            }
        }
        prop_assert!(self.committed.iter().all(|c| *c <= 1), "a byte was committed twice");
        Ok(())
    }

    /// Drive every worker until the file is done: the download can always
    /// finish from wherever the interleaving left it.
    fn finish(&mut self) -> Result<(), TestCaseError> {
        for w in 0..WORKERS {
            self.commit(w);
        }
        for _ in 0..100_000 {
            if self.l.is_complete() {
                break;
            }
            for w in 0..WORKERS {
                if self.w[w].lease.is_none() {
                    self.place(w, 64);
                    if self.w[w].lease.is_none() {
                        match self.l.acquire_stream(Self::iface(w), WorkerId(w as u64), 64, None, 256, 8, &|_| Duration::ZERO, self.now) {
                            Err(NoWork::Complete) => break,
                            _ => self.reclaim(w, 2),
                        }
                    }
                }
                self.claim(w, 64);
                self.commit(w);
                self.check()?;
            }
        }
        prop_assert!(self.l.is_complete(), "the download could not finish");
        prop_assert!(self.committed.iter().all(|c| *c == 1), "every byte written exactly once");
        let written: RangeSet = self.l.written().clone();
        prop_assert!(written.covers(&ByteRange::new(0, self.l.total())));
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(600))]

    #[test]
    fn stream_ownership_holds_under_any_interleaving(
        total in 64u64..2048,
        ops in prop::collection::vec(arb_op(), 1..200),
    ) {
        let mut sim = Sim::new(total);
        for op in &ops {
            sim.apply(op);
            sim.check()?;
        }
        sim.finish()?;
    }
}
