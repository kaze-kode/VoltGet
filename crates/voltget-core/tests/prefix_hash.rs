// SPDX-License-Identifier: AGPL-3.0-only
//! The checksums a finished file is checked against are hashed over its
//! gap-free start while it downloads (ENG-063), and only what was not hashed
//! yet is read at completion. Whatever happens to the transfer (a pause, a
//! crash, a restart, a file published before the last stop), the digest that
//! is checked is the digest of the bytes the file holds.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::{PublishedFile, ResumeManifest, ResumeStore};
use voltget_core::scheduler::{ByteRange, RangeSet};
use voltget_core::session::{DigestAlgorithm, DownloadRequest, DownloadSession, DownloadSummary, ExpectedDigest, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn link(if_index: u32) -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: format!("HashLink{if_index}"),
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

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() }
}

/// A destination of its own; the file, its part file and its resume state
/// removed afterwards.
struct Out(PathBuf);

impl Out {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-prefix-{tag}-{}-{nanos}.bin", std::process::id())))
    }

    fn part(&self) -> PathBuf {
        voltget_core::partial::part_path(&self.0)
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.part());
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn sha256(b: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(b))
}

fn digest(a: DigestAlgorithm, b: &[u8]) -> String {
    use sha2::Digest as _;
    match a {
        DigestAlgorithm::Sha256 => sha256(b),
        DigestAlgorithm::Sha512 => hex::encode(sha2::Sha512::digest(b)),
        DigestAlgorithm::Md5 => hex::encode(md5::Md5::digest(b)),
    }
}

/// An origin slow enough that the transfer takes a few seconds.
async fn slow_origin(body: &bytes::Bytes, bps: u64) -> TestOrigin {
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(bps);
    TestOrigin::start(b).await.unwrap()
}

fn with_sha256(o: &TestOrigin, out: &Out, body: &[u8]) -> DownloadRequest {
    let mut req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
    req.expected_sha256 = Some(sha256(body));
    req
}

/// Every byte of the file is accounted for once: hashed while it downloaded,
/// or read at completion.
fn assert_hashed_once(s: &DownloadSummary, total: u64) {
    assert_eq!(s.verify.hashed_during_transfer + s.verify.read_at_completion, total, "{:?}", s.verify);
}

