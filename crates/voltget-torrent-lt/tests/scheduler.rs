// SPDX-License-Identifier: AGPL-3.0-only
//! The Multi-WAN scheduler driving libtorrent through an emulated pair of
//! WANs. 127.0.0.2 and 127.0.0.3 are the two adapters; every seeder sits
//! behind a relay that meters what it sends by the address the connection
//! came from, so each "WAN" has its own capacity shared by all of its
//! connections. Only built with the `native` feature.
#![cfg(feature = "native")]

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use voltget_torrent::testing::{make_single_file_torrent, seed_with, SeedOptions, Seeder};
use voltget_torrent_lt::multiwan::MultiWan;
use voltget_torrent_lt::scheduler::SchedulerConfig;
use voltget_torrent_lt::{LtAdd, LtConfig, LtId, LtSession};

const MIB: u64 = 1024 * 1024;

fn ip(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(127, 0, 0, last))
}

fn content(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A link's capacity: a token bucket shared by every connection over it.
struct Link {
    bps: f64,
    state: Mutex<(f64, Instant)>,
}

impl Link {
    fn new(bps: u64) -> Arc<Self> {
        Arc::new(Self { bps: bps as f64, state: Mutex::new((0.0, Instant::now())) })
    }

    async fn take(&self, n: usize) {
        loop {
            let wait = {
                let mut s = self.state.lock().unwrap();
                let now = Instant::now();
                let burst = self.bps * 0.05;
                s.0 = (s.0 + self.bps * now.duration_since(s.1).as_secs_f64()).min(burst.max(n as f64));
                s.1 = now;
                if s.0 >= n as f64 {
                    s.0 -= n as f64;
                    return;
                }
                (n as f64 - s.0) / self.bps
            };
            tokio::time::sleep(Duration::from_secs_f64(wait.max(0.001))).await;
        }
    }
}

type Links = Arc<HashMap<IpAddr, Arc<Link>>>;

/// A relay in front of `seeder`: what the seeder sends is metered by the
/// link of the address the connection came from.
async fn relay(seeder: SocketAddr, links: Links) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((client, from)) = l.accept().await else { return };
            let link = links.get(&from.ip()).cloned();
            tokio::spawn(async move {
                let Ok(upstream) = TcpStream::connect(seeder).await else { return };
                let (mut cr, mut cw) = client.into_split();
                let (mut ur, mut uw) = upstream.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut cr, &mut uw).await;
                    let _ = uw.shutdown().await;
                });
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    let n = match ur.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if let Some(link) = &link {
                        link.take(n).await;
                    }
                    if cw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                let _ = cw.shutdown().await;
            });
        }
    });
    addr
}

struct Bench {
    _root: Root,
    torrent: bytes::Bytes,
    peers: Vec<SocketAddr>,
    _seeders: Vec<Seeder>,
    out: std::path::PathBuf,
    data: Vec<u8>,
}

