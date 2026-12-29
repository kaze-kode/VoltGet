// SPDX-License-Identifier: AGPL-3.0-only
//! Half-open byte ranges and a sorted, merged, disjoint set of them.
//!
//! # Why half-open
//!
//! HTTP `Range` is inclusive (`bytes=0-1023` is 1024 bytes). Carrying inclusive
//! ranges through the engine invites off-by-one errors in exactly the places
//! where they are most expensive — the last chunk of a file, and the boundary
//! created when a chunk is split for work stealing. Internally everything is
//! half-open `[start, end)`; conversion to the inclusive wire form happens once,
//! at the request boundary.
//!
//! # Why a range set at all
//!
//! The predecessor engine tracked progress as *chunk indices* and separately as
//! byte ranges, in two different persistence paths that disagreed. After a chunk
//! was split at runtime, an index no longer described any fixed span, so resume
//! reinterpreted index `n` as `[n*chunk_size, (n+1)*chunk_size)` and marked
//! never-downloaded bytes as complete. The file was silently corrupt and the UI
//! said "done".
//!
//! There is exactly one representation here — byte ranges — and it is the same
//! one that gets persisted.

use serde::{Deserialize, Serialize};

/// A half-open byte range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    /// Construct a range, panicking on an inverted one (a programming error).
    pub fn new(start: u64, end: u64) -> Self {
        debug_assert!(start <= end, "inverted range {start}..{end}");
        Self { start, end }
    }

    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    pub fn contains(&self, offset: u64) -> bool {
        offset >= self.start && offset < self.end
    }

    /// Render as an inclusive HTTP `Range` header value.
    ///
    /// Returns `None` for an empty range — asking for zero bytes is not a
    /// meaningful request and must never reach the wire.
    pub fn to_http_range(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        Some(format!("bytes={}-{}", self.start, self.end - 1))
    }

    /// Parse the inclusive pair from a `Content-Range` into a half-open range.
    pub fn from_inclusive(start: u64, end_inclusive: u64) -> Option<Self> {
        if end_inclusive < start {
            return None;
        }
        Some(Self {
            start,
            end: end_inclusive.checked_add(1)?,
        })
    }

    /// Split into `[start, at)` and `[at, end)`.
    ///
    /// Returns `None` if `at` is not strictly inside the range, so a split can
    /// never produce an empty piece.
    pub fn split_at(&self, at: u64) -> Option<(ByteRange, ByteRange)> {
        if at <= self.start || at >= self.end {
            return None;
        }
        Some((
            ByteRange::new(self.start, at),
            ByteRange::new(at, self.end),
        ))
    }

    pub fn intersects(&self, other: &ByteRange) -> bool {
        self.start < other.end && other.start < self.end
    }
}

impl std::fmt::Display for ByteRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}, {})", self.start, self.end)
    }
}

/// A set of non-overlapping byte ranges, kept sorted and coalesced.
///
/// Invariants, upheld by every mutating method and checked by
/// [`RangeSet::assert_invariants`] in debug builds:
/// * ranges are sorted by `start`
/// * no range is empty
/// * no two ranges overlap or touch (touching ranges are merged)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeSet {
    ranges: Vec<ByteRange>,
}

impl RangeSet {
    pub fn new() -> Self {
        Self { ranges: Vec::new() }
    }

