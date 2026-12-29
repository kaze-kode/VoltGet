// SPDX-License-Identifier: AGPL-3.0-only
//! A finished file's checksums, computed while it downloads (ENG-063), and
//! its blocks checked in the same read (ENG-062, C1).
//!
//! A checksum the user gave, or one the server stated (ENG-035), is checked
//! on the finished file before it takes its name. Hashed only then, a 4 GiB
//! file is read once more from first byte to last after its last byte
//! arrived. Here the part file's start, written without a gap, is hashed in
//! order beside the transfer, and completion reads only what was not hashed
//! yet.
//!
//! The same read checks each block against what the engine wrote there
//! (its claims, [`crate::integrity`]) once the whole block has been read.
//! A block that held is recorded with the claims it held against; before
//! publishing, only blocks not recorded so, written again since, or whose
//! claims changed are read once more ([`Beside::holding`]). This is one read
//! of the file, not one for the digests and another for the blocks. It runs
//! for every segmented download, with or without a checksum.
//!
//! What is hashed is what the part file holds, never what the ledger says it
//! holds. The hasher reads the file through a handle of its own, in order
//! from byte 0, and the disk writer reports every positioned write to it
//! ([`WriteWatch`]). A write that lands below where the hasher has read to
//! (the mirrors' bytes let go and fetched again, a request's late write into
//! bytes that changed hands, anything at all) taints the running digests,
//! and the finished file is hashed again in full, as before; the bytes it
//! wrote are recorded, so their blocks are read again before publishing. So
//! does a read that fails. The ledger's gap-free written prefix only says how
//! far reading is worth it now.
//!
//! Another program's writes are not reported here. They are kept out
//! instead: the disk writer's handle lets no one else write the part file
//! ([`crate::disk::DiskWriter::guarded`]), and from its close to the rename a
//! guard handle does the same. Where that cannot be had, nothing read beside
//! the transfer is trusted for the blocks: the check before publishing reads
//! the whole file, as it always did.
//!
//! Nothing is kept across runs. A paused, resumed or restarted download
//! hashes its restored bytes again from byte 0, beside the transfer; a crash
//! leaves no half-made digest behind to trust. A download published before
//! the last stop (ENG-061), a stream and FTP are hashed whole at the end.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::DigestAlgorithm;
use crate::integrity::Claim;
use crate::scheduler::{ByteRange, RangeSet};

/// How much is read and hashed between two looks at the watch and the
/// signals. Small enough that stopping is quick and that the bytes are still
/// in the core's cache when they are hashed after the read, large enough
/// that the locks cost nothing beside the hashing.
const READ_STEP: usize = 256 * 1024;

/// How long the hasher waits for more of the start to be written before it
/// looks again. A finish or a stop wakes it at once.
const POLL: Duration = Duration::from_millis(50);

/// The disk writer's side: where the hasher has read to, and whether a write
/// landed below it.
///
/// The hasher raises the mark under the lock *before* it reads; the writer
/// looks at it under the same lock *after* each write. A write whose look
/// came first had finished before the read began, so the read sees its
/// bytes; one whose look came after sees the raised mark and taints.
#[derive(Default)]
pub struct WriteWatch {
    state: Mutex<WatchState>,
}

#[derive(Default)]
struct WatchState {
    read_to: u64,
    tainted: bool,
    /// The bytes of every write that landed below `read_to`: their blocks
    /// are read again before publishing.
    rewritten: RangeSet,
}

impl WriteWatch {
    /// A write of `len` bytes at `offset` was made (or tried: a failed write
    /// may have changed bytes too).
    pub fn wrote(&self, offset: u64, len: u64) {
        let mut s = self.state.lock().unwrap();
        if offset < s.read_to {
            s.tainted = true;
            s.rewritten.insert(ByteRange::new(offset, offset + len.max(1)));
        }
    }

    /// The hasher is about to read up to `end`. `false` once tainted:
    /// no digest made from then on can be used.
    fn reading_to(&self, end: u64) -> bool {
        let mut s = self.state.lock().unwrap();
        s.read_to = s.read_to.max(end);
        !s.tainted
    }

    fn tainted(&self) -> bool {
        self.state.lock().unwrap().tainted
    }