struct Root(std::path::PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `peers` seeders at `peer_bps` each, behind relays metered by `links`.
async fn bench(tag: &str, len: usize, peers: usize, peer_bps: u32, links: &[(u8, u64)]) -> Bench {
    let root = std::env::temp_dir().join(format!("vg-lt-sched-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let data = content(len);
    let made = make_single_file_torrent(&root.join("seed"), "data.bin", &data).await.unwrap();
    let links: Links = Arc::new(links.iter().map(|(a, bps)| (ip(*a), Link::new(*bps))).collect());
    let mut seeders = Vec::new();
    let mut addrs = Vec::new();
    for _ in 0..peers {
        let s = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: 0, upload_bps: Some(peer_bps) })
            .await
            .unwrap();
        addrs.push(relay(s.addr, links.clone()).await);
        seeders.push(s);
    }
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    Bench { torrent: made.bytes, peers: addrs, _seeders: seeders, out, data, _root: Root(root) }
}

fn session(adapters: &[u8]) -> LtSession {
    LtSession::start(&LtConfig {
        listen: adapters.iter().map(|a| SocketAddr::new(ip(*a), 0)).collect(),
        outgoing: adapters.iter().map(|a| ip(*a)).collect(),
        multiple_connections_per_ip: true,
        ..Default::default()
    })
    .unwrap()
}

/// Quick decisions for short transfers. The pay-back gate is off: these
/// tests check that rebalancing and probing work; the gate has its own unit
/// test, and the benchmark runs the default.
fn fast_config() -> SchedulerConfig {
    SchedulerConfig { rebalance_every: Duration::from_secs(3), min_payback: Duration::ZERO, ..Default::default() }
}

/// Bytes per adapter, from the largest reading of each connection.
#[derive(Default)]
struct Ledger(BTreeMap<(SocketAddr, SocketAddr), (u64, Instant)>);

impl Ledger {
    fn sample(&mut self, lt: &LtSession, id: LtId) {
        let now = Instant::now();
        for p in lt.peers(id) {
            if let (Some(l), Some(r)) = (p.local, p.remote) {
                let e = self.0.entry((l, r)).or_insert((0, now));
                if p.downloaded > e.0 {
                    *e = (p.downloaded, now);
                }
            }
        }
    }

    /// Whether any connection over `adapter` gained bytes after `since`.
    fn grew_after(&self, adapter: IpAddr, since: Instant) -> bool {
        self.0.iter().any(|((l, _), (b, t))| l.ip() == adapter && *t > since && *b > 0)
    }

    fn connections(&self, adapter: IpAddr) -> usize {
        self.0.keys().filter(|(l, _)| l.ip() == adapter).count()
    }
}

/// How a run went.
struct Outcome {
    secs: f64,
    /// Payload received, and what was wanted: the difference is bytes
    /// fetched twice (end-game overlap).
    downloaded: u64,
    wanted: u64,
}

impl Outcome {
    /// One session, one piece picker: what came in is what was wanted, plus
    /// the protocol's own end-game overlap.
    fn assert_little_waste(&self) {
        assert!(self.downloaded <= self.wanted + self.wanted / 20, "downloaded {} for {}", self.downloaded, self.wanted);
    }
}

/// Runs to the end with `on_tick` once a second.
async fn run(
    lt: &LtSession,
    b: &Bench,
    ledger: &mut Ledger,
    mut on_tick: impl FnMut(&LtSession, LtId, f64, Instant),
) -> Outcome {
    let id = lt
        .add(LtAdd { torrent: Some(&b.torrent), save_path: Some(&b.out), peers: b.peers.clone(), ..Default::default() })
        .unwrap();
    let started = Instant::now();
    let mut next = started;
    loop {
        ledger.sample(lt, id);
        let s = lt.status(id).unwrap();
        assert!(s.error.is_none(), "{:?}", s.error);
        if s.finished {
            break;
        }
        if Instant::now() >= next {
            let done = if s.total_wanted > 0 { s.total_wanted_done as f64 / s.total_wanted as f64 } else { 0.0 };
            on_tick(lt, id, done, Instant::now());
            next += Duration::from_secs(1);
        }
        assert!(started.elapsed() < Duration::from_secs(120), "not finished: {s:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let secs = started.elapsed().as_secs_f64();
    lt.flush(id).unwrap();
    while !lt.status(id).unwrap().flushed {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // libtorrent updates its counters about once a second: read them after.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let s = lt.status(id).unwrap();
    assert!(std::fs::read(b.out.join("data.bin")).unwrap() == b.data, "not byte-exact");
    Outcome { secs, downloaded: s.downloaded, wanted: s.total_wanted }
}

#[tokio::test(flavor = "multi_thread")]
async fn scarce_peers_move_to_the_link_with_room() {
    // Six peers at 1 MiB/s; WAN .2 carries 6 MiB/s, WAN .3 only 1.5.
    let b = bench("scarce", 48 * MIB as usize + 12_345, 6, MIB as u32, &[(2, 6 * MIB), (3, 3 * MIB / 2)]).await;
    let lt = session(&[2, 3]);
    let mut ledger = Ledger::default();
    let mut wan = MultiWan::new(fast_config());
    let mut plans = Vec::new();
    let outcome = run(&lt, &b, &mut ledger, |lt, id, _, now| {
        let p = wan.tick(lt, &[id], &[ip(2), ip(3)], now).unwrap();
        plans.push(p);
    })
    .await;
    outcome.assert_little_waste();
    let secs = outcome.secs;
    let last = plans.last().unwrap();
    let slots = |a: IpAddr| last.slots.iter().find(|(x, _)| *x == a).map_or(0, |(_, n)| *n);
    println!("scheduled: {secs:.2} s, slots .2 {} .3 {}, rebalances {}", slots(ip(2)), slots(ip(3)),
        plans.iter().filter(|p| p.reconnect).count());
    assert!(slots(ip(2)) > slots(ip(3)), "{last:?}");
    assert!(slots(ip(3)) >= 1, "exploration keeps a slot");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_wan_stops_at_once_and_a_returning_one_is_used_again() {
    let b = bench("fail", 48 * MIB as usize + 12_345, 6, MIB as u32, &[(2, 4 * MIB), (3, 4 * MIB)]).await;
    let lt = session(&[2, 3]);
    let mut ledger = Ledger::default();
    let mut wan = MultiWan::new(fast_config());
    let mut lost_at = None;
    let mut back_at = None;
    let outcome = run(&lt, &b, &mut ledger, |lt, id, done, now| {
        let eligible: Vec<IpAddr> = if done < 0.25 {
            vec![ip(2), ip(3)]
        } else if done < 0.55 {
            lost_at.get_or_insert(now);
            vec![ip(2)]
        } else {
            back_at.get_or_insert(now);
            vec![ip(2), ip(3)]
        };
        wan.tick(lt, &[id], &eligible, now).unwrap();
    })
    .await;
    outcome.assert_little_waste();
    let (lost, back) = (lost_at.expect("went down"), back_at.expect("came back"));
    // While .3 was out, nothing came over it.
    let during = ledger
        .0
        .iter()
        .any(|((l, _), (b, t))| l.ip() == ip(3) && *t > lost + Duration::from_millis(500) && *t < back && *b > 0);
    assert!(!during, "the failed WAN carried bytes while it was out");
    assert!(ledger.grew_after(ip(3), back), "the returning WAN was used again");
    assert!(ledger.connections(ip(2)) > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_eligible_wan_holds_the_torrent_until_one_returns() {
    let b = bench("none", 24 * MIB as usize + 12_345, 4, 2 * MIB as u32, &[(2, 4 * MIB), (3, 4 * MIB)]).await;
    let lt = session(&[2, 3]);
    let mut ledger = Ledger::default();
    let mut wan = MultiWan::new(fast_config());
    let mut gone: Option<(Instant, u64)> = None;
    let mut held_bytes: Option<u64> = None;
    let outcome = run(&lt, &b, &mut ledger, |lt, id, done, now| {
        let wanted_done = lt.status(id).unwrap().total_wanted_done;
        let eligible: Vec<IpAddr> = match gone {
            None if done > 0.3 => {
                gone = Some((now, wanted_done));
                vec![]
            }
            Some((t, at)) if now.duration_since(t) < Duration::from_secs(4) => {
                // Held: allow a little in flight when the pause landed.
                held_bytes = Some(wanted_done.saturating_sub(at));
                vec![]
            }
            Some(_) => vec![ip(3)],
            None => vec![ip(2), ip(3)],
        };
        wan.tick(lt, &[id], &eligible, now).unwrap();
    })
    .await;
    outcome.assert_little_waste();
    let held = held_bytes.expect("was held");
    assert!(held <= 4 * MIB, "{held} bytes arrived with no eligible WAN");
}

/// Round-robin against the scheduler, one run per call:
/// `MW_ARM` = `rr` | `sched`, `MW_SCEN` = `scarce` | `rich` | `equal`.
/// Prints one `RUN` line. Run only under BENCH.LOCK, in rotated pairs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by the G4 pair script"]
async fn multiwan_benchmark() {
    let arm = std::env::var("MW_ARM").unwrap_or_else(|_| "sched".into());
    let scen = std::env::var("MW_SCEN").unwrap_or_else(|_| "scarce".into());
    let (peers, links): (usize, [(u8, u64); 2]) = match scen.as_str() {
        "scarce" => (6, [(2, 6 * MIB), (3, 3 * MIB / 2)]),
        "rich" => (16, [(2, 6 * MIB), (3, 3 * MIB / 2)]),
        "equal" => (8, [(2, 4 * MIB), (3, 4 * MIB)]),
        other => panic!("unknown scenario {other}"),
    };
    let size: usize = std::env::var("MW_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(64);
    let b = bench(&format!("bench-{scen}-{arm}"), size * MIB as usize + 12_345, peers, MIB as u32, &links).await;
    let lt = session(&[2, 3]);
    let mut ledger = Ledger::default();
    let mut wan = MultiWan::new(SchedulerConfig::default());
    let mut reconnects = 0;
    let outcome = run(&lt, &b, &mut ledger, |lt, id, _, now| {
        if arm == "sched" && wan.tick(lt, &[id], &[ip(2), ip(3)], now).unwrap().reconnect {
            reconnects += 1;
        }
    })
    .await;
    let bytes = |a: IpAddr| ledger.0.iter().filter(|((l, _), _)| l.ip() == a).map(|(_, (b, _))| *b).sum::<u64>();
    println!(
        "RUN scen={scen} size={size} arm={arm} secs={:.3} downloaded={} wanted={} a_bytes={} b_bytes={} a_conns={} b_conns={} reconnects={reconnects}",
        outcome.secs,
        outcome.downloaded,
        outcome.wanted,
        bytes(ip(2)),
        bytes(ip(3)),
        ledger.connections(ip(2)),
        ledger.connections(ip(3))
    );
}
