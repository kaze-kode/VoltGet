// SPDX-License-Identifier: AGPL-3.0-only
//! Seed a torrent on this machine, for looking at VoltGet by hand.
//!
//! Makes a file of known content, builds a `.torrent` over it, and serves it
//! until stopped. Local service discovery is on, so a VoltGet running on the
//! same machine finds the peer without a tracker and without the Internet.
//!
//!   cargo run -p voltget-torrent --features test-support --example qa_seed_torrent
//!
//! It prints the `.torrent` path, the magnet link and the port it is on.
//!
//!   qa_seed_torrent [folder] [size] [tracker url | --tracker-on <lan ip>]
//!
//! A magnet link carries no peer, and on a LAN without DHT nothing else
//! answers for it. `--tracker-on` runs a minimal HTTP tracker on that address
//! that names this seeder, and writes it into the torrent and the magnet.
//! Nothing here is part of the product: the example is behind the same
//! `test-support` feature as the swarm the tests run.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};
use voltget_torrent::TorrentInfo;
use voltget_torrent::testing::make_torrent_with;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    let root = std::env::args().nth(1).map(std::path::PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("voltget-qa-seed"));
    let size: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(3_000_000);
    std::fs::create_dir_all(&root)?;

    // Two files, so file selection has something to select.
    let big: Vec<u8> = (0..size).map(|i| (i as u8).wrapping_mul(37).wrapping_add(11)).collect();
    let small: Vec<u8> = (0..size / 6).map(|i| (i as u8).wrapping_mul(13)).collect();
    // A tracker, when one is given: a magnet link has nothing else to ask.
    let arg3 = std::env::args().nth(3);
    let own_tracker = match arg3.as_deref() {
        Some("--tracker-on") => {
            let ip: IpAddr = std::env::args().nth(4).expect("--tracker-on <lan ip>").parse()?;
            Some(tokio::net::TcpListener::bind((ip, 0)).await?)
        }
        _ => None,
    };
    let trackers: Vec<String> = match &own_tracker {
        Some(l) => vec![format!("http://{}/announce", l.local_addr()?)],
        None => arg3.into_iter().collect(),
    };
    let made = make_torrent_with(
        &root,
        "VoltGet QA Torrent",
        &[("feature.bin", big), ("extras/notes.bin", small)],
        trackers.clone(),
    )
    .await?;
    let info = TorrentInfo::from_bytes(&made.bytes).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let torrent_path = root.join("voltget-qa.torrent");
    std::fs::write(&torrent_path, &made.bytes)?;

    let session = Session::new_with_opts(
        made.data_dir.clone(),
        SessionOptions {
            dht: None,
            disable_trackers: trackers.is_empty(),
            // The one thing left on: how VoltGet finds this peer.
            disable_local_service_discovery: false,
            persistence: None,
            listen: Some(ListenerOptions { listen_addr: (Ipv4Addr::UNSPECIFIED, 0).into(), ..Default::default() }),
            ..Default::default()
        },
    )
    .await?;
    session
        .add_torrent(
            AddTorrent::TorrentFileBytes(made.bytes.clone()),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(made.data_dir.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .await?;

    // The tracker answers every announce with this seeder, at the tracker's
    // own address and the port the session listens on.
    if let Some(listener) = own_tracker {
        let seeder: Arc<OnceLock<SocketAddr>> = Arc::new(OnceLock::new());
        let port = session.listen_addr().map(|a| a.port()).expect("the session listens");
        let _ = seeder.set(SocketAddr::new(listener.local_addr()?.ip(), port));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let seeder = seeder.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let Some(SocketAddr::V4(a)) = seeder.get().copied() else { return };
                    let mut body = b"d8:intervali30e5:peers6:".to_vec();
                    body.extend_from_slice(&a.ip().octets());
                    body.extend_from_slice(&a.port().to_be_bytes());
                    body.push(b'e');
                    let head = format!("HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        println!("tracker      : {}", trackers[0]);
    }

    println!("torrent file : {}", torrent_path.display());
    println!("magnet       : {}", info.magnet().to_uri());
    println!("info hash    : {}", info.info_hash);
    println!("data         : {}", made.data_dir.display());
    println!("listening on : {:?}", session.listen_addr());
    println!("total        : {} bytes in {} files", info.total_bytes, info.files.len());
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let stats = session.with_torrents(|it| it.into_iter().next().map(|(_, h)| h.stats()));
        if let Some(s) = stats {
            let peers = s.live.as_ref().map(|l| l.snapshot.peer_stats.live).unwrap_or(0);
            println!("seeding: finished={} uploaded={} peers={peers}", s.finished, s.uploaded_bytes);
        }
    }
}
