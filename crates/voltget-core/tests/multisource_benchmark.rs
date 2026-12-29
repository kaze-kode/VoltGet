// SPDX-License-Identifier: AGPL-3.0-only
//! Several sources at once (MP3 Phase F): what verified mirrors are worth,
//! and what slow, flaky, corrupt or expiring ones cost.
//!
//! A benchmark, `#[ignore]`d. One download from its own address and its
//! mirrors, each an origin of its own paced to a known capacity, over one
//! adapter or two (127.0.0.1, 127.0.0.2). The same scenario runs alone (the
//! download's own address only, `MS_ARM=alone`) and with its mirrors
//! (`MS_ARM=mirrors`), so rotated pairs measure what the mirrors add.
//! Measured, in useful committed bytes:
//!
//! * elapsed, and fill: the size over what the sources could have carried in
//!   that time (the arm's own sources; a corrupt mirror carries nothing);
//! * each source's share of the file;
//! * redundant bytes (received, not kept);
//! * the file exact, every time.
//!
//! The test origin caps each origin's capacity, and with two adapters each
//! (origin, adapter) pair: it cannot model one physical WAN link shared by
//! several origins. Real mirrors on real networks are not run here.
//!
//! ```text
//! cargo test --release -p voltget-core --test multisource_benchmark -- --ignored --nocapture --test-threads=1
//! MS_SCEN=ms-two-equal,ms-fast-slow MS_ARM=alone (same command)
//! ```

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest, Sha256};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::LocalDestinations;
use voltget_core::session::{DownloadRequest, DownloadSession, Mirror, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MB: f64 = 1_000_000.0;
const MIB: u64 = 1024 * 1024;
const SIZE: usize = 24 * MIB as usize;
const A: &str = "127.0.0.1";
const B: &str = "127.0.0.2";

fn iface(id: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: name.into(),
        description: "synthetic test adapter".into(),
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

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// How a mirror misbehaves.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Every response cut after this many bytes.
    Flaky(u64),
    /// Other bytes of the same length, from the start.
    Corrupt,
    /// 403 once it has served this many bytes (its signed link expired).
    Expires(u64),
}

struct Source {
    /// MB/s, per adapter when there are two.
    mbps: f64,
    fault: Fault,
}

struct Scenario {
    name: &'static str,
    /// The download's own address first, then its mirrors.
    sources: Vec<Source>,
    two_wans: bool,
}

fn s(mbps: f64) -> Source {
    Source { mbps, fault: Fault::None }
}

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario { name: "ms-two-equal", sources: vec![s(4.0), s(4.0)], two_wans: false },
        Scenario { name: "ms-fast-slow", sources: vec![s(6.0), s(1.0)], two_wans: false },
        Scenario { name: "ms-three-unequal", sources: vec![s(4.0), s(2.0), s(1.0)], two_wans: false },
        Scenario { name: "ms-very-slow", sources: vec![s(6.0), s(0.128)], two_wans: false },
        Scenario { name: "ms-flaky", sources: vec![s(4.0), Source { mbps: 4.0, fault: Fault::Flaky(256 * 1024) }], two_wans: false },
        Scenario { name: "ms-corrupt", sources: vec![s(4.0), Source { mbps: 4.0, fault: Fault::Corrupt }], two_wans: false },
        Scenario { name: "ms-expiring", sources: vec![s(4.0), Source { mbps: 4.0, fault: Fault::Expires(4 * MIB) }], two_wans: false },
        Scenario { name: "ms-same-mirror-two-wans", sources: vec![s(2.0), s(2.0)], two_wans: true },
        Scenario { name: "ms-mirrors-x-multiwan", sources: vec![s(2.0), s(2.0), s(1.0)], two_wans: true },
    ]
}

