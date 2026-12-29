// SPDX-License-Identifier: AGPL-3.0-only
//! Durable per-block checksums (ENG-062): the bytes a resume keeps are the
//! bytes that were written there, block by block, and so are the bytes a
//! finished file is published with. A damaged block is fetched again, and
//! only it; the file is SHA-256 exact.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_core::integrity::{intersect, BlockBook};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::{ResumeManifest, ResumeStore};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::scheduler::{ByteRange, RangeSet};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1062),
        ipv6_if_index: 1062,
        name: "OnlyLink".into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })]
}

struct Out(PathBuf);

impl Out {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-blocks-{tag}-{}", std::process::id())))
    }

    fn part(&self) -> PathBuf {
        voltget_core::partial::part_path(&self.0)
    }

    fn store(&self) -> ResumeStore {
        ResumeStore::for_destination(&self.0)
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.part());
        for p in self.store().written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() }
}

fn request(o: &TestOrigin, out: &Out) -> DownloadRequest {
    let mut req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
    // The two sampled windows are not this test's: they could hit the damage
    // by chance and start the download over, which is right but not what is
    // tested here. Only the block check stands between the damage and the file.
    req.content_proven = true;
    req
}

/// Start the download and stop it once `at_least` bytes are committed.
async fn interrupted(o: &TestOrigin, out: &Out, at_least: u64) {
    let session = DownloadSession::prepare(request(o, out), cfg(), link()).await.unwrap();
    let handle = session.handle();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(30);
    while committed.load(Ordering::Relaxed) < at_least {
        // A session that ended (finished the whole file, or failed) before the
        // stop point says so: "never got going" hid both.
        if running.is_finished() {
            let how = match running.await {
                Ok(Ok(_)) => "finished the whole file".to_string(),
                Ok(Err(e)) => format!("failed: {e:?}"),
                Err(e) => format!("task: {e:?}"),
            };
            panic!("the session ended before {at_least} bytes were committed ({} were): {how}", committed.load(Ordering::Relaxed));
        }
        assert!(Instant::now() < until, "never got going: {} of {at_least} bytes committed in 30 s", committed.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle.cancel();
    let _ = running.await;
}

async fn origin(len: usize, bps: u64) -> (TestOrigin, bytes::Bytes) {
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(bps);
    (TestOrigin::start(b).await.unwrap(), body)
}

/// What the resume will read: the manifest with the written journal.
async fn saved(out: &Out) -> ResumeManifest {
    out.store().load_with_written(voltget_core::resume::BootStamp::current()).await.unwrap().expect("a manifest to resume")
}

fn flip(part: &std::path::Path, at: u64, len: u64) {
    flip_through(&std::fs::OpenOptions::new().read(true).write(true).open(part).unwrap(), at, len);
}

/// [`flip`] through a handle another program already holds.
fn flip_through(f: &std::fs::File, at: u64, len: u64) {
    let mut buf = vec![0u8; len as usize];
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        f.seek_read(&mut buf, at).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::FileExt::read_exact_at(f, &mut buf, at).unwrap();
    for b in &mut buf {
        *b ^= 0x5A;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        f.seek_write(&buf, at).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::FileExt::write_all_at(f, &buf, at).unwrap();
    f.sync_all().unwrap();
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// The block (1 MiB for these sizes) holding `at`.
fn block_of(at: u64) -> ByteRange {
    ByteRange::new(at / MIB * MIB, (at / MIB + 1) * MIB)
}

/// The bytes asked again to compare where ranges meet (B-28, B-42), as the
/// download counts them.
fn compared(summary: &voltget_core::session::DownloadSummary) -> u64 {
    summary.integrity.witness_bytes + summary.integrity.seam_check_bytes
}

fn within(set: &RangeSet, r: ByteRange) -> u64 {
    set.iter().map(|c| c.end.min(r.end).saturating_sub(c.start.max(r.start))).sum()
}

/// The acceptance test: 4 KiB overwritten inside a committed range between
/// sessions → that block, and nothing else of what was kept, is fetched
/// again, and the file is SHA-256 exact. Twenty places, chosen across the
/// committed ranges.
#[tokio::test]
async fn a_4kib_overwrite_inside_a_committed_range_is_fetched_again_alone() {
    let (o, body) = origin(6 * MIB as usize + 4321, 3_000_000).await;
    let want = sha(&body);
    for run in 0..20u64 {
        let out = Out::new(&format!("overwrite-{run}"));
        interrupted(&o, &out, 3 * MIB).await;
        let before = saved(&out).await;
        let committed = before.committed.clone();
        assert!(before.blocks.is_some(), "run {run}: the checkpoint kept no block record");
        // A place inside the committed bytes, a different one each run.
        let spans: Vec<ByteRange> = committed.iter().copied().filter(|r| r.len() >= 8192).collect();
        let r = spans[(run as usize) % spans.len()];
        let at = r.start + (r.len() - 4096) * ((run * 7 + 3) % 20) / 20;
        // Inside one block: the 4 KiB do not cross into the next.
        let at = at.min(block_of(at).end - 4096);
        flip(&out.part(), at, 4096);
        let damaged = block_of(at);

        let sent_before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
        let session = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap();
        let restored = session.restored_bytes();
        assert_eq!(
            restored,
            committed.total_bytes() - within(&committed, damaged),
            "run {run}: the damaged block (and only it) is not kept: {at} in {damaged:?}"
        );
        let summary = session.run(|_| {}).await.unwrap();
        assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), want, "run {run}: the file is not exact");
        let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - sent_before - compared(&summary);
        let left = body.len() as u64 - restored;
        // What was left and the damaged block, a probe's byte: no more.
        assert!(sent >= left && sent <= left + 128 * 1024, "run {run}: sent {sent} for {left} left");
    }
}

/// The same with the bytes the record vouches for left alone: everything
/// committed is kept, nothing of it is fetched again.
#[tokio::test]
async fn an_untouched_part_keeps_every_committed_byte() {
    let (o, body) = origin(5 * MIB as usize + 99, 3_000_000).await;
    let out = Out::new("untouched");
    interrupted(&o, &out, 2 * MIB).await;
    let committed = saved(&out).await.committed;
    let sent_before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let session = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap();
    assert_eq!(session.restored_bytes(), committed.total_bytes());
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body));
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - sent_before - compared(&summary);
    assert!(sent <= body.len() as u64 - committed.total_bytes() + 128 * 1024, "sent {sent}");
}

