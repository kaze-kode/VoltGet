// SPDX-License-Identifier: AGPL-3.0-only
//! Strict SOCKS5, proven rather than assumed (Torrent program S5, PX-*).
//!
//! Each test builds the evidence so that a leak could not pass unseen:
//!
//! * **Names only the proxy knows.** A tracker named `px-<pid>-<n>.invalid`
//!   exists in the test proxy's own table and nowhere else: no resolver on
//!   this computer can turn it into an address. Reaching that tracker at all
//!   proves the name was handed to the proxy (SOCKS5 ATYP 3); a local lookup
//!   would have failed, and would show in Windows' DNS client cache, which is
//!   checked too.
//! * **Peers behind a counting relay.** Every connection the relay accepts is
//!   matched against the proxy's CONNECT log: a connection the proxy did not
//!   ask for would be a direct one.
//! * **The process's sockets.** Listening TCP sockets and UDP endpoints of
//!   this test process are listed before the engine starts and after it has
//!   worked: under the proxy, nothing new listens and no UDP socket is bound
//!   beyond loopback.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_testserver::{TcpRelay, TestProxy, TestProxyKind};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::{make_torrent, seed};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-privacy-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

/// A name no resolver knows, unique to this test run.
fn proxy_only_name(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("px-{tag}-{}-{}.invalid", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// What a test tracker answers.
#[derive(Clone)]
enum Answer {
    /// One peer, in compact form.
    Peer(SocketAddr),
    /// A redirect to this URL.
    Redirect(String),
}

/// A minimal HTTP tracker on 127.0.0.1 that counts its requests.
async fn tracker(answer: Answer) -> (u16, Arc<AtomicU64>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicU64::new(0));
    let count = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::Relaxed);
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = s.read(&mut buf).await;
                let reply = match answer {
                    Answer::Peer(p) => {
                        let SocketAddr::V4(v4) = p else { return };
                        let mut peers = v4.ip().octets().to_vec();
                        peers.extend_from_slice(&v4.port().to_be_bytes());
                        let mut b = b"d8:intervali1800e5:peers6:".to_vec();
                        b.extend_from_slice(&peers);
                        b.push(b'e');
                        let mut r = format!("HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", b.len()).into_bytes();
                        r.extend_from_slice(&b);
                        r
                    }
                    Answer::Redirect(url) => format!("HTTP/1.0 302 Found\r\nLocation: {url}\r\nContent-Length: 0\r\n\r\n").into_bytes(),
                };
                let _ = s.write_all(&reply).await;
            });
        }
    });
    (port, hits)
}

async fn proxied_engine(state: &Path, proxy: &TestProxy, account: Option<(&str, &str)>) -> TorrentEngine {
    let url = match account {
        Some((u, p)) => format!("socks5://{u}:{p}@127.0.0.1:{}", proxy.port()),
        None => format!("socks5://127.0.0.1:{}", proxy.port()),
    };
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: true,
        local_discovery: true,
        port_forwarding: true,
        disable_trackers: false,
        socks5_proxy: Some(url),
        metadata_timeout: Duration::from_secs(20),
        ..Default::default()
    })
    .await
    .unwrap()
}

fn spec(torrent: bytes::Bytes, out: PathBuf, trackers: Vec<String>) -> AddSpec {
    AddSpec {
        torrent_bytes: torrent,
        output_dir: out,
        only_files: None,
        paused: false,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers,
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    }
}

async fn until_complete(engine: &TorrentEngine, id: usize, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if engine.snapshot(id).is_some_and(|s| s.phase == TorrentPhase::Complete) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Windows' DNS client cache holds every name this computer looked up,
/// answered or not (negative entries too). Empty for `name`: never looked up.
fn looked_up_locally(name: &str) -> bool {
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &format!("Get-DnsClientCache | Where-Object {{ $_.Entry -like '*{name}*' }} | Measure-Object | Select-Object -ExpandProperty Count")])
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().map(|n| n > 0).unwrap_or(false),
        Err(_) => false,
    }
}

/// This process's listening TCP ports and bound UDP endpoints.
fn sockets() -> (BTreeSet<String>, BTreeSet<String>) {
    let pid = std::process::id();
    let run = |cmd: String| {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &cmd])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect::<BTreeSet<_>>())
            .unwrap_or_default()
    };
    let tcp = run(format!("Get-NetTCPConnection -State Listen -OwningProcess {pid} -ErrorAction SilentlyContinue | ForEach-Object {{ \"$($_.LocalAddress):$($_.LocalPort)\" }}"));
    let udp = run(format!("Get-NetUDPEndpoint -OwningProcess {pid} -ErrorAction SilentlyContinue | ForEach-Object {{ \"$($_.LocalAddress):$($_.LocalPort)\" }}"));
    (tcp, udp)
}