/// Run the first attempt until `at` bytes are committed, then stop it the
/// way `stop` says.
async fn first_attempt_until(req: DownloadRequest, at: u64, crash: bool) -> u64 {
    let store = ResumeStore::for_destination(&req.destination);
    let session = DownloadSession::prepare(req, cfg(), link(971)).await.unwrap();
    let handle = session.handle();
    let seen = Arc::new(AtomicU64::new(0));
    let s2 = seen.clone();
    let task = tokio::spawn(session.run(move |snap| {
        s2.store(snap.committed_bytes, Ordering::Relaxed);
        if !crash && snap.committed_bytes >= at {
            handle.cancel();
        }
    }));
    if crash {
        for _ in 0..600 {
            if seen.load(Ordering::Relaxed) >= at {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A crash leaves what the last checkpoint made durable: wait until
        // one holds the file's start, so there is a start to restore.
        for _ in 0..100 {
            if let Ok(Some(m)) = store.load().await {
                if m.committed.iter().next().is_some_and(|r| r.start == 0) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The process dies: nothing after this line of the run happens.
        task.abort();
        let _ = task.await;
    } else {
        let e = task.await.unwrap().expect_err("paused");
        assert!(matches!(e, Error::Cancelled), "{e:?}");
    }
    seen.load(Ordering::Relaxed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_supplied_sha256_is_hashed_while_the_file_downloads() {
    let body = Behaviour::pseudo_random(8 * MIB + 7);
    let o = slow_origin(&body, 6_000_000).await;
    let out = Out::new("sha256");
    let s = DownloadSession::prepare(with_sha256(&o, &out, &body), cfg(), link(970)).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(s.sha256.as_deref(), Some(sha256(&body).as_str()));
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "the file is not byte-exact");
    assert_eq!(s.verify.fallback, None);
    assert!(s.verify.hashed_during_transfer > 0, "nothing was hashed during the transfer: {:?}", s.verify);
    assert!(s.verify.read_at_completion < body.len() as u64, "the whole file was read at completion: {:?}", s.verify);
    assert_hashed_once(&s, body.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sha512_and_md5_are_hashed_while_the_file_downloads() {
    let body = Behaviour::pseudo_random(6 * MIB + 3);
    let o = slow_origin(&body, 6_000_000).await;
    for algorithm in [DigestAlgorithm::Sha512, DigestAlgorithm::Md5] {
        let out = Out::new(algorithm.name());
        let mut req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
        req.expected_digest = Some(ExpectedDigest { algorithm, hex: digest(algorithm, &body).to_uppercase() });
        let s = DownloadSession::prepare(req, cfg(), link(972)).await.unwrap().run(|_| {}).await.unwrap();
        assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "{}: the file is not byte-exact", algorithm.name());
        assert_eq!(s.verify.fallback, None, "{}", algorithm.name());
        assert!(s.verify.hashed_during_transfer > 0, "{}: {:?}", algorithm.name(), s.verify);
        assert_hashed_once(&s, body.len() as u64);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_checksum_hashed_during_the_transfer_still_fails_the_download() {
    let body = Behaviour::pseudo_random(4 * MIB);
    let o = slow_origin(&body, 6_000_000).await;
    for algorithm in [DigestAlgorithm::Sha256, DigestAlgorithm::Sha512, DigestAlgorithm::Md5] {
        let out = Out::new(&format!("wrong-{}", algorithm.name()));
        let mut req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
        let mut other = body.to_vec();
        other[body.len() - 1] ^= 1;
        match algorithm {
            DigestAlgorithm::Sha256 => req.expected_sha256 = Some(sha256(&other)),
            a => req.expected_digest = Some(ExpectedDigest { algorithm: a, hex: digest(a, &other) }),
        }
        let e = DownloadSession::prepare(req, cfg(), link(973)).await.unwrap().run(|_| {}).await.unwrap_err();
        assert!(matches!(e, Error::Integrity(_)), "{}: {e:?}", algorithm.name());
        assert!(!out.0.exists(), "{}: a file that failed its check took its name", algorithm.name());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_download_hashes_its_restored_start_again_on_resume() {
    let body = Behaviour::pseudo_random(8 * MIB + 1);
    let o = slow_origin(&body, 4_000_000).await;
    let out = Out::new("pause");
    first_attempt_until(with_sha256(&o, &out, &body), 3 * MIB as u64, false).await;

    let session = DownloadSession::prepare(with_sha256(&o, &out, &body), cfg(), link(971)).await.unwrap();
    let restored = session.restored_bytes();
    assert!(restored > 0 && restored < body.len() as u64, "restored {restored}");
    let s = session.run(|_| {}).await.unwrap();
    assert_eq!(s.sha256.as_deref(), Some(sha256(&body).as_str()));
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "the resumed file is not byte-exact");
    // The restored bytes are hashed again, from byte 0, beside the transfer.
    assert!(s.verify.hashed_during_transfer > 0, "{:?}", s.verify);
    assert_hashed_once(&s, body.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crashed_download_hashes_from_the_first_byte_on_restart() {
    let body = Behaviour::pseudo_random(8 * MIB + 5);
    let o = slow_origin(&body, 4_000_000).await;
    let out = Out::new("crash");
    first_attempt_until(with_sha256(&o, &out, &body), 3 * MIB as u64, true).await;

    let session = DownloadSession::prepare(with_sha256(&o, &out, &body), cfg(), link(971)).await.unwrap();
    assert!(session.restored_bytes() > 0, "nothing restored after the crash");
    let s = session.run(|_| {}).await.unwrap();
    assert_eq!(s.sha256.as_deref(), Some(sha256(&body).as_str()));
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "the restarted file is not byte-exact");
    assert_hashed_once(&s, body.len() as u64);
}

/// What is checked is what the part file holds, not what the resume state
/// says it holds: a byte changed on disk between a crash and the restart
/// is never published, though no write of this run touched it.
///
/// C1 (ENG-062 + ENG-063 together): with the block record the crash left,
/// the resume's block check finds the change first and fetches that block
/// again, so the file is exact and its checksum matches. With a record this
/// build cannot read (an earlier build's), the changed bytes are kept and
/// claimed as they are; then only the restored bytes hashed again stand
/// between the change and the name, and the checksum fails the download.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restored_byte_changed_on_disk_fails_the_check() {
    let body = Behaviour::pseudo_random(8 * MIB + 9);
    let o = slow_origin(&body, 4_000_000).await;
    for legacy in [false, true] {
        let out = Out::new(if legacy { "changed-legacy" } else { "changed" });
        first_attempt_until(with_sha256(&o, &out, &body), 3 * MIB as u64, true).await;

        let store = ResumeStore::for_destination(&out.0);
        let mut m = store.load().await.unwrap().expect("a manifest");
        let first = m.committed.iter().next().copied().expect("something committed");
        assert_eq!(first.start, 0, "the start is committed");
        if legacy {
            m.blocks = None;
            store.discard_written().await;
            store.save(&m).await.unwrap();
        } else {
            assert!(m.blocks.is_some(), "the crash left no block record");
        }
        {
            use std::io::{Read, Seek, SeekFrom, Write};
            let at = first.end / 2;
            // The aborted run's workers let go of the part file shortly after
            // (a real crash lets go at once); until then its writer lets no
            // other program write it (C1).
            let until = std::time::Instant::now() + Duration::from_secs(30);
            let mut f = loop {
                match std::fs::OpenOptions::new().read(true).write(true).open(out.part()) {
                    Ok(f) => break f,
                    Err(e) if e.raw_os_error() == Some(32) && std::time::Instant::now() < until => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(e) => panic!("the part file stayed held after the crash: {e}"),
                }
            };
            let mut b = [0u8; 1];
            f.seek(SeekFrom::Start(at)).unwrap();
            f.read_exact(&mut b).unwrap();
            f.seek(SeekFrom::Start(at)).unwrap();
            f.write_all(&[b[0] ^ 0x5a]).unwrap();
        }
        // The resume check's two sampled windows would catch the change now
        // and then, and start over: withheld.
        let mut req = with_sha256(&o, &out, &body);
        req.content_proven = true;
        let ran = DownloadSession::prepare(req, cfg(), link(971)).await.unwrap().run(|_| {}).await;
        if legacy {
            let e = ran.unwrap_err();
            assert!(matches!(e, Error::Integrity(_)), "{e:?}");
            assert!(!out.0.exists(), "a file that failed its check took its name");
        } else {
            let s = ran.expect("the changed block is fetched again");
            assert_eq!(s.sha256.as_deref(), Some(sha256(&body).as_str()));
            assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "the file is not byte-exact");
        }
    }
}

/// A download published before the last stop (ENG-061) is not downloaded
/// again: its checksum is hashed over the whole file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adopted_published_file_is_hashed_whole() {
    let body = Behaviour::pseudo_random(3 * MIB + 11);
    let o = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = Out::new("adopted");
    let session = DownloadSession::prepare(with_sha256(&o, &out, &body), cfg(), link(974)).await.unwrap();
    let identity = session.identity().clone();
    let first = session.run(|_| {}).await.unwrap();
    assert_hashed_once(&first, body.len() as u64);
    let Some(published) = PublishedFile::of(&out.0) else {
        eprintln!("SKIP: no file ids on this file system");
        return;
    };
    let mut m = ResumeManifest::new("dl-adopted", o.file_url(), identity, out.0.clone());
    let mut all = RangeSet::new();
    all.insert(ByteRange::new(0, first.total_bytes));
    m.set_committed(all);
    m.published = Some(published);
    ResumeStore::for_destination(&out.0).save(&m).await.unwrap();

    let s = DownloadSession::prepare(with_sha256(&o, &out, &body), cfg(), link(974)).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(s.destination, out.0);
    assert_eq!(s.sha256.as_deref(), Some(sha256(&body).as_str()));
    assert_eq!(s.verify.hashed_during_transfer, 0, "{:?}", s.verify);
    assert_eq!(s.verify.read_at_completion, body.len() as u64, "{:?}", s.verify);
}

/// Without a checksum to check, nothing is hashed.
#[tokio::test]
async fn without_a_checksum_nothing_is_hashed() {
    let body = Behaviour::pseudo_random(2 * MIB);
    let o = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = Out::new("none");
    let req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
    let s = DownloadSession::prepare(req, cfg(), link(975)).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(s.sha256, None);
    assert_eq!(s.verify, Default::default());
}

#[cfg(not(windows))]
fn cpu_seconds() -> f64 {
    voltget_testserver::proc_stats::cpu_seconds()
}

#[cfg(windows)]
fn cpu_seconds() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    // SAFETY: the current process's pseudo-handle and four valid out-pointers.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) } == 0 {
        return f64::NAN;
    }
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
    t(k) + t(u)
}

#[cfg(not(windows))]
fn private_bytes() -> u64 {
    voltget_testserver::proc_stats::private_bytes()
}

#[cfg(windows)]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a zeroed struct of the documented size and the current process.
    unsafe {
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        m.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut m as *mut _ as *mut _, m.cb) == 0 {
            return 0;
        }
        m.PrivateUsage as u64
    }
}

/// Bytes this process has read and written through I/O calls
/// (`ReadTransferCount`, `WriteTransferCount`): files, and whatever else
/// Windows counts there.
fn io_bytes() -> (u64, u64) {
    #[cfg(not(windows))]
    return voltget_testserver::proc_stats::io_bytes();
    #[cfg(windows)]
    io_bytes_windows()
}

#[cfg(windows)]
fn io_bytes_windows() -> (u64, u64) {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};
    // SAFETY: a zeroed plain-data out-struct for the current process.
    unsafe {
        let mut c: IO_COUNTERS = std::mem::zeroed();
        if GetProcessIoCounters(GetCurrentProcess(), &mut c) == 0 {
            return (0, 0);
        }
        (c.ReadTransferCount, c.WriteTransferCount)
    }
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
}

/// What the process spent between [`Meter::start`] and [`Meter::end`]: CPU
/// time, the most private memory it held above where it started (sampled
/// every 20 ms), and the bytes it read and wrote.
struct Meter {
    cpu: f64,
    io: (u64, u64),
    base: u64,
    peak: Arc<AtomicU64>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    sampler: Option<std::thread::JoinHandle<()>>,
}

impl Meter {
    fn start() -> Self {
        let base = private_bytes();
        let peak = Arc::new(AtomicU64::new(base));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sampler = std::thread::spawn({
            let (peak, stop) = (peak.clone(), stop.clone());
            move || {
                while !stop.load(Ordering::Relaxed) {
                    peak.fetch_max(private_bytes(), Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });
        Self { cpu: cpu_seconds(), io: io_bytes(), base, peak, stop, sampler: Some(sampler) }
    }

    /// CPU seconds, peak private MiB above the start, MiB read, MiB written.
    fn end(mut self) -> (f64, f64, f64, f64) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.sampler.take().unwrap().join();
        let peak = self.peak.load(Ordering::Relaxed).max(private_bytes());
        let (r, w) = io_bytes();
        let mib = |b: u64| b as f64 / MIB as f64;
        (cpu_seconds() - self.cpu, mib(peak.saturating_sub(self.base)), mib(r - self.io.0), mib(w - self.io.1))
    }
}

/// For the benchmark's R: read `part` from byte 0 through a handle of its
/// own, in 4 MiB steps, up to as many bytes as the download has committed,
/// until `done`. What it read.
fn side_reader(part: PathBuf, committed: Arc<AtomicU64>, done: Arc<std::sync::atomic::AtomicBool>) -> std::thread::JoinHandle<u64> {
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut f = loop {
            if done.load(Ordering::Relaxed) {
                return 0;
            }
            match std::fs::File::open(&part) {
                Ok(f) => break f,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        };
        let step = 4 * MIB as u64;
        let mut buf = vec![0u8; step as usize];
        let mut at = 0u64;
        while !done.load(Ordering::Relaxed) {
            if committed.load(Ordering::Relaxed) >= at + step {
                if f.read_exact(&mut buf).is_err() {
                    break;
                }
                at += step;
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        at
    })
}

/// The measurement behind ENG-063, on a file of `PREFIX_BENCH_GIB` GiB
/// (default 4), `PREFIX_BENCH_REPS` times (default 3), on the loopback at
/// full speed and with the origin capped at 100 MB/s. Each repetition
/// downloads the file twice: once without a checksum, whose finished file is
/// then hashed whole, which is exactly what completion did before (A), and
/// once with the checksum hashed beside the transfer (B). R, for a
/// diagnosis, is A with the test reading the part file through a handle of
/// its own behind the transfer, as the hasher does, without hashing.
/// `PREFIX_BENCH_CONDS` (`loopback,100MBps`) and `PREFIX_BENCH_VARIANTS`
/// (`A,B`) choose; the order rotates between repetitions. Per download: the
/// transfer's time and the checks' time after the last byte, what the whole
/// of it (A's hashing included) cost the process in CPU, private memory and
/// I/O, the disk writer's own time in writes and syncs, and wall-clock marks
/// to line up with the system's disk counters. Release build:
/// `cargo test --release -p voltget-core --test prefix_hash four_gib -- --ignored --nocapture --test-threads 1`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a 4 GiB measurement; run by hand in a release build"]
async fn four_gib_completion_verify_time() {
    let gib: u64 = std::env::var("PREFIX_BENCH_GIB").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
    let reps: u32 = std::env::var("PREFIX_BENCH_REPS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let dir = std::env::var("PREFIX_BENCH_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    let total = gib * 1024 * 1024 * 1024;
    let truth = tokio::task::spawn_blocking(move || {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        let mut buf = vec![0u8; MIB];
        let mut at = 0u64;
        while at < total {
            let n = (total - at).min(MIB as u64) as usize;
            for (i, b) in buf[..n].iter_mut().enumerate() {
                *b = voltget_testserver::virtual_byte(at + i as u64);
            }
            h.update(&buf[..n]);
            at += n as u64;
        }
        hex::encode(h.finalize())
    })
    .await
    .unwrap();
    let conds = std::env::var("PREFIX_BENCH_CONDS").unwrap_or_else(|_| "loopback,100MBps".into());
    let variants = std::env::var("PREFIX_BENCH_VARIANTS").unwrap_or_else(|_| "A,B".into());
    let variants: Vec<&str> = variants.split(',').collect();
    println!("\nBENCH\tcondition\trep\tvariant\telapsed_s\tMBps\tverify_at_completion_s\tend_to_end_s\tread_at_completion_MiB\thashed_during_MiB\tfallback\tcpu_s\tpeak_private_MiB\tio_read_MiB\tio_write_MiB\tstart_unix_ms\tend_unix_ms\twrites\twrite_s\tsyncs\tsync_s\tside_read_MiB");
    for (cond, cap) in [("loopback", None), ("100MBps", Some(100_000_000u64))] {
        if !conds.split(',').any(|c| c == cond) {
            continue;
        }
        let mut b = Behaviour::serving(Vec::<u8>::new());
        b.virtual_len = Some(total);
        b.origin_capacity_bps = cap;
        let o = TestOrigin::start(b).await.unwrap();
        for rep in 1..=reps {
            let mut order = variants.clone();
            order.rotate_left((rep as usize - 1) % variants.len());
            for variant in order {
                let out = Out(dir.join(format!("voltget-prefix-bench-{}-{cond}-{rep}-{variant}.bin", std::process::id())));
                let mut req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
                if variant == "B" {
                    req.expected_sha256 = Some(truth.clone());
                }
                let began_ms = unix_ms();
                let began = std::time::Instant::now();
                let meter = Meter::start();
                let committed = Arc::new(AtomicU64::new(0));
                let disk = Arc::new(std::sync::Mutex::new(voltget_core::disk::DiskTiming::default()));
                let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let side = (variant == "R").then(|| side_reader(out.part(), committed.clone(), done.clone()));
                let s = DownloadSession::prepare(req, SessionConfig::default(), link(976))
                    .await
                    .unwrap()
                    .run({
                        let (committed, disk) = (committed.clone(), disk.clone());
                        move |snap| {
                            committed.store(snap.committed_bytes, Ordering::Relaxed);
                            *disk.lock().unwrap() = snap.boost.disk;
                        }
                    })
                    .await
                    .unwrap();
                done.store(true, Ordering::Relaxed);
                let side_read = side.map_or(0, |t| t.join().unwrap());
                let disk = *disk.lock().unwrap();
                let (verify, read, during, fallback) = if variant != "B" {
                    // What completion did before: the finished file hashed whole.
                    let began = std::time::Instant::now();
                    let got = voltget_core::session::digest_file(&out.0, DigestAlgorithm::Sha256).await.unwrap();
                    let t = began.elapsed();
                    assert_eq!(got, truth, "the file is not the origin's");
                    (t, total, 0, None)
                } else {
                    assert_eq!(s.sha256.as_deref(), Some(truth.as_str()));
                    assert_hashed_once(&s, total);
                    (s.verify.completion, s.verify.read_at_completion, s.verify.hashed_during_transfer, s.verify.fallback)
                };
                let end_to_end = began.elapsed().as_secs_f64();
                let (cpu, peak, io_r, io_w) = meter.end();
                let secs = s.elapsed.as_secs_f64();
                println!(
                    "BENCH\t{cond}\t{rep}\t{variant}\t{secs:.3}\t{:.1}\t{:.3}\t{end_to_end:.3}\t{:.1}\t{:.1}\t{}\t{cpu:.2}\t{peak:.1}\t{io_r:.1}\t{io_w:.1}\t{began_ms}\t{}\t{}\t{:.3}\t{}\t{:.3}\t{:.1}",
                    total as f64 / secs / 1e6,
                    verify.as_secs_f64(),
                    read as f64 / MIB as f64,
                    during as f64 / MIB as f64,
                    fallback.unwrap_or("-"),
                    unix_ms(),
                    disk.writes,
                    disk.write_micros as f64 / 1e6,
                    disk.syncs,
                    disk.sync_micros as f64 / 1e6,
                    side_read as f64 / MIB as f64
                );
                drop(out);
                // The deleted file's pages, and the disk's write cache, settle
                // before the next download.
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}
