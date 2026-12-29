// SPDX-License-Identifier: AGPL-3.0-only
//! A swarm a test can run by itself.
//!
//! Behind the `test-support` feature, so nothing here is built into VoltGet.
//! It exists so that the Core's tests — and anything else that needs a real
//! torrent — can make one and serve it on loopback, with no tracker, no DHT
//! and no Internet: the transfer under test is then as deterministic as a
//! local file copy, and a failure means a real failure rather than a swarm
//! having a bad day.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};

/// A port that TCP and UDP can both have, looked for far apart: Windows hands
/// ports out one after the other, and the blocks it keeps from UDP (Hyper-V,
/// WSL, Docker) can be hundreds of ports wide.
pub fn free_port() -> u16 {
    let first = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap().local_addr().unwrap().port();
    let far_apart = (0..64u32).map(|i| (49_152 + (u32::from(first) + i * 997) % 16_384) as u16);
    std::iter::once(first).chain(far_apart).find(|p| crate::engine::port_free(*p)).expect("a free port")
}

/// A torrent made from files on disk, and the folder they are in.
pub struct MadeTorrent {
    pub bytes: Bytes,
    pub data_dir: PathBuf,
}

/// The piece length of every test torrent: small on purpose, so a test file of
/// a few hundred kilobytes spans several pieces and piece verification and
/// per-file selection are actually exercised.
pub const TEST_PIECE: usize = 32 * 1024;

/// Write `files` under `root/name` and make a torrent of them.
pub async fn make_torrent(root: &Path, name: &str, files: &[(&str, Vec<u8>)]) -> std::io::Result<MadeTorrent> {
    make_torrent_with(root, name, files, Vec::new()).await
}

/// The same, with trackers written into the torrent.
pub async fn make_torrent_with(
    root: &Path,
    name: &str,
    files: &[(&str, Vec<u8>)],
    trackers: Vec<String>,
) -> std::io::Result<MadeTorrent> {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir)?;
    let mut sorted: Vec<(&str, &Vec<u8>)> = files.iter().map(|(p, c)| (*p, c)).collect();
    // One order, whatever the order given: by path, as most tools write it.
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    for (path, content) in &sorted {
        let p = dir.join(path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, content)?;
    }
    let entries: Vec<(Vec<String>, &[u8])> =
        sorted.iter().map(|(p, c)| (p.split('/').map(str::to_string).collect(), c.as_slice())).collect();
    let bytes = write_v1(name, &entries, false, &trackers);
    Ok(MadeTorrent { bytes, data_dir: dir })
}

/// A torrent of one file, not a folder: `root/name` is the file itself and
/// `root` is where a seeder finds it.
pub async fn make_single_file_torrent(root: &Path, name: &str, content: &[u8]) -> std::io::Result<MadeTorrent> {
    std::fs::create_dir_all(root)?;
    std::fs::write(root.join(name), content)?;
    let bytes = write_v1(name, &[(vec![name.to_string()], content)], true, &[]);
    Ok(MadeTorrent { bytes, data_dir: root.to_path_buf() })
}

/// A BitTorrent v1 `.torrent` for `files`, written by hand (BEP 3), with
/// [`TEST_PIECE`] pieces. Exact for every length, an exact multiple of the
/// piece length included.
pub fn write_v1(name: &str, files: &[(Vec<String>, &[u8])], single: bool, trackers: &[String]) -> Bytes {
    write_v1_with(name, files, single, trackers, false)
}

/// The same, marked private (BEP 27) when `private`.
pub fn write_v1_with(name: &str, files: &[(Vec<String>, &[u8])], single: bool, trackers: &[String], private: bool) -> Bytes {
    use crate::bencode::write::{bytes as b, int};
    let all: Vec<u8> = files.iter().flat_map(|(_, c)| c.iter().copied()).collect();
    let mut pieces = Vec::with_capacity(all.len().div_ceil(TEST_PIECE) * 20);
    for chunk in all.chunks(TEST_PIECE) {
        pieces.extend_from_slice(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, chunk).as_ref());
    }
    let mut info = vec![b'd'];
    if single {
        b(&mut info, b"length");
        int(&mut info, files[0].1.len() as i64);
    } else {
        b(&mut info, b"files");
        info.push(b'l');
        for (path, content) in files {
            info.push(b'd');
            b(&mut info, b"length");
            int(&mut info, content.len() as i64);
            b(&mut info, b"path");
            info.push(b'l');
            for c in path {
                b(&mut info, c.as_bytes());
            }
            info.push(b'e');
            info.push(b'e');
        }
        info.push(b'e');
    }
    b(&mut info, b"name");
    b(&mut info, name.as_bytes());
    b(&mut info, b"piece length");
    int(&mut info, TEST_PIECE as i64);
    b(&mut info, b"pieces");
    b(&mut info, &pieces);
    if private {
        b(&mut info, b"private");
        int(&mut info, 1);
    }
    info.push(b'e');
    let mut t = vec![b'd'];
    if let Some(first) = trackers.first() {
        b(&mut t, b"announce");
        b(&mut t, first.as_bytes());
        b(&mut t, b"announce-list");
        t.push(b'l');
        for tr in trackers {
            t.push(b'l');
            b(&mut t, tr.as_bytes());
            t.push(b'e');
        }
        t.push(b'e');
    }
    b(&mut t, b"info");
    t.extend_from_slice(&info);
    t.push(b'e');
    Bytes::from(t)
}

