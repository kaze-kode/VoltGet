// SPDX-License-Identifier: AGPL-3.0-only
//! Property-based tests for the range set and the ledger.
//!
//! Hand-written examples check the cases we thought of. These check the cases
//! we did not. One rare range bug silently corrupts a multi-gigabyte download
//! and surfaces only when someone tries to use the file, so this logic is worth
//! testing harder than ordinary business logic.
//!
//! Every property here is an invariant the rest of the engine relies on without
//! re-checking.

use std::time::{Duration, Instant};

use voltget_core::interfaces::InterfaceId;
use voltget_core::scheduler::ledger::{
    ChunkLedger, CommitOutcome, Generation, JobId, NoWork, WorkerId,
};
use voltget_core::scheduler::{ByteRange, RangeSet};
use proptest::prelude::*;

const JOB: JobId = JobId(7);
const IFACES: [InterfaceId; 3] = [
    InterfaceId::new(3),
    InterfaceId::new(12),
    InterfaceId::new(20),
];

/// Arbitrary, possibly overlapping, possibly out-of-order ranges — the shape of
/// untrusted persisted state.
fn arb_ranges(max: u64) -> impl Strategy<Value = Vec<ByteRange>> {
    prop::collection::vec((0u64..max, 0u64..max), 0..24).prop_map(|pairs| {
        pairs
            .into_iter()
            .map(|(a, b)| {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                ByteRange::new(lo, hi)
            })
            .collect()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// A normalised set never contains overlapping or touching ranges.
    #[test]
    fn normalised_ranges_never_overlap(raw in arb_ranges(500)) {
        let set = RangeSet::from_unsorted(raw);
        let slice = set.as_slice();
        for w in slice.windows(2) {
            prop_assert!(
                w[0].end < w[1].start,
                "ranges {} and {} overlap or touch after normalisation",
                w[0],
                w[1]
            );
        }
        for r in slice {
            prop_assert!(!r.is_empty(), "empty range survived normalisation: {r}");
        }
    }

    /// Normalisation preserves coverage exactly: no byte is gained or lost.
    #[test]
    fn normalisation_preserves_coverage(raw in arb_ranges(300)) {
        let set = RangeSet::from_unsorted(raw.clone());
        for b in 0u64..300 {
            let expected = raw.iter().any(|r| r.contains(b));
            let actual = set.intersects(&ByteRange::new(b, b + 1));
            prop_assert_eq!(expected, actual, "coverage differs at byte {}", b);
        }
    }

    /// completed ∪ missing covers the file exactly, and their intersection is
    /// empty. This is the property that makes "is it done?" answerable.
    #[test]
    fn completed_and_missing_partition_the_file(
        raw in arb_ranges(400),
        total in 1u64..400,
    ) {
        let set = RangeSet::from_unsorted(raw);
        let gaps = set.gaps_within(total);

        let covered: u64 = set
            .iter()
            .filter_map(|r| {
                let s = r.start.min(total);
                let e = r.end.min(total);
                (s < e).then_some(e - s)
            })
            .sum();
        let missing: u64 = gaps.iter().map(|g| g.len()).sum();
        prop_assert_eq!(covered + missing, total, "union must cover the file exactly");

        // Intersection empty, byte by byte.
        for b in 0..total {
            let in_set = set.intersects(&ByteRange::new(b, b + 1));
            let in_gap = gaps.iter().any(|g| g.contains(b));
            prop_assert!(
                in_set != in_gap,
                "byte {} is in both completed and missing, or neither",
                b
            );
        }

        // Gaps themselves are ordered and disjoint.
        for w in gaps.windows(2) {
            prop_assert!(w[0].end <= w[1].start, "gaps {} and {} overlap", w[0], w[1]);
        }
    }

    /// Inserting can only ever increase coverage, never reduce it, and never
    /// exceed the ranges inserted.
    #[test]
    fn inserting_never_decreases_coverage(raw in arb_ranges(300)) {
        let mut set = RangeSet::new();
        let mut last = 0u64;
        for r in raw {
            set.insert(r);
            let now = set.total_bytes();
            prop_assert!(now >= last, "coverage fell from {} to {}", last, now);
            last = now;
        }
    }

    /// Removing a range leaves exactly the complement of what was removed.
    #[test]
    fn remove_is_exact(raw in arb_ranges(200), a in 0u64..200, b in 0u64..200) {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let cut = ByteRange::new(lo, hi);
        let mut set = RangeSet::from_unsorted(raw.clone());
        set.remove(cut);
        for byte in 0u64..200 {
            let was = raw.iter().any(|r| r.contains(byte));
            let expected = was && !cut.contains(byte);
            let actual = set.intersects(&ByteRange::new(byte, byte + 1));
            prop_assert_eq!(expected, actual, "remove wrong at byte {}", byte);
        }
    }

    /// Half-open ↔ inclusive conversions round-trip for every non-empty range.
    #[test]
    fn http_range_round_trips(start in 0u64..10_000, len in 1u64..10_000) {
        let r = ByteRange::new(start, start + len);
        let header = r.to_http_range().expect("non-empty range has a header");
        let spec = header.strip_prefix("bytes=").unwrap();
        let (s, e) = spec.split_once('-').unwrap();
        let parsed = ByteRange::from_inclusive(s.parse().unwrap(), e.parse().unwrap()).unwrap();
        prop_assert_eq!(parsed, r, "inclusive/half-open conversion lost a byte");
    }
}

/// One step in a randomised ledger session.
#[derive(Debug, Clone)]
enum Op {
    Acquire { iface: usize, worker: u64, want: u64 },
    CommitSome { frac: u8 },
    Release,
    Surrender,
    ReclaimSplit,
    DropInterface { iface: usize },
    BumpGeneration,
    Sync,
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0usize..3, 0u64..4, 1u64..5_000)
            .prop_map(|(iface, worker, want)| Op::Acquire { iface, worker, want }),
        10 => (1u8..=10).prop_map(|frac| Op::CommitSome { frac }),
        2 => Just(Op::Release),
        2 => Just(Op::Surrender),
        3 => Just(Op::ReclaimSplit),
        1 => (0usize..3).prop_map(|iface| Op::DropInterface { iface }),
        1 => Just(Op::BumpGeneration),
        2 => Just(Op::Sync),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    /// The headline invariant: across arbitrary interleavings of acquire,
    /// commit, release, surrender, reclaim, interface loss and generation
    /// bumps, no byte is ever written twice and the ledger's internal
    /// invariants always hold.
    #[test]
    fn ledger_invariants_hold_under_arbitrary_operation_sequences(
        ops in prop::collection::vec(arb_op(), 1..300),
        total in 1_000u64..40_000,
    ) {
        let mut l = ChunkLedger::new(JOB, total);
        let mut times_written = vec![0u32; total as usize];
        let mut open: Vec<(voltget_core::scheduler::LeaseId, Generation, WorkerId)> = Vec::new();

        for op in ops {
            match op {
                Op::Acquire { iface, worker, want } => {
                    if let Ok(lease) = l.acquire(IFACES[iface], WorkerId(worker), want) {
                        open.push((lease.id, lease.generation, lease.worker));
                    }
                }
                Op::CommitSome { frac } => {
                    let Some(&(id, gen, worker)) = open.first() else { continue };
                    // Find the lease's cursor; it may have been shortened or removed.
                    let Some(lease) = l.leases().find(|x| x.id == id).cloned() else {
                        open.retain(|(i, _, _)| *i != id);
                        continue;
                    };
                    let chunk = (lease.remaining() * frac as u64 / 10).max(1);
                    let want = l.clamp(id, gen, worker, lease.next_offset(), chunk);
                    let start = lease.next_offset();
                    let out = l.commit(id, gen, worker, want);
                    let n = out.newly_written();
                    for b in start..start + n {
                        times_written[b as usize] += 1;
                    }
                    if matches!(out, CommitOutcome::LeaseComplete { .. }) || out.is_rejected() {
                        open.retain(|(i, _, _)| *i != id);
                    }
                }
                Op::Release => {
                    if let Some((id, _, _)) = open.pop() {
                        l.release(id);
                    }
                }
                Op::Surrender => {
                    if let Some((id, _, _)) = open.pop() {
                        l.surrender(id);
                    }
                }
                Op::ReclaimSplit => {
                    if let Some((lease, _)) = l.reclaim(
                        IFACES[0],
                        WorkerId(99),
                        256,
                        Duration::from_secs(30),
                        true,
                        Instant::now(),
                    ) {
                        open.push((lease.id, lease.generation, lease.worker));
                    }
                }
                Op::DropInterface { iface } => {
                    l.release_interface(IFACES[iface]);
                    open.clear();
                }
                Op::BumpGeneration => {
                    l.bump_generation();
                    // Every previously open lease is now stale. Prove it.
                    for (id, gen, worker) in open.drain(..) {
                        let out = l.commit(id, gen, worker, 4_096);
                        prop_assert!(
                            out.is_rejected(),
                            "a superseded worker was allowed to commit: {:?}",
                            out
                        );
                    }
                }
                Op::Sync => l.mark_durable(&l.written().clone()),
            }

            // --- invariants after every single operation ---

            // written never exceeds the file
            prop_assert!(l.written_bytes() <= total);
            // durable ⊆ written
            prop_assert!(l.durable_bytes() <= l.written_bytes());
            for r in l.durable().iter() {
                prop_assert!(l.written().covers(r), "durable {} not in written", r);
            }
            // written and missing partition the file
            let missing: u64 = l.missing().iter().map(|r| r.len()).sum();
            prop_assert_eq!(l.written_bytes() + missing, total);
            // live leases never overlap each other
            let live: Vec<_> = l.leases().cloned().collect();
            for (i, a) in live.iter().enumerate() {
                for b in &live[i + 1..] {
                    prop_assert!(
                        !a.range.intersects(&b.range),
                        "live leases {} and {} overlap",
                        a.range,
                        b.range
                    );
                }
                // a lease never covers already-written bytes ahead of its cursor
                prop_assert!(
                    !l.written().intersects(&a.unstarted_tail())
                        || a.unstarted_tail().is_empty(),
                    "lease tail {} overlaps written data",
                    a.unstarted_tail()
                );
                prop_assert!(a.range.end <= total, "lease extends past EOF");
            }
        }

        // The property that matters most.
        for (i, n) in times_written.iter().enumerate() {
            prop_assert!(*n <= 1, "byte {} was written {} times", i, n);
        }
    }
}

#[test]
fn a_full_randomised_session_converges_and_writes_every_byte_once() {
    // Complements the property test: drives a ledger all the way to completion
    // rather than for a bounded number of steps, so convergence itself is
    // checked, not just per-step invariants.
    const TOTAL: u64 = 250_000;
    let mut l = ChunkLedger::new(JOB, TOTAL);
    let mut times_written = vec![0u32; TOTAL as usize];
    let mut round = 0u64;
    // Deterministic xorshift: reproducible failures, no external dependency.
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    while !l.is_complete() {
        round += 1;
        assert!(round < 2_000_000, "ledger failed to converge");
        let iface = IFACES[(next() % 3) as usize];
        let worker = WorkerId(next() % 4);

        let lease = match l.acquire(iface, worker, 1 + next() % 9_000) {
            Ok(x) => Some(x),
            Err(NoWork::Complete) => break,
            Err(NoWork::AllLeased) => l
                .reclaim(iface, worker, 512, Duration::from_secs(30), true, Instant::now())
                .map(|(x, _)| x),
        };
        let Some(lease) = lease else {
            // Nothing acquirable: drain an open lease so we cannot livelock.
            let Some(open) = l.leases().next().cloned() else { break };
            let want = l.clamp(
                open.id,
                open.generation,
                open.worker,
                open.next_offset(),
                8_192,
            );
            let start = open.next_offset();
            let n = l
                .commit(open.id, open.generation, open.worker, want)
                .newly_written();
            for b in start..start + n {
                times_written[b as usize] += 1;
            }
            continue;
        };

        let chunk = (lease.range.len() / (1 + next() % 3)).max(1);
        let want = l.clamp(lease.id, lease.generation, lease.worker, lease.next_offset(), chunk);
        let start = lease.next_offset();
        let n = l
            .commit(lease.id, lease.generation, lease.worker, want)
            .newly_written();
        for b in start..start + n {
            times_written[b as usize] += 1;
        }

        match next() % 17 {
            0 => l.release(lease.id),
            1 => l.surrender(lease.id),
            2 => {
                l.release_interface(IFACES[(next() % 3) as usize]);
            }
            3 => {
                l.mark_durable(&l.written().clone());
            }
            _ => {}
        }
    }

    assert!(l.is_complete());
    assert_eq!(l.written_bytes(), TOTAL);
    assert!(l.missing().is_empty());
    for (i, n) in times_written.iter().enumerate() {
        assert_eq!(*n, 1, "byte {i} was written {n} times, expected exactly once");
    }
}