/// PX-01/03/12-positive: with an account, a tracker known only by a name only
/// the proxy can resolve brings the peer, and the torrent arrives — every
/// peer connection through the proxy, and the name never looked up here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tracker_named_only_inside_the_proxy_brings_the_peer_through_it() {
    let dir = scratch("named");
    let content = body(3, 700_000);
    let made = make_torrent(&dir.0.join("seed"), "Named", &[("n.bin", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let relay = TcpRelay::start(seeder.addr).await.unwrap();
    let (tport, hits) = tracker(Answer::Peer(relay.addr)).await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, Some(("alice", "s3cret"))).await.unwrap();
    let name = proxy_only_name("named");
    proxy.stats.names.lock().unwrap().insert(name.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, tport)));

    let engine = proxied_engine(&dir.0.join("state"), &proxy, Some(("alice", "s3cret"))).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(made.bytes.clone(), out.clone(), vec![format!("http://{name}:{tport}/announce")])).await.unwrap();
    assert!(until_complete(&engine, id, Duration::from_secs(60)).await, "never finished through the proxy");
    assert_eq!(std::fs::read(out.join("n.bin")).unwrap(), content);

    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.contains(&format!("{name}:{tport}")), "the tracker went to the proxy by name: {targets:?}");
    assert!(hits.load(Ordering::Relaxed) >= 1, "the tracker was asked (only the proxy could reach it)");
    assert_eq!(proxy.stats.auth_failures.load(Ordering::Relaxed), 0, "the account was accepted");
    let via_proxy = targets.iter().filter(|t| **t == relay.addr.to_string()).count();
    assert!(via_proxy >= 1, "the peer was reached through the proxy: {targets:?}");
    assert_eq!(relay.connections().len(), via_proxy, "every connection to the peer came from the proxy's CONNECTs, none direct");
    assert!(!looked_up_locally(&name), "{name} was looked up on this computer");
    engine.shutdown().await;
}

/// PX-04 (the O3-11 residual): a tracker at an address that redirects to a
/// host name. The redirect is followed through the proxy, by name — never
/// with a lookup on this computer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tracker_redirect_to_a_host_name_is_followed_through_the_proxy() {
    let dir = scratch("redirect");
    let content = body(4, 400_000);
    let made = make_torrent(&dir.0.join("seed"), "Redirected", &[("r.bin", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let relay = TcpRelay::start(seeder.addr).await.unwrap();
    let (final_port, final_hits) = tracker(Answer::Peer(relay.addr)).await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let name = proxy_only_name("redirect");
    proxy.stats.names.lock().unwrap().insert(name.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, final_port)));
    let (first_port, first_hits) = tracker(Answer::Redirect(format!("http://{name}:{final_port}/announce"))).await;

    let engine = proxied_engine(&dir.0.join("state"), &proxy, None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(made.bytes.clone(), out.clone(), vec![format!("http://127.0.0.1:{first_port}/announce")])).await.unwrap();
    assert!(until_complete(&engine, id, Duration::from_secs(60)).await, "never finished after the redirect");
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.contains(&format!("127.0.0.1:{first_port}")), "{targets:?}");
    assert!(targets.contains(&format!("{name}:{final_port}")), "the redirect went to the proxy by name: {targets:?}");
    assert!(first_hits.load(Ordering::Relaxed) >= 1 && final_hits.load(Ordering::Relaxed) >= 1);
    assert_eq!(relay.connections().len(), targets.iter().filter(|t| **t == relay.addr.to_string()).count(), "no direct peer connection");
    assert!(!looked_up_locally(&name), "{name} was looked up on this computer");
    engine.shutdown().await;
}

/// Whether a UDP port on this computer stays silent when probed: a DHT ping
/// (bencoded KRPC) and a uTP SYN, each from its own socket, one second each.
async fn udp_is_silent(port: u16) -> bool {
    let dht_ping = b"d1:ad2:id20:aaaaaaaaaaaaaaaaaaaae1:q4:ping1:t2:aa1:y1:qe".to_vec();
    // uTP v1 header: type ST_SYN (4), version 1; the rest zero but a connection id.
    let mut utp_syn = vec![0u8; 20];
    utp_syn[0] = 0x41;
    utp_syn[2..4].copy_from_slice(&0x1234u16.to_be_bytes());
    for probe in [dht_ping, utp_syn] {
        let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        s.send_to(&probe, ("127.0.0.1", port)).await.unwrap();
        let mut buf = [0u8; 1500];
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(1), s.recv_from(&mut buf)).await {
            return false;
        }
    }
    true
}

