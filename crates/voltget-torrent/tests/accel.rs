// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent acceleration measurements (Torrent program S14.5).
//!
//! A benchmark, not a gate: every scenario is `#[ignore]` and run one process
//! per run, under BENCH.LOCK, by `torrent-scratch/s14.5/accel_bench.sh`. It
//! uses only engine APIs that the S14 baseline (`b8c203a`) already had, so the
//! same harness measures the baseline and every change.
//!
//! `VOLTGET_ACCEL` picks the scenario; each run prints one line,
//! `ACCEL {json}`. Swarms are on loopback: seeds are libtorrent sessions on
//! 127.0.0.1, reached through [`LatencyProxy`] paths (a round trip and a
//! window: a link of `window / rtt` bytes a second) or plain relays. A seed
//! that must not reach the downloader (as a home user behind NAT cannot be
//! dialled) runs with `seeding_outgoing_connections` off. Evidence class:
//! LOOPBACK. Nothing here measures a real network or real disk hardware
//! other than this machine's.
//!
//! Scenarios:
//! * `mag_xpe_open`, `mag_xpe_nat`: a magnet link naming its one seed
//!   (`x.pe`), the seed able / not able to dial the downloader back.
//! * `mag_xpe_nat_tcp`: the same with a TCP-only seed 50 ms away.
//! * `mag_tracker_nat`: a magnet link with a tracker that names the seed;
//!   `mag_tracker_slow`: the same tracker answering after 400 ms, as an HTTP
//!   tracker on the Internet takes a few hundred milliseconds.
//! * `mag_late_nat`: a magnet link whose seed comes up 3 s after the first
//!   dial (a failed first attempt, then a reconnect).
//! * `swarm_healthy`: four seeds at about 5 MB/s each.
//! * `swarm_mixed`: two fast seeds, two slow ones.
//! * `swarm_tail`: three fast seeds and one very slow one (the endgame).
//! * `swarm_stall`: four fast seeds, one goes silent at 90 % (the endgame);
//!   `swarm_drop`: one goes away at 90 %; `swarm_pause95`: paused at 95 %
//!   for a second and resumed.
//! * `mw_unequal`, `mw_single`, `mw_loss`: Multi-WAN over two loopback
//!   adapters (see [`multiwan`]).
//! * `mwcap_single`, `mwcap_equal`, `mwcap_unequal`, `mwcap_loss`, `mwcap_cell`:
//!   Multi-WAN with each adapter a link of fixed shared capacity (see
//!   [`multiwan_cap`]).
//! * `lt_healthy`, `lt_tail`, `lt_stall`: the swarm scenarios with a raw
//!   session and `VOLTGET_ACCEL_LT` / `VOLTGET_ACCEL_RTT`, for sweeps.
//! * `probe_path`: one plain TCP stream over the fast swarm path (its ceiling).
//! * `bulk_engine`: one large file from two unshaped seeds, through the engine.
//! * `bulk_lt`: the same through a raw session built as the engine's standard
//!   session is, plus `VOLTGET_ACCEL_LT` settings (`name=value,...`).
//!
//! `VOLTGET_ACCEL_DATA` is a folder kept between runs (the content and its
//! torrents are made once); `VOLTGET_ACCEL_MIB` sizes the bulk file (default
//! 1024); `VOLTGET_ACCEL_FORMAT` is `v1` (default) or `hybrid`.
#![cfg(windows)]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_testserver::{LatencyProxy, TcpRelay};
use voltget_torrent::create::{CreateOptions, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};
use voltget_torrent::MagnetLink;
use voltget_torrent_lt::{LtAdd, LtConfig, LtSession, Setting};

const MIB: u64 = 1024 * 1024;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// CPU seconds this process has used (user + kernel), and its peak working
/// set and peak commit in MiB.
fn process() -> (f64, u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut a, mut b, mut k, mut u) = (z, z, z, z);
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the current process's pseudo-handle and correctly sized structs.
    unsafe {
        GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u);
        GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb);
    }
    let secs = |f: FILETIME| ((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)) as f64 / 1e7;
    (secs(k) + secs(u), c.PeakWorkingSetSize as u64 / MIB, c.PeakPagefileUsage as u64 / MIB)
}

/// Content of `len` bytes, the same every time.
fn content(len: u64) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// A one-file torrent of `len` bytes in `pieces`-byte pieces, made once in
/// the data folder and kept: (torrent, folder the file is in, file name).
fn made(len: u64, piece: u32, format: TorrentFormat) -> (Bytes, PathBuf, String) {
    let root = PathBuf::from(env("VOLTGET_ACCEL_DATA").unwrap_or_else(|| std::env::temp_dir().join("voltget-accel-data").to_string_lossy().into_owned()));
    let tag = format!("{}-{}-{:?}", len / 1024, piece / 1024, format).to_lowercase();
    let dir = root.join(&tag);
    let name = "payload.bin".to_string();
    let file = dir.join(&name);
    let torrent = root.join(format!("{tag}.torrent"));
    if !(file.metadata().is_ok_and(|m| m.len() == len) && torrent.exists()) {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, content(len)).unwrap();
        let progress = voltget_torrent::create::CreateProgress::default();
        let c = voltget_torrent::create::create_blocking(
            &CreateOptions { source: file.clone(), format, piece_size: Some(piece), ..Default::default() },
            &progress,
        )
        .unwrap();
        std::fs::write(&torrent, &c.bytes).unwrap();
    }
    (Bytes::from(std::fs::read(&torrent).unwrap()), dir, name)
}

