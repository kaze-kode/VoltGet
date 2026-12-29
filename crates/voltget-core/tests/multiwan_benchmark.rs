// SPDX-License-Identifier: AGPL-3.0-only
//! Two links at once (MP3 Phase E): does Multi-WAN use each link for what it
//! is worth, and follow a link that changes, fails or comes back?
//!
//! A diagnostic, `#[ignore]`d. One download over two simulated adapters
//! (127.0.0.1 and 127.0.0.2, distinct source addresses the test origin
//! models as separate links with their own capacity). Measured, in useful
//! committed bytes:
//!
//! * fill: the download's average rate over the capacity the links actually
//!   had while it ran (the sum, following each change);
//! * each link's share of the bytes against its share of the capacity;
//! * after a change, how long until the download is back above 90 % of the
//!   new total (`adapt_s`);
//! * the file exact, every time.
//!
//! Physical Multi-WAN (two real networks to a real origin) is not run here.
//! Packet loss cannot be given to TCP from user space on Windows; a flaky
//! link is modelled as one whose connections are reset.
//!
//! ```text
//! cargo test --release -p voltget-core --test multiwan_benchmark -- --ignored --nocapture --test-threads=1
//! MW_SCEN=mw-80-20,mw-b-returns MW_TRIALS=3 (same command)
//! ```

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, LatencyProxy, TestOrigin};

const MB: f64 = 1_000_000.0;
const MIB: u64 = 1024 * 1024;
const M: u64 = 1_000_000;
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

/// Link capacities (MB/s) from a moment on (seconds from the start).
type Plan = Vec<(f64, f64, f64)>;
/// What else happens to the origin at a moment.
type Event = (f64, fn(&mut Behaviour));
/// Progress samples: seconds since the start, bytes committed, bytes committed per link.
type Samples = Arc<Mutex<Vec<(f64, u64, Vec<u64>)>>>;

struct Scenario {
    name: &'static str,
    size: u64,
    /// (from, A MB/s, B MB/s): capacity steps. The first starts at 0.
    plan: Plan,
    events: Vec<Event>,
    /// Link B through a relay this far away (ms round trip).
    b_rtt_ms: Option<u64>,
}

fn base(b: &mut Behaviour) {
    // Each connection is held to 2 MB/s, as on a real path, so filling a
    // link takes several connections and the controller has work to do.
    b.throttle_bps = Some(2 * M);
    b.response_delay = Some(Duration::from_millis(20));
    b.live_link_capacity = true;
}

fn b_down(b: &mut Behaviour) {
    b.fail_sources = vec![ip(B)];
}
fn b_up(b: &mut Behaviour) {
    b.fail_sources.clear();
}

fn scenarios() -> Vec<Scenario> {
    let plain = |name, a: f64, b: f64| Scenario { name, size: 192 * MIB, plan: vec![(0.0, a, b)], events: vec![], b_rtt_ms: None };
    vec![
        plain("mw-50-50", 10.0, 10.0),
        plain("mw-80-20", 16.0, 4.0),
        plain("mw-fast-veryslow", 19.0, 0.5),
        // B comes and goes: every response to it reset for a second, then a
        // second of service, to 12 s.
        Scenario {
            name: "mw-fast-flaky",
            size: 192 * MIB,
            plan: vec![(0.0, 10.0, 10.0)],
            events: (1..=12).map(|s| (s as f64, if s % 2 == 1 { b_down as fn(&mut Behaviour) } else { b_up })).collect(),
            b_rtt_ms: None,
        },
        // B is gone (every response reset) from 3 s.
        Scenario { name: "mw-b-disappears", size: 192 * MIB, plan: vec![(0.0, 10.0, 10.0)], events: vec![(3.0, b_down)], b_rtt_ms: None },
        // B is gone from 2 s to 6 s, then works again.
        Scenario {
            name: "mw-b-returns",
            size: 384 * MIB,
            plan: vec![(0.0, 10.0, 10.0)],
            events: vec![(2.0, b_down), (6.0, b_up)],
            b_rtt_ms: None,
        },
        // At 4 s the links swap most of their capacity.
        Scenario { name: "mw-capacity-shift", size: 256 * MIB, plan: vec![(0.0, 4.0, 16.0), (4.0, 16.0, 4.0)], events: vec![], b_rtt_ms: None },
        Scenario { name: "mw-b-hirtt", size: 192 * MIB, plan: vec![(0.0, 10.0, 10.0)], events: vec![], b_rtt_ms: Some(250) },
    ]
}

