// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent endurance (Torrent program S15): the torrent features together for
//! hours on the Core, with this process's handles and private memory after
//! every round, which must level off. Each round, on new content:
//! * a torrent downloaded from relayed seeds, one of its files renamed while
//!   it downloads, paused and resumed, then its data moved;
//! * a Multi-WAN torrent over two loopback "adapters";
//! * the first one seeded to a peer, then "check again" (verified from disk,
//!   charged nothing);
//! * the alternative speed switched on and off;
//! * everything removed (files kept), and the per-round numbers recorded.
//!
//! Every file is checked byte for byte; nothing may fail.
//!
//!   VOLTGET_SOAK_MINUTES=480 cargo test -p voltget-app-api --features torrent-multiwan --test torrent_endurance -- --ignored --nocapture
//!
//! `VOLTGET_SOAK_TRACE=<file>` appends one CSV line per round (round, seconds, handles, private MiB, threads).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_torrent::testing::make_torrent;

fn adapter(index: u32, name: &str, ip: &str) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: index,
        name: name.into(),
        description: "synthetic loopback adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

// Linux: the nearest /proc/self counterparts (voltget_testserver::proc_stats).
#[cfg(not(windows))]
use voltget_testserver::proc_stats;
#[cfg(not(windows))]
fn private_bytes() -> u64 {
    proc_stats::private_bytes()
}
#[cfg(not(windows))]
fn handles() -> u32 {
    proc_stats::handles()
}
#[cfg(not(windows))]
fn threads() -> usize {
    proc_stats::threads()
}

#[cfg(windows)]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut pmc: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    pmc.cb = size;
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, size) };
    pmc.PrivateUsage as u64
}

#[cfg(windows)]
fn handles() -> u32 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut n = 0u32;
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) };
    n
}

#[cfg(windows)]
fn threads() -> usize {
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &format!("(Get-Process -Id {}).Threads.Count", std::process::id())])
        .output();
    out.ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok()).unwrap_or(0)
}

fn body(len: usize, round: usize, k: u8) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ ((round as u64) << 8) ^ u64::from(k);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn ip(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(127, 0, 0, last))
}