/// A seed: a libtorrent session on 127.0.0.1 with the whole torrent.
/// `dials` off: it never connects out, as nobody can dial a user behind NAT.
fn seed(torrent: &[u8], data: &Path, dials: bool) -> (LtSession, SocketAddr) {
    seed_utp(torrent, data, dials, false)
}

/// [`seed`], speaking uTP as well as TCP when `utp`.
fn seed_utp(torrent: &[u8], data: &Path, dials: bool, utp: bool) -> (LtSession, SocketAddr) {
    let s = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![std::net::IpAddr::from(Ipv4Addr::LOCALHOST)],
        multiple_connections_per_ip: true,
        utp,
        extra: vec![Setting::Bool("seeding_outgoing_connections", dials)],
        ..Default::default()
    })
    .unwrap();
    let id = s.add(LtAdd { torrent: Some(torrent), save_path: Some(data), ..Default::default() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(600);
    while !s.status(id).is_some_and(|st| st.seeding) {
        assert!(Instant::now() < deadline, "the seed never finished checking");
        std::thread::sleep(Duration::from_millis(20));
    }
    let port = s.listen_port().unwrap();
    (s, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

/// An HTTP tracker on 127.0.0.1 that names `peer` to every announce.
async fn tracker(peer: SocketAddr, delay: Duration) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let SocketAddr::V4(peer) = peer else { panic!("an IPv4 peer") };
    let mut answer = b"d8:intervali1800e5:peers6:".to_vec();
    answer.extend_from_slice(&peer.ip().octets());
    answer.extend_from_slice(&peer.port().to_be_bytes());
    answer.push(b'e');
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else { return };
            let answer = answer.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let mut request = Vec::new();
                let mut buf = [0u8; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(&answer).await;
                let _ = conn.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}/announce"), task)
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("voltget-accel-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn leech(state: &Path, peers: Vec<SocketAddr>, trackers: bool, local_swarm: bool) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: !trackers,
        initial_peers: peers,
        // Several seeds share 127.0.0.1 only in the swarm scenarios; a magnet
        // run keeps the engine's real reconnect timing.
        local_test_swarm: local_swarm,
        metadata_timeout: Duration::from_secs(60),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Progress over one download: when each share of the bytes was verified.
#[derive(Default)]
struct Timeline {
    marks: Vec<(f64, f64)>,
    first_byte: Option<f64>,
    done: Option<f64>,
    failed: u64,
    peers_max: u32,
}

impl Timeline {
    fn at(&self, share: f64) -> Option<f64> {
        self.marks.iter().find(|(s, _)| *s >= share).map(|(_, t)| *t)
    }
}

/// Follow `id` until it is complete or `within` has passed, sampling every
/// 50 ms; times are seconds since `t0`. `on_sample` may act on the share done.
async fn follow(e: &TorrentEngine, id: TorrentHandleId, t0: Instant, within: Duration, mut on_sample: impl FnMut(f64)) -> Timeline {
    let mut tl = Timeline::default();
    let deadline = Instant::now() + within;
    loop {
        let s = e.snapshot(id).expect("in the engine");
        let t = t0.elapsed().as_secs_f64();
        if s.downloaded_bytes > 0 && tl.first_byte.is_none() {
            tl.first_byte = Some(t);
        }
        if s.selected_bytes > 0 {
            let share = s.downloaded_bytes as f64 / s.selected_bytes as f64;
            tl.marks.push((share, t));
            on_sample(share);
        }
        tl.failed = s.failed_bytes;
        tl.peers_max = tl.peers_max.max(s.peers_connected);
        if s.phase == TorrentPhase::Complete {
            tl.done = Some(t);
            return tl;
        }
        if Instant::now() >= deadline {
            return tl;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn exact(out: &Path, name: &str, data: &Path) -> bool {
    std::fs::read(out.join(name)).ok() == std::fs::read(data.join(name)).ok()
}

fn json_opt(v: Option<f64>) -> String {
    v.map_or("null".into(), |x| format!("{x:.3}"))
}

fn report(scenario: &str, fields: &[(&str, String)]) {
    let (cpu, ws, commit) = process();
    let mut line = format!("{{\"scenario\":\"{scenario}\"");
    for (k, v) in fields {
        line.push_str(&format!(",\"{k}\":{v}"));
    }
    line.push_str(&format!(",\"cpu_s\":{cpu:.2},\"peak_ws_mib\":{ws},\"peak_commit_mib\":{commit}}}"));
    println!("ACCEL {line}");
}

fn timeline_fields(tl: &Timeline, size: u64, ok: bool) -> Vec<(&'static str, String)> {
    let rate = match (tl.at(0.10), tl.at(0.90)) {
        (Some(a), Some(b)) if b > a => Some(0.8 * size as f64 / (b - a) / 1e6),
        _ => None,
    };
    let tail = match (tl.at(0.95), tl.done) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    let tail90 = match (tl.at(0.90), tl.done) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    vec![
        ("first_byte_s", json_opt(tl.first_byte)),
        ("t10_s", json_opt(tl.at(0.10))),
        ("t50_s", json_opt(tl.at(0.50))),
        ("t90_s", json_opt(tl.at(0.90))),
        ("t95_s", json_opt(tl.at(0.95))),
        ("t99_s", json_opt(tl.at(0.99))),
        ("complete_s", json_opt(tl.done)),
        ("mid_rate_mbs", json_opt(rate)),
        ("tail95_s", json_opt(tail)),
        ("tail90_s", json_opt(tail90)),
        ("failed_bytes", tl.failed.to_string()),
        ("peers_max", tl.peers_max.to_string()),
        ("exact", ok.to_string()),
    ]
}

async fn magnet(scenario: &str) {
    let size = 16 * MIB;
    let (torrent, data, name) = made(size, 256 * 1024, TorrentFormat::V1);
    let info = voltget_torrent::TorrentInfo::from_bytes(&torrent).unwrap();
    let dials = scenario == "mag_xpe_open";
    // Most peers speak uTP as well as TCP (libtorrent tries uTP first): the
    // seed does, reached directly. `mag_xpe_nat_tcp` is a TCP-only peer 50 ms
    // away, and `mag_late_nat` one that is down at first (both TCP only).
    let (seed_lt, seed_addr) = seed_utp(&torrent, &data, dials, true);
    let late = scenario == "mag_late_nat";
    let (path, _proxy) = if late {
        // A port nothing answers on yet; the relay to the seed opens on it 3 s
        // after the first dial.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        (SocketAddr::from((Ipv4Addr::LOCALHOST, port)), None)
    } else if scenario == "mag_xpe_nat_tcp" {
        let p = LatencyProxy::start(seed_addr, Duration::from_millis(50), MIB as usize).await.unwrap();
        (SocketAddr::from((Ipv4Addr::LOCALHOST, p.port())), Some(p))
    } else {
        (seed_addr, None)
    };
    let with_tracker = scenario.starts_with("mag_tracker");
    let (tracker_url, _tracker) = if with_tracker {
        let delay = if scenario == "mag_tracker_slow" { Duration::from_millis(400) } else { Duration::ZERO };
        let (u, t) = tracker(path, delay).await;
        (Some(u), Some(t))
    } else {
        (None, None)
    };
    let mut link = format!("magnet:?xt=urn:btih:{}", info.info_hash);
    match &tracker_url {
        Some(u) => link.push_str(&format!("&tr={}", u.replace(':', "%3A").replace('/', "%2F"))),
        None => link.push_str(&format!("&x.pe={path}")),
    }
    let magnet = MagnetLink::parse(&link).unwrap();
    let dir = scratch(scenario);
    let e = leech(&dir.join("state"), Vec::new(), with_tracker, false).await;
    let late_relay = if late {
        let target = seed_addr;
        Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            TcpRelay::start_on(path, target).await.unwrap()
        }))
    } else {
        None
    };
    let t0 = Instant::now();
    let connected = std::sync::Mutex::new(None::<f64>);
    let resolved = e
        .resolve_watching(&magnet, None, || false, |s| {
            if s.peers_connected > 0 {
                connected.lock().unwrap().get_or_insert(t0.elapsed().as_secs_f64());
            }
            true
        })
        .await;
    let t_meta = t0.elapsed().as_secs_f64();
    let Ok(resolved) = resolved else {
        report(scenario, &[("metadata", "false".into()), ("metadata_s", format!("{t_meta:.3}"))]);
        return;
    };
    let out = dir.join("out");
    let id = e
        .add(AddSpec {
            torrent_bytes: resolved.torrent_bytes.clone(),
            output_dir: out.clone(),
            trackers: magnet.trackers.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let t_added = t0.elapsed().as_secs_f64();
    // `VOLTGET_ACCEL_TRACE`: the first seconds after the hand-over, every 20 ms
    // (peers connected / known, verified bytes), for diagnosis.
    if env("VOLTGET_ACCEL_TRACE").is_some() {
        let until = Instant::now() + Duration::from_secs(8);
        let mut last = None;
        while Instant::now() < until {
            let s = e.snapshot(id).unwrap();
            let now = (s.peers_connected, s.peers_known, s.downloaded_bytes > 0);
            if last != Some(now) {
                println!("TRACE {:.3} connected={} known={} bytes={}", t0.elapsed().as_secs_f64(), s.peers_connected, s.peers_known, s.downloaded_bytes);
                last = Some(now);
            }
            if s.downloaded_bytes > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let tl = follow(&e, id, t0, Duration::from_secs(60), |_| {}).await;
    let ok = tl.done.is_some() && exact(&out, &name, &data);
    let mut f = vec![
        ("metadata", "true".into()),
        ("connected_s", json_opt(*connected.lock().unwrap())),
        ("metadata_s", format!("{t_meta:.3}")),
        ("added_s", format!("{t_added:.3}")),
        ("after_metadata_first_byte_s", json_opt(tl.first_byte.map(|t| t - t_meta))),
    ];
    f.extend(timeline_fields(&tl, size, ok));
    report(scenario, &f);
    e.shutdown().await;
    drop(late_relay);
    drop(seed_lt);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A path to a seed: `rtt` round trip, `window` bytes in flight.
async fn shaped(seed: SocketAddr, rtt_ms: u64, window: usize) -> LatencyProxy {
    LatencyProxy::start(seed, Duration::from_millis(rtt_ms), window).await.unwrap()
}

async fn swarm(scenario: &str) {
    let size = 128 * MIB;
    let (torrent, data, name) = made(size, 512 * 1024, TorrentFormat::V1);
    // (rtt ms, window): fast is about 5 MB/s.
    let fast = (50, 256 * 1024);
    let paths: Vec<(u64, usize)> = match scenario {
        "swarm_healthy" | "swarm_stall" | "swarm_drop" | "swarm_pause95" => vec![fast; 4],
        "swarm_mixed" => vec![fast, fast, (300, 32 * 1024), (300, 32 * 1024)],
        "swarm_tail" => vec![fast, fast, fast, (1000, 16 * 1024)],
        _ => unreachable!(),
    };
    let mut seeds = Vec::new();
    let mut proxies = Vec::new();
    let mut relays = Vec::new();
    for (i, (rtt, win)) in paths.iter().enumerate() {
        let (s, addr) = seed(&torrent, &data, false);
        // In `swarm_stall` the first seed's path can go silent.
        let target = if scenario == "swarm_stall" && i == 0 {
            let r = TcpRelay::start(addr).await.unwrap();
            let a = r.addr;
            relays.push(r);
            a
        } else {
            addr
        };
        proxies.push(shaped(target, *rtt, *win).await);
        seeds.push(Some(s));
    }
    let dir = scratch(scenario);
    let e = leech(&dir.join("state"), proxies.iter().map(|p| SocketAddr::from((Ipv4Addr::LOCALHOST, p.port()))).collect(), false, true).await;
    let out = dir.join("out");
    let t0 = Instant::now();
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), ..Default::default() }).await.unwrap();
    // `swarm_pause95`: paused at 95 % for a second, then resumed.
    let mut before = Vec::new();
    if scenario == "swarm_pause95" {
        let deadline = Instant::now() + Duration::from_secs(300);
        while Instant::now() < deadline {
            let s = e.snapshot(id).unwrap();
            if s.selected_bytes > 0 {
                let share = s.downloaded_bytes as f64 / s.selected_bytes as f64;
                before.push((share, t0.elapsed().as_secs_f64()));
                if share >= 0.95 {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        e.pause(id).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        e.resume(id).await.unwrap();
    }
    let mut silenced = false;
    let mut tl = follow(&e, id, t0, Duration::from_secs(300), |share| {
        if !silenced && share >= 0.90 {
            if let Some(r) = relays.first() {
                r.silence(Duration::from_secs(600));
                silenced = true;
            }
            if scenario == "swarm_drop" {
                // One seed goes away: its connections close.
                seeds[0] = None;
                silenced = true;
            }
        }
    })
    .await;
    let first = before.iter().find(|(share, _)| *share > 0.0).map(|(_, t)| *t);
    before.append(&mut tl.marks);
    tl.marks = before;
    if first.is_some() {
        tl.first_byte = first;
    }
    let ok = tl.done.is_some() && exact(&out, &name, &data);
    report(scenario, &timeline_fields(&tl, size, ok));
    e.shutdown().await;
    drop(seeds);
    let _ = std::fs::remove_dir_all(&dir);
}

fn format_of() -> TorrentFormat {
    match env("VOLTGET_ACCEL_FORMAT").as_deref() {
        Some("hybrid") => TorrentFormat::Hybrid,
        _ => TorrentFormat::V1,
    }
}

async fn bulk_engine() {
    let size = env("VOLTGET_ACCEL_MIB").and_then(|v| v.parse().ok()).unwrap_or(1024) * MIB;
    let (torrent, data, name) = made(size, 1024 * 1024, format_of());
    let seeds: Vec<_> = (0..2).map(|_| seed(&torrent, &data, false)).collect();
    let dir = scratch("bulk_engine");
    let e = leech(&dir.join("state"), seeds.iter().map(|(_, a)| *a).collect(), false, true).await;
    let out = dir.join("out");
    let (cpu0, _, _) = process();
    let t0 = Instant::now();
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), ..Default::default() }).await.unwrap();
    let tl = follow(&e, id, t0, Duration::from_secs(900), |_| {}).await;
    let (cpu1, _, _) = process();
    let ok = tl.done.is_some() && exact(&out, &name, &data);
    let mut f = timeline_fields(&tl, size, ok);
    f.push(("format", format!("\"{:?}\"", format_of())));
    f.push(("size_mib", (size / MIB).to_string()));
    f.push(("download_cpu_s", format!("{:.2}", cpu1 - cpu0)));
    f.push(("rate_mbs", json_opt(tl.done.map(|d| size as f64 / d / 1e6))));
    report("bulk_engine", &f);
    e.shutdown().await;
    drop(seeds);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ask a raw session to write out what it holds of `id` and wait until it
/// has (at most 60 s): seconds taken, `None` if it never said so.
fn flush_wait(lt: &LtSession, id: voltget_torrent_lt::LtId) -> Option<f64> {
    let t = Instant::now();
    lt.flush(id).ok()?;
    while t.elapsed() < Duration::from_secs(60) {
        if lt.status(id).is_some_and(|st| st.flushed) {
            return Some(t.elapsed().as_secs_f64());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// The settings given in `VOLTGET_ACCEL_LT`, e.g. `hashing_threads=2`.
fn lt_extra() -> Vec<Setting> {
    let Some(v) = env("VOLTGET_ACCEL_LT") else { return Vec::new() };
    v.split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| {
            let k: &'static str = Box::leak(k.trim().to_string().into_boxed_str());
            match v.trim() {
                "true" => Setting::Bool(k, true),
                "false" => Setting::Bool(k, false),
                n => Setting::Int(k, n.parse().expect("an integer setting")),
            }
        })
        .collect()
}

async fn bulk_lt() {
    let size = env("VOLTGET_ACCEL_MIB").and_then(|v| v.parse().ok()).unwrap_or(1024) * MIB;
    let (torrent, data, name) = made(size, 1024 * 1024, format_of());
    let seeds: Vec<_> = (0..2).map(|_| seed(&torrent, &data, false)).collect();
    let dir = scratch("bulk_lt");
    let extra = lt_extra();
    // The engine's standard session, as `standard_config` builds it (no
    // proxy, test swarm on loopback), plus the settings under test.
    let lt = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![std::net::IpAddr::from(Ipv4Addr::LOCALHOST)],
        multiple_connections_per_ip: true,
        utp: true,
        min_reconnect_secs: 1,
        extra: extra.clone(),
        ..Default::default()
    })
    .unwrap();
    let out = dir.join("out");
    let (cpu0, _, _) = process();
    let t0 = Instant::now();
    let peers: Vec<SocketAddr> = seeds.iter().map(|(_, a)| *a).collect();
    let id = lt.add(LtAdd { torrent: Some(&torrent), save_path: Some(&out), peers, ..Default::default() }).unwrap();
    let mut marks = Vec::new();
    let mut done = None;
    let mut first_byte = None;
    let deadline = Instant::now() + Duration::from_secs(900);
    while Instant::now() < deadline {
        let st = lt.status(id).unwrap();
        let t = t0.elapsed().as_secs_f64();
        if st.total_wanted_done > 0 && first_byte.is_none() {
            first_byte = Some(t);
        }
        if st.total_wanted > 0 {
            marks.push((st.total_wanted_done as f64 / st.total_wanted as f64, t));
        }
        if st.finished || st.seeding {
            done = Some(t);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (cpu1, _, _) = process();
    let flush = done.and_then(|_| flush_wait(&lt, id));
    let tl = Timeline { marks, first_byte, done, failed: 0, peers_max: 0 };
    let ok = done.is_some() && exact(&out, &name, &data);
    let mut f = timeline_fields(&tl, size, ok);
    f.push(("format", format!("\"{:?}\"", format_of())));
    f.push(("size_mib", (size / MIB).to_string()));
    f.push(("settings", format!("\"{}\"", extra.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(" "))));
    f.push(("download_cpu_s", format!("{:.2}", cpu1 - cpu0)));
    f.push(("rate_mbs", json_opt(done.map(|d| size as f64 / d / 1e6))));
    f.push(("flush_s", json_opt(flush)));
    report("bulk_lt", &f);
    drop(lt);
    drop(seeds);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The swarm scenarios with a raw session (built as the engine's standard
/// session is, uTP off: the paths are TCP) taking `VOLTGET_ACCEL_LT`, for
/// setting sweeps: `lt_healthy` four seeds, `lt_tail` three and a very slow one
/// (16 KiB window), `lt_stall` four, the first going silent at 90 %. Each path
/// has `VOLTGET_ACCEL_RTT` ms (default 200) and a 1 MiB window (about 5 MB/s
/// at 200 ms), the slow one a 16 KiB window.
async fn swarm_lt(scenario: &str) {
    let size = 128 * MIB;
    let (torrent, data, name) = made(size, 512 * 1024, TorrentFormat::V1);
    let rtt: u64 = env("VOLTGET_ACCEL_RTT").and_then(|v| v.parse().ok()).unwrap_or(200);
    let fast = (rtt, MIB as usize);
    let paths: Vec<(u64, usize)> = match scenario {
        "lt_healthy" | "lt_stall" => vec![fast; 4],
        "lt_tail" => vec![fast, fast, fast, (rtt, 16 * 1024)],
        _ => unreachable!(),
    };
    let mut seeds = Vec::new();
    let mut proxies = Vec::new();
    let mut relays = Vec::new();
    for (i, (r, w)) in paths.iter().enumerate() {
        let (s, addr) = seed(&torrent, &data, false);
        let target = if scenario == "lt_stall" && i == 0 {
            let relay = TcpRelay::start(addr).await.unwrap();
            let a = relay.addr;
            relays.push(relay);
            a
        } else {
            addr
        };
        proxies.push(shaped(target, *r, *w).await);
        seeds.push(s);
    }
    let dir = scratch(scenario);
    let mut extra = vec![Setting::Bool("enable_outgoing_utp", false)];
    extra.extend(lt_extra());
    let lt = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![std::net::IpAddr::from(Ipv4Addr::LOCALHOST)],
        multiple_connections_per_ip: true,
        utp: true,
        min_reconnect_secs: 1,
        extra: extra.clone(),
        ..Default::default()
    })
    .unwrap();
    let out = dir.join("out");
    let peers: Vec<SocketAddr> = proxies.iter().map(|p| SocketAddr::from((Ipv4Addr::LOCALHOST, p.port()))).collect();
    let t0 = Instant::now();
    let id = lt.add(LtAdd { torrent: Some(&torrent), save_path: Some(&out), peers, ..Default::default() }).unwrap();
    let (mut marks, mut done, mut first_byte, mut silenced, mut redundant) = (Vec::new(), None, None, false, 0);
    let deadline = Instant::now() + Duration::from_secs(600);
    while Instant::now() < deadline {
        let st = lt.status(id).unwrap();
        let t = t0.elapsed().as_secs_f64();
        if st.total_wanted_done > 0 && first_byte.is_none() {
            first_byte = Some(t);
        }
        if st.total_wanted > 0 {
            let share = st.total_wanted_done as f64 / st.total_wanted as f64;
            marks.push((share, t));
            if !silenced && share >= 0.90 {
                if let Some(r) = relays.first() {
                    r.silence(Duration::from_secs(900));
                    silenced = true;
                }
            }
        }
        redundant = st.redundant_bytes;
        if st.finished || st.seeding {
            done = Some(t);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let flush = done.and_then(|_| flush_wait(&lt, id));
    let tl = Timeline { marks, first_byte, done, failed: 0, peers_max: 0 };
    let ok = done.is_some() && exact(&out, &name, &data);
    let mut f = timeline_fields(&tl, size, ok);
    f.push(("flush_s", json_opt(flush)));
    f.push(("rtt_ms", rtt.to_string()));
    f.push(("redundant_bytes", redundant.to_string()));
    f.push(("settings", format!("\"{}\"", extra.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(" "))));
    report(scenario, &f);
    drop(lt);
    drop(seeds);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Multi-WAN over two loopback adapters (127.0.0.2, 127.0.0.3). Each of four
/// seeds is reached through a path whose round trip depends on the adapter
/// the connection leaves from (128 KiB window): `mw_unequal` 20 ms over A,
/// 200 ms over B (about 6.5 and 0.65 MB/s per connection); `mw_single` A
/// only, the reference; `mw_loss` both 20 ms, B taken away at 30 % and given
/// back at 60 %. Reports the per-adapter verified bytes, which must add up to
/// the file.
async fn multiwan(scenario: &str) {
    let size = 96 * MIB;
    let (torrent, data, name) = made(size, 512 * 1024, TorrentFormat::V1);
    let a = std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let b = std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
    let rtt_b = if scenario == "mw_unequal" { 200 } else { 20 };
    let mut seeds = Vec::new();
    let mut proxies = Vec::new();
    for _ in 0..4 {
        let (s, addr) = seed(&torrent, &data, false);
        proxies.push(
            LatencyProxy::start_by_source(addr, vec![(a, Duration::from_millis(20)), (b, Duration::from_millis(rtt_b))], Duration::from_millis(20), 128 * 1024)
                .await
                .unwrap(),
        );
        seeds.push(s);
    }
    let dir = scratch(scenario);
    let e = leech(&dir.join("state"), proxies.iter().map(|p| SocketAddr::from((Ipv4Addr::LOCALHOST, p.port()))).collect(), false, true).await;
    let adapters = if scenario == "mw_single" { vec![a] } else { vec![a, b] };
    let out = dir.join("out");
    let t0 = Instant::now();
    let id = e
        .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), multi_wan: Some(adapters.clone()), ..Default::default() })
        .await
        .unwrap();
    let (mut lost_at, mut back_at) = (None, None);
    let tl = follow(&e, id, t0, Duration::from_secs(300), |share| {
        if scenario == "mw_loss" {
            if lost_at.is_none() && share >= 0.30 {
                e.set_multi_wan_adapters(vec![a]);
                lost_at = Some(t0.elapsed().as_secs_f64());
            } else if lost_at.is_some() && back_at.is_none() && share >= 0.60 {
                e.set_multi_wan_adapters(vec![a, b]);
                back_at = Some(t0.elapsed().as_secs_f64());
            }
        }
    })
    .await;
    let ok = tl.done.is_some() && exact(&out, &name, &data);
    let s = e.snapshot(id).unwrap();
    let by = |x: std::net::IpAddr| s.adapters.iter().filter(|r| r.local == x).map(|r| r.verified).sum::<u64>();
    let sum: u64 = s.adapters.iter().map(|r| r.verified).sum();
    let mut f = timeline_fields(&tl, size, ok);
    f.push(("verified_a_mib", format!("{:.2}", by(a) as f64 / MIB as f64)));
    f.push(("verified_b_mib", format!("{:.2}", by(b) as f64 / MIB as f64)));
    f.push(("verified_sum_is_size", (sum == size).to_string()));
    f.push(("network_verified_is_size", (s.network_verified_bytes == size).to_string()));
    f.push(("lost_at_s", json_opt(lost_at)));
    f.push(("back_at_s", json_opt(back_at)));
    report(scenario, &f);
    e.shutdown().await;
    drop(seeds);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One WAN's capacity: a token bucket every connection from its address
/// shares (as connections over one link share its bandwidth).
struct Bucket {
    rate: f64,
    tokens: f64,
    at: Instant,
}

type Buckets = std::sync::Arc<std::collections::HashMap<std::net::IpAddr, std::sync::Arc<tokio::sync::Mutex<Bucket>>>>;

fn buckets(caps: &[(std::net::IpAddr, u64)]) -> Buckets {
    std::sync::Arc::new(
        caps.iter()
            .map(|(ip, bps)| (*ip, std::sync::Arc::new(tokio::sync::Mutex::new(Bucket { rate: *bps as f64, tokens: 0.0, at: Instant::now() }))))
            .collect(),
    )
}

/// A relay in front of `upstream` whose downstream bytes are paced by the
/// client address's bucket (unlisted addresses are not paced). It connects
/// upstream from the client's own address, so the seed sees each adapter.
async fn link_shaper(upstream: SocketAddr, links: Buckets) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((client, peer)) = listener.accept().await else { return };
            let bucket = links.get(&peer.ip()).cloned();
            tokio::spawn(async move {
                let Ok(sock) = tokio::net::TcpSocket::new_v4() else { return };
                if sock.bind(SocketAddr::new(peer.ip(), 0)).is_err() {
                    return;
                }
                let Ok(up) = sock.connect(upstream).await else { return };
                let _ = up.set_nodelay(true);
                let _ = client.set_nodelay(true);
                let (mut cr, mut cw) = client.into_split();
                let (mut ur, mut uw) = up.into_split();
                let to_up = tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut cr, &mut uw).await;
                    let _ = uw.shutdown().await;
                });
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    let n = match ur.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if let Some(b) = &bucket {
                        loop {
                            let wait = {
                                let mut b = b.lock().await;
                                let now = Instant::now();
                                // At most 50 ms of burst.
                                b.tokens = (b.tokens + now.duration_since(b.at).as_secs_f64() * b.rate).min(b.rate * 0.05);
                                b.at = now;
                                if b.tokens >= n as f64 {
                                    b.tokens -= n as f64;
                                    None
                                } else {
                                    Some(Duration::from_secs_f64((n as f64 - b.tokens) / b.rate))
                                }
                            };
                            match wait {
                                None => break,
                                Some(d) => tokio::time::sleep(d.max(Duration::from_millis(1))).await,
                            }
                        }
                    }
                    if cw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                to_up.abort();
            });
        }
    });
    (port, task)
}

/// Multi-WAN with each adapter a link of fixed capacity, shared by all its
/// connections (`link_shaper`): `mwcap_single` A only (3 MB/s), the
/// reference; `mwcap_equal` A and B at 3 MB/s each; `mwcap_unequal` A 4, B
/// 1.5 MB/s; `mwcap_loss` both 3 MB/s, B taken away at 30 % and given back at
/// 60 %; `mwcap_cell` A 4 MB/s 20 ms away, B 1.5 MB/s 200 ms away (cellular-like).
/// 60 %. Four seeds; the per-adapter verified bytes must add up to the file.
async fn multiwan_cap(scenario: &str) {
    let size = 96 * MIB;
    let (torrent, data, name) = made(size, 512 * 1024, TorrentFormat::V1);
    let a = std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let b = std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
    let (ca, cb) = if matches!(scenario, "mwcap_unequal" | "mwcap_cell") { (4_000_000, 1_500_000) } else { (3_000_000, 3_000_000) };
    let links = buckets(&[(a, ca), (b, cb)]);
    let mut seeds = Vec::new();
    let mut shapers = Vec::new();
    let mut delays = Vec::new();
    for _ in 0..4 {
        let (s, addr) = seed(&torrent, &data, false);
        // `mwcap_cell`: B's link is also 200 ms away (A's 20 ms); 4 MiB
        // windows, so capacity is still the limit.
        let target = if scenario == "mwcap_cell" {
            let d = LatencyProxy::start_by_source(addr, vec![(a, Duration::from_millis(20)), (b, Duration::from_millis(200))], Duration::from_millis(20), 4 * MIB as usize)
                .await
                .unwrap();
            let t = SocketAddr::from((Ipv4Addr::LOCALHOST, d.port()));
            delays.push(d);
            t
        } else {
            addr
        };
        shapers.push(link_shaper(target, links.clone()).await);
        seeds.push(s);
    }
    let dir = scratch(scenario);
    let e = leech(&dir.join("state"), shapers.iter().map(|(p, _)| SocketAddr::from((Ipv4Addr::LOCALHOST, *p))).collect(), false, true).await;
    let adapters = if scenario == "mwcap_single" { vec![a] } else { vec![a, b] };
    let out = dir.join("out");
    let t0 = Instant::now();
    let id = e
        .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), multi_wan: Some(adapters.clone()), ..Default::default() })
        .await
        .unwrap();
    let (mut lost_at, mut back_at) = (None, None);
    let tl = follow(&e, id, t0, Duration::from_secs(300), |share| {
        if scenario == "mwcap_loss" {
            if lost_at.is_none() && share >= 0.30 {
                e.set_multi_wan_adapters(vec![a]);
                lost_at = Some(t0.elapsed().as_secs_f64());
            } else if lost_at.is_some() && back_at.is_none() && share >= 0.60 {
                e.set_multi_wan_adapters(vec![a, b]);
                back_at = Some(t0.elapsed().as_secs_f64());
            }
        }
    })
    .await;
    let ok = tl.done.is_some() && exact(&out, &name, &data);
    let s = e.snapshot(id).unwrap();
    let by = |x: std::net::IpAddr| s.adapters.iter().filter(|r| r.local == x).map(|r| r.verified).sum::<u64>();
    let sum: u64 = s.adapters.iter().map(|r| r.verified).sum();
    let mut f = timeline_fields(&tl, size, ok);
    f.push(("verified_a_mib", format!("{:.2}", by(a) as f64 / MIB as f64)));
    f.push(("verified_b_mib", format!("{:.2}", by(b) as f64 / MIB as f64)));
    f.push(("verified_sum_is_size", (sum == size).to_string()));
    f.push(("network_verified_is_size", (s.network_verified_bytes == size).to_string()));
    f.push(("lost_at_s", json_opt(lost_at)));
    f.push(("back_at_s", json_opt(back_at)));
    f.push(("rate_mbs", json_opt(tl.done.map(|d| size as f64 / d / 1e6))));
    report(scenario, &f);
    e.shutdown().await;
    for (_, t) in shapers {
        t.abort();
    }
    drop(seeds);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What one plain TCP stream gets through the swarm scenarios' fast path
/// (50 ms, 256 KiB window): the ceiling a peer connection could reach on it.
async fn probe_path() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let total: usize = 64 * MIB as usize;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut c, _) = listener.accept().await.unwrap();
        let chunk = vec![7u8; 64 * 1024];
        let mut sent = 0;
        while sent < total {
            c.write_all(&chunk).await.unwrap();
            sent += chunk.len();
        }
    });
    let p = shaped(origin, 50, 256 * 1024).await;
    let mut c = tokio::net::TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, p.port()))).await.unwrap();
    let mut buf = vec![0u8; 256 * 1024];
    let (mut got, mut t10) = (0usize, None);
    let t0 = Instant::now();
    while got < total {
        let n = c.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        got += n;
        if t10.is_none() && got >= total / 10 {
            t10 = Some(t0.elapsed().as_secs_f64());
        }
    }
    let t = t0.elapsed().as_secs_f64();
    let mid = 0.9 * total as f64 / (t - t10.unwrap()) / 1e6;
    report("probe_path", &[("bytes", got.to_string()), ("mid_rate_mbs", format!("{mid:.3}")), ("nominal_mbs", format!("{:.3}", 256.0 * 1024.0 / 0.05 / 1e6))]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark: run by torrent-scratch/s14.5/accel_bench.sh under BENCH.LOCK"]
async fn accel_run() {
    let scenario = env("VOLTGET_ACCEL").expect("VOLTGET_ACCEL names the scenario");
    match scenario.as_str() {
        s if s.starts_with("mag_") => magnet(s).await,
        s if s.starts_with("swarm_") => swarm(s).await,
        "bulk_engine" => bulk_engine().await,
        "bulk_lt" => bulk_lt().await,
        "probe_path" => probe_path().await,
        s if s.starts_with("mw_") => multiwan(s).await,
        s if s.starts_with("mwcap_") => multiwan_cap(s).await,
        s if s.starts_with("lt_") => swarm_lt(s).await,
        other => panic!("no scenario {other}"),
    }
}
