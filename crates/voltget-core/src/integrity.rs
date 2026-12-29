// SPDX-License-Identifier: AGPL-3.0-only
//! Durable per-block checksums of a download's part file (ENG-062).
//!
//! Each write leaves a *claim*: the CRC-32 of the bytes it put on disk, cut at
//! block boundaries and computed from the buffer it wrote, so recording costs
//! no read. A block's claims for adjacent bytes merge into one. A write over
//! bytes another claim already covers stays a claim of its own, so a block
//! can hold claims that disagree.
//!
//! A checkpoint saves the claims beside the ranges it commits
//! ([`crate::resume::ResumeManifest::blocks`]). A resume reads every committed
//! block and checks its claims before any of it is trusted
//! ([`restore`]). A block that fails a claim, or has none, is fetched again,
//! and only that block. Before the finished file takes its name every block is
//! checked once more, in one sequential read ([`check`]). A wrong or stale
//! claim can only cost a re-fetch: the check trusts only what the disk still
//! matches.
//!
//! These are the engine's own record of what it wrote, not digests from the
//! server. They say whether the bytes on disk are still the bytes that arrived.
//! They do not say the source is authentic: that takes a checksum the user gave
//! or a digest the server sent (ENG-035).

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::scheduler::{ByteRange, RangeSet};

/// The checksum the record holds: CRC-32 (IEEE), hardware-assisted where
/// the processor has it (`crc32fast`), well above disk and network speeds.
pub const ALGO: &str = "crc32";

/// The smallest block. A damaged range is fetched again a block at a time.
const MIN_BLOCK: u64 = 1 << 20;
/// At most this many blocks: a larger file has larger blocks, so the record
/// stays small (8 hex digits a block, 64 KiB at most).
const MAX_BLOCKS: u64 = 8192;

/// At most this large: each reader holds one whole block, and the size it
/// comes from is whatever a server declared (audit run 3: 2^62 bytes asked
/// for a 2^49-byte block). Up to 512 GiB keeps 8192 blocks; a larger file
/// has more blocks, which the record only holds as they are written.
const MAX_BLOCK: u64 = 64 << 20;

/// The block size for a file of `total` bytes: a power of two, at least
/// 1 MiB and at most 64 MiB, with at most 8192 blocks up to 512 GiB.
pub fn block_size(total: u64) -> u64 {
    total.div_ceil(MAX_BLOCKS).max(1).next_power_of_two().clamp(MIN_BLOCK, MAX_BLOCK)
}

/// "These bytes, as written, had this CRC-32." Never crosses a block
/// boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    pub start: u64,
    pub len: u64,
    pub crc: u32,
}

impl Claim {
    pub fn end(&self) -> u64 {
        self.start + self.len
    }

    fn range(&self) -> ByteRange {
        ByteRange::new(self.start, self.end())
    }
}

/// `crc(a ‖ b)` from `crc(a)`, `crc(b)` and the length of `b`.
fn combine(a: u32, b: u32, len_b: u64) -> u32 {
    let mut h = crc32fast::Hasher::new_with_initial(a);
    h.combine(&crc32fast::Hasher::new_with_initial_len(b, len_b));
    h.finalize()
}

/// The claims of `buf` written at `offset`, cut at multiples of `block`.
/// Computed before the write, outside any lock.
pub fn claims_of(block: u64, offset: u64, buf: &[u8]) -> Vec<Claim> {
    let mut out = Vec::with_capacity(2);
    let mut at = 0usize;
    while at < buf.len() {
        let start = offset + at as u64;
        let room = (block - start % block) as usize;
        let n = room.min(buf.len() - at);
        out.push(Claim { start, len: n as u64, crc: crc32fast::hash(&buf[at..at + n]) });
        at += n;
    }
    out
}

/// One download's claims, by block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockBook {
    block: u64,
    total: u64,
    /// Claims by block index, sorted by start.
    blocks: BTreeMap<u64, Vec<Claim>>,
    /// Bytes whose claims were made from the disk ([`claim_from_disk`]), not
    /// from the writes: what an earlier build's manifest kept, on its sampled
    /// check alone. Their claims say the bytes have not changed since that
    /// resume, not that they are what arrived. They stay marked until they
    /// are written again or let go.
    adopted: RangeSet,
}