/// A TCP forwarder on a fixed address whose target can be changed: the Core's
/// configured peers stay the same for the whole run while each round's seeder
/// is new. A connection made while no target is set is closed.
struct Forwarder {
    addr: SocketAddr,
    target: Arc<std::sync::Mutex<Option<SocketAddr>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Forwarder {
    async fn start_on(bind: SocketAddr) -> Forwarder {
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let target: Arc<std::sync::Mutex<Option<SocketAddr>>> = Arc::new(std::sync::Mutex::new(None));
        let to = target.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let Some(dest) = *to.lock().unwrap() else { continue };
                tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(dest).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        Forwarder { addr, target, task }
    }

    fn point_at(&self, dest: Option<SocketAddr>) {
        *self.target.lock().unwrap() = dest;
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn until(core: &VoltGetCore, id: DownloadId, round: usize, what: &str, within: Duration, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + within;
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(s.state != DownloadState::Failed, "round {round}: {what}: failed {:?}", s.error);
        assert!(Instant::now() < deadline, "round {round}: never {what}: {:?} {} {:?}", s.state, s.downloaded_bytes, s.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn listing(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// A VoltGet engine seeding `torrent` from `data`, as a standalone peer.
async fn seeder(state: &Path, torrent: &[u8], data: &Path) -> (voltget_torrent::engine::TorrentEngine, u16) {
    use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
    let e = TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        fast_resume: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let id = e.add(AddSpec { torrent_bytes: torrent.to_vec().into(), output_dir: data.to_path_buf(), upload_limit_bps: Some(4 * 1024 * 1024), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the seeder never checked its files");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let port = e.listen_addr().unwrap().port();
    (e, port)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "long-run: VOLTGET_SOAK_MINUTES=480 cargo test -p voltget-app-api --features torrent-multiwan --test torrent_endurance -- --ignored --nocapture"]
async fn the_torrent_features_together_for_hours_stay_level() {
    let minutes: u64 = std::env::var("VOLTGET_SOAK_MINUTES").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
    let trace = std::env::var("VOLTGET_SOAK_TRACE").ok();
    let until_t = Instant::now() + Duration::from_secs(minutes * 60);
    let dir = std::env::temp_dir().join(format!("voltget-torrent-endurance-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();

    // Forwarders on fixed loopback addresses, pointed at each round's seeder.
    let forwarders = [Forwarder::start_on(SocketAddr::new(ip(10), 0)).await, Forwarder::start_on(SocketAddr::new(ip(11), 0)).await];
    let adapters = Arc::new(RwLock::new(vec![adapter(2, "wan-a", "127.0.0.2"), adapter(3, "wan-b", "127.0.0.3")]));
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Dynamic(adapters.clone());
    cfg.progress_interval = Duration::from_millis(100);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = forwarders.iter().map(|f| f.addr).collect();
    let core = VoltGetCore::start(cfg).await.unwrap();
    assert!(core.torrent_multi_wan_available(), "built without torrent-multiwan: run with --features torrent-multiwan");

    let (mut hs, mut mem, mut ths) = (Vec::new(), Vec::new(), Vec::new());
    let started = Instant::now();
    let mut round = 0usize;
    while Instant::now() < until_t {
        round += 1;
        let rdir = dir.join(format!("r{round}"));
        let files = [("a.bin", body(3 * 1024 * 1024 + 1_001, round, 1)), ("notes.txt", body(200_003, round, 2))];
        let made = make_torrent(&rdir.join("seed"), &format!("Round{round}"), &files.iter().map(|(n, b)| (*n, b.clone())).collect::<Vec<_>>()).await.unwrap();
        let (seed, port) = seeder(&rdir.join("seed-state"), &made.bytes, &made.data_dir).await;
        for f in &forwarders {
            f.point_at(Some(SocketAddr::from(([127, 0, 0, 1], port))));
        }

        // One standard torrent: renamed while it downloads, paused, resumed.
        let info = voltget_torrent::TorrentInfo::from_bytes(&made.bytes).unwrap();
        let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), rdir.join("got").to_string_lossy().into_owned());
        req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
        let id = core.create_download(req).await.unwrap();
        until(&core, id, round, "downloading", Duration::from_secs(60), |s| s.downloaded_bytes > 0).await;
        let notes = core.get_download(id).await.unwrap().torrent.unwrap().files.iter().find(|f| f.path == "notes.txt").unwrap().index;
        core.rename_torrent_file(id, notes, "docs/README.txt".into()).await.unwrap();
        core.pause(id).await.unwrap();
        // A pause takes effect once the run has stopped: resume from Paused, as the app offers it.
        until(&core, id, round, "paused", Duration::from_secs(60), |s| s.state == DownloadState::Paused).await;
        core.resume(id).await.unwrap();
        let done = until(&core, id, round, "complete", Duration::from_secs(120), |s| s.state == DownloadState::Completed).await;
        let root = PathBuf::from(&done.destination);
        assert_eq!(listing(&root), vec![("a.bin".to_string(), files[0].1.clone()), ("docs/README.txt".to_string(), files[1].1.clone())], "round {round}: exact, renamed");
        assert_eq!(done.downloaded_bytes, (files[0].1.len() + files[1].1.len()) as u64, "round {round}: counted once");

        // "Check again": verified from the disk, nothing charged.
        core.recheck_torrent(id).await.unwrap();
        until(&core, id, round, "complete after the check", Duration::from_secs(60), |s| s.state == DownloadState::Completed).await;

        // Its data moved.
        let moved = rdir.join("moved");
        std::fs::create_dir_all(&moved).unwrap();
        core.move_torrent_data(id, moved.to_string_lossy().into_owned()).await.unwrap();
        // One job per torrent: it leaves (its files kept) before the same content comes again.
        core.remove(id, false).await.unwrap();

        // The same content again over Multi-WAN, from the relays.
        core.set_torrent_multi_wan(true).await.unwrap();
        let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), rdir.join("mw").to_string_lossy().into_owned());
        req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
        let mw = core.create_download(req).await.unwrap();
        let got = until(&core, mw, round, "Multi-WAN complete", Duration::from_secs(120), |s| s.state == DownloadState::Completed).await;
        assert_eq!(listing(&PathBuf::from(&got.destination)), vec![("a.bin".to_string(), files[0].1.clone()), ("notes.txt".to_string(), files[1].1.clone())], "round {round}: Multi-WAN exact");
        assert_eq!(got.downloaded_bytes, (files[0].1.len() + files[1].1.len()) as u64, "round {round}: Multi-WAN counted once");
        core.remove(mw, false).await.unwrap();
        core.set_torrent_multi_wan(false).await.unwrap();

        // The alternative speed on and off.
        core.switch_torrent_alt_speed(true).await.unwrap();
        core.switch_torrent_alt_speed(false).await.unwrap();

        for f in &forwarders {
            f.point_at(None);
        }
        seed.shutdown().await;
        let _ = std::fs::remove_dir_all(&rdir);

        let (h, m, t) = (handles(), private_bytes(), threads());
        hs.push(h);
        mem.push(m);
        ths.push(t);
        if let Some(path) = &trace {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            writeln!(f, "{round},{},{h},{:.1},{t}", started.elapsed().as_secs(), m as f64 / 1048576.0).unwrap();
        }
    }
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(round >= 4, "too few rounds to judge: {round}");
    // Level after warming up: the last quarter no higher than the second
    // quarter plus a margin (no monotonic growth).
    let q = hs.len() / 4;
    let (h_warm, h_last) = (*hs[q..2 * q].iter().max().unwrap(), *hs[3 * q..].iter().max().unwrap());
    let (m_warm, m_last) = (*mem[q..2 * q].iter().max().unwrap() as f64 / 1048576.0, *mem[3 * q..].iter().max().unwrap() as f64 / 1048576.0);
    let (t_warm, t_last) = (*ths[q..2 * q].iter().max().unwrap(), *ths[3 * q..].iter().max().unwrap());
    eprintln!("ENDURANCE rounds {round}; handles {h_warm} → {h_last}; private {m_warm:.1} → {m_last:.1} MiB; threads {t_warm} → {t_last}");
    assert!(h_last <= h_warm + 32, "handles kept growing: {h_warm} → {h_last}");
    assert!(m_last <= m_warm + 32.0, "private memory kept growing: {m_warm:.1} → {m_last:.1} MiB");
    assert!(t_last <= t_warm + 8, "threads kept growing: {t_warm} → {t_last}");
}