/// Bytes the resume checked, changed during the final session by another
/// program that had the part file open for writing before it started (so
/// the session could not keep it from writing, C1): the check before
/// publishing reads the whole file, finds them, that block is fetched again,
/// and the file takes its name only once it is exact.
///
/// On one connection, so what the origin sends is what it was asked for, to
/// the byte. On several, splits near the end cut live responses the origin
/// had already written, and the block fetched again has a tail and splits of
/// its own: 1 MiB + 352 KB over the bound once on Windows under load
/// (Linux RC1, r20). `..._asks_for_no_other_kept_byte` holds that to the
/// requests themselves.
#[tokio::test]
async fn bytes_changed_after_the_resume_checked_them_are_caught_before_publishing() {
    let one = SessionConfig { boost: BoostMode::SingleConnection, ..cfg() };
    let c = changed_after_the_resume("after-resume", one).await;
    let sent = c.o.stats().body_bytes_sent.load(Ordering::Relaxed) - c.sent_before;
    let left = c.body.len() as u64 - c.restored;
    assert!(sent >= left + 4096 && sent <= left + MIB + 128 * 1024, "sent {sent} for {left} left and one block");
}

/// The same on as many connections as a download uses, splits and all: of
/// what the resume kept, only the changed block is asked for again.
#[tokio::test]
async fn bytes_changed_after_the_resume_checked_them_are_caught_and_asks_for_no_other_kept_byte() {
    let c = changed_after_the_resume("after-resume-split", cfg()).await;
    let mut others = c.kept.clone();
    for b in &c.damaged {
        others.remove(*b);
    }
    let asked: Vec<ByteRange> = c.o.stats().requests()[c.asked_before..]
        .iter()
        .map(|r| {
            let range = r.range.as_deref().and_then(|r| r.strip_prefix("bytes=")).expect("a range");
            let (from, to) = range.split_once('-').unwrap();
            ByteRange::new(from.parse().unwrap(), to.parse().map_or(c.body.len() as u64, |to: u64| to + 1))
        })
        // The one-byte request that asks what the server is may be of a kept byte.
        .filter(|r| r.len() > 1)
        .collect();
    assert!(!asked.is_empty());
    let asked = not_witnesses(&asked, &others, c.body.len() as u64);
    let again: Vec<(&ByteRange, u64)> = asked.iter().map(|r| (r, within(&others, *r))).filter(|(_, n)| *n > 0).collect();
    assert!(again.is_empty(), "kept {:?} (changed {:?}), yet asked for again: {again:?}", c.kept, c.damaged);
    let mut changed_blocks = RangeSet::new();
    for b in &c.damaged {
        changed_blocks.insert(*b);
    }
    let changed: u64 = asked.iter().map(|r| within(&changed_blocks, *r)).sum();
    assert!(changed > 0, "the changed block was fetched again: asked {asked:?}");
}

