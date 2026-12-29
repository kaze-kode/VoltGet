// SPDX-License-Identifier: AGPL-3.0-only
//! The Hybrid Integrity Guard's A/B bench (the development records
//! §3). A diagnostic, `#[ignore]`d. **UNVERIFIED until compiled and run.**
//!
//! Arm-neutral on purpose: it uses only what the base (`3b33a0e`) has too,
//! so arm A runs this very file copied into a clean checkout of the base, and
//! arm B runs it on the branch. The integrity fields the base lacks
//! (`witness_bytes`, `spread_bytes`, `consistency`) are printed through the
//! report's `Debug` form and read by the analysis, never named here.
//!
//! One run = one download = one `MEASURE hab …` line. The runner rotates the
//! arms (ABBA…) by calling each arm's binary in turn with `HAB_TRIAL`; this
//! test never alternates arms itself.
//!
//! | Scenario | Plan | What |
//! |---|---|---|
//! | `s1-protected` | S1 | strong ETag; 1 and 2 adapters; `HAB_SIZES` |
//! | `s2-unprotected` | S2 | no validator; 1 adapter; `HAB_SIZES` |
//! | `s3-multiwan` | S3 | no validator; 2 adapters (127.0.0.1, 127.0.0.2), consistent origin |
//! | `s4-ratelimit` | S4 | no validator; one 4 MiB/s limit; 64 MiB |
//! | `s5-h2`, `s5-h3` | S5 | no validator over HTTP/2 and HTTP/3 (`--features test-trust-roots`) |
//! | `s7-republish` | S7 | the whole file republished (same length) once a quarter was sent |
//! | `s8-edit` | S8 | a 1 MiB same-length edit at a seeded offset, switched in at a seeded point |
//!
//! S6 (consolidated `user`, `short-*`) is the existing `consolidated_benchmark`.
//!
//! ```text
//! cargo test --release -p voltget-core --features test-trust-roots --test hybrid_ab -- --ignored --nocapture --test-threads=1
//! HAB_ARM=B HAB_SCEN=s2-unprotected HAB_SIZES=256m HAB_TRIAL=3 (same command)
//! ```
//!
//! Environment: `HAB_ARM` (label, default `?`), `HAB_SCEN` (comma list,
//! default all), `HAB_SIZES` (default `256m,1g`), `HAB_TRIAL` (label and S8
//! seed, default 1), `HAB_CAP_MIBS` (each path's link capacity, default 100;
//! 0 = uncapped).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::limiter::{RateLimiter, RateLimits};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const PATH_A: &str = "127.0.0.1";
const PATH_B: &str = "127.0.0.2";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn arm() -> String {
    env("HAB_ARM").unwrap_or_else(|| "?".into())
}

fn trial() -> u64 {
    env("HAB_TRIAL").and_then(|s| s.parse().ok()).unwrap_or(1)
}

fn wanted(scen: &str) -> bool {
    env("HAB_SCEN").is_none_or(|l| l.split(',').any(|s| s.trim() == scen))
}

fn parse_size(s: &str) -> u64 {
    let s = s.trim().to_ascii_lowercase();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = n.parse().unwrap_or_else(|_| panic!("HAB_SIZES: bad size {s:?}"));
    match unit {
        "" => n,
        "k" => n * KIB,
        "m" => n * MIB,
        "g" => n * 1024 * MIB,
        _ => panic!("HAB_SIZES: bad unit in {s:?}"),
    }
}

fn sizes() -> Vec<u64> {
    env("HAB_SIZES").unwrap_or_else(|| "256m,1g".into()).split(',').map(parse_size).collect()
}

/// Each path's link capacity, bytes/s; `None` = uncapped loopback.
fn cap() -> Option<u64> {
    let mibs: u64 = env("HAB_CAP_MIBS").and_then(|s| s.parse().ok()).unwrap_or(100);
    (mibs > 0).then_some(mibs * MIB)
}