impl BlockBook {
    pub fn new(total: u64) -> Self {
        Self { block: block_size(total), total, blocks: BTreeMap::new(), adopted: RangeSet::new() }
    }

    /// For one stream of unknown or known length, written in order and
    /// never resumed: its claims are only checked before it is published.
    pub fn sequential(total: Option<u64>) -> Self {
        Self { block: total.map(block_size).unwrap_or(MIN_BLOCK), total: total.unwrap_or(u64::MAX), blocks: BTreeMap::new(), adopted: RangeSet::new() }
    }

    pub fn block(&self) -> u64 {
        self.block
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Record the claims of one write (from [`claims_of`] with this book's
    /// block size). Bytes written are no longer [`Self::adopted`].
    pub fn record(&mut self, claims: impl IntoIterator<Item = Claim>) {
        for c in claims {
            if self.insert(c) {
                self.adopted.remove(c.range());
            }
        }
    }

    /// Whether `c` was kept (it lies inside one block of the file).
    fn insert(&mut self, c: Claim) -> bool {
        if c.len == 0 || c.end() > self.total || c.start / self.block != (c.end() - 1) / self.block {
            return false;
        }
        let v = self.blocks.entry(c.start / self.block).or_default();
        if v.iter().any(|p| p.start < c.end() && c.start < p.end()) {
            // Written again: the same bytes say what they say now; others
            // keep both claims, and the check settles it.
            match v.iter_mut().find(|p| p.start == c.start && p.len == c.len) {
                Some(same) => same.crc = c.crc,
                None => {
                    let at = v.partition_point(|p| p.start <= c.start);
                    v.insert(at, c);
                }
            }
            return true;
        }
        let at = v.partition_point(|p| p.start < c.start);
        let left = at.checked_sub(1).filter(|&i| v[i].end() == c.start && !overlapped(v, i));
        let right = (at < v.len() && v[at].start == c.end() && !overlapped(v, at)).then_some(at);
        match (left, right) {
            (Some(l), Some(r)) => {
                let (next_crc, next_len) = (v[r].crc, v[r].len);
                let joined = combine(combine(v[l].crc, c.crc, c.len), next_crc, next_len);
                v[l] = Claim { start: v[l].start, len: v[l].len + c.len + next_len, crc: joined };
                v.remove(r);
            }
            (Some(l), None) => v[l] = Claim { start: v[l].start, len: v[l].len + c.len, crc: combine(v[l].crc, c.crc, c.len) },
            (None, Some(r)) => v[r] = Claim { start: c.start, len: c.len + v[r].len, crc: combine(c.crc, v[r].crc, v[r].len) },
            (None, None) => v.insert(at, c),
        }
        true
    }

    /// Drop every claim that touches `r`: its bytes are fetched again.
    pub fn forget(&mut self, r: ByteRange) {
        if r.is_empty() {
            return;
        }
        let (first, last) = (r.start / self.block, (r.end - 1) / self.block);
        let mut gone = Vec::new();
        for i in first..=last {
            if let Some(v) = self.blocks.get_mut(&i) {
                v.retain(|c| {
                    let hit = c.start < r.end && r.start < c.end();
                    if hit {
                        gone.push(c.range());
                    }
                    !hit
                });
                if v.is_empty() {
                    self.blocks.remove(&i);
                }
            }
        }
        for g in gone {
            self.adopted.remove(g);
        }
    }

    /// Take `ranges` out of the claims and keep the rest of every block they
    /// touch (mirrors' bytes let go). A claim cannot be cut, so each such
    /// block is read once and checked against its claims first; the bytes
    /// that stay are then claimed as read, which those claims just vouched
    /// for. A block that no longer matches its claims keeps none.
    pub fn forget_keeping(&mut self, part: &Path, ranges: &RangeSet) -> io::Result<()> {
        let touched: Vec<u64> = self
            .blocks
            .keys()
            .copied()
            .filter(|&i| ranges.intersects(&ByteRange::new(i * self.block, ((i + 1) * self.block).min(self.total))))
            .collect();
        if touched.is_empty() {
            return Ok(());
        }
        let file = open_sequential(part)?;
        let mut buf = vec![0u8; self.block as usize];
        for i in touched {
            let Some(claims) = self.blocks.remove(&i) else { continue };
            let from = claims.iter().map(|c| c.start).min().unwrap_or(0);
            let to = claims.iter().map(Claim::end).max().unwrap_or(from);
            let bytes = &mut buf[..(to - from) as usize];
            read_exact_at(&file, bytes, from)?;
            if !claims.iter().all(|c| crc32fast::hash(&bytes[(c.start - from) as usize..(c.end() - from) as usize]) == c.crc) {
                self.adopted.remove(ByteRange::new(from, to));
                continue;
            }
            let mut keep = RangeSet::new();
            for c in &claims {
                keep.insert(c.range());
            }
            for r in ranges.iter() {
                keep.remove(*r);
            }
            for k in keep.iter() {
                let crc = crc32fast::hash(&bytes[(k.start - from) as usize..(k.end - from) as usize]);
                self.insert(Claim { start: k.start, len: k.end - k.start, crc });
            }
        }
        // What stays keeps where its claims came from; what goes is gone.
        for r in ranges.iter() {
            self.adopted.remove(*r);
        }
        Ok(())
    }

    /// Every byte some claim covers.
    pub fn covered(&self) -> RangeSet {
        let mut s = RangeSet::new();
        for c in self.blocks.values().flatten() {
            s.insert(c.range());
        }
        s
    }

    pub fn claims(&self) -> impl Iterator<Item = &Claim> {
        self.blocks.values().flatten()
    }

    /// Block `i`'s claims, sorted by start (C1: what the read beside the
    /// transfer checks a block against, `session::prefix_hash`).
    pub fn claims_in(&self, i: u64) -> Vec<Claim> {
        self.blocks.get(&i).cloned().unwrap_or_default()
    }

    /// The bytes whose claims were made from the disk, not from the writes
    /// (see the field). Empty for a download this build wrote all of.
    pub fn adopted(&self) -> &RangeSet {
        &self.adopted
    }

    /// Add `other`'s claims (a later record of the same file).
    pub fn merge(&mut self, other: &BlockBook) {
        if other.block != self.block || other.total != self.total {
            return;
        }
        for c in other.claims() {
            if !self.blocks.get(&(c.start / self.block)).is_some_and(|v| v.contains(c)) {
                self.insert(*c);
            }
        }
        // Said of either record, said of both: never fewer than either.
        for r in other.adopted.iter() {
            self.adopted.insert(*r);
        }
    }

    /// What a manifest keeps.
    pub fn to_record(&self) -> BlockRecord {
        let mut whole = String::new();
        let mut parts = Vec::new();
        let n = self.total.div_ceil(self.block);
        let mut last_whole = 0;
        for i in 0..n {
            let span = ByteRange::new(i * self.block, ((i + 1) * self.block).min(self.total));
            let claims = self.blocks.get(&i).map(Vec::as_slice).unwrap_or_default();
            let full = claims.iter().position(|c| c.start == span.start && c.end() == span.end);
            match full {
                Some(k) => {
                    whole.push_str(&format!("{:08x}", claims[k].crc));
                    last_whole = whole.len();
                }
                None => whole.push_str(NONE),
            }
            for (k, c) in claims.iter().enumerate() {
                if Some(k) != full {
                    parts.push(format!("{:x}+{:x}={:08x}", c.start, c.len, c.crc));
                }
            }
        }
        whole.truncate(last_whole);
        let adopted = self.adopted.iter().map(|r| format!("{:x}+{:x}", r.start, r.end - r.start)).collect();
        BlockRecord { algo: ALGO.into(), block: self.block, whole, parts, adopted }
    }

    /// The claims a manifest kept, for a file of `total` bytes. `None` when
    /// it is not a record this build reads: another checksum, another block
    /// size, or anything malformed. Then nothing in it is believed.
    pub fn from_record(rec: &BlockRecord, total: u64) -> Option<Self> {
        let mut book = Self::new(total);
        if rec.algo != ALGO || rec.block != book.block || rec.whole.len() % 8 != 0 || !rec.whole.is_ascii() {
            return None;
        }
        let n = total.div_ceil(book.block);
        if rec.whole.len() as u64 / 8 > n {
            return None;
        }
        for (i, hex) in rec.whole.as_bytes().chunks(8).enumerate() {
            let hex = std::str::from_utf8(hex).ok()?;
            if hex == NONE {
                continue;
            }
            let i = i as u64;
            let start = i * book.block;
            let end = ((i + 1) * book.block).min(total);
            book.blocks.entry(i).or_default().push(Claim { start, len: end - start, crc: u32::from_str_radix(hex, 16).ok()? });
        }
        for p in &rec.parts {
            let (range, crc) = p.split_once('=')?;
            let (start, len) = range.split_once('+')?;
            let c = Claim { start: u64::from_str_radix(start, 16).ok()?, len: u64::from_str_radix(len, 16).ok()?, crc: u32::from_str_radix(crc, 16).ok()? };
            if c.len == 0 || c.end() > total || c.start / book.block != (c.end() - 1) / book.block {
                return None;
            }
            let v = book.blocks.entry(c.start / book.block).or_default();
            let at = v.partition_point(|p| p.start <= c.start);
            v.insert(at, c);
        }
        for a in &rec.adopted {
            let (start, len) = a.split_once('+')?;
            let (start, len) = (u64::from_str_radix(start, 16).ok()?, u64::from_str_radix(len, 16).ok()?);
            if len == 0 || start.checked_add(len)? > total {
                return None;
            }
            book.adopted.insert(ByteRange::new(start, start + len));
        }
        Some(book)
    }
}

/// A block with no whole-block claim in [`BlockRecord::whole`].
const NONE: &str = "--------";

/// Whether claim `i` of a block shares a byte with another of its claims.
fn overlapped(v: &[Claim], i: usize) -> bool {
    let c = v[i];
    v.iter().enumerate().any(|(k, p)| k != i && p.start < c.end() && c.start < p.end())
}

/// The claims as a manifest keeps them: one 8-digit CRC per block for the
/// usual whole-block claim (`--------` for none), the rest as
/// `start+len=crc`, all in hex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRecord {
    pub algo: String,
    pub block: u64,
    pub whole: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<String>,
    /// [`BlockBook::adopted`], each `start+len` in hex. Absent: none. A
    /// build before it reads the claims and ignores this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adopted: Vec<String>,
}

/// What a read of blocks found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checked {
    /// The bytes of every block whose claims all matched.
    pub good: RangeSet,
    /// Blocks with a claim the disk no longer matches, whole.
    pub damaged: Vec<ByteRange>,
    pub blocks_read: u64,
    pub bytes_read: u64,
}