async fn origin(body: &bytes::Bytes, src: &Source, etag: usize, two_wans: bool) -> Arc<TestOrigin> {
    let served = match src.fault {
        Fault::Corrupt => bytes::Bytes::from(body.iter().map(|b| b ^ 0x5a).collect::<Vec<u8>>()),
        _ => body.clone(),
    };
    let mut b = Behaviour::serving(served);
    b.etag = Some(format!("\"source-{etag}\""));
    b.last_modified = None;
    let bps = (src.mbps * MB) as u64;
    if two_wans {
        b.link_capacity_by_source = vec![(ip(A), bps), (ip(B), bps)];
    } else {
        b.origin_capacity_bps = Some(bps);
    }
    if let Fault::Flaky(n) = src.fault {
        b.fail_after_bytes = Some(n);
    }
    let o = Arc::new(TestOrigin::start(b).await.unwrap());
    if let Fault::Expires(after) = src.fault {
        let (stats, h) = (o.shared_stats(), o.behaviour_handle());
        tokio::spawn(async move {
            while stats.bytes_served.load(std::sync::atomic::Ordering::Relaxed) < after {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            h.lock().unwrap().force_status = Some(403);
        });
    }
    o
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run explicitly with --release -- --ignored --nocapture --test-threads=1"]
async fn multisource_benchmark() {
    let two_wans_ok = std::net::TcpListener::bind("127.0.0.2:0").is_ok();
    let only: Vec<String> = std::env::var("MS_SCEN").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
    let trials: usize = std::env::var("MS_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let with_mirrors = std::env::var("MS_ARM").map(|a| a != "alone").unwrap_or(true);
    let body = Behaviour::pseudo_random(SIZE);
    let sha = hex::encode(Sha256::digest(&body));
    for sc in scenarios() {
        if !only.is_empty() && !only.iter().any(|o| o == sc.name) {
            continue;
        }
        if sc.two_wans && !two_wans_ok {
            eprintln!("skipping {}: needs 127.0.0.2", sc.name);
            continue;
        }
        for trial in 1..=trials {
            let mut origins = Vec::new();
            for (i, src) in sc.sources.iter().enumerate() {
                origins.push(origin(&body, src, i, sc.two_wans).await);
            }
            let out = TempFile(std::env::temp_dir().join(format!("voltget-ms-bench-{}-{trial}-{}.bin", sc.name, std::process::id())));
            let mut req = DownloadRequest::new(origins[0].file_url(), &out.0).unwrap();
            req.expected_sha256 = Some(sha.clone());
            if with_mirrors {
                req.mirrors = origins[1..].iter().map(|o| Mirror::new(o.file_url(), LocalDestinations::Allow)).collect();
            }
            let links = if sc.two_wans { vec![iface(981, "LinkA", A), iface(982, "LinkB", B)] } else { vec![iface(981, "LinkA", A)] };
            let wans = if sc.two_wans { 2.0 } else { 1.0 };
            let start = Instant::now();
            let session = DownloadSession::prepare(req, SessionConfig::default(), links).await.unwrap();
            let summary = session.run(|_| {}).await;
            let elapsed = start.elapsed().as_secs_f64();
            let ok = summary.is_ok() && std::fs::read(&out.0).map(|d| d == body.as_ref()).unwrap_or(false);
            // What the arm's sources could carry: a corrupt mirror carries
            // nothing; an expiring one only until it expires (counted whole:
            // fill is then a lower bound).
            let used = if with_mirrors { sc.sources.len() } else { 1 };
            let capacity_mbps: f64 = sc.sources[..used].iter().filter(|s| s.fault != Fault::Corrupt).map(|s| s.mbps * wans).sum();
            let fill = SIZE as f64 / (capacity_mbps * MB * elapsed);
            let (shares, redundant) = match &summary {
                Ok(s) => (
                    (0..sc.sources.len() as u16).map(|k| s.per_source_bytes.get(&k).copied().unwrap_or(0) as f64 / SIZE as f64).collect::<Vec<_>>(),
                    s.boost.wire.redundant_bytes,
                ),
                Err(_) => (vec![], 0),
            };
            let row = serde_json::json!({
                "scenario": sc.name, "trial": trial, "ok": ok, "arm": if with_mirrors { "mirrors" } else { "alone" },
                "elapsed_s": format!("{elapsed:.3}"),
                "fill": format!("{fill:.3}"),
                "share_primary": shares.first().map(|v| format!("{v:.3}")),
                "share_mirrors": (shares.len() > 1).then(|| format!("{:.3}", shares[1..].iter().sum::<f64>())),
                "redundant_mb": format!("{:.3}", redundant as f64 / MB),
                "error": summary.as_ref().err().map(|e| e.to_string()),
            });
            println!("RUN {row}");
        }
    }
}