fn adapter(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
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

fn paths(n: usize) -> Vec<Arc<NetInterface>> {
    let all = vec![adapter(9701, "AbPathA", PATH_A), adapter(9702, "AbPathB", PATH_B)];
    all.into_iter().take(n).collect()
}

fn alias_available() -> bool {
    std::net::TcpListener::bind(format!("{PATH_B}:0")).is_ok()
}

/// Production settings: the bench measures the product, not test clocks.
fn product() -> SessionConfig {
    SessionConfig { boost: BoostMode::Auto, ..SessionConfig::default() }
}

/// The origin's shape: protected (strong ETag, the test server's default) or
/// not (no ETag, no Last-Modified), each path capped at [`cap`].
fn shaped(body: Bytes, protected: bool, n_paths: usize) -> Behaviour {
    let mut b = Behaviour::serving(body);
    if protected {
        assert!(b.etag.as_deref().is_some_and(|e| !e.starts_with("W/")), "the test server's default ETag is strong");
    } else {
        b.etag = None;
        b.last_modified = None;
    }
    if let Some(bps) = cap() {
        let ips = [PATH_A, PATH_B];
        b.link_capacity_by_source = ips[..n_paths].iter().map(|ip| (ip.parse().unwrap(), bps)).collect();
    }
    b
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-hab-{tag}-{}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
            let _ = std::fs::remove_dir(p);
        }
    }
}

/// What one run measured. `outcome` is `ok`, `mixed` (published, matching
/// no version), or `err:<kind>`.
struct Run {
    outcome: String,
    elapsed: Duration,
    summary: Option<DownloadSummary>,
    sent: u64,
    requests: u64,
    ranged: u64,
}

fn report(scen: &str, size: u64, n_paths: usize, proto: &str, r: &Run, extra: &str) {
    let secs = r.elapsed.as_secs_f64().max(1e-9);
    let (redundant, peak, boost_requests, per_if, integrity) = match &r.summary {
        Some(s) => (
            s.boost.redundant_bytes,
            s.boost.peak_connections,
            s.boost.requests,
            s.per_interface_bytes.iter().map(|(id, b)| format!("{}:{b}", id.if_index)).collect::<Vec<_>>().join("/"),
            // One line, whatever fields the arm's report has.
            format!("{:?}", s.integrity).replace(['\n', '\r'], " "),
        ),
        None => (0, 0, 0, String::new(), String::new()),
    };
    println!(
        "MEASURE hab scen={scen} arm={} trial={} size={size} paths={n_paths} proto={proto} cap_mibs={} outcome={} \
         elapsed_ms={} file_mibps={:.2} sent={} extra_bytes={} origin_requests={} origin_206={} boost_requests={boost_requests} \
         redundant={redundant} peak_conn={peak} per_if={per_if} {extra} integrity={integrity}",
        arm(),
        trial(),
        cap().map_or(0, |c| c / MIB),
        r.outcome,
        r.elapsed.as_millis(),
        size as f64 / MIB as f64 / secs,
        r.sent,
        r.sent as i64 - size as i64,
        r.requests,
        r.ranged,
    );
}

fn error_kind(e: &Error) -> String {
    // The variant's name only: messages carry offsets and URLs.
    let d = format!("{e:?}");
    d.split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or("?").to_string()
}