/// Read every block of `part` that has claims and meets `wanted`, once and in
/// order, and check its claims.
pub fn check(part: &Path, book: &BlockBook, wanted: &RangeSet) -> io::Result<Checked> {
    check_reading(part, book, wanted, &mut |_, _| {})
}

/// [`check`], handing `read` every span it reads, at its offset, in order: a
/// stream's digests are made in the same read (C1).
pub fn check_reading(part: &Path, book: &BlockBook, wanted: &RangeSet, read: &mut dyn FnMut(u64, &[u8])) -> io::Result<Checked> {
    check_reading_bound(part, book, wanted, read, None)
}

/// [`check_reading`] of one file only (audit run 3, F15): with `bound`, the
/// file read has to be the one the download wrote, or nothing is read and
/// the error says so ([`crate::partial::was_replaced`]).
pub fn check_reading_bound(
    part: &Path,
    book: &BlockBook,
    wanted: &RangeSet,
    read: &mut dyn FnMut(u64, &[u8]),
    bound: Option<crate::file_id::Identity>,
) -> io::Result<Checked> {
    let file = open_sequential(part)?;
    crate::partial::opened_is(&file, bound.as_ref())?;
    let mut out = Checked::default();
    let mut buf = vec![0u8; book.block as usize];
    for (&i, claims) in &book.blocks {
        let span = ByteRange::new(i * book.block, ((i + 1) * book.block).min(book.total));
        if !wanted.intersects(&span) || claims.is_empty() {
            continue;
        }
        let from = claims.iter().map(|c| c.start).min().unwrap_or(span.start);
        let to = claims.iter().map(Claim::end).max().unwrap_or(span.start);
        let bytes = &mut buf[..(to - from) as usize];
        // A part file cut short (by another program) no longer holds what
        // was written there: those blocks are damage, fetched again, like
        // bytes written over.
        match read_exact_at(&file, bytes, from) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                out.damaged.push(span);
                continue;
            }
            Err(e) => return Err(e),
        }
        out.blocks_read += 1;
        out.bytes_read += to - from;
        read(from, bytes);
        let ok = claims.iter().all(|c| crc32fast::hash(&bytes[(c.start - from) as usize..(c.end() - from) as usize]) == c.crc);
        if ok {
            for c in claims {
                out.good.insert(c.range());
            }
        } else {
            out.damaged.push(span);
        }
    }
    Ok(out)
}