    fn rewritten(&self) -> RangeSet {
        self.state.lock().unwrap().rewritten.clone()
    }

    /// Where the hasher has read to, for tests.
    #[cfg(test)]
    pub(crate) fn read_to(&self) -> u64 {
        self.state.lock().unwrap().read_to
    }
}

/// What the run tells the hasher.
#[derive(Default)]
struct Signal {
    /// The file is complete and nothing writes to it any more: hash to
    /// `total` and finish.
    finish: bool,
    stop: bool,
}

struct Control {
    signal: Mutex<Signal>,
    wake: Condvar,
}

impl Control {
    fn stop(&self) {
        self.signal.lock().unwrap().stop = true;
        self.wake.notify_all();
    }
}

/// The digests of a finished file, and how they were made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixDigests {
    /// Lowercase hex, per algorithm asked for.
    pub hex: Vec<(DigestAlgorithm, String)>,
    /// Hashed while the transfer ran.
    pub during_transfer: u64,
    /// Read at completion, after the last byte was written.
    pub at_completion: u64,
}

impl PrefixDigests {
    pub fn get(&self, algorithm: DigestAlgorithm) -> Option<&str> {
        self.hex.iter().find(|(a, _)| *a == algorithm).map(|(_, h)| h.as_str())
    }
}

/// Why the incremental digests could not be used: the file is hashed again
/// in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// A write landed in bytes already hashed.
    Rewritten,
    /// Reading the part file failed.
    ReadFailed,
    /// The hasher ended before it was asked to finish.
    Stopped,
}

impl Fallback {
    pub fn reason(self) -> &'static str {
        match self {
            Fallback::Rewritten => "bytes already hashed were written again",
            Fallback::ReadFailed => "the part file could not be read while it downloaded",
            Fallback::Stopped => "the hasher stopped early",
        }
    }
}

/// Where the claims of each block come from: the session's block book.
pub struct BlockSource {
    /// The book's block size.
    pub block: u64,
    /// Block `i`'s claims now.
    pub claims: Box<dyn Fn(u64) -> Vec<Claim> + Send>,
}

/// The blocks the read beside the transfer checked, and what was written
/// below it since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Beside {
    block: u64,
    total: u64,
    /// Block index → the claims it held against, every byte of the block
    /// covered.
    held: BTreeMap<u64, Vec<Claim>>,
    rewritten: RangeSet,
}

impl Beside {
    /// The bytes the check before publishing need not read again: blocks
    /// that held against the very claims `claims` gives for them now, and
    /// that no write has touched since they were read.
    pub fn holding(&self, claims: impl Fn(u64) -> Vec<Claim>) -> RangeSet {
        let mut out = RangeSet::new();
        for (&i, held) in &self.held {
            let span = ByteRange::new(i * self.block, ((i + 1) * self.block).min(self.total));
            if self.rewritten.intersects(&span) || claims(i) != *held {
                continue;
            }
            out.insert(span);
        }
        out
    }
}

/// What the hasher ended with.
pub struct Finished {
    /// The digests, or why they cannot be used. `None` with no algorithm
    /// asked for.
    pub digests: Option<Result<PrefixDigests, Fallback>>,
    pub beside: Beside,
}

/// The checksums a finished file must match, in the algorithms they are
/// stated in, hashed over the part file's gap-free start as it is written,
/// and the blocks checked in the same read. Dropped, it stops;
/// [`Self::finish`] once the file is complete.
pub struct PrefixHasher {
    control: Arc<Control>,
    watch: Arc<WriteWatch>,
    digesting: bool,
    task: Option<tokio::task::JoinHandle<(Result<PrefixDigests, Fallback>, Beside)>>,
}

