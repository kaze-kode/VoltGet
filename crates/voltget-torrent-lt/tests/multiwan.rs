// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent Multi-WAN on loopback: 127.0.0.2 and 127.0.0.3 stand in for two
//! adapters, librqbit seeders (VoltGet's own test swarm) serve the torrent,
//! and libtorrent fetches it. Only built with the `native` feature.
#![cfg(feature = "native")]

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use voltget_torrent::testing::{make_single_file_torrent, seed_with, SeedOptions, Seeder};
use voltget_torrent_lt::{LtAdd, LtConfig, LtError, LtId, LtSession};

// Not a multiple of the piece length: librqbit 9.0.1's `create_torrent` (which
// makes the test swarm's torrents) writes one piece hash too many when the
// length is an exact multiple, and libtorrent rightly refuses that file.
const SIZE: usize = 24 * 1024 * 1024 + 12_345;

fn content() -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..SIZE)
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

fn listen(addrs: &[u8]) -> Vec<SocketAddr> {
    addrs.iter().map(|a| SocketAddr::new(ip(*a), 0)).collect()
}

struct Swarm {
    _root: tempdir::Dir,
    torrent: bytes::Bytes,
    seeders: Vec<Seeder>,
    out: std::path::PathBuf,
}

mod tempdir {
    /// A folder removed when dropped.
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("vg-lt-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

async fn swarm(tag: &str, seeders: usize, upload_bps: u32) -> Swarm {
    let root = tempdir::Dir::new(tag);
    let made = make_single_file_torrent(&root.0.join("seed"), "data.bin", &content()).await.unwrap();
    let mut list = Vec::new();
    for _ in 0..seeders {
        list.push(
            seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: 0, upload_bps: Some(upload_bps) })
                .await
                .unwrap(),
        );
    }
    let out = root.0.join("out");
    std::fs::create_dir_all(&out).unwrap();
    Swarm { torrent: made.bytes, seeders: list, out, _root: root }
}

fn session(listen_on: &[u8], outgoing: &[u8]) -> LtSession {
    LtSession::start(&LtConfig {
        listen: listen(listen_on),
        outgoing: outgoing.iter().map(|a| ip(*a)).collect(),
        multiple_connections_per_ip: true,
        ..Default::default()
    })
    .unwrap()
}

/// Bytes per connection, keyed by (local, remote), as the largest reading seen.
type Connections = BTreeMap<(SocketAddr, SocketAddr), u64>;

fn sample(lt: &LtSession, id: LtId, seen: &mut Connections) {
    if std::env::var_os("VG_LT_DEBUG").is_some() {
        for p in lt.peers(id) {
            println!("PEER local={:?} remote={:?} utp={} down={}", p.local, p.remote, p.utp, p.downloaded);
        }
    }
    for p in lt.peers(id) {
        if let (Some(l), Some(r)) = (p.local, p.remote) {
            let e = seen.entry((l, r)).or_default();
            *e = (*e).max(p.downloaded);
        }
    }
}

fn by_local(seen: &Connections) -> BTreeMap<IpAddr, (usize, u64)> {
    let mut m: BTreeMap<IpAddr, (usize, u64)> = BTreeMap::new();
    for ((l, _), b) in seen {
        let e = m.entry(l.ip()).or_default();
        e.0 += 1;
        e.1 += b;
    }
    m
}