/// One download from `url`; the origin's counters read before and after so a
/// warm-up does not count.
async fn run(o: &TestOrigin, url: String, cfg: SessionConfig, links: Vec<Arc<NetInterface>>, out: &TempFile, want: &[Bytes]) -> Run {
    let st = o.stats();
    let (s0, q0, r0) = (st.body_bytes_sent.load(Ordering::Relaxed), st.total_requests.load(Ordering::Relaxed), st.ranged_requests.load(Ordering::Relaxed));
    let t0 = Instant::now();
    let result = async {
        let session = DownloadSession::prepare(DownloadRequest::new(url, &out.0)?, cfg, links).await?;
        tokio::time::timeout(Duration::from_secs(600), session.run(|_| {})).await.unwrap_or_else(|_| panic!("a run outlasted 600 s"))
    }
    .await;
    let elapsed = t0.elapsed();
    let (outcome, summary) = match result {
        Ok(s) => {
            let got = std::fs::read(&out.0).unwrap();
            let outcome = if want.iter().any(|w| got == w.as_ref()) { "ok".to_string() } else { "mixed".to_string() };
            (outcome, Some(s))
        }
        Err(e) => {
            println!("NOTE hab run ended: {e}");
            (format!("err:{}", error_kind(&e)), None)
        }
    };
    Run {
        outcome,
        elapsed,
        summary,
        sent: st.body_bytes_sent.load(Ordering::Relaxed) - s0,
        requests: st.total_requests.load(Ordering::Relaxed) - q0,
        ranged: st.ranged_requests.load(Ordering::Relaxed) - r0,
    }
}

