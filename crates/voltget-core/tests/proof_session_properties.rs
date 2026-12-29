// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase D: the engine's invariants end to end, under
//! randomised conditions no hand-written test lines up.
//!
//! `ledger_properties.rs` and `stream_ledger_properties.rs` prove the ledger's
//! rules on a model of the workers. This file drives the real engine instead:
//! a real session against a test origin whose behaviour, size, links, mirrors,
//! faults and interruptions are drawn from one seed. Whatever was drawn, at the
//! end of every case:
//!
//! * the published file is exactly the origin's bytes, and no part file is left;
//! * progress never went backwards within a run and never passed the total;
//! * every byte was credited once: what this attempt committed plus what was
//!   restored is the file, and the per-adapter and per-source credits add up to
//!   what was committed, not more (an adapter or mirror is never paid twice for
//!   one byte);
//! * a mirror serving another file wrote nothing;
//! * an adapter taken away mid-run, and given back, changes none of that.
//!
//! A failure prints its seed; `PROOF_SEED=<n>` runs that one case again.
//! `PROOF_SEEDS` sets how many cases (default 10 here; the ignored campaign
//! runs 150 from `PROOF_SEED_BASE`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::LocalDestinations;
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, Mirror, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const A: &str = "127.0.0.1";
const B: &str = "127.0.0.2";
/// No one run of a case may take longer: a hang is a failure, not a wait.
const RUN_LIMIT: Duration = Duration::from_secs(120);

/// Deterministic xorshift64*: one seed, one case, on every machine.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }
    /// True one time in `n`.
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