/// A resume whose kept bytes changed under it.
struct Changed {
    o: TestOrigin,
    body: bytes::Bytes,
    /// What the resume kept and checked, all of it.
    kept: RangeSet,
    restored: u64,
    /// The blocks the change touched.
    damaged: Vec<ByteRange>,
    sent_before: u64,
    asked_before: usize,
}

/// A download stopped past 2 MiB, resumed with `resume_cfg`, and 4 KiB of
/// what the resume kept changed by another program once it is under way; it
/// runs to its end and is published exact.
async fn changed_after_the_resume(tag: &str, resume_cfg: SessionConfig) -> Changed {
    let (o, body) = origin(6 * MIB as usize + 17, 3_000_000).await;
    let out = Out::new(tag);
    interrupted(&o, &out, 2 * MIB).await;
    let committed = saved(&out).await.committed;
    let r = *committed.iter().find(|r| r.len() >= 8192).unwrap();
    let at = r.start + r.len() / 2 - 2048;
    let mut damaged = vec![block_of(at)];
    if block_of(at + 4095) != damaged[0] {
        damaged.push(block_of(at + 4095));
    }

    // Another program holds the part open for writing, sharing everything.
    let held = std::fs::OpenOptions::new().read(true).write(true).open(out.part()).unwrap();
    let sent_before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let asked_before = o.stats().requests().len();
    let session = DownloadSession::prepare(request(&o, &out), resume_cfg, link()).await.unwrap();
    let restored = session.restored_bytes();
    assert_eq!(restored, committed.total_bytes(), "nothing is damaged yet");
    let progress = Arc::new(AtomicU64::new(0));
    let seen = progress.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    // Under way again, then the kept bytes change.
    let until = Instant::now() + Duration::from_secs(30);
    while progress.load(Ordering::Relaxed) < restored + 256 * 1024 {
        assert!(Instant::now() < until, "the resume never got going");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(progress.load(Ordering::Relaxed) < body.len() as u64, "finished before the change: slow the origin");
    flip_through(&held, at, 4096);
    let summary = running.await.unwrap().unwrap();
    drop(held);
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body), "a file damaged after its resume was published");
    assert!(!summary.integrity.guarded, "another program could write it: {:?}", summary.integrity);
    assert_eq!(summary.integrity.checked_beside, 0, "unguarded, nothing read beside the transfer is trusted: {:?}", summary.integrity);
    Changed { o, body, kept: committed, restored, damaged, sent_before, asked_before }
}