impl PrefixHasher {
    /// Hash `part` from byte 0 up to what `written` says the start holds
    /// without a gap, as it grows, and check each block it has read whole
    /// against `blocks`. `watch` is the part file's disk writer's
    /// ([`crate::disk::DiskWriter::write_watch`]). `None` with nothing to
    /// hash for and no blocks to check.
    pub fn start(
        part: PathBuf,
        total: u64,
        algorithms: Vec<DigestAlgorithm>,
        watch: Arc<WriteWatch>,
        written: impl Fn() -> u64 + Send + 'static,
        blocks: Option<BlockSource>,
    ) -> Option<Self> {
        if algorithms.is_empty() && blocks.is_none() {
            return None;
        }
        let digesting = !algorithms.is_empty();
        let control = Arc::new(Control { signal: Mutex::new(Signal::default()), wake: Condvar::new() });
        let task = tokio::task::spawn_blocking({
            let control = control.clone();
            let watch = watch.clone();
            move || hash_loop(&part, total, &algorithms, &watch, &written, &control, blocks.as_ref())
        });
        Some(Self { control, watch, digesting, task: Some(task) })
    }

    /// Nothing writes to the file any more and every byte of it is written:
    /// hash what is left and return the digests, or why they cannot be used,
    /// and the blocks the read checked.
    pub async fn finish(mut self) -> Finished {
        {
            self.control.signal.lock().unwrap().finish = true;
            self.control.wake.notify_all();
        }
        let task = self.task.take().expect("finished once");
        let (digests, mut beside) = task.await.unwrap_or((Err(Fallback::Stopped), Beside::default()));
        // A write after the last read would have been seen by now: the
        // writer was closed before this was asked.
        beside.rewritten = self.watch.rewritten();
        let digests = self.digesting.then(|| if self.watch.tainted() { Err(Fallback::Rewritten) } else { digests });
        Finished { digests, beside }
    }