    /// Build from arbitrary, possibly overlapping/unsorted input.
    ///
    /// Used when loading persisted state, which must be treated as untrusted.
    pub fn from_unsorted(mut input: Vec<ByteRange>) -> Self {
        input.retain(|r| !r.is_empty());
        input.sort_unstable();
        let mut ranges: Vec<ByteRange> = Vec::with_capacity(input.len());
        for r in input {
            match ranges.last_mut() {
                // Overlapping or adjacent — extend rather than append.
                Some(last) if r.start <= last.end => {
                    last.end = last.end.max(r.end);
                }
                _ => ranges.push(r),
            }
        }
        Self { ranges }
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ByteRange> {
        self.ranges.iter()
    }

    pub fn as_slice(&self) -> &[ByteRange] {
        &self.ranges
    }

    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    /// Total bytes covered.
    pub fn total_bytes(&self) -> u64 {
        self.ranges.iter().map(|r| r.len()).sum()
    }

    /// Add a range, merging with any it overlaps or touches.
    pub fn insert(&mut self, r: ByteRange) {
        if r.is_empty() {
            return;
        }
        // Find the first range that ends at or after r.start; everything from
        // there that starts at or before r.end merges into one.
        let first = self.ranges.partition_point(|x| x.end < r.start);
        let mut merged = r;
        let mut last = first;
        while last < self.ranges.len() && self.ranges[last].start <= merged.end {
            merged.start = merged.start.min(self.ranges[last].start);
            merged.end = merged.end.max(self.ranges[last].end);
            last += 1;
        }
        self.ranges.splice(first..last, std::iter::once(merged));
        self.assert_invariants();
    }

    /// True when every byte of `r` is covered.
    pub fn covers(&self, r: &ByteRange) -> bool {
        if r.is_empty() {
            return true;
        }
        let idx = self.ranges.partition_point(|x| x.end <= r.start);
        matches!(self.ranges.get(idx), Some(x) if x.start <= r.start && x.end >= r.end)
    }

    /// True when any byte of `r` is covered.
    pub fn intersects(&self, r: &ByteRange) -> bool {
        if r.is_empty() {
            return false;
        }
        let idx = self.ranges.partition_point(|x| x.end <= r.start);
        matches!(self.ranges.get(idx), Some(x) if x.start < r.end)
    }

    /// The gaps inside `[0, total)` that this set does not cover.
    ///
    /// This is how the scheduler finds work: everything not yet committed and
    /// not currently leased.
    pub fn gaps_within(&self, total: u64) -> Vec<ByteRange> {
        let mut out = Vec::new();
        let mut cursor = 0u64;
        for r in &self.ranges {
            if r.start > cursor {
                out.push(ByteRange::new(cursor, r.start.min(total)));
            }
            cursor = cursor.max(r.end);
            if cursor >= total {
                break;
            }
        }
        if cursor < total {
            out.push(ByteRange::new(cursor, total));
        }
        out.retain(|r| !r.is_empty());
        out
    }

    /// Remove everything covered by `r`.
    pub fn remove(&mut self, r: ByteRange) {
        if r.is_empty() {
            return;
        }
        let mut out = Vec::with_capacity(self.ranges.len() + 1);
        for x in self.ranges.drain(..) {
            if !x.intersects(&r) {
                out.push(x);
                continue;
            }
            // Keep the parts of x outside r.
            if x.start < r.start {
                out.push(ByteRange::new(x.start, r.start));
            }
            if x.end > r.end {
                out.push(ByteRange::new(r.end, x.end));
            }
        }
        self.ranges = out;
        self.assert_invariants();
    }

    #[inline]
    fn assert_invariants(&self) {
        #[cfg(debug_assertions)]
        {
            for w in self.ranges.windows(2) {
                debug_assert!(
                    w[0].end < w[1].start,
                    "range set invariant violated: {} then {}",
                    w[0],
                    w[1]
                );
            }
            for r in &self.ranges {
                debug_assert!(!r.is_empty(), "empty range in set: {r}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(start: u64, end: u64) -> ByteRange {
        ByteRange::new(start, end)
    }

    #[test]
    fn http_range_is_inclusive_on_the_wire() {
        // 1024 half-open bytes must ask for 0-1023, not 0-1024.
        assert_eq!(r(0, 1024).to_http_range().unwrap(), "bytes=0-1023");
        assert_eq!(r(1024, 2048).to_http_range().unwrap(), "bytes=1024-2047");
        // A zero-length range must never hit the wire.
        assert_eq!(r(5, 5).to_http_range(), None);
    }

    #[test]
    fn parses_inclusive_content_range() {
        assert_eq!(ByteRange::from_inclusive(0, 1023), Some(r(0, 1024)));
        // Single byte: bytes 0-0/N is one byte.
        assert_eq!(ByteRange::from_inclusive(0, 0), Some(r(0, 1)));
        // Inverted is rejected rather than wrapping.
        assert_eq!(ByteRange::from_inclusive(10, 5), None);
    }

    #[test]
    fn split_never_produces_empty_pieces() {
        let a = r(0, 100);
        assert_eq!(a.split_at(40), Some((r(0, 40), r(40, 100))));
        assert_eq!(a.split_at(0), None);
        assert_eq!(a.split_at(100), None);
        assert_eq!(a.split_at(200), None);
    }

    #[test]
    fn insert_merges_overlapping_and_adjacent() {
        let mut s = RangeSet::new();
        s.insert(r(0, 10));
        s.insert(r(20, 30));
        assert_eq!(s.as_slice(), &[r(0, 10), r(20, 30)]);
        // Adjacent ranges coalesce.
        s.insert(r(10, 20));
        assert_eq!(s.as_slice(), &[r(0, 30)]);
        // Overlapping is absorbed.
        s.insert(r(5, 15));
        assert_eq!(s.as_slice(), &[r(0, 30)]);
    }

    #[test]
    fn insert_bridges_multiple_existing_ranges() {
        let mut s = RangeSet::from_unsorted(vec![r(0, 10), r(20, 30), r(40, 50)]);
        s.insert(r(5, 45));
        assert_eq!(s.as_slice(), &[r(0, 50)]);
    }

    #[test]
    fn from_unsorted_normalises_untrusted_input() {
        // Simulates a hand-edited or corrupted resume file.
        let s = RangeSet::from_unsorted(vec![
            r(30, 40),
            r(0, 10),
            r(5, 20),
            r(100, 100), // empty
            r(35, 50),
        ]);
        assert_eq!(s.as_slice(), &[r(0, 20), r(30, 50)]);
        assert_eq!(s.total_bytes(), 40);
    }

    #[test]
    fn gaps_are_the_work_that_remains() {
        let s = RangeSet::from_unsorted(vec![r(0, 100), r(200, 300)]);
        assert_eq!(
            s.gaps_within(500),
            vec![r(100, 200), r(300, 500)]
        );
        // Fully covered leaves no work.
        let full = RangeSet::from_unsorted(vec![r(0, 500)]);
        assert!(full.gaps_within(500).is_empty());
        // Nothing done yet means the whole file.
        assert_eq!(RangeSet::new().gaps_within(500), vec![r(0, 500)]);
    }

    #[test]
    fn gaps_clamp_to_total() {
        // Persisted state claiming bytes past EOF must not invent work or panic.
        let s = RangeSet::from_unsorted(vec![r(0, 100), r(400, 9999)]);
        let gaps = s.gaps_within(500);
        assert_eq!(gaps, vec![r(100, 400)]);
    }

    #[test]
    fn covers_requires_every_byte() {
        let s = RangeSet::from_unsorted(vec![r(0, 100), r(200, 300)]);
        assert!(s.covers(&r(0, 100)));
        assert!(s.covers(&r(10, 90)));
        assert!(!s.covers(&r(90, 210)), "a gap in the middle is not covered");
        assert!(!s.covers(&r(150, 160)));
        assert!(s.covers(&r(5, 5)), "empty range is trivially covered");
    }

    #[test]
    fn remove_splits_a_containing_range() {
        let mut s = RangeSet::from_unsorted(vec![r(0, 100)]);
        s.remove(r(40, 60));
        assert_eq!(s.as_slice(), &[r(0, 40), r(60, 100)]);
    }

    #[test]
    fn remove_across_multiple_ranges() {
        let mut s = RangeSet::from_unsorted(vec![r(0, 20), r(30, 50), r(60, 80)]);
        s.remove(r(10, 70));
        assert_eq!(s.as_slice(), &[r(0, 10), r(70, 80)]);
    }

    /// The property that matters most: a set built from any interleaving of
    /// inserts covers exactly the bytes that were inserted, and its gaps are
    /// exactly the complement. This is what prevents "done" on a file with
    /// holes.
    #[test]
    fn coverage_and_gaps_are_exact_complements() {
        const TOTAL: u64 = 1000;
        let mut s = RangeSet::new();
        let inserts = [
            r(100, 200),
            r(0, 50),
            r(900, 1000),
            r(150, 300),
            r(500, 600),
        ];
        for i in inserts {
            s.insert(i);
        }
        let gaps = s.gaps_within(TOTAL);

        // Byte-by-byte truth check against the set operations.
        let mut expected = vec![false; TOTAL as usize];
        for i in inserts {
            for b in i.start..i.end {
                expected[b as usize] = true;
            }
        }
        for b in 0..TOTAL {
            let in_set = s.intersects(&r(b, b + 1));
            let in_gap = gaps.iter().any(|g| g.contains(b));
            assert_eq!(in_set, expected[b as usize], "coverage wrong at byte {b}");
            assert_ne!(in_set, in_gap, "byte {b} is in both set and gaps, or neither");
        }
        assert_eq!(s.total_bytes() + gaps.iter().map(|g| g.len()).sum::<u64>(), TOTAL);
    }
}