fn capacity_at(plan: &Plan, t: f64) -> (f64, f64) {
    let (_, a, b) = plan.iter().rev().find(|(from, _, _)| *from <= t).copied().unwrap_or(plan[0]);
    (a, b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run explicitly with --release -- --ignored --nocapture --test-threads=1"]
async fn multiwan_benchmark() {
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        eprintln!("skipping: needs 127.0.0.2");
        return;
    }
    let only: Vec<String> = std::env::var("MW_SCEN").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
    let trials: usize = std::env::var("MW_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    for sc in scenarios() {
        if !only.is_empty() && !only.iter().any(|o| o == sc.name) {
            continue;
        }
        for trial in 1..=trials {
            let mut b = Behaviour::serving(Behaviour::pseudo_random(sc.size as usize));
            base(&mut b);
            let (a0, b0) = capacity_at(&sc.plan, 0.0);
            b.link_capacity_by_source = vec![(ip(A), (a0 * MB) as u64), (ip(B), (b0 * MB) as u64)];
            if sc.events.iter().any(|(t, _)| *t == 0.0) {
                for (_, f) in sc.events.iter().filter(|(t, _)| *t == 0.0) {
                    f(&mut b);
                }
            }
            let origin = Arc::new(TestOrigin::start(b).await.unwrap());
            let relay = match sc.b_rtt_ms {
                Some(ms) => Some(LatencyProxy::start_by_source(origin.addr(), vec![(ip(B), Duration::from_millis(ms))], Duration::from_millis(10), 8 * MIB as usize).await.unwrap()),
                None => None,
            };
            let url = relay.as_ref().map_or_else(|| origin.file_url(), |r| format!("http://127.0.0.1:{}/file", r.port()));
            let out = TempFile(std::env::temp_dir().join(format!("voltget-mw-{}-{trial}-{}.bin", sc.name, std::process::id())));
            let cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(250), ..SessionConfig::default() };
            let req = DownloadRequest::new(&url, &out.0).unwrap();
            let links = vec![iface(971, "LinkA", A), iface(972, "LinkB", B)];
            let session = DownloadSession::prepare(req, cfg, links).await.unwrap();
            let start = Instant::now();
            // Capacity steps and events, on time.
            let driver = {
                let origin = origin.clone();
                let plan = sc.plan.clone();
                let events: Vec<Event> = sc.events.iter().filter(|(t, _)| *t > 0.0).copied().collect();
                tokio::spawn(async move {
                    let mut moments: Vec<f64> = plan.iter().map(|(t, _, _)| *t).chain(events.iter().map(|(t, _)| *t)).filter(|t| *t > 0.0).collect();
                    moments.sort_by(f64::total_cmp);
                    moments.dedup();
                    for t in moments {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(start + Duration::from_secs_f64(t))).await;
                        let (a, b) = capacity_at(&plan, t);
                        origin.set(|x| {
                            x.link_capacity_by_source = vec![(ip(A), (a * MB) as u64), (ip(B), (b * MB) as u64)];
                            for (_, f) in events.iter().filter(|(at, _)| *at == t) {
                                f(x);
                            }
                        });
                    }
                })
            };
            let samples: Samples = Arc::default();
            let recorder = samples.clone();
            let summary = session
                .run(move |s| {
                    recorder.lock().unwrap().push((start.elapsed().as_secs_f64(), s.committed_bytes, s.links.iter().map(|l| l.bytes_committed).collect()));
                })
                .await;
            driver.abort();
            let elapsed = start.elapsed().as_secs_f64();
            let ok = summary.is_ok() && std::fs::read(&out.0).map(|d| d == origin.body().as_ref()).unwrap_or(false);
            let samples = samples.lock().unwrap().clone();
            // Capacity the links had while it ran, integrated over time;
            // a link whose responses are all reset has none.
            let dead = |t: f64| {
                sc.events.iter().filter(|(at, _)| *at <= t).fold(false, |_, (at, f)| {
                    let mut x = Behaviour::serving(bytes::Bytes::new());
                    f(&mut x);
                    let _ = at;
                    x.fail_sources.contains(&ip(B))
                })
            };
            let steps = 400;
            let mut cap_bytes = 0.0;
            for i in 0..steps {
                let t = elapsed * (i as f64 + 0.5) / steps as f64;
                let (a, b) = capacity_at(&sc.plan, t);
                cap_bytes += (a + if dead(t) { 0.0 } else { b }) * MB * elapsed / steps as f64;
            }
            let fill = sc.size as f64 / cap_bytes;
            let last = samples.last().cloned().unwrap_or((0.0, 0, vec![]));
            let per: Vec<f64> = last.2.iter().map(|b| *b as f64 / sc.size.max(1) as f64).collect();
            let (ca, cb) = capacity_at(&sc.plan, 0.0);
            // After the last change: first sample from which the download's
            // rate over 1 s stays above 90 % of the new total.
            let last_change = sc.plan.iter().map(|(t, _, _)| *t).chain(sc.events.iter().map(|(t, _)| *t)).fold(0.0, f64::max);
            let adapt = (last_change > 0.0).then(|| {
                let (a, b) = capacity_at(&sc.plan, last_change + 0.01);
                let want = 0.9 * (a + if dead(last_change + 0.01) { 0.0 } else { b }) * MB;
                samples
                    .iter()
                    .filter(|(t, _, _)| *t >= last_change)
                    .find(|(t, c, _)| samples.iter().find(|(u, _, _)| *u >= t + 1.0).is_some_and(|(_, c2, _)| (*c2 - *c) as f64 >= want))
                    .map(|(t, _, _)| t - last_change)
            });
            let row = serde_json::json!({
                "scenario": sc.name, "trial": trial, "ok": ok,
                "elapsed_s": format!("{elapsed:.2}"),
                "fill": format!("{fill:.3}"),
                "share_a": per.first().map(|v| format!("{v:.3}")),
                "share_b": per.get(1).map(|v| format!("{v:.3}")),
                "capacity_share_a_at_start": format!("{:.3}", ca / (ca + cb)),
                "adapt_s": adapt.flatten().map(|v| format!("{v:.2}")),
                "error": summary.as_ref().err().map(|e| e.to_string()),
            });
            println!("RUN {row}");
        }
    }
}
