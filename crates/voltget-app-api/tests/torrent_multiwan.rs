// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent Multi-WAN through the Core: two loopback addresses stand in for two
//! adapters, librqbit seeders serve the torrent, and with the setting on the
//! Core runs it on libtorrent over both. Built only with `torrent-multiwan`.
//! Its seeders and relays, side by side in one program, can need more than the
//! 1,024 open files Linux gives a program: `ulimit -n 65536` first.
#![cfg(feature = "torrent-multiwan")]

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_torrent::testing::{make_torrent, seed_with, MadeTorrent, SeedOptions, Seeder};
use voltget_torrent::TorrentInfo;

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-tmw-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn adapter(index: u32, name: &str, ip: &str) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: index,
        name: name.into(),
        description: format!("synthetic adapter on {ip}"),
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

// Not a multiple of the 32 KiB piece: librqbit 9.0.1 miscounts those
// (docs/TORRENT-MULTIWAN.md).
fn body(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

struct Setup {
    dir: Scratch,
    made: MadeTorrent,
    _seeders: Vec<Seeder>,
    /// One in front of each seeder when asked for: who connected, from which adapter.
    relays: Vec<voltget_testserver::TcpRelay>,
    core: VoltGetCore,
    adapters: Arc<RwLock<Vec<NetInterface>>>,
    content: Vec<u8>,
}

async fn setup(tag: &str, len: usize, seeders: usize, upload_bps: u32, multi_wan: bool) -> Setup {
    let content = body(len);
    setup_files(tag, "Multi", &[("big.bin", content.clone())], content, seeders, upload_bps, multi_wan, false).await
}

#[allow(clippy::too_many_arguments)]
async fn setup_files(tag: &str, name: &str, files: &[(&str, Vec<u8>)], content: Vec<u8>, seeders: usize, upload_bps: u32, multi_wan: bool, relayed: bool) -> Setup {
    setup_routed(tag, name, files, content, seeders, upload_bps, multi_wan, relayed, None).await
}

/// As `setup_files`, with the way out over the adapter `route` names.
#[allow(clippy::too_many_arguments)]
async fn setup_routed(tag: &str, name: &str, files: &[(&str, Vec<u8>)], content: Vec<u8>, seeders: usize, upload_bps: u32, multi_wan: bool, relayed: bool, route: Option<Arc<AtomicU32>>) -> Setup {
    let dir = scratch(tag);
    let made = make_torrent(&dir.0.join("seed"), name, files).await.unwrap();
    let mut list = Vec::new();
    for _ in 0..seeders {
        list.push(
            seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: 0, upload_bps: Some(upload_bps) })
                .await
                .unwrap(),
        );
    }
    let mut relays = Vec::new();
    if relayed {
        for s in &list {
            relays.push(voltget_testserver::TcpRelay::start(s.addr).await.unwrap());
        }
    }
    let peers = if relayed { relays.iter().map(|r| r.addr).collect() } else { list.iter().map(|s| s.addr).collect() };
    let adapters = Arc::new(RwLock::new(vec![adapter(2, "wan-a", "127.0.0.2"), adapter(3, "wan-b", "127.0.0.3")]));
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Dynamic(adapters.clone());
    cfg.progress_interval = Duration::from_millis(100);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = peers;
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    if let Some(route) = route {
        cfg.route_probe = Some(Arc::new(move || voltget_core::interfaces::DefaultRoutes { v4: Some(route.load(Ordering::Relaxed)), v6: None }));
    }
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_torrent_multi_wan(multi_wan).await.unwrap();
    Setup { dir, made, _seeders: list, relays, core, adapters, content }
}