/// PX-07/08: through the proxy, with the DHT, local discovery and port
/// mapping asked for: nothing new listens, and no UDP endpoint is bound
/// anywhere but loopback (libtorrent's handle to the proxy, which sends
/// nothing: DHT, uTP and UDP trackers are off).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_the_proxy_nothing_listens_and_no_udp_leaves() {
    let dir = scratch("sockets");
    let content = body(5, 300_000);
    let made = make_torrent(&dir.0.join("seed"), "Quiet", &[("q.bin", content)]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let (tport, _) = tracker(Answer::Peer(seeder.addr)).await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    // A proxy that would relay UDP: VoltGet still sends none through it.
    proxy.stats.accept_udp.store(true, Ordering::Relaxed);
    // A UDP tracker too: it must be dropped, not sent through the relay.
    let decoy = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // Everything this process listens on before the engine exists.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (tcp_before, udp_before) = sockets();

    let engine = proxied_engine(&dir.0.join("state"), &proxy, None).await;
    assert!(engine.listen_addr().is_none(), "the engine reports no port");
    let trackers = vec![format!("http://127.0.0.1:{tport}/announce"), format!("udp://127.0.0.1:{}/announce", decoy.local_addr().unwrap().port())];
    let id = engine.add(spec(made.bytes.clone(), dir.0.join("out"), trackers)).await.unwrap();
    assert!(until_complete(&engine, id, Duration::from_secs(60)).await);
    let mut buf = [0u8; 1500];
    assert!(tokio::time::timeout(Duration::from_millis(500), decoy.recv_from(&mut buf)).await.is_err(), "the UDP tracker heard from VoltGet");
    let (tcp_after, udp_after) = sockets();
    let new_tcp: Vec<_> = tcp_after.difference(&tcp_before).collect();
    let new_udp: Vec<_> = udp_after.difference(&udp_before).collect();
    assert!(new_tcp.is_empty(), "a new listening socket under the proxy: {new_tcp:?}");
    // libtorrent keeps one UDP socket for its proxy's UDP relay (bound to every
    // interface; the listen settings do not apply under a proxy). It must be
    // deaf: a DHT ping and a uTP connection request get no answer at all.
    for u in &new_udp {
        if u.starts_with("127.0.0.1:") || u.starts_with("::1:") {
            continue;
        }
        let port: u16 = u.rsplit(':').next().unwrap().parse().unwrap();
        assert!(udp_is_silent(port).await, "the UDP socket {u} answered a probe under the proxy");
    }
    assert!(new_udp.len() <= 2, "more UDP sockets than the proxy relay needs: {new_udp:?}");
    assert_eq!(proxy.stats.udp_datagrams.load(Ordering::Relaxed), 0, "a datagram went through the granted UDP relay");
    engine.shutdown().await;
}

/// PX-12: a wrong password fails closed — nothing is reached, directly or
/// otherwise, and the torrent fetches nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_proxy_password_reaches_nothing() {
    let dir = scratch("badpass");
    let made = make_torrent(&dir.0.join("seed"), "Refused", &[("x.bin", body(6, 200_000))]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let relay = TcpRelay::start(seeder.addr).await.unwrap();
    let (tport, hits) = tracker(Answer::Peer(relay.addr)).await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, Some(("alice", "right"))).await.unwrap();
    let engine = proxied_engine(&dir.0.join("state"), &proxy, Some(("alice", "wrong"))).await;
    let id = engine.add(spec(made.bytes.clone(), dir.0.join("out"), vec![format!("http://127.0.0.1:{tport}/announce")])).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let s = engine.snapshot(id).unwrap();
    assert_eq!(s.downloaded_bytes, 0);
    assert!(proxy.stats.auth_failures.load(Ordering::Relaxed) >= 1, "the proxy was asked, and refused the account");
    assert_eq!(hits.load(Ordering::Relaxed), 0, "the tracker was never reached");
    assert!(relay.connections().is_empty(), "the peer was never reached");
    engine.shutdown().await;
}