/// A seed that speaks only the plain protocol (it refuses encryption both
/// ways), on 127.0.0.1: put behind a relay that damages what it carries
/// (`voltget_testserver::TcpRelay::start_corrupting_on`), it is a lying
/// peer whose every stream can be damaged.
pub struct PlainSeed {
    pub session: voltget_torrent_lt::LtSession,
    pub port: u16,
}

/// Start a [`PlainSeed`] of `torrent`, whose files are in `data_dir`, capped
/// at `upload_bps`; it returns once it has checked them.
pub async fn plain_seed(torrent: &[u8], data_dir: &Path, upload_bps: Option<u64>) -> anyhow::Result<PlainSeed> {
    use voltget_torrent_lt::{LtAdd, LtConfig, LtSession, Setting};
    let session = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![std::net::IpAddr::from(Ipv4Addr::LOCALHOST)],
        multiple_connections_per_ip: true,
        upload_bps,
        extra: vec![Setting::Int("out_enc_policy", 2), Setting::Int("in_enc_policy", 2)],
        ..Default::default()
    })?;
    let id = session.add(LtAdd { torrent: Some(torrent), save_path: Some(data_dir), ..Default::default() })?;
    for _ in 0..1200 {
        if session.status(id).is_some_and(|st| st.seeding) {
            let port = session.listen_port().ok_or_else(|| anyhow::anyhow!("the plain seed did not get a port"))?;
            return Ok(PlainSeed { session, port });
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("the plain seed never finished checking its files")
}

/// A peer that has the whole torrent and serves it on loopback.
///
/// Keep the returned session alive for as long as the torrent is needed;
/// dropping it stops serving.
pub struct Seeder {
    pub session: Arc<Session>,
    pub addr: SocketAddr,
}

/// How a test seeder serves.
#[derive(Debug, Clone, Copy, Default)]
pub struct SeedOptions {
    /// Listen on this loopback port; 0 for any. A seeder started again on
    /// the port of one that stopped is the same peer coming back.
    pub port: u16,
    /// Serve at most this many bytes a second.
    pub upload_bps: Option<u32>,
}

/// Start seeding `torrent`, whose files are already in `data_dir`.
pub async fn seed(torrent: Bytes, data_dir: &Path) -> anyhow::Result<Seeder> {
    seed_with(torrent, data_dir, SeedOptions::default()).await
}

/// [`seed`], on a chosen port and at a chosen pace.
pub async fn seed_with(torrent: Bytes, data_dir: &Path, opts: SeedOptions) -> anyhow::Result<Seeder> {
    // librqbit's dependency chain compiles a second rustls provider in.
    voltget_core::net::tls::install_crypto_provider();
    let session = Session::new_with_opts(
        data_dir.to_path_buf(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: None,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, opts.port).into(),
                ..Default::default()
            }),
            ratelimits: librqbit::limits::LimitsConfig {
                upload_bps: opts.upload_bps.and_then(std::num::NonZeroU32::new),
                download_bps: None,
            },
            ..Default::default()
        },
    )
    .await?;
    session
        .add_torrent(
            AddTorrent::TorrentFileBytes(torrent),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(data_dir.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .await?;
    // It cannot serve what it has not hashed.
    for _ in 0..600 {
        let done = session.with_torrents(|it| it.into_iter().next().map(|(_, h)| h.stats().finished));
        if done == Some(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let addr = session.listen_addr().ok_or_else(|| anyhow::anyhow!("the seeder did not get a port"))?;
    Ok(Seeder { session, addr })
}