async fn plain(scen: &str, size: u64, protected: bool, n_paths: usize) {
    if n_paths > 1 && !alias_available() {
        println!("SKIP hab scen={scen} paths={n_paths}: needs the loopback alias {PATH_B}");
        return;
    }
    let body = Behaviour::pseudo_random(size as usize);
    let o = TestOrigin::start(shaped(body.clone(), protected, n_paths)).await.unwrap();
    let out = TempFile::new(scen);
    let r = run(&o, o.file_url(), product(), paths(n_paths), &out, std::slice::from_ref(&body)).await;
    report(scen, size, n_paths, "h1", &r, "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "A/B bench: run by the IDM-REA verify runner in an exclusive window"]
async fn hybrid_ab() {
    for size in sizes() {
        if wanted("s1-protected") {
            plain("s1-protected", size, true, 1).await;
            plain("s1-protected", size, true, 2).await;
        }
        if wanted("s2-unprotected") {
            plain("s2-unprotected", size, false, 1).await;
        }
        if wanted("s3-multiwan") {
            plain("s3-multiwan", size, false, 2).await;
        }
    }
    if wanted("s4-ratelimit") {
        ratelimited().await;
    }
    #[cfg(feature = "test-trust-roots")]
    for proto in ["h2", "h3"] {
        if wanted(&format!("s5-{proto}")) {
            over_tls(proto).await;
        }
    }
    if wanted("s7-republish") {
        republished().await;
    }
    if wanted("s8-edit") {
        edited().await;
    }
}

/// S4: one 4 MiB/s limit; the witnesses are charged to it, so the wire never
/// carries more than the limit and the file's rate drops by at most their share.
async fn ratelimited() {
    const SIZE: u64 = 64 * MIB;
    const LIMIT: u64 = 4 * MIB;
    let body = Behaviour::pseudo_random(SIZE as usize);
    let o = TestOrigin::start(shaped(body.clone(), false, 1)).await.unwrap();
    let out = TempFile::new("s4");
    let mut cfg = product();
    cfg.rate = RateLimits::new(vec![RateLimiter::new(Some(LIMIT))]);
    let r = run(&o, o.file_url(), cfg, paths(1), &out, std::slice::from_ref(&body)).await;
    let wire = r.sent as f64 / r.elapsed.as_secs_f64().max(1e-9) / MIB as f64;
    report("s4-ratelimit", SIZE, 1, "h1", &r, &format!("limit_mibps={} wire_mibps={wire:.3}", LIMIT / MIB));
}

/// S5: the unprotected download over HTTP/2 and HTTP/3. HTTP/3 is measured as
/// a later download from the origin (its offer known), as `http3_benchmark` does.
#[cfg(feature = "test-trust-roots")]
async fn over_tls(proto: &str) {
    const SIZE: u64 = 256 * MIB;
    let body = Behaviour::pseudo_random(SIZE as usize);
    let behaviour = shaped(body.clone(), false, 1);
    let (o, ca) = if proto == "h3" { TestOrigin::start_tls_h3(behaviour).await.unwrap() } else { TestOrigin::start_tls(behaviour).await.unwrap() };
    voltget_core::net::tls::test_roots::add_der(ca);
    voltget_core::net::quic::forget_all();
    let config = || {
        let mut c = product();
        c.client.http3 = proto == "h3";
        c
    };
    if proto == "h3" {
        let warm = TempFile::new("s5-warm");
        o.set(|b| b.body = Behaviour::pseudo_random(64 * KIB as usize));
        let w = run(&o, o.file_url(), config(), paths(1), &warm, &[]).await;
        if w.summary.is_none() {
            println!("NOTE hab s5-h3 warm-up failed: {}", w.outcome);
        }
        let restore = body.clone();
        o.set(move |b| b.body = restore);
    }
    let out = TempFile::new(&format!("s5-{proto}"));
    let r = run(&o, o.file_url(), config(), paths(1), &out, std::slice::from_ref(&body)).await;
    report(&format!("s5-{proto}"), SIZE, 1, proto, &r, "");
}

/// Run `url` while switching the origin to `next` once `after` more body bytes
/// were sent. Returns the run and how far the download had got (bytes sent)
/// when it ended or the switch happened.
async fn switching(o: &TestOrigin, out: &TempFile, after: u64, next: Bytes, want: &[Bytes]) -> Run {
    let from = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let switch = async {
        while o.stats().body_bytes_sent.load(Ordering::Relaxed) < from + after {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        o.set(move |b| b.body = next);
    };
    tokio::select! {
        r = run(o, o.file_url(), product(), paths(1), out, want) => r,
        // The switch never fires only if the download ended first.
        () = async { switch.await; std::future::pending::<()>().await } => unreachable!(),
    }
}

/// S7: a whole-file republish (same length) once a quarter of the file was
/// sent. The base sees it at 100 % at best; the branch's first witness after
/// the change should see it. `seen_at` is the share of the file sent when the
/// attempt ended.
async fn republished() {
    const SIZE: u64 = 64 * MIB;
    let first = Behaviour::pseudo_random(SIZE as usize);
    let second = Bytes::from(first.iter().map(|b| b ^ 0x5A).collect::<Vec<u8>>());
    let o = TestOrigin::start(shaped(first.clone(), false, 1)).await.unwrap();
    let out = TempFile::new("s7");
    let r = switching(&o, &out, SIZE / 4, second.clone(), &[first, second]).await;
    let seen_at = r.sent as f64 / SIZE as f64;
    report("s7-republish", SIZE, 1, "h1", &r, &format!("switch_at=0.25 seen_at={seen_at:.3}"));
}

/// S8: a 1 MiB same-length edit at an offset and switch point seeded by the
/// trial. Detected (`err:`), published unchanged (`ok`, the version that
/// matches), or published mixed (`mixed`): the rate over trials is compared
/// with the design's estimate `(R·W + 4·64 KiB + 4d)/S`.
async fn edited() {
    const SIZE: u64 = 256 * MIB;
    const EDIT: u64 = MIB;
    // splitmix64: deterministic per trial, the same on both arms.
    let mut z = trial().wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut next = || {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut x = z;
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    };
    let at = next() % (SIZE - EDIT);
    let switch = SIZE / 10 + next() % (SIZE * 8 / 10);
    let first = Behaviour::pseudo_random(SIZE as usize);
    let mut v = first.to_vec();
    for b in &mut v[at as usize..(at + EDIT) as usize] {
        *b ^= 0xA5;
    }
    let second = Bytes::from(v);
    let o = TestOrigin::start(shaped(first.clone(), false, 1)).await.unwrap();
    let out = TempFile::new("s8");
    let r = switching(&o, &out, switch, second.clone(), &[first, second]).await;
    report("s8-edit", SIZE, 1, "h1", &r, &format!("edit_at={at} edit_len={EDIT} switch_after={switch}"));
}