async fn start(s: &Setup) -> DownloadId {
    let info = TorrentInfo::from_bytes(&s.made.bytes).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(s.made.bytes.to_vec()), files: None });
    s.core.create_download(req).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, want: DownloadState, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == want {
            return;
        }
        assert!(Instant::now() < deadline, "never reached {want:?}: {:?} ({} bytes) {:?}", s.state, s.downloaded_bytes, s.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn exact(s: &Setup) {
    let got = std::fs::read(s.dir.0.join("downloads").join("Multi").join("big.bin")).unwrap();
    assert!(got == s.content, "the file is not byte-exact");
}

fn has(plan: &[(IpAddr, u32)], last: u8) -> bool {
    plan.iter().any(|(a, n)| *a == IpAddr::V4(Ipv4Addr::new(127, 0, 0, last)) && *n > 0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_multi_wan_on_a_torrent_runs_over_both_adapters() {
    let s = setup("both", 16 * MIB + 12_345, 4, 2 * MIB as u32, true).await;
    assert!(s.core.torrent_multi_wan_available());
    let id = start(&s).await;
    until(&s.core, id, DownloadState::Completed, Duration::from_secs(60)).await;
    exact(&s);
    let plan = s.core.torrent_multi_wan_plan().await.expect("the torrent ran on the Multi-WAN session");
    assert!(has(&plan, 2) && has(&plan, 3), "both adapters in the plan: {plan:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_taken_away_leaves_the_plan_and_the_torrent_finishes() {
    let s = setup("away", 24 * MIB + 12_345, 4, MIB as u32, true).await;
    let id = start(&s).await;
    // Wait for some progress, then take wan-b away.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let d = s.core.get_download(id).await.unwrap().summary;
        if d.downloaded_bytes > (4 * MIB) as u64 {
            break;
        }
        assert!(Instant::now() < deadline, "no progress: {d:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.adapters.write().unwrap().retain(|a| a.name != "wan-b");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let plan = s.core.torrent_multi_wan_plan().await.unwrap_or_default();
        if has(&plan, 2) && !has(&plan, 3) {
            break;
        }
        assert!(Instant::now() < deadline, "wan-b is still planned: {plan:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    until(&s.core, id, DownloadState::Completed, Duration::from_secs(90)).await;
    exact(&s);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_multi_wan_off_a_torrent_runs_as_it_always_did() {
    let s = setup("off", 4 * MIB + 12_345, 2, 4 * MIB as u32, false).await;
    let id = start(&s).await;
    until(&s.core, id, DownloadState::Completed, Duration::from_secs(60)).await;
    exact(&s);
    assert!(s.core.torrent_multi_wan_plan().await.is_none(), "nothing ran on the Multi-WAN session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_multi_wan_torrents_film_can_be_previewed_while_it_downloads() {
    // The film is last and its bytes differ from the extras', so a preview
    // read from the wrong place in the torrent cannot pass for it.
    let extras = body(6 * MIB + 12_345);
    let film: Vec<u8> = body(3 * MIB + 777).iter().map(|b| b ^ 0xA5).collect();
    // Two seeders at 512 KiB/s: about nine seconds for the whole torrent.
    let s = setup_files("preview", "Show", &[("a-extras.bin", extras), ("z-film.mkv", film.clone())], film.clone(), 2, MIB as u32 / 2, true, false).await;
    let id = start(&s).await;
    until(&s.core, id, DownloadState::Downloading, Duration::from_secs(30)).await;
    assert!(s.core.get_download(id).await.unwrap().summary.previewable, "a running Multi-WAN torrent with a film in it can be previewed");

    let deadline = Instant::now() + Duration::from_secs(60);
    let p = loop {
        match s.core.preview(id).await {
            Ok(p) => break p,
            Err(e) => {
                let e = e.to_string();
                assert!(e.contains("not enough has arrived") || e.contains("not running"), "{e}");
            }
        }
        assert!(Instant::now() < deadline, "the film's start never arrived");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let d = s.core.get_download(id).await.unwrap().summary;
    assert!(
        d.downloaded_bytes * 3 < d.total_bytes.unwrap() * 2,
        "the preview came early, not with the torrent nearly done ({} of {})",
        d.downloaded_bytes,
        d.total_bytes.unwrap()
    );
    let plan = s.core.torrent_multi_wan_plan().await.expect("the torrent ran on the Multi-WAN session");
    assert!(has(&plan, 2) && has(&plan, 3), "both adapters still carry it: {plan:?}");
    assert!(p.bytes >= MIB as u64, "{} bytes", p.bytes);
    assert_eq!(p.total, Some(film.len() as u64));
    let path = PathBuf::from(&p.path);
    assert_eq!(path.file_name().unwrap().to_string_lossy(), format!("{}-z-film.mkv", id.0), "named for the film, not the torrent");
    let copy = std::fs::read(&path).unwrap();
    assert_eq!(copy.len() as u64, p.bytes);
    assert!(copy == film[..copy.len()], "the preview is the film's own start, byte for byte");

    until(&s.core, id, DownloadState::Completed, Duration::from_secs(90)).await;
    let d = s.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.downloaded_bytes, d.total_bytes.unwrap(), "what is counted is the torrent, once: nothing extra for the preview");
    assert!(s.core.preview(id).await.is_err(), "a finished torrent opens its files; it is not previewed");
    let root = s.dir.0.join("downloads").join("Show");
    assert_eq!(std::fs::read(root.join("z-film.mkv")).unwrap(), film);
}

// ── N-TOR-01: an adapter out of a Multi-WAN torrent carries nothing ───────

/// Connections each seeder saw from `ip`, accepted after `after` (all, with
/// `None`), and the bytes sent back on them after `after`.
fn from(s: &Setup, ip: &str, after: Option<Instant>) -> (usize, u64) {
    let ip: IpAddr = ip.parse().unwrap();
    let conns: Vec<_> = s.relays.iter().flat_map(|r| r.connections()).filter(|c| c.source == ip).collect();
    let new = conns.iter().filter(|c| after.is_none_or(|t| c.accepted > t)).count();
    let late = conns.iter().filter(|c| after.is_some_and(|t| c.last_back.is_some_and(|l| l > t))).map(|c| c.bytes_back).sum();
    (new, late)
}

/// N-TOR-01. Excluded from the start, wan-b never opens a peer connection;
/// taken away mid-download, it opens none once it has left the plan. Seen at
/// the seeders, not inferred from the plan. `VOLTGET_TORRENT_ROUNDS` rounds (5).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-TOR-01 loop: VOLTGET_TORRENT_ROUNDS"]
async fn an_adapter_out_of_a_multi_wan_torrent_opens_no_connection() {
    let rounds: u64 = std::env::var("VOLTGET_TORRENT_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    for n in 1..=rounds {
        // Excluded before it starts.
        let content = body(8 * MIB + 12_345);
        let s = setup_files(&format!("excl{n}"), "Multi", &[("big.bin", content.clone())], content, 2, 2 * MIB as u32, true, true).await;
        // Two left once wan-b is out, so it stays Multi-WAN: with one, the
        // torrent follows Windows' route, which on a machine whose real
        // default-route adapter has index 3 is "wan-b" here, and it waits.
        s.adapters.write().unwrap().push(adapter(4, "wan-c", "127.0.0.1"));
        s.core
            .set_interface_policy(voltget_app_api::InterfacePolicy { excluded: vec![3], ..Default::default() })
            .await
            .unwrap();
        let id = start(&s).await;
        until(&s.core, id, DownloadState::Completed, Duration::from_secs(90)).await;
        exact(&s);
        let (b, _) = from(&s, "127.0.0.3", None);
        let (a, _) = from(&s, "127.0.0.2", None);
        let (c, _) = from(&s, "127.0.0.1", None);
        let plan = s.core.torrent_multi_wan_plan().await.unwrap_or_default();
        println!("round {n}/{rounds} excluded: connections wan-a {a}, wan-b {b}, wan-c {c}; plan {plan:?}");
        assert_eq!(b, 0, "an excluded adapter reached a peer");
        assert!(a + c > 0, "the relays saw the transfer");
        assert!(!has(&plan, 3), "an excluded adapter in the plan: {plan:?}");
        s.core.shutdown().await.unwrap();
        drop(s);

        // Taken away mid-download.
        let s = setup_files(&format!("gone{n}"), "Multi", &[("big.bin", body(24 * MIB + 12_345))], body(24 * MIB + 12_345), 10, MIB as u32 / 2, true, true).await;
        let id = start(&s).await;
        let deadline = Instant::now() + Duration::from_secs(30);
        while s.core.get_download(id).await.unwrap().summary.downloaded_bytes <= (4 * MIB) as u64 {
            assert!(Instant::now() < deadline, "no progress");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (before, _) = from(&s, "127.0.0.3", None);
        // Slots hand new connections out in turn: with enough peers wan-b has
        // some before it goes, or taking it away proves nothing.
        assert!(before > 0, "wan-b carried no connection before it went");
        s.adapters.write().unwrap().retain(|a| a.name != "wan-b");
        let removed = Instant::now();
        let deadline = removed + Duration::from_secs(10);
        let left = loop {
            let plan = s.core.torrent_multi_wan_plan().await.unwrap_or_default();
            if has(&plan, 2) && !has(&plan, 3) {
                break Instant::now();
            }
            assert!(Instant::now() < deadline, "wan-b is still planned: {plan:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        until(&s.core, id, DownloadState::Completed, Duration::from_secs(90)).await;
        exact(&s);
        let (new, late) = from(&s, "127.0.0.3", Some(left));
        let sources: Vec<(IpAddr, u64)> = s.relays.iter().flat_map(|r| r.connections()).map(|c| (c.source, c.bytes_back)).collect();
        println!("round {n}/{rounds} removed: every connection the seeders saw (source, bytes back): {sources:?}");
        let last = s
            .relays
            .iter()
            .flat_map(|r| r.connections())
            .filter(|c| c.source == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3)))
            .filter_map(|c| c.last_back)
            .max()
            .map(|t| t.saturating_duration_since(removed));
        println!(
            "round {n}/{rounds} removed: wan-b had {before} connections, left the plan {:?} after removal,              {new} new connections after, {late} bytes on connections still moving after, last byte {last:?} after removal",
            left - removed
        );
        assert_eq!(new, 0, "a removed adapter opened a peer connection after it left the plan");
        s.core.shutdown().await.unwrap();
    }
}

/// The moment the Multi-WAN session gives neither card a slot any more.
async fn off_the_cards(s: &Setup) -> Instant {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let plan = s.core.torrent_multi_wan_plan().await.unwrap_or_default();
        if !has(&plan, 2) && !has(&plan, 3) {
            return Instant::now();
        }
        assert!(Instant::now() < deadline, "the cards still carry it outside the VPN: {plan:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn until_seeding(s: &Setup, id: DownloadId) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let d = s.core.get_download(id).await.unwrap().summary;
        if d.torrent.as_ref().is_some_and(|t| t.phase == voltget_app_api::TorrentPhase::Seeding) {
            return;
        }
        assert!(Instant::now() < deadline, "never seeding: {:?} {:?}", d.state, d.torrent);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A-01: a VPN that connects while a torrent runs over the cards, then while
/// it seeds over them. It leaves the cards and carries on the way any torrent
/// goes under a VPN. Before, it kept them until it was started again, and its
/// peers and trackers went on seeing the cards' addresses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vpn_that_connects_takes_a_multi_wan_torrent_off_the_cards() {
    const VPN: u32 = 9;
    let len = 24 * MIB + 12_345;
    let route = Arc::new(AtomicU32::new(2));
    let s = setup_routed("vpn", "Multi", &[("big.bin", body(len))], body(len), 10, MIB as u32 / 2, true, true, Some(route.clone())).await;
    s.core
        .set_seeding_policy(voltget_app_api::SeedPolicy { mode: voltget_app_api::SeedMode::Forever, ratio: 1.0, minutes: 60, max_active: None })
        .await
        .unwrap();
    let vpn = NetInterface { kind: InterfaceKind::Vpn, has_gateway: false, ..adapter(VPN, "wg0", "127.0.0.1") };
    let connect = || {
        s.adapters.write().unwrap().push(vpn.clone());
        route.store(VPN, Ordering::Relaxed);
    };

    // While it downloads.
    let id = start(&s).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while s.core.get_download(id).await.unwrap().summary.downloaded_bytes <= (4 * MIB) as u64 {
        assert!(Instant::now() < deadline, "no progress");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(from(&s, "127.0.0.2", None).0 > 0 && from(&s, "127.0.0.3", None).0 > 0, "both cards carried it before the VPN");
    connect();
    let left = off_the_cards(&s).await;
    until(&s.core, id, DownloadState::Completed, Duration::from_secs(120)).await;
    exact(&s);
    for card in ["127.0.0.2", "127.0.0.3"] {
        assert_eq!(from(&s, card, Some(left)).0, 0, "{card} reached a peer outside the VPN");
    }
    until_seeding(&s, id).await;

    // While it seeds: over the cards again first, the VPN gone.
    s.core.stop_seeding(id).await.unwrap();
    route.store(2, Ordering::Relaxed);
    s.adapters.write().unwrap().retain(|a| a.name != "wg0");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // Refused, or without effect, until it has stopped.
        let _ = s.core.seed_torrent(id).await;
        let plan = s.core.torrent_multi_wan_plan().await.unwrap_or_default();
        if has(&plan, 2) && has(&plan, 3) {
            break;
        }
        assert!(Instant::now() < deadline, "never seeded over both cards: {plan:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    until_seeding(&s, id).await;
    connect();
    off_the_cards(&s).await;
    // It was held, not stopped: it seeds again by itself, off the cards.
    tokio::time::sleep(Duration::from_secs(3)).await;
    until_seeding(&s, id).await;
    off_the_cards(&s).await;
    s.core.shutdown().await.unwrap();
}

/// A-01, the other way round: adapters the user chose for a torrent are
/// their choice, VPN or not, and it stays on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vpn_that_connects_leaves_a_torrent_on_the_adapters_chosen_for_it() {
    let len = 24 * MIB + 12_345;
    let route = Arc::new(AtomicU32::new(2));
    let s = setup_routed("vpn-chosen", "Multi", &[("big.bin", body(len))], body(len), 10, MIB as u32 / 2, true, true, Some(route.clone())).await;
    let info = TorrentInfo::from_bytes(&s.made.bytes).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(s.made.bytes.to_vec()), files: None });
    req.policy.interfaces.allowed = vec![2, 3];
    let id = s.core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while s.core.get_download(id).await.unwrap().summary.downloaded_bytes <= (2 * MIB) as u64 {
        assert!(Instant::now() < deadline, "no progress");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.adapters.write().unwrap().push(NetInterface { kind: InterfaceKind::Vpn, has_gateway: false, ..adapter(9, "wg0", "127.0.0.1") });
    route.store(9, Ordering::Relaxed);
    until(&s.core, id, DownloadState::Completed, Duration::from_secs(90)).await;
    exact(&s);
    // The seeders learn of one another from it and connect too, from this
    // address, with nothing to fetch: so it is what was carried that counts.
    let carried = |ip: &str| -> Vec<u64> {
        let ip: IpAddr = ip.parse().unwrap();
        s.relays.iter().flat_map(|r| r.connections()).filter(|c| c.source == ip).map(|c| c.bytes_back).collect()
    };
    let most = carried("127.0.0.1").into_iter().max().unwrap_or(0);
    assert!(most < 16 * 1024, "it left the adapters chosen for it: {most} bytes came another way");
    let by_cards: u64 = carried("127.0.0.2").iter().sum::<u64>() + carried("127.0.0.3").iter().sum::<u64>();
    assert!(by_cards >= len as u64, "all of it came over the cards chosen: {by_cards} of {len} bytes");
    s.core.shutdown().await.unwrap();
}

/// S14 MR-01: a Multi-WAN torrent stopped part-way (VoltGet closed) and
/// started again finishes byte-exact over both adapters, its downloaded count
/// is the file's size, and what each adapter is credited adds up to it:
/// nothing counted twice across the restart, nothing lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_multi_wan_torrent_across_a_restart_counts_every_byte_once() {
    let len = 16 * MIB + 4_321;
    // Relayed seeders, as MR-02: peers reached over each adapter, so both carry.
    let s = setup_files("restart", "Multi", &[("big.bin", body(len))], body(len), 10, MIB as u32 / 2, true, true).await;
    let id = start(&s).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let d = s.core.get_download(id).await.unwrap().summary;
        if d.downloaded_bytes > len as u64 / 3 {
            break;
        }
        assert!(Instant::now() < deadline, "never a third done: {:?} {}", d.state, d.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.core.shutdown().await.unwrap();

    // The same configuration again (setup's), the same state folder.
    let mut cfg = CoreConfig::new(s.dir.0.join("state"), s.dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Dynamic(s.adapters.clone());
    cfg.progress_interval = Duration::from_millis(100);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = s._seeders.iter().map(|x| x.addr).collect();
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    let core = VoltGetCore::start(cfg).await.unwrap();
    // A job active at exit comes back paused; resumed by hand.
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed, Duration::from_secs(90)).await;
    exact(&s);
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.downloaded_bytes, len as u64, "counted once");
    let credited: u64 = d.per_interface.iter().map(|c| c.bytes).sum();
    assert_eq!(credited, len as u64, "every byte credited to an adapter, once: {:?}", d.per_interface);
    assert!(d.per_interface.iter().filter(|c| c.bytes > 0).count() >= 2, "both adapters carried it: {:?}", d.per_interface);
    core.shutdown().await.unwrap();
}

/// S14 MR-02 (PM-07 on loopback): an adapter that comes back with another
/// address. wan-b moves from 127.0.0.3 to 127.0.0.4 mid-download: the old
/// address opens nothing new once the change is seen, the new one carries
/// peers, and the torrent finishes byte-exact, counted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_back_with_another_address_carries_on_from_it() {
    let len = 24 * MIB + 12_345;
    let s = setup_files("readdr", "Multi", &[("big.bin", body(len))], body(len), 10, MIB as u32 / 2, true, true).await;
    let id = start(&s).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while s.core.get_download(id).await.unwrap().summary.downloaded_bytes <= (4 * MIB) as u64 {
        assert!(Instant::now() < deadline, "no progress");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(from(&s, "127.0.0.3", None).0 > 0, "wan-b carried connections before its address changed");
    {
        let mut list = s.adapters.write().unwrap();
        list.retain(|a| a.name != "wan-b");
        list.push(adapter(3, "wan-b", "127.0.0.4"));
    }
    let changed = Instant::now();
    until(&s.core, id, DownloadState::Completed, Duration::from_secs(120)).await;
    exact(&s);
    // A moment for the change to reach the plan (one decision), then: nothing
    // new from the old address, something from the new one.
    let settle = changed + Duration::from_secs(5);
    let (old_new, _) = from(&s, "127.0.0.3", Some(settle));
    let (new_addr, _) = from(&s, "127.0.0.4", None);
    assert_eq!(old_new, 0, "the old address opened connections after the change");
    assert!(new_addr > 0, "the new address carried peers");
    assert_eq!(s.core.get_download(id).await.unwrap().summary.downloaded_bytes, len as u64);
    s.core.shutdown().await.unwrap();
}