/// The committed bytes a resume may trust, and the claims that go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub committed: RangeSet,
    pub book: BlockBook,
    /// Committed bytes not trusted: in a damaged block, or claimed by nothing.
    pub dropped: u64,
    pub damaged: Vec<ByteRange>,
    pub bytes_read: u64,
}

/// Check every committed block of `part` against `book` before it is trusted
/// (a resume). Only what a claim vouches for, in a block whose claims all
/// still match, stays committed; the rest is fetched again.
pub fn restore(part: &Path, committed: &RangeSet, book: &BlockBook) -> io::Result<Restored> {
    let checked = check(part, book, committed)?;
    let trusted = intersect(committed, &checked.good);
    let mut kept = book.clone();
    kept.blocks.retain(|&i, _| {
        let span = ByteRange::new(i * book.block, ((i + 1) * book.block).min(book.total));
        checked.good.intersects(&span) && !checked.damaged.contains(&span)
    });
    kept.adopted = intersect(&book.adopted, &trusted);
    Ok(Restored {
        dropped: committed.total_bytes() - trusted.total_bytes(),
        committed: trusted,
        book: kept,
        damaged: checked.damaged,
        bytes_read: checked.bytes_read,
    })
}

/// Claims for `committed` made from the bytes on disk now, for a manifest an
/// earlier build wrote: it has no record, and its bytes were trusted on the
/// sampled check alone, as they always were. From here on they are checked
/// like any others.
pub fn claim_from_disk(part: &Path, committed: &RangeSet, total: u64) -> io::Result<BlockBook> {
    let file = open_sequential(part)?;
    let mut book = BlockBook::new(total);
    let block = book.block;
    let mut buf = vec![0u8; block as usize];
    for r in committed.iter() {
        let mut at = r.start;
        while at < r.end.min(total) {
            let end = ((at / block + 1) * block).min(r.end).min(total);
            let bytes = &mut buf[..(end - at) as usize];
            read_exact_at(&file, bytes, at)?;
            book.insert(Claim { start: at, len: end - at, crc: crc32fast::hash(bytes) });
            book.adopted.insert(ByteRange::new(at, end));
            at = end;
        }
    }
    Ok(book)
}