/// C1: while it downloads, no other program can write the part file (reading
/// stays open to all), so what the read beside the transfer checked is still
/// on disk at publishing.
/// Windows: Linux has no sharing modes, and the whole file is read again
/// before it is published instead (the two tests below).
#[cfg(windows)]
#[tokio::test]
async fn no_other_program_can_write_the_part_while_it_downloads() {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let (o, body) = origin(6 * MIB as usize + 5, 3_000_000).await;
    let out = Out::new("guarded");
    let session = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap();
    let progress = Arc::new(AtomicU64::new(0));
    let seen = progress.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(30);
    while progress.load(Ordering::Relaxed) < MIB {
        assert!(Instant::now() < until, "never got going");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(progress.load(Ordering::Relaxed) < body.len() as u64, "finished too soon: slow the origin");
    let e = std::fs::OpenOptions::new().read(true).write(true).open(out.part()).expect_err("another program opened the part for writing");
    assert_eq!(e.raw_os_error(), Some(ERROR_SHARING_VIOLATION), "{e}");
    let reader = std::fs::File::open(out.part()).expect("reading the part stays open to others");
    drop(reader);
    let summary = running.await.unwrap().unwrap();
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body));
    assert!(summary.integrity.guarded, "{:?}", summary.integrity);
}

/// C1, the one read: a guarded download's blocks are checked in the read
/// beside the transfer, and the check before publishing reads only what that
/// read could not vouch for. Every byte is checked once; the file is exact.
#[tokio::test]
async fn the_check_before_publishing_reads_only_what_the_read_beside_the_transfer_did_not_check() {
    let (o, body) = origin(8 * MIB as usize + 13, 6_000_000).await;
    let out = Out::new("one-read");
    let summary = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body));
    let r = &summary.integrity;
    if !cfg!(windows) {
        // Nothing keeps other programs from writing the part here, so every
        // byte is read again at the publish.
        assert!(!r.guarded && r.read_at_publish == body.len() as u64, "{r:?}");
        return;
    }
    assert!(r.guarded, "{r:?}");
    assert!(r.checked_beside > 0, "nothing was checked beside the transfer: {r:?}");
    assert_eq!(r.checked_beside + r.read_at_publish, body.len() as u64, "every byte checked once: {r:?}");
    assert!(r.read_at_publish < body.len() as u64 / 2, "most of the file was read again: {r:?}");
    // Nothing here is a source digest: no checksum was given.
    assert_eq!(summary.verify, Default::default());
}

/// C1: a resumed download's kept bytes are checked before they are trusted
/// (the resume's check), and again in the read beside the transfer; the
/// publish read is still only what that read did not check.
#[tokio::test]
async fn a_resumed_download_is_checked_in_one_read_beside_the_transfer_too() {
    let (o, body) = origin(6 * MIB as usize + 21, 3_000_000).await;
    let out = Out::new("one-read-resumed");
    interrupted(&o, &out, 2 * MIB).await;
    let session = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap();
    assert!(session.restored_bytes() > 0);
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body));
    let r = &summary.integrity;
    if !cfg!(windows) {
        assert!(!r.guarded && r.read_at_publish == body.len() as u64, "{r:?}");
        return;
    }
    assert!(r.guarded && r.checked_beside > 0, "{r:?}");
    assert_eq!(r.checked_beside + r.read_at_publish, body.len() as u64, "{r:?}");
}

/// A manifest an earlier build wrote has no record: its bytes are kept as
/// they always were (on the sampled check), and claimed as they are now, so
/// a later change to them is caught like any other.
#[tokio::test]
async fn a_manifest_without_a_record_resumes_as_before_and_is_checked_from_then_on() {
    let (o, body) = origin(5 * MIB as usize + 3, 3_000_000).await;
    let out = Out::new("legacy");
    interrupted(&o, &out, 2 * MIB).await;
    let mut m = saved(&out).await;
    m.blocks = None;
    out.store().discard_written().await;
    out.store().save(&m).await.unwrap();
    out.store().save(&m).await.unwrap();
    let committed = m.committed.clone();

    let session = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap();
    assert_eq!(session.restored_bytes(), committed.total_bytes(), "kept as before");
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body));
}

