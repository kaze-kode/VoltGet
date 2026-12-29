// SPDX-License-Identifier: AGPL-3.0-only
//! Seam samples (IDM-REA feature 1): bytes the download received twice,
//! compared for nothing.
//!
//! When a steal shortens a request, or its lease moves on, the worker drops
//! what it has already read past its new end, and another request fetches
//! those offsets again. Nothing compared the two. A few of the dropped bytes
//! are kept here, copied (never a view that would keep a whole read buffer
//! alive), and before the finished file takes its name they are compared
//! with what the part file holds there. Equal is what one version of the
//! file gives; different is the download's own source serving two versions
//! under one identity (`Error::InconsistentSource`).
//!
//! No request and no byte on the wire: a download with no seam takes no
//! sample. Bytes a mirror lane received, or wrote, are never compared — a
//! mirror's bytes are its digest's to judge (`session::mirrors`).

use std::io;
use std::path::Path;

use bytes::Bytes;

use crate::scheduler::{ByteRange, RangeSet};

/// The most bytes kept from one seam.
pub(crate) const SAMPLE_BYTES: usize = 32 * 1024;
/// Seams kept per download (≤ 256 KiB in all); later ones are only counted.
pub(crate) const MAX_SAMPLES: usize = 8;

/// The seams a download has seen, for as long as the download runs (across
/// the runs a damaged block can cost).
#[derive(Debug, Default)]
pub(crate) struct SeamBook {
    samples: Vec<(u64, Bytes)>,
    /// Seams seen, kept or not.
    pub(crate) seen: u64,
}

impl SeamBook {
    /// A worker dropped `bytes`, which it had received for the offsets from
    /// `offset`: another request fetches them again.
    pub(crate) fn note(&mut self, offset: u64, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.seen += 1;
        if self.samples.len() < MAX_SAMPLES {
            let n = bytes.len().min(SAMPLE_BYTES);
            self.samples.push((offset, Bytes::copy_from_slice(&bytes[..n])));
        }
    }

    /// Bytes held, for the memory bound.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.samples.iter().map(|(_, b)| b.len()).sum()
    }

    /// The samples that can be compared: every byte written, none by a
    /// mirror lane.
    pub(crate) fn comparable(&self, written: &RangeSet, mirrored: &RangeSet) -> Vec<(u64, Bytes)> {
        self.samples
            .iter()
            .filter(|(at, b)| {
                let r = ByteRange::new(*at, at + b.len() as u64);
                written.covers(&r) && !mirrored.intersects(&r)
            })
            .cloned()
            .collect()
    }
}

/// What comparing the samples with the part file found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SeamCheck {
    /// Samples compared, and their bytes.
    pub(crate) samples: usize,
    pub(crate) bytes: u64,
    /// The first offset where a sample and the part file differ.
    pub(crate) differs_at: Option<u64>,
}

/// Compare `samples` with the same bytes of `part` (blocking: the caller
/// runs it off the async threads).
pub(crate) fn compare(part: &Path, samples: &[(u64, Bytes)]) -> io::Result<SeamCheck> {
    let mut out = SeamCheck::default();
    for (at, want) in samples {
        let got = crate::source::read_at(part, *at, want.len() as u64)?;
        out.samples += 1;
        out.bytes += want.len() as u64;
        if got.as_slice() != want.as_ref() {
            let first = got.iter().zip(want.iter()).position(|(a, b)| a != b).unwrap_or(0) as u64;
            out.differs_at = Some(at + first);
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seam_keeps_a_bounded_copy_and_counts_the_rest() {
        let mut s = SeamBook::default();
        s.note(0, &[]);
        assert_eq!(s.seen, 0, "nothing dropped, no seam");
        let big = vec![7u8; 3 * SAMPLE_BYTES];
        for i in 0..(MAX_SAMPLES as u64 + 3) {
            s.note(i * 1_000_000, &big);
        }
        assert_eq!(s.seen, MAX_SAMPLES as u64 + 3);
        assert_eq!(s.samples.len(), MAX_SAMPLES);
        assert_eq!(s.held(), MAX_SAMPLES * SAMPLE_BYTES, "a copy of at most SAMPLE_BYTES each");
    }

    #[test]
    fn only_written_bytes_no_mirror_wrote_are_compared() {
        let mut s = SeamBook::default();
        s.note(0, &[1; 100]);
        s.note(1_000, &[2; 100]);
        s.note(5_000, &[3; 100]);
        let written = RangeSet::from_unsorted(vec![ByteRange::new(0, 2_000)]);
        let mirrored = RangeSet::from_unsorted(vec![ByteRange::new(1_050, 1_060)]);
        let got = s.comparable(&written, &mirrored);
        assert_eq!(got.iter().map(|(at, _)| *at).collect::<Vec<_>>(), vec![0], "unwritten and mirrored seams are left out");
    }

    #[test]
    fn the_part_file_is_compared_and_the_first_difference_found() {
        let dir = std::env::temp_dir().join(format!("voltget-seam-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("f.part");
        let body: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&part, &body).unwrap();
        let same = [(100, Bytes::copy_from_slice(&body[100..600])), (9_000, Bytes::copy_from_slice(&body[9_000..9_500]))];
        let c = compare(&part, &same).unwrap();
        assert_eq!((c.samples, c.bytes, c.differs_at), (2, 1_000, None));
        let mut other = body[2_000..2_400].to_vec();
        other[37] ^= 0xFF;
        let c = compare(&part, &[(2_000, Bytes::from(other))]).unwrap();
        assert_eq!(c.differs_at, Some(2_037));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