    /// Stop hashing, and wait until the hasher has let go of the file.
    pub async fn stop(mut self) {
        self.control.stop();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for PrefixHasher {
    fn drop(&mut self) {
        // A run that returned early, or was dropped: the hasher ends at its
        // next step and lets go of the file.
        self.control.stop();
    }
}

/// Running digests over bytes read in order: the hasher's, and the stream's
/// check before publishing (one read for both, `DownloadSession::run_stream`).
pub(crate) struct Digests(Vec<(DigestAlgorithm, Running)>);

impl Digests {
    pub(crate) fn new(algorithms: &[DigestAlgorithm]) -> Self {
        Self(algorithms.iter().map(|a| (*a, Running::new(*a))).collect())
    }

    pub(crate) fn update(&mut self, b: &[u8]) {
        for (_, h) in self.0.iter_mut() {
            h.update(b);
        }
    }

    pub(crate) fn finish(self, during_transfer: u64, at_completion: u64) -> PrefixDigests {
        PrefixDigests { hex: self.0.into_iter().map(|(a, h)| (a, h.hex())).collect(), during_transfer, at_completion }
    }
}

enum Running {
    Sha256(sha2::Sha256),
    Sha512(sha2::Sha512),
    Md5(md5::Md5),
}

impl Running {
    fn new(a: DigestAlgorithm) -> Self {
        use sha2::Digest as _;
        match a {
            DigestAlgorithm::Sha256 => Running::Sha256(sha2::Sha256::new()),
            DigestAlgorithm::Sha512 => Running::Sha512(sha2::Sha512::new()),
            DigestAlgorithm::Md5 => Running::Md5(md5::Md5::new()),
        }
    }

    fn update(&mut self, b: &[u8]) {
        use sha2::Digest as _;
        match self {
            Running::Sha256(h) => h.update(b),
            Running::Sha512(h) => h.update(b),
            Running::Md5(h) => md5::Digest::update(h, b),
        }
    }

    fn hex(self) -> String {
        use sha2::Digest as _;
        match self {
            Running::Sha256(h) => hex::encode(h.finalize()),
            Running::Sha512(h) => hex::encode(h.finalize()),
            Running::Md5(h) => hex::encode(md5::Digest::finalize(h)),
        }
    }
}

/// Whether `bytes`, block `span` read whole, holds every one of `claims`,
/// and the claims cover all of it.
fn block_holds(span: ByteRange, bytes: &[u8], claims: &[Claim]) -> bool {
    let mut sorted: Vec<&Claim> = claims.iter().collect();
    sorted.sort_by_key(|c| c.start);
    let mut covered = span.start;
    for c in &sorted {
        if c.start < span.start || c.end() > span.end {
            return false;
        }
        if c.start > covered {
            return false;
        }
        covered = covered.max(c.end());
        let at = (c.start - span.start) as usize;
        if crc32fast::hash(&bytes[at..at + c.len as usize]) != c.crc {
            return false;
        }
    }
    covered == span.end
}

fn hash_loop(
    part: &std::path::Path,
    total: u64,
    algorithms: &[DigestAlgorithm],
    watch: &WriteWatch,
    written: &dyn Fn() -> u64,
    control: &Control,
    blocks: Option<&BlockSource>,
) -> (Result<PrefixDigests, Fallback>, Beside) {
    let mut beside = Beside { block: blocks.map_or(1, |b| b.block), total, ..Beside::default() };
    let Ok(mut file) = std::fs::File::open(part) else { return (Err(Fallback::ReadFailed), beside) };
    let mut running = Digests::new(algorithms);
    // One block at a time when blocks are checked: a block is checked once
    // it is all read.
    let step = blocks.map_or(READ_STEP as u64, |b| b.block);
    let mut buf = vec![0u8; step as usize];
    let mut hashed = 0u64;
    let mut at_finish: Option<u64> = None;
    let mut digests_good = true;
    loop {
        let target = {
            let mut s = control.signal.lock().unwrap();
            loop {
                if s.stop {
                    return (Err(Fallback::Stopped), beside);
                }
                if s.finish {
                    at_finish.get_or_insert(hashed);
                    break total;
                }
                let available = written().min(total);
                if available > hashed {
                    break available;
                }
                s = control.wake.wait_timeout(s, POLL).unwrap().0;
            }
        };
        if hashed >= target {
            break;
        }
        // Never across a block's end, and a step at most at a time.
        let block_start = hashed / step * step;
        let end = target.min(hashed + READ_STEP as u64).min(block_start + step);
        if !watch.reading_to(end) {
            digests_good = false;
            if blocks.is_none() {
                return (Err(Fallback::Rewritten), beside);
            }
        }
        let (from, to) = ((hashed - block_start) as usize, (end - block_start) as usize);
        if file.read_exact(&mut buf[from..to]).is_err() {
            return (Err(Fallback::ReadFailed), beside);
        }
        if digests_good {
            running.update(&buf[from..to]);
        }
        hashed = end;
        if let Some(b) = blocks {
            let block_end = (block_start + step).min(total);
            if hashed == block_end {
                let i = block_start / step;
                let span = ByteRange::new(block_start, block_end);
                let claims = (b.claims)(i);
                if !claims.is_empty() && block_holds(span, &buf[..(block_end - block_start) as usize], &claims) {
                    beside.held.insert(i, claims);
                }
            }
        }
    }
    let during_transfer = at_finish.unwrap_or(hashed);
    let digests = if digests_good { Ok(running.finish(during_transfer, hashed - during_transfer)) } else { Err(Fallback::Rewritten) };
    (digests, beside)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn reader(w: &Arc<AtomicU64>) -> impl Fn() -> u64 + Send + 'static {
        let w = w.clone();
        move || w.load(Ordering::Relaxed)
    }

    fn temp(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("voltget-prefix-hash-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
        p
    }

    fn sha256(b: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(b))
    }

    fn body(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect()
    }

    /// Wait until the hasher has read to `at` (it reads as soon as `written`
    /// says so).
    async fn read_to(watch: &WriteWatch, at: u64) {
        for _ in 0..400 {
            if watch.read_to() >= at {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the hasher never read to {at}");
    }

    #[tokio::test]
    async fn the_start_is_hashed_while_it_is_written_and_the_rest_at_completion() {
        let path = temp("grow");
        let data = body(10 * 1024 * 1024 + 123);
        std::fs::write(&path, &data).unwrap();
        let watch = Arc::new(WriteWatch::default());
        let written = Arc::new(AtomicU64::new(0));
        let total = data.len() as u64;
        let h = PrefixHasher::start(path.clone(), total, vec![DigestAlgorithm::Sha256, DigestAlgorithm::Sha512, DigestAlgorithm::Md5], watch.clone(), reader(&written), None).unwrap();
        written.store(6 * 1024 * 1024, Ordering::Relaxed);
        read_to(&watch, 6 * 1024 * 1024).await;
        let d = h.finish().await.digests.unwrap().unwrap();
        assert_eq!(d.get(DigestAlgorithm::Sha256), Some(sha256(&data).as_str()));
        {
            use sha2::Digest as _;
            assert_eq!(d.get(DigestAlgorithm::Sha512), Some(hex::encode(sha2::Sha512::digest(&data)).as_str()));
            assert_eq!(d.get(DigestAlgorithm::Md5), Some(hex::encode(md5::Md5::digest(&data)).as_str()));
        }
        assert_eq!(d.during_transfer, 6 * 1024 * 1024);
        assert_eq!(d.at_completion, total - 6 * 1024 * 1024);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_write_below_what_was_hashed_falls_back() {
        let path = temp("rewrite");
        let data = body(5 * 1024 * 1024);
        std::fs::write(&path, &data).unwrap();
        let watch = Arc::new(WriteWatch::default());
        let written = Arc::new(AtomicU64::new(0));
        let h = PrefixHasher::start(path.clone(), data.len() as u64, vec![DigestAlgorithm::Sha256], watch.clone(), reader(&written), None).unwrap();
        written.store(4 * 1024 * 1024, Ordering::Relaxed);
        read_to(&watch, 4 * 1024 * 1024).await;
        // Bytes already hashed change (a mirror's let go and fetched again):
        // the running digest no longer describes the file.
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(1000)).unwrap();
            f.write_all(b"other bytes").unwrap();
        }
        watch.wrote(1000, 11);
        assert_eq!(h.finish().await.digests, Some(Err(Fallback::Rewritten)));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_write_beyond_what_was_hashed_is_hashed_as_written() {
        let path = temp("ahead");
        let mut data = body(3 * 1024 * 1024);
        std::fs::write(&path, &data).unwrap();
        let watch = Arc::new(WriteWatch::default());
        let written = Arc::new(AtomicU64::new(0));
        let h = PrefixHasher::start(path.clone(), data.len() as u64, vec![DigestAlgorithm::Sha256], watch.clone(), reader(&written), None).unwrap();
        written.store(1024 * 1024, Ordering::Relaxed);
        read_to(&watch, 1024 * 1024).await;
        data[2 * 1024 * 1024] ^= 0xff;
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(2 * 1024 * 1024)).unwrap();
            f.write_all(&data[2 * 1024 * 1024..2 * 1024 * 1024 + 1]).unwrap();
        }
        watch.wrote(2 * 1024 * 1024, 1);
        let d = h.finish().await.digests.unwrap().unwrap();
        assert_eq!(d.get(DigestAlgorithm::Sha256), Some(sha256(&data).as_str()));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_stopped_hasher_lets_go_of_the_file() {
        let path = temp("stop");
        std::fs::write(&path, body(1024)).unwrap();
        let watch = Arc::new(WriteWatch::default());
        let h = PrefixHasher::start(path.clone(), 1024, vec![DigestAlgorithm::Md5], watch, || 0, None).unwrap();
        h.stop().await;
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn nothing_to_hash_for_starts_nothing() {
        assert!(PrefixHasher::start(temp("none"), 1, vec![], Arc::new(WriteWatch::default()), || 0, None).is_none());
    }

    const MIB: u64 = 1024 * 1024;

    /// Block `i`'s claims for `data` written whole, as the session's book has
    /// them (C1: ENG-062's claims checked in ENG-063's read).
    fn claims_by_block(data: &[u8]) -> Arc<BTreeMap<u64, Vec<Claim>>> {
        let mut by: BTreeMap<u64, Vec<Claim>> = BTreeMap::new();
        for c in crate::integrity::claims_of(MIB, 0, data) {
            by.entry(c.start / MIB).or_default().push(c);
        }
        Arc::new(by)
    }

    fn source(by: &Arc<BTreeMap<u64, Vec<Claim>>>) -> BlockSource {
        let by = by.clone();
        BlockSource { block: MIB, claims: Box::new(move |i| by.get(&i).cloned().unwrap_or_default()) }
    }

    async fn beside(path: &std::path::Path, total: u64, by: &Arc<BTreeMap<u64, Vec<Claim>>>, algorithms: Vec<DigestAlgorithm>, between: impl FnOnce(&WriteWatch)) -> Finished {
        let watch = Arc::new(WriteWatch::default());
        let written = Arc::new(AtomicU64::new(total));
        let h = PrefixHasher::start(path.to_path_buf(), total, algorithms, watch.clone(), reader(&written), Some(source(by))).unwrap();
        read_to(&watch, total).await;
        between(&watch);
        h.finish().await
    }

    fn get(by: &Arc<BTreeMap<u64, Vec<Claim>>>) -> impl Fn(u64) -> Vec<Claim> + '_ {
        move |i| by.get(&i).cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn every_block_read_whole_is_checked_against_its_claims_in_the_same_read() {
        let path = temp("blocks");
        let data = body((3 * MIB + 5) as usize);
        std::fs::write(&path, &data).unwrap();
        let by = claims_by_block(&data);
        let f = beside(&path, data.len() as u64, &by, vec![DigestAlgorithm::Sha256], |_| {}).await;
        // The digest and the blocks, from one read.
        let d = f.digests.unwrap().unwrap();
        assert_eq!(d.get(DigestAlgorithm::Sha256), Some(sha256(&data).as_str()));
        let mut all = RangeSet::new();
        all.insert(ByteRange::new(0, data.len() as u64));
        assert_eq!(f.beside.holding(get(&by)), all, "every block held");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_block_whose_bytes_are_not_its_claims_is_not_held() {
        let path = temp("blocks-bad");
        let data = body((4 * MIB) as usize);
        let by = claims_by_block(&data);
        let mut disk = data.clone();
        disk[(MIB + 4096) as usize] ^= 0x5a;
        std::fs::write(&path, &disk).unwrap();
        let f = beside(&path, data.len() as u64, &by, vec![], |_| {}).await;
        assert!(f.digests.is_none(), "no digest was asked for");
        let held = f.beside.holding(get(&by));
        assert!(!held.intersects(&ByteRange::new(MIB, 2 * MIB)), "the changed block held: {held:?}");
        assert_eq!(held.total_bytes(), 3 * MIB, "the other blocks held: {held:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_block_written_again_after_it_was_read_is_read_again_before_publishing() {
        let path = temp("blocks-rewritten");
        let data = body((3 * MIB) as usize);
        std::fs::write(&path, &data).unwrap();
        let by = claims_by_block(&data);
        // The engine writes into block 2 after the read passed it.
        let f = beside(&path, data.len() as u64, &by, vec![DigestAlgorithm::Md5], |w| w.wrote(2 * MIB + 10, 4)).await;
        assert_eq!(f.digests, Some(Err(Fallback::Rewritten)));
        let held = f.beside.holding(get(&by));
        assert_eq!(held.as_slice(), &[ByteRange::new(0, 2 * MIB)], "block 2 is read again: {held:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_block_whose_claims_changed_since_or_do_not_cover_it_is_read_again() {
        let path = temp("blocks-claims");
        let data = body((3 * MIB) as usize);
        std::fs::write(&path, &data).unwrap();
        let mut by = (*claims_by_block(&data)).clone();
        // Block 1 claims only its first half: the rest is vouched for by nothing.
        let half = &data[MIB as usize..(MIB + MIB / 2) as usize];
        by.insert(1, vec![Claim { start: MIB, len: MIB / 2, crc: crc32fast::hash(half) }]);
        let by = Arc::new(by);
        let f = beside(&path, data.len() as u64, &by, vec![], |_| {}).await;
        let held = f.beside.holding(get(&by));
        assert!(!held.intersects(&ByteRange::new(MIB, 2 * MIB)), "a block half claimed held: {held:?}");
        // Block 0's claims as the book has them at publishing are not those it held against.
        let mut later = (*by).clone();
        later.get_mut(&0).unwrap().push(Claim { start: 0, len: 1, crc: crc32fast::hash(&data[..1]) });
        let held = f.beside.holding(move |i| later.get(&i).cloned().unwrap_or_default());
        assert_eq!(held.as_slice(), &[ByteRange::new(2 * MIB, 3 * MIB)], "{held:?}");
        let _ = std::fs::remove_file(&path);
    }
}