/// Bytes an earlier build's manifest kept are never promoted: their claims
/// are made from the disk at the resume, and the record keeps saying so
/// (`adopted`) through later resumes, while what this build writes is its
/// own. A change made to them after that resume is still caught, that block
/// alone fetched again. Nothing here is a source digest.
#[tokio::test]
async fn bytes_an_earlier_build_kept_stay_marked_as_claimed_from_the_disk() {
    // Far more than the two stops ask for: on a busy machine the first one
    // comes late (3 MiB late once), and the second is counted from there.
    let (o, body) = origin(16 * MIB as usize + 3, 3_000_000).await;
    let out = Out::new("legacy-mark");
    interrupted(&o, &out, 2 * MIB).await;
    let mut m = saved(&out).await;
    m.blocks = None;
    out.store().discard_written().await;
    out.store().save(&m).await.unwrap();
    let legacy = m.committed.clone();

    // This build resumes it and is stopped again, further on.
    interrupted(&o, &out, legacy.total_bytes() + 2 * MIB).await;
    let m = saved(&out).await;
    let book = BlockBook::from_record(m.blocks.as_ref().expect("a record"), m.identity.size).expect("one this build reads");
    assert_eq!(*book.adopted(), intersect(&legacy, &m.committed), "the earlier build's bytes, and only they, are marked");
    let mut written_here = m.committed.clone();
    for r in legacy.iter() {
        written_here.remove(*r);
    }
    assert!(written_here.total_bytes() >= MIB, "this build wrote some of it: {written_here:?}");
    assert_eq!(intersect(book.adopted(), &written_here).total_bytes(), 0, "nothing this build wrote is marked");

    let at = legacy.iter().next().unwrap().start + 8192;
    flip(&out.part(), at, 4096);
    let session = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap();
    assert_eq!(session.restored_bytes(), m.committed.total_bytes() - within(&m.committed, block_of(at)), "the changed block alone is let go");
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body));
    assert!(summary.verified_by.is_none(), "claims made from the disk are no source digest");
}

/// A part file cut short by another program between sessions: what it still
/// holds is kept, the blocks it no longer holds are fetched again (before,
/// the read failed and the download started over). The file is exact.
///
/// On one connection, so what the origin sends is what it was asked for, to
/// the byte. Several split each other's live responses near the end and cut
/// them at the seam, and what arrives until the cut connection has closed is
/// thrown away: the price of a faster finish, 8 to 114 KB for this file on an
/// idle machine and up to 557 KB on a busy one (measured, 104), and no word
/// about what was kept. `..._asks_for_nothing_it_kept` holds that to the
/// requests themselves.
#[tokio::test]
async fn a_part_file_cut_short_between_sessions_keeps_what_it_still_holds() {
    let one = SessionConfig { boost: BoostMode::SingleConnection, ..cfg() };
    let Resumed { o, body, kept, got, sent_before, .. } = resumed_after_a_cut_part("cut-short", one).await;
    let kept = kept.total_bytes();
    assert_eq!(got, sha(&body));
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - sent_before;
    assert!(sent <= body.len() as u64 - kept + 128 * 1024, "sent {sent}; only what was not kept is fetched again");
}

/// `asked` without the 16 KiB before each boundary of `kept` a resume went on
/// from, each asked at most once (B-28's witness of the bytes kept there).
fn not_witnesses(asked: &[ByteRange], kept: &RangeSet, total: u64) -> Vec<ByteRange> {
    let a: Vec<(u64, u64)> = asked.iter().map(|r| (r.start, r.end)).collect();
    let k: Vec<(u64, u64)> = kept.iter().map(|r| (r.start, r.end)).collect();
    let (rest, _) = voltget_testserver::without_resume_witnesses(&a, &k, total).unwrap_or_else(|e| panic!("{e}"));
    rest.into_iter().map(|(s, e)| ByteRange::new(s, e)).collect()
}