/// The bytes in both sets.
pub fn intersect(a: &RangeSet, b: &RangeSet) -> RangeSet {
    let (a, b) = (a.as_slice(), b.as_slice());
    let mut out = RangeSet::new();
    let (mut i, mut k) = (0, 0);
    while i < a.len() && k < b.len() {
        let start = a[i].start.max(b[k].start);
        let end = a[i].end.min(b[k].end);
        if start < end {
            out.insert(ByteRange::new(start, end));
        }
        if a[i].end < b[k].end {
            i += 1;
        } else {
            k += 1;
        }
    }
    out
}

fn open_sequential(path: &Path) -> io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_SEQUENTIAL_SCAN: read-ahead for one pass in order.
        o.custom_flags(0x0800_0000);
    }
    o.open(path)
}

fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("the part file ends before byte {offset}")));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    #[test]
    fn combined_claims_are_the_crc_of_the_whole() {
        let a = bytes(70_000, 1);
        let b = bytes(5_000, 9);
        let whole: Vec<u8> = a.iter().chain(&b).copied().collect();
        assert_eq!(combine(crc32fast::hash(&a), crc32fast::hash(&b), b.len() as u64), crc32fast::hash(&whole));
    }

    #[test]
    fn block_sizes_keep_the_record_small() {
        assert_eq!(block_size(0), MIN_BLOCK);
        assert_eq!(block_size(3 << 20), MIN_BLOCK);
        assert_eq!(block_size(4 << 30), MIN_BLOCK);
        assert_eq!(block_size(50_000_000_000), 8 << 20);
        assert!(50_000_000_000u64.div_ceil(block_size(50_000_000_000)) <= MAX_BLOCKS);
    }

    #[test]
    fn writes_in_any_order_make_one_claim_per_block() {
        let total = 3 * MIN_BLOCK + 123;
        let data = bytes(total as usize, 7);
        let mut book = BlockBook::new(total);
        // Out of order, in odd sizes, across block boundaries.
        let mut pieces: Vec<(u64, u64)> = Vec::new();
        let mut at = 0;
        let mut n = 1;
        while at < total {
            let len = (n * 7919 % 300_000 + 1).min(total - at);
            pieces.push((at, len));
            at += len;
            n += 1;
        }
        pieces.reverse();
        let mid = pieces.len() / 2;
        pieces.swap(1, mid);
        for (o, l) in pieces {
            book.record(claims_of(book.block(), o, &data[o as usize..(o + l) as usize]));
        }
        assert_eq!(book.claims().count(), 4);
        for c in book.claims() {
            assert_eq!(c.crc, crc32fast::hash(&data[c.start as usize..c.end() as usize]));
        }
        let rec = book.to_record();
        assert!(rec.parts.is_empty());
        assert_eq!(rec.whole.len(), 4 * 8);
        assert_eq!(BlockBook::from_record(&rec, total), Some(book));
    }

    #[test]
    fn a_write_over_claimed_bytes_keeps_both_claims() {
        let total = 2 * MIN_BLOCK;
        let mut book = BlockBook::new(total);
        book.record(claims_of(book.block(), 0, &bytes(1000, 1)));
        book.record(claims_of(book.block(), 500, &bytes(1000, 2)));
        assert_eq!(book.claims().count(), 2);
        let rec = book.to_record();
        assert_eq!(rec.parts.len(), 2);
        assert_eq!(BlockBook::from_record(&rec, total), Some(book));
    }

    #[test]
    fn a_record_this_build_cannot_read_is_not_believed() {
        let book = BlockBook::new(5 * MIN_BLOCK);
        let mut rec = book.to_record();
        rec.algo = "md5".into();
        assert_eq!(BlockBook::from_record(&rec, 5 * MIN_BLOCK), None);
        let mut rec = book.to_record();
        rec.block *= 2;
        assert_eq!(BlockBook::from_record(&rec, 5 * MIN_BLOCK), None);
        let mut rec = book.to_record();
        rec.whole = "zz".into();
        assert_eq!(BlockBook::from_record(&rec, 5 * MIN_BLOCK), None);
        let mut rec = book.to_record();
        rec.parts = vec![format!("{:x}+{:x}=00000000", MIN_BLOCK - 1, 2)];
        assert_eq!(BlockBook::from_record(&rec, 5 * MIN_BLOCK), None, "a claim across a block boundary");
    }

    #[test]
    fn restore_trusts_only_blocks_the_disk_still_matches() {
        let dir = std::env::temp_dir().join(format!("voltget-integrity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("restore.part");
        let total = 4 * MIN_BLOCK + 10;
        let data = bytes(total as usize, 3);
        std::fs::write(&part, &data).unwrap();
        let mut book = BlockBook::new(total);
        book.record(claims_of(book.block(), 0, &data));
        let mut committed = RangeSet::new();
        committed.insert(ByteRange::new(0, total));

        let r = restore(&part, &committed, &book).unwrap();
        assert_eq!(r.committed, committed);
        assert_eq!((r.dropped, r.bytes_read), (0, total));

        // 4 KiB overwritten inside block 2.
        let mut bad = data.clone();
        for b in &mut bad[(2 * MIN_BLOCK + 300) as usize..(2 * MIN_BLOCK + 300 + 4096) as usize] {
            *b ^= 0x5a;
        }
        std::fs::write(&part, &bad).unwrap();
        let r = restore(&part, &committed, &book).unwrap();
        assert_eq!(r.damaged, vec![ByteRange::new(2 * MIN_BLOCK, 3 * MIN_BLOCK)]);
        assert_eq!(r.dropped, MIN_BLOCK);
        assert!(!r.committed.intersects(&ByteRange::new(2 * MIN_BLOCK, 3 * MIN_BLOCK)));
        assert_eq!(r.book.claims().count(), 4);

        // Committed bytes no claim covers are not trusted either.
        let mut half = BlockBook::new(total);
        half.record(claims_of(half.block(), 0, &data[..MIN_BLOCK as usize]));
        let r = restore(&part, &committed, &half).unwrap();
        assert_eq!(r.committed.total_bytes(), MIN_BLOCK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claims_made_from_disk_check_like_written_ones() {
        let dir = std::env::temp_dir().join(format!("voltget-integrity-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("legacy.part");
        let total = 2 * MIN_BLOCK + 77;
        let data = bytes(total as usize, 5);
        std::fs::write(&part, &data).unwrap();
        let committed = RangeSet::from_unsorted(vec![ByteRange::new(10, MIN_BLOCK + 5), ByteRange::new(2 * MIN_BLOCK, total)]);
        let book = claim_from_disk(&part, &committed, total).unwrap();
        let mut written = BlockBook::new(total);
        for r in committed.iter() {
            written.record(claims_of(written.block(), r.start, &data[r.start as usize..r.end as usize]));
        }
        assert_eq!(book.claims().collect::<Vec<_>>(), written.claims().collect::<Vec<_>>());
        assert_eq!(*book.adopted(), committed, "claims made from the disk say so");
        assert!(written.adopted().is_empty());
        assert_eq!(restore(&part, &committed, &book).unwrap().committed, committed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bytes_claimed_from_the_disk_stay_so_until_written_again_or_let_go() {
        let dir = std::env::temp_dir().join(format!("voltget-integrity-adopted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("adopted.part");
        let total = 4 * MIN_BLOCK;
        let data = bytes(total as usize, 11);
        std::fs::write(&part, &data).unwrap();
        let committed = RangeSet::from_unsorted(vec![ByteRange::new(0, 3 * MIN_BLOCK)]);
        let mut book = claim_from_disk(&part, &committed, total).unwrap();
        let set = |v: &[(u64, u64)]| RangeSet::from_unsorted(v.iter().map(|&(a, b)| ByteRange::new(a, b)).collect());

        // Kept by the record, through a resume of an unchanged part.
        let rec = book.to_record();
        assert_eq!(rec.adopted, vec![format!("0+{:x}", 3 * MIN_BLOCK)]);
        assert_eq!(BlockBook::from_record(&rec, total), Some(book.clone()));
        assert_eq!(*restore(&part, &committed, &book).unwrap().book.adopted(), committed);

        // Written again: those bytes are this build's own now.
        book.record(claims_of(book.block(), 0, &data[..65536]));
        assert_eq!(*book.adopted(), set(&[(65536, 3 * MIN_BLOCK)]));
        // Let go (fetched again): no longer anything.
        book.forget(ByteRange::new(MIN_BLOCK, MIN_BLOCK + 1));
        assert!(!book.adopted().intersects(&ByteRange::new(MIN_BLOCK, 2 * MIN_BLOCK)), "{:?}", book.adopted());
        // A damaged block at a resume is no longer adopted either.
        let fresh = claim_from_disk(&part, &committed, total).unwrap();
        let mut changed = data.clone();
        changed[(2 * MIN_BLOCK + 9) as usize] ^= 2;
        std::fs::write(&part, &changed).unwrap();
        let r = restore(&part, &committed, &fresh).unwrap();
        assert_eq!(*r.book.adopted(), set(&[(0, 2 * MIN_BLOCK)]));
        // Merged records never say less.
        let mut a = BlockBook::new(total);
        a.merge(&fresh);
        assert_eq!(a.adopted(), fresh.adopted());

        // A record whose list this build cannot read is not believed.
        for bad in ["zz+1", "0+0", format!("0+{:x}", total + 1).as_str()] {
            let mut rec = fresh.to_record();
            rec.adopted = vec![bad.to_string()];
            assert_eq!(BlockBook::from_record(&rec, total), None, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_part_cut_short_is_damage_to_fetch_again_not_an_error() {
        let dir = std::env::temp_dir().join(format!("voltget-integrity-short-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("short.part");
        let total = 3 * MIN_BLOCK + 500;
        let data = bytes(total as usize, 13);
        let mut book = BlockBook::new(total);
        book.record(claims_of(book.block(), 0, &data));
        std::fs::write(&part, &data[..(MIN_BLOCK + MIN_BLOCK / 2) as usize]).unwrap();
        let mut all = RangeSet::new();
        all.insert(ByteRange::new(0, total));
        let c = check(&part, &book, &all).unwrap();
        assert_eq!(c.good, RangeSet::from_unsorted(vec![ByteRange::new(0, MIN_BLOCK)]));
        assert_eq!(c.damaged, vec![ByteRange::new(MIN_BLOCK, 2 * MIN_BLOCK), ByteRange::new(2 * MIN_BLOCK, 3 * MIN_BLOCK), ByteRange::new(3 * MIN_BLOCK, total)]);
        let r = restore(&part, &all, &book).unwrap();
        assert_eq!((r.committed.total_bytes(), r.dropped), (MIN_BLOCK, total - MIN_BLOCK));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn letting_bytes_go_keeps_the_claims_of_the_rest_of_their_blocks() {
        let dir = std::env::temp_dir().join(format!("voltget-integrity-keep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("keep.part");
        let total = 3 * MIN_BLOCK;
        let data = bytes(total as usize, 9);
        std::fs::write(&part, &data).unwrap();
        let mut book = BlockBook::new(total);
        book.record(claims_of(book.block(), 0, &data));
        let gone = RangeSet::from_unsorted(vec![ByteRange::new(100, 5000), ByteRange::new(2 * MIN_BLOCK + 10, 3 * MIN_BLOCK)]);
        book.forget_keeping(&part, &gone).unwrap();
        let mut want = RangeSet::from_unsorted(vec![ByteRange::new(0, total)]);
        for r in gone.iter() {
            want.remove(*r);
        }
        assert_eq!(book.covered(), want);
        for c in book.claims() {
            assert_eq!(c.crc, crc32fast::hash(&data[c.start as usize..c.end() as usize]));
        }
        // A block the disk no longer matches keeps nothing.
        let mut bad = data.clone();
        bad[(MIN_BLOCK + 7) as usize] ^= 1;
        std::fs::write(&part, &bad).unwrap();
        let mut book = BlockBook::new(total);
        book.record(claims_of(book.block(), 0, &data));
        book.forget_keeping(&part, &RangeSet::from_unsorted(vec![ByteRange::new(MIN_BLOCK, MIN_BLOCK + 1)])).unwrap();
        assert!(!book.covered().intersects(&ByteRange::new(MIN_BLOCK, 2 * MIN_BLOCK)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn intersect_is_the_common_bytes() {
        let set = |v: &[(u64, u64)]| RangeSet::from_unsorted(v.iter().map(|&(a, b)| ByteRange::new(a, b)).collect());
        assert_eq!(intersect(&set(&[(0, 10), (20, 30)]), &set(&[(5, 25)])), set(&[(5, 10), (20, 25)]));
        assert_eq!(intersect(&set(&[(0, 10)]), &set(&[])), set(&[]));
    }

    // Audit run 3 (RC2 c374b0d0): lead voltget-core/integrity/block_size-unbounded-buffer-from-declared-size. Written to fail on RC2 and pass once fixed.
    #[test]
    fn a_declared_size_cannot_set_a_huge_block() {
        // A server may declare any u64 size; each reader allocates one whole block.
        let b = block_size(1u64 << 62);
        assert!(b <= 1 << 30, "a 2^62-byte declaration asks for a {b}-byte buffer");
    }
}
