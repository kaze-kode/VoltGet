// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-062 engineering measurement (VoltGet only, not Phase 6): a fresh
//! download and an interrupted one resumed, timed end to end, with the
//! process's CPU time. Public API only, so the same file builds on the commit
//! before ENG-062 and on ENG-062 itself. Release build:
//! `BI_BENCH_LABEL=A cargo test --release -p voltget-core --test block_integrity_bench -- --ignored --nocapture --test-threads 1`
//!
//! C1 (ENG-062 + ENG-063 as one pipeline): `tail_s` is the time from the last
//! byte committed to the end of the run, the cost of the checks before the
//! file takes its name; `BI_BENCH_SHA=1` gives each download its SHA-256 to
//! meet. Still public API only, so it builds on W1, the merged union and C1.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1063),
        ipv6_if_index: 1063,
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

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The process's CPU time so far, user + kernel.
#[cfg(not(windows))]
fn cpu() -> Duration {
    Duration::from_secs_f64(voltget_testserver::proc_stats::cpu_seconds())
}

/// The process's CPU time so far, user + kernel.
#[cfg(windows)]
fn cpu() -> Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) * 100;
    Duration::from_nanos(t(k) + t(u))
}

fn verify(path: &std::path::Path, total: u64) {
    use std::io::Read;
    let mut f = std::fs::File::open(path).unwrap();
    let mut buf = vec![0u8; MIB as usize];
    let mut at = 0u64;
    while at < total {
        let n = f.read(&mut buf).unwrap();
        assert!(n > 0, "short file at {at}");
        for (i, b) in buf[..n].iter().enumerate() {
            assert_eq!(*b, voltget_testserver::virtual_byte(at + i as u64), "byte {} differs", at + i as u64);
        }
        at += n as u64;
    }
}

/// The virtual body's SHA-256.
fn body_sha256(total: u64) -> String {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; MIB as usize];
    let mut at = 0u64;
    while at < total {
        let n = (total - at).min(MIB) as usize;
        for (i, b) in buf[..n].iter_mut().enumerate() {
            *b = voltget_testserver::virtual_byte(at + i as u64);
        }
        h.update(&buf[..n]);
        at += n as u64;
    }
    hex::encode(h.finalize())
}

/// A progress callback that notes when the last byte was committed.
fn last_byte(total: u64, seen: Option<Arc<AtomicU64>>) -> (Arc<Mutex<Option<Instant>>>, impl FnMut(ProgressSnapshot) + Send + 'static) {
    let at = Arc::new(Mutex::new(None));
    let mark = at.clone();
    (at, move |s: ProgressSnapshot| {
        if let Some(seen) = &seen {
            seen.store(s.committed_bytes, Ordering::Relaxed);
        }
        if s.committed_bytes >= total {
            mark.lock().unwrap().get_or_insert_with(Instant::now);
        }
    })
}

fn tail(end: Instant, last: &Mutex<Option<Instant>>) -> f64 {
    last.lock().unwrap().map_or(f64::NAN, |t| end.duration_since(t).as_secs_f64())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "an ENG-062 measurement; run by hand in a release build"]
async fn block_integrity_cost() {
    let gib: u64 = std::env::var("BI_BENCH_GIB").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let reps: u32 = std::env::var("BI_BENCH_REPS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let dir = std::env::var("BI_BENCH_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    let label = std::env::var("BI_BENCH_LABEL").unwrap_or_else(|_| "?".into());
    let with_sha = std::env::var("BI_BENCH_SHA").is_ok_and(|v| v == "1");
    let total = gib * 1024 * MIB;
    let sha = with_sha.then(|| body_sha256(total));
    let request = |o: &TestOrigin, out: &Out| {
        let mut r = DownloadRequest::new(o.file_url(), &out.0).unwrap();
        r.expected_sha256 = sha.clone();
        r
    };
    let mut b = Behaviour::serving(Vec::<u8>::new());
    b.virtual_len = Some(total);
    let o = TestOrigin::start(b).await.unwrap();
    println!("\nBENCH\tlabel\tscenario\trep\tprepare_s\trun_s\tend_to_end_s\tMBps\tcpu_s\trestored_MiB\ttail_s\tsha");
    for rep in 1..=reps {
        // Fresh: one download, start to finish.
        let out = Out(dir.join(format!("voltget-bi-bench-{}-{label}-fresh-{rep}.bin", std::process::id())));
        let (c0, t0) = (cpu(), Instant::now());
        let session = DownloadSession::prepare(request(&o, &out), SessionConfig::default(), link()).await.unwrap();
        let prepared = t0.elapsed();
        let (last, on_progress) = last_byte(total, None);
        session.run(on_progress).await.unwrap();
        let end = Instant::now();
        let (e2e, used) = (end - t0, cpu() - c0);
        println!("BENCH\t{label}\tfresh\t{rep}\t{:.3}\t{:.3}\t{:.3}\t{:.1}\t{:.2}\t0\t{:.3}\t{with_sha}", prepared.as_secs_f64(), (e2e - prepared).as_secs_f64(), e2e.as_secs_f64(), total as f64 / e2e.as_secs_f64() / 1e6, used.as_secs_f64(), tail(end, &last));
        verify(&out.0, total);
        drop(out);

        // Resumed: stopped half way, then started again.
        let out = Out(dir.join(format!("voltget-bi-bench-{}-{label}-resume-{rep}.bin", std::process::id())));
        let session = DownloadSession::prepare(request(&o, &out), SessionConfig::default(), link()).await.unwrap();
        let handle = session.handle();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
        while committed.load(Ordering::Relaxed) < total / 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.cancel();
        let _ = running.await;
        let (c0, t0) = (cpu(), Instant::now());
        let session = DownloadSession::prepare(request(&o, &out), SessionConfig::default(), link()).await.unwrap();
        let prepared = t0.elapsed();
        let restored = session.restored_bytes();
        let (last, on_progress) = last_byte(total, None);
        session.run(on_progress).await.unwrap();
        let end = Instant::now();
        let (e2e, used) = (end - t0, cpu() - c0);
        println!("BENCH\t{label}\tresume\t{rep}\t{:.3}\t{:.3}\t{:.3}\t{:.1}\t{:.2}\t{}\t{:.3}\t{with_sha}", prepared.as_secs_f64(), (e2e - prepared).as_secs_f64(), e2e.as_secs_f64(), (total - restored) as f64 / e2e.as_secs_f64() / 1e6, used.as_secs_f64(), restored / MIB, tail(end, &last));
        verify(&out.0, total);
    }
}