/// The same on as many connections as a download uses, splits and all: no
/// request asks for a byte that was kept, but for the witness of each
/// boundary the resume went on from.
#[tokio::test]
async fn a_resume_after_a_cut_part_asks_for_nothing_it_kept() {
    let Resumed { o, body, kept, got, asked_before, .. } = resumed_after_a_cut_part("cut-short-split", cfg()).await;
    assert_eq!(got, sha(&body));
    let asked: Vec<ByteRange> = o.stats().requests()[asked_before..]
        .iter()
        .map(|r| {
            let range = r.range.as_deref().and_then(|r| r.strip_prefix("bytes=")).expect("a range");
            let (from, to) = range.split_once('-').unwrap();
            ByteRange::new(from.parse().unwrap(), to.parse().map_or(body.len() as u64, |to: u64| to + 1))
        })
        // The one-byte request that asks what the server is may be of a kept byte.
        .filter(|r| r.len() > 1)
        .collect();
    assert!(!asked.is_empty());
    let asked = not_witnesses(&asked, &kept, body.len() as u64);
    let again: Vec<(&ByteRange, u64)> = asked.iter().map(|r| (r, within(&kept, *r))).filter(|(_, n)| *n > 0).collect();
    assert!(again.is_empty(), "kept {kept:?}, yet asked for again: {again:?}");
}

/// A resume that ran to its end.
struct Resumed {
    o: TestOrigin,
    body: bytes::Bytes,
    /// What it kept of the first session.
    kept: RangeSet,
    /// The finished file's SHA-256.
    got: String,
    /// What the origin had sent, and been asked, before it.
    sent_before: u64,
    asked_before: usize,
}

/// A download stopped past 3 MiB, its part file cut to 2 MiB and a little by
/// another program, and resumed with `resume_cfg` to its end.
async fn resumed_after_a_cut_part(tag: &str, resume_cfg: SessionConfig) -> Resumed {
    let (o, body) = origin(6 * MIB as usize + 77, 3_000_000).await;
    let out = Out::new(tag);
    interrupted(&o, &out, 3 * MIB).await;
    let m = saved(&out).await;
    let cut = 2 * MIB + 12_345;
    std::fs::OpenOptions::new().write(true).open(out.part()).unwrap().set_len(cut).unwrap();
    let mut whole_blocks = RangeSet::new();
    whole_blocks.insert(ByteRange::new(0, cut / MIB * MIB));
    let kept = intersect(&m.committed, &whole_blocks);
    assert!(kept.total_bytes() >= MIB, "something before the cut was committed: {:?}", m.committed);

    let sent_before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let asked_before = o.stats().requests().len();
    let session = DownloadSession::prepare(request(&o, &out), resume_cfg, link()).await.unwrap();
    assert_eq!(session.restored_bytes(), kept.total_bytes(), "what the part still holds is kept, not a fresh start");
    let summary = session.run(|_| {}).await.unwrap();
    let got = sha(&std::fs::read(&summary.destination).unwrap());
    Resumed { o, body, kept, got, sent_before, asked_before }
}

/// One stream (an origin that ignores ranges): a block damaged before the
/// file takes its name means the stream again, and the file is exact.
#[tokio::test]
async fn a_stream_damaged_before_publishing_is_fetched_again() {
    let body = Behaviour::pseudo_random(3 * MIB as usize + 5);
    let mut b = Behaviour::serving(body.clone());
    b.support_ranges = false;
    b.throttle_bps = Some(2_000_000);
    let o = TestOrigin::start(b).await.unwrap();
    let out = Out::new("stream");
    let session = DownloadSession::prepare(request(&o, &out), cfg(), link()).await.unwrap();
    let progress = Arc::new(AtomicU64::new(0));
    let seen = progress.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(30);
    while progress.load(Ordering::Relaxed) < MIB {
        assert!(Instant::now() < until, "the stream never got going");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Well behind what is flushed already (the stream buffers 256 KiB).
    flip(&out.part(), 4096, 4096);
    let summary = running.await.unwrap().unwrap();
    assert_eq!(sha(&std::fs::read(&summary.destination).unwrap()), sha(&body), "a damaged stream was published");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    assert!(sent >= 2 * body.len() as u64 - MIB, "the stream was not fetched again: {sent}");
}