/// Runs until finished, flushed and on disk; `at` is called on every reading
/// with the fraction done.
async fn finish(lt: &LtSession, id: LtId, out: &Path, seen: &mut Connections, mut at: impl FnMut(f64, &mut Connections)) {
    let started = Instant::now();
    loop {
        sample(lt, id, seen);
        let s = lt.status(id).expect("status");
        assert!(s.error.is_none(), "{:?}", s.error);
        if s.total_wanted > 0 {
            at(s.total_wanted_done as f64 / s.total_wanted as f64, seen);
        }
        if s.finished {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "not finished in 60 s: {s:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    lt.flush(id).unwrap();
    let started = Instant::now();
    while !lt.status(id).unwrap().flushed {
        assert!(started.elapsed() < Duration::from_secs(10), "never flushed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let got = std::fs::read(out.join("data.bin")).unwrap();
    let want = content();
    if got != want {
        let first = got.iter().zip(&want).position(|(a, b)| a != b);
        let st = lt.status(id).unwrap();
        panic!(
            "not byte-exact: len {} (want {}), first difference at {first:?} (piece {:?}); wanted_done {} of {}, state {:?}",
            got.len(),
            want.len(),
            first.map(|f| f / 32_768),
            st.total_wanted_done,
            st.total_wanted,
            st.state
        );
    }
}

fn add(lt: &LtSession, s: &Swarm) -> LtId {
    lt.add(LtAdd {
        torrent: Some(&s.torrent),
        save_path: Some(&s.out),
        peers: s.seeders.iter().map(|x| x.addr).collect(),
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn an_empty_adapter_list_is_refused() {
    let r = LtSession::start(&LtConfig { listen: listen(&[2]), outgoing: vec![], ..Default::default() });
    assert_eq!(r.err(), Some(LtError::NoInterfaces));
    let lt = session(&[2], &[2]);
    assert_eq!(lt.set_interfaces(&listen(&[2]), &[], true), Err(LtError::NoInterfaces));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_torrent_uses_both_adapters() {
    let s = swarm("both", 6, 2 * 1024 * 1024).await;
    let lt = session(&[2, 3], &[2, 3]);
    let id = add(&lt, &s);
    let mut seen = Connections::new();
    finish(&lt, id, &s.out, &mut seen, |_, _| {}).await;
    let per = by_local(&seen);
    let (a, b) = (per.get(&ip(2)).copied().unwrap_or_default(), per.get(&ip(3)).copied().unwrap_or_default());
    println!("per adapter: .2 {a:?}  .3 {b:?}");
    assert!(a.0 >= 2 && b.0 >= 2, "connections on each adapter: {per:?}");
    assert!(a.1 > SIZE as u64 / 5 && b.1 > SIZE as u64 / 5, "bytes on each adapter: {per:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_taken_away_carries_nothing_more() {
    let s = swarm("away", 6, 2 * 1024 * 1024).await;
    let lt = session(&[2, 3], &[2, 3]);
    let id = add(&lt, &s);
    let mut seen = Connections::new();
    let mut at_switch: Option<Connections> = None;
    finish(&lt, id, &s.out, &mut seen, |done, seen| {
        if done > 0.3 && at_switch.is_none() {
            lt.set_interfaces(&listen(&[2]), &[ip(2)], true).unwrap();
            at_switch = Some(seen.clone());
        }
    })
    .await;
    let before = at_switch.expect("switched");
    assert!(before.keys().any(|(l, _)| l.ip() == ip(3)), ".3 carried traffic before the switch: {before:?}");
    for ((l, r), bytes) in &seen {
        if l.ip() == ip(3) {
            let then = before.get(&(*l, *r)).copied();
            assert!(then.is_some(), "a new connection on the removed adapter: {l} -> {r}");
            assert!(*bytes <= then.unwrap() + 64 * 1024, "{l} -> {r} grew from {then:?} to {bytes} after removal");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn listing_an_adapter_more_often_gives_it_more_peers() {
    let s = swarm("weight", 12, 2 * 1024 * 1024).await;
    let lt = session(&[2, 3], &[2, 2, 2, 3]);
    let id = add(&lt, &s);
    let mut seen = Connections::new();
    finish(&lt, id, &s.out, &mut seen, |_, _| {}).await;
    let per = by_local(&seen);
    let (a, b) = (per.get(&ip(2)).map_or(0, |x| x.0), per.get(&ip(3)).map_or(0, |x| x.0));
    println!("connections: .2 {a}  .3 {b}");
    assert!(b >= 1 && a >= 2 * b, "weighted 3:1, got {a}:{b}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_magnet_brings_its_torrent_file() {
    let s = swarm("magnet", 2, 8 * 1024 * 1024).await;
    let hash = voltget_torrent::input::TorrentInfo::from_bytes(&s.torrent).unwrap().info_hash;
    let lt = session(&[2], &[2]);
    let magnet = format!("magnet:?xt=urn:btih:{}", hash.to_hex());
    let id = lt
        .add(LtAdd {
            magnet: Some(&magnet),
            save_path: Some(&s.out),
            peers: s.seeders.iter().map(|x| x.addr).collect(),
            ..Default::default()
        })
        .unwrap();
    let mut seen = Connections::new();
    finish(&lt, id, &s.out, &mut seen, |_, _| {}).await;
    let file = lt.torrent_file(id).expect("the .torrent once the metadata is in");
    let parsed = voltget_torrent::input::TorrentInfo::from_bytes(&file).unwrap();
    assert_eq!(parsed.info_hash, hash);
}


// ── TOR-D3: an adapter withdrawn carries nothing more, an empty plan none ──

/// An HTTP tracker on 127.0.0.1 that writes down, for every announce, the
/// address it came from and its `event`. The session's adapters are
/// 127.0.0.2 and .3: an announce's source address is the adapter it left by.
struct Tracker {
    url: String,
    seen: std::sync::Arc<std::sync::Mutex<Vec<(IpAddr, String)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Tracker {
    async fn start() -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/announce", listener.local_addr().unwrap().port());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut c, from)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let (mut buf, mut n) = (vec![0u8; 8192], 0);
                    while n < buf.len() {
                        match c.read(&mut buf[n..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(k) => n += k,
                        }
                        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let line = head.lines().next().unwrap_or_default();
                    let event = line.split(['?', '&', ' ']).find_map(|kv| kv.strip_prefix("event=")).unwrap_or_default().to_string();
                    log.lock().unwrap().push((from.ip(), event));
                    let body = b"d8:intervali1800e5:peers0:e";
                    let _ = c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await;
                    let _ = c.write_all(body).await;
                });
            }
        });
        Self { url, seen, task }
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Every announce since the `from`th.
    fn since(&self, from: usize) -> Vec<(IpAddr, String)> {
        self.seen.lock().unwrap()[from..].to_vec()
    }
}

/// Whether anything accepts a connection at `addr` (a refusal, or no answer
/// in time, is "nothing listens").
fn listening(addr: SocketAddr) -> bool {
    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok()
}

async fn port_now(lt: &LtSession) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(p) = lt.listen_port() {
            return p;
        }
        assert!(Instant::now() < deadline, "the session never listened");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// TOR-D3. Each change of the eligible adapters goes [.2, .3] → [.3] → none
/// → [.3]. After each, nothing is announced from, and nothing listens on,
/// an adapter that is no longer eligible — including the "stopped" announce
/// pausing sends when none is left. Before, the driver paused with the
/// session still on its adapters, so that announce left over them and their
/// listeners stayed open.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_no_longer_eligible_announces_nothing_and_listens_on_nothing() {
    use voltget_torrent_lt::multiwan::MultiWan;
    let tracker = Tracker::start().await;
    let root = tempdir::Dir::new("parked");
    let made = make_single_file_torrent(&root.0.join("seed"), "data.bin", &content()).await.unwrap();
    let out = root.0.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let lt = session(&[2, 3], &[2, 3]);
    let id = lt
        .add(LtAdd { torrent: Some(&made.bytes), save_path: Some(&out), trackers: vec![tracker.url.clone()], ..Default::default() })
        .unwrap();
    let mut mw = MultiWan::new(Default::default());
    let quiet = Duration::from_secs(3);

    // Both adapters announce.
    mw.tick(&lt, &[id], &[ip(2), ip(3)], Instant::now()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !(tracker.since(0).iter().any(|(a, _)| *a == ip(2)) && tracker.since(0).iter().any(|(a, _)| *a == ip(3))) {
        assert!(Instant::now() < deadline, "never announced from both adapters: {:?}", tracker.since(0));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let p0 = port_now(&lt).await;
    assert!(listening(SocketAddr::new(ip(2), p0)) || listening(SocketAddr::new(ip(3), p0)), "listening on the adapters to begin with");

    // .2 withdrawn.
    let mark = tracker.count();
    mw.tick(&lt, &[id], &[ip(3)], Instant::now()).unwrap();
    tokio::time::sleep(quiet).await;
    let after: Vec<_> = tracker.since(mark).into_iter().filter(|(a, _)| *a == ip(2)).collect();
    assert!(after.is_empty(), "announced over .2 after it was withdrawn: {after:?}");
    let p1 = port_now(&lt).await;
    for p in [p0, p1] {
        assert!(!listening(SocketAddr::new(ip(2), p)), "still listening on .2:{p} after it was withdrawn");
    }

    // None left: everything pauses, and nothing it sends leaves over .2 or .3.
    let mark = tracker.count();
    mw.tick(&lt, &[id], &[], Instant::now()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !lt.status(id).is_some_and(|s| s.paused) {
        assert!(Instant::now() < deadline, "never paused");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(quiet).await;
    let after: Vec<_> = tracker.since(mark).into_iter().filter(|(a, _)| *a == ip(2) || *a == ip(3)).collect();
    assert!(after.is_empty(), "announced over an adapter with none eligible: {after:?}");
    for a in [2, 3] {
        for p in [p0, p1] {
            assert!(!listening(SocketAddr::new(ip(a), p)), "still listening on 127.0.0.{a}:{p} with no adapter eligible");
        }
    }

    // .3 back: the torrent runs again, over .3 only.
    let mark = tracker.count();
    mw.tick(&lt, &[id], &[ip(3)], Instant::now()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !tracker.since(mark).iter().any(|(a, _)| *a == ip(3)) {
        assert!(Instant::now() < deadline, "never announced again over .3: {:?}", tracker.since(mark));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The status is the session's cache, refreshed from its alerts.
    while lt.status(id).is_some_and(|s| s.paused) {
        assert!(Instant::now() < deadline, "never resumed");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let wrong: Vec<_> = tracker.since(mark).into_iter().filter(|(a, _)| *a != ip(3)).collect();
    assert!(wrong.is_empty(), "announced other than over .3: {wrong:?}");
    assert!(listening(SocketAddr::new(ip(3), port_now(&lt).await)), "listening on .3 again");
}

// ── TOR-D7: a long tracker address is never shown in part ─────────────────

/// A tracker address is shown with its secret parts hidden
/// (`voltget_torrent::share::masked`), which needs the whole address: a
/// passkey cut in two is two short pieces, and short pieces look like names.
/// Before, libtorrent's tracker list reached VoltGet cut at 511 bytes, so the
/// passkey of a long address showed up to its cut. An address too long to
/// hand over whole is handed over as nothing at all, and shown as hidden.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_tracker_address_reaches_voltget_whole_or_not_at_all() {
    use voltget_torrent::share::masked;
    let root = tempdir::Dir::new("long-tracker");
    let made = make_single_file_torrent(&root.0.join("seed"), "data.bin", b"tracker address lengths").await.unwrap();
    let out = root.0.join("out");
    std::fs::create_dir_all(&out).unwrap();
    // The passkey straddles byte 511: before, 9 of its characters showed.
    let passkey = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6";
    let head = "http://127.0.0.1:9/";
    let pad = "p".repeat(511 - 9 - head.len() - 1);
    let long = format!("{head}{pad}/{passkey}/announce");
    assert!(long.len() > 520 && long.find(passkey).unwrap() + 9 == 511);
    let huge = format!("{head}{}/{passkey}/announce", "q".repeat(5000));
    let lt = session(&[2], &[2]);
    let id = lt
        .add(LtAdd { torrent: Some(&made.bytes), save_path: Some(&out), trackers: vec![long.clone(), huge.clone()], paused: true, ..Default::default() })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let urls = loop {
        let urls: Vec<String> = lt.trackers(id).into_iter().map(|t| t.url).collect();
        if urls.iter().any(|u| u.len() > 520 || u.contains("/p")) {
            break urls;
        }
        assert!(Instant::now() < deadline, "the trackers never listed: {urls:?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(urls.contains(&long), "the 520-byte address is handed over whole: {:?}", urls.iter().map(String::len).collect::<Vec<_>>());
    for u in &urls {
        let shown = masked(u);
        assert!(!shown.contains(&passkey[..6]), "a part of the passkey shows: {shown}");
        assert!(!u.contains('q') || u.is_empty(), "an address too long to hand over whole is handed over as nothing");
    }
}