fn link(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: name.to_string(),
        description: format!("synthetic test adapter on {ip}"),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

fn second_loopback_usable() -> bool {
    std::net::TcpListener::bind(format!("{B}:0")).is_ok()
}

struct Out(PathBuf);

impl Out {
    fn new(seed: u64) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-proof-{seed}-{}-{nanos}.bin", std::process::id())))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// What one seed drew, printed with every failure.
#[derive(Debug, Clone)]
struct Case {
    seed: u64,
    size: u64,
    two_links: bool,
    etag: bool,
    throttle_bps: Option<u64>,
    jitter: bool,
    fail_after_bytes: Option<u64>,
    max_concurrent: Option<(usize, u16)>,
    max_range_len: Option<u64>,
    no_ranges: bool,
    claims_ranges_anyway: bool,
    hides_accept_ranges: bool,
    stall_b_once: bool,
    drop_link_b: bool,
    good_mirror: bool,
    bad_mirror: bool,
    streams: bool,
    pin: Option<usize>,
    preview: bool,
    /// Each: stop at this fraction (per mille) of the file, by crash (true) or pause.
    interruptions: Vec<(u64, bool)>,
    /// 0 plain HTTP; with `test-trust-roots`, 1 TLS offering HTTP/1.1 only, 2 TLS offering h2 only.
    transport: u8,
}

impl Case {
    fn draw(seed: u64, two_ok: bool) -> Self {
        let mut r = Rng::new(seed);
        let size = match r.below(8) {
            0 => r.range(1, 4 * KIB),
            1 => 64 * KIB,
            2 => MIB + 7,
            3 => r.range(KIB, 512 * KIB),
            _ => r.range(512 * KIB, 12 * MIB),
        };
        let no_ranges = r.one_in(10);
        let mirrors_ok = !no_ranges;
        let two_links = two_ok && r.one_in(3);
        let throttle_bps = (!r.one_in(3)).then(|| (size * 1000 / r.range(300, 1500)).max(2 * MIB));
        let interruptions = (0..r.below(3)).map(|_| (r.range(100, 900), r.one_in(2))).collect();
        let mut case = Case {
            seed,
            size,
            two_links,
            etag: r.one_in(2),
            throttle_bps,
            jitter: r.one_in(4),
            // Every response cut short: only where ranges let a download go on
            // from the cut (without them, no client could ever finish).
            fail_after_bytes: r.one_in(5).then(|| r.range(32 * KIB, MIB)).filter(|_| !no_ranges),
            max_concurrent: r.one_in(5).then(|| (r.range(1, 3) as usize, if r.one_in(2) { 429 } else { 503 })),
            max_range_len: r.one_in(6).then(|| r.range(64 * KIB, 2 * MIB)),
            no_ranges,
            claims_ranges_anyway: !no_ranges && r.one_in(12),
            hides_accept_ranges: r.one_in(8),
            stall_b_once: two_links && r.one_in(4),
            drop_link_b: two_links && r.one_in(3),
            good_mirror: mirrors_ok && r.one_in(6),
            bad_mirror: mirrors_ok && r.one_in(8),
            streams: r.one_in(2),
            pin: r.one_in(3).then(|| r.range(1, 6) as usize),
            preview: r.one_in(5),
            interruptions,
            transport: if cfg!(feature = "test-trust-roots") { r.below(3) as u8 } else { 0 },
        };
        // A server that only claims ranges sends the whole body every time:
        // a cut there is as final as without ranges.
        if case.claims_ranges_anyway {
            case.fail_after_bytes = None;
        }
        case
    }

    fn behaviour(&self, body: bytes::Bytes) -> Behaviour {
        let mut b = Behaviour::serving(body);
        if self.etag {
            b.etag = Some(format!("\"proof-{}\"", self.seed));
        }
        b.throttle_bps = self.throttle_bps;
        if self.jitter {
            b.rate_jitter = Some((0.3, Duration::from_millis(100)));
        }
        b.fail_after_bytes = self.fail_after_bytes;
        if let Some((n, status)) = self.max_concurrent {
            b.max_concurrent = Some(n);
            b.busy_status = status;
            b.retry_after_secs = Some(1);
        }
        b.max_range_len = self.max_range_len;
        b.support_ranges = !self.no_ranges;
        b.claim_ranges_anyway = self.claims_ranges_anyway;
        b.advertise_accept_ranges = !self.hides_accept_ranges;
        if self.stall_b_once {
            b.stall_sources = vec![(B.parse().unwrap(), 16 * KIB)];
            b.stall_limit = Some(1);
        }
        b
    }
}

#[cfg(feature = "test-trust-roots")]
fn trust(ca: Vec<u8>) {
    voltget_core::net::tls::test_roots::add_der(ca);
}

#[cfg(not(feature = "test-trust-roots"))]
fn trust(_: Vec<u8>) {
    unreachable!("TLS cases are drawn only with test-trust-roots");
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// Same length, other bytes: what a wrong mirror serves.
fn other(body: &bytes::Bytes) -> bytes::Bytes {
    bytes::Bytes::from(body.iter().map(|b| b ^ 0x5a).collect::<Vec<u8>>())
}

/// What one run saw through the progress callback.
#[derive(Default)]
struct Watch {
    committed: AtomicU64,
    /// Set if progress ever went backwards or past the total.
    broken: AtomicBool,
    last: AtomicU64,
}

fn progress_watch(w: Arc<Watch>) -> impl FnMut(voltget_core::telemetry::ProgressSnapshot) + Send + 'static {
    move |s| {
        let prev = w.last.swap(s.committed_bytes, Ordering::Relaxed);
        if s.committed_bytes < prev || (s.length_known && s.committed_bytes > s.total_bytes) {
            w.broken.store(true, Ordering::Relaxed);
        }
        w.committed.store(s.committed_bytes, Ordering::Relaxed);
    }
}

async fn run_case(case: &Case) {
    let ctx = format!("{case:?}");
    let body = Behaviour::pseudo_random(case.size as usize);
    // The same properties whatever the transport (proof pack D6).
    let origin = match case.transport {
        0 => TestOrigin::start(case.behaviour(body.clone())).await.unwrap(),
        t => {
            let protocols = if t == 1 { vec![b"http/1.1".to_vec()] } else { vec![b"h2".to_vec()] };
            let (o, ca) = TestOrigin::start_tls_offering(case.behaviour(body.clone()), protocols).await.unwrap();
            trust(ca);
            o
        }
    };
    let mut keep = Vec::new();
    let mut mirrors = Vec::new();
    let mut bad_index = None;
    if case.good_mirror {
        let mut b = Behaviour::serving(body.clone());
        b.throttle_bps = case.throttle_bps;
        let m = TestOrigin::start(b).await.unwrap();
        mirrors.push(Mirror::new(m.file_url(), LocalDestinations::Allow));
        keep.push(m);
    }
    if case.bad_mirror {
        let m = TestOrigin::start(Behaviour::serving(other(&body))).await.unwrap();
        mirrors.push(Mirror::new(m.file_url(), LocalDestinations::Allow));
        bad_index = Some(mirrors.len() as u16);
        keep.push(m);
    }
    let out = Out::new(case.seed);
    let size = case.size;
    let links = || {
        let mut v = vec![link(981, "ProofA", A)];
        if case.two_links {
            v.push(link(982, "ProofB", B));
        }
        v
    };
    let request = || {
        let mut req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        if !mirrors.is_empty() {
            req.expected_sha256 = Some(sha256_hex(&body));
            req.mirrors = mirrors.clone();
        }
        req
    };
    let cfg = || SessionConfig {
        continuous_streams: case.streams,
        pin_connections: case.pin,
        telemetry_interval: Duration::from_millis(50),
        checkpoint_interval: Duration::from_millis(100),
        ..SessionConfig::default()
    };

    // The interrupted runs: stopped by a crash (the task dropped mid-flight)
    // or a pause (the handle's cancel), at the drawn point or at the end.
    let mut finished_early = None;
    let mut published_by_crash = false;
    for (i, &(per_mille, crash)) in case.interruptions.iter().enumerate() {
        if published_by_crash {
            break;
        }
        let session = DownloadSession::prepare(request(), cfg(), links()).await.unwrap_or_else(|e| panic!("prepare {i}: {e} {ctx}"));
        assert!(session.restored_bytes() <= size, "restored past the end {ctx}");
        let handle = session.handle();
        if case.preview {
            handle.want_prefix(MIB.min(size));
        }
        let watch = Arc::new(Watch::default());
        let mut running = tokio::spawn(session.run(progress_watch(watch.clone())));
        let stop_at = size * per_mille / 1000;
        let until = Instant::now() + RUN_LIMIT;
        let result = loop {
            if running.is_finished() {
                break Some((&mut running).await.unwrap());
            }
            if watch.committed.load(Ordering::Relaxed) >= stop_at {
                break None;
            }
            assert!(Instant::now() < until, "interrupted run {i} hung {ctx}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(!watch.broken.load(Ordering::Relaxed), "progress went backwards or past the total in run {i} {ctx}");
        match result {
            Some(r) => {
                finished_early = Some(r.unwrap_or_else(|e| panic!("run {i} failed: {e} {ctx}")));
                break;
            }
            None if crash => {
                running.abort();
                // The crash raced the last byte: a run that had already
                // returned is a finished download, not an interrupted one.
                if let Ok(r) = running.await {
                    finished_early = Some(r.unwrap_or_else(|e| panic!("run {i} failed: {e} {ctx}")));
                    break;
                }
            }
            None => {
                handle.cancel();
                let stopped = tokio::time::timeout(RUN_LIMIT, running).await.unwrap_or_else(|_| panic!("pause {i} never stopped {ctx}"));
                if let Ok(Ok(s)) = stopped {
                    // The pause raced the last byte: a finished download is a finished download.
                    finished_early = Some(s);
                    break;
                }
            }
        }
        // An unfinished download never publishes its file. A crash can land
        // after the publishing rename (it runs on a blocking thread and
        // finishes whatever happens to the task): then the file is all there,
        // exact, and the next start must cope with it (below).
        if finished_early.is_none() && out.path().exists() {
            let got = std::fs::read(out.path()).unwrap();
            assert!(got == body.as_ref(), "an unfinished download published {} bytes that are not the file {ctx}", got.len());
            println!("PROOF seed={} crash {i} landed after the publish", case.seed);
            published_by_crash = true;
        }
    }

    // Started again after a crash that landed after the publish: the
    // published file is never touched, and the run either finishes (with
    // nothing to fetch, or exactly again beside it) or says why it cannot.
    if published_by_crash {
        let outcome = match DownloadSession::prepare(request(), cfg(), links()).await {
            Ok(session) => tokio::time::timeout(RUN_LIMIT, session.run(|_| {})).await.unwrap_or_else(|_| panic!("the run after a publish hung {ctx}")).map(|s| s.destination),
            Err(e) => Err(e),
        };
        println!("PROOF seed={} run after the publish: {outcome:?}", case.seed);
        assert!(std::fs::read(out.path()).unwrap() == body.as_ref(), "the published file changed {ctx}");
        if let Ok(dest) = &outcome {
            assert!(std::fs::read(dest).unwrap() == body.as_ref(), "the run after the publish wrote other bytes to {} {ctx}", dest.display());
            if dest != out.path() {
                let _ = std::fs::remove_file(dest);
            }
        }
        drop(keep);
        return;
    }

    // The final run, to the end.
    let (summary, restored) = match finished_early {
        Some(s) => (s, None),
        None => {
            let session = DownloadSession::prepare(request(), cfg(), links()).await.unwrap_or_else(|e| panic!("final prepare: {e} {ctx}"));
            let restored = session.restored_bytes();
            assert!(restored <= size, "restored {restored} of {size} {ctx}");
            let handle = session.handle();
            if case.preview {
                handle.want_prefix(MIB.min(size));
            }
            let watch = Arc::new(Watch::default());
            let running = tokio::spawn(session.run(progress_watch(watch.clone())));
            if case.drop_link_b {
                // Link B goes away a moment in, and comes back.
                tokio::time::sleep(Duration::from_millis(150)).await;
                handle.set_interfaces(vec![link(981, "ProofA", A)]);
                tokio::time::sleep(Duration::from_millis(300)).await;
                handle.set_interfaces(links());
            }
            let s = tokio::time::timeout(RUN_LIMIT, running)
                .await
                .unwrap_or_else(|_| panic!("the final run hung {ctx}"))
                .unwrap()
                .unwrap_or_else(|e| panic!("the final run failed: {e} {ctx}"));
            assert!(!watch.broken.load(Ordering::Relaxed), "progress went backwards or past the total {ctx}");
            assert_eq!(handle.live_workers(), 0, "a worker outlived its download {ctx}");
            (s, Some(restored))
        }
    };

    // The file, exactly; nothing left beside it.
    let got = std::fs::read(out.path()).unwrap_or_else(|e| panic!("no published file: {e} {ctx}"));
    assert!(got == body.as_ref(), "the published file is not the origin's bytes ({} vs {}) {ctx}", got.len(), body.len());
    assert!(!voltget_core::partial::part_path(out.path()).exists(), "a part file was left behind {ctx}");
    assert_eq!(summary.total_bytes, size, "{ctx}");

    // Every byte credited once.
    let w = summary.boost.wire;
    assert!(w.useful_bytes <= w.received_bytes, "useful {} > received {} {ctx}", w.useful_bytes, w.received_bytes);
    if let Some(restored) = restored {
        assert_eq!(w.useful_bytes + restored, size, "useful {} + restored {restored} is not the file {ctx}", w.useful_bytes);
    } else {
        assert!(w.useful_bytes <= size, "useful {} past the file {ctx}", w.useful_bytes);
    }
    let by_link: u64 = summary.per_interface_bytes.values().sum();
    if !summary.per_interface_bytes.is_empty() {
        assert_eq!(by_link, w.useful_bytes, "per-adapter credit {by_link} != useful {} {ctx}", w.useful_bytes);
    }
    if !summary.per_source_bytes.is_empty() {
        let by_source: u64 = summary.per_source_bytes.values().sum();
        assert_eq!(by_source, w.useful_bytes, "per-source credit {by_source} != useful {} {ctx}", w.useful_bytes);
    }
    if let Some(bad) = bad_index {
        let wrote = summary.per_source_bytes.get(&bad).copied().unwrap_or(0);
        assert_eq!(wrote, 0, "the mirror serving another file wrote {wrote} bytes {ctx}");
    }
    drop(keep);
}

fn seeds(default_count: u64, default_base: u64) -> Vec<u64> {
    if let Some(one) = std::env::var("PROOF_SEED").ok().and_then(|s| s.parse().ok()) {
        return vec![one];
    }
    let n = std::env::var("PROOF_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(default_count);
    let base = std::env::var("PROOF_SEED_BASE").ok().and_then(|s| s.parse().ok()).unwrap_or(default_base);
    (base..base + n).collect()
}

async fn run_seeds(seeds: Vec<u64>) {
    let two_ok = second_loopback_usable();
    let started = Instant::now();
    for seed in &seeds {
        let case = Case::draw(*seed, two_ok);
        let t = Instant::now();
        run_case(&case).await;
        println!("PROOF seed={seed} ok in {:.2} s: {case:?}", t.elapsed().as_secs_f64());
    }
    println!("PROOF {} cases in {:.1} s", seeds.len(), started.elapsed().as_secs_f64());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn randomised_sessions_keep_every_engine_invariant() {
    run_seeds(seeds(10, 1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "proof campaign: PROOF_SEEDS=150 by default, run --release -- --ignored --nocapture"]
async fn randomised_sessions_campaign() {
    run_seeds(seeds(150, 1000)).await;
}
