// SPDX-License-Identifier: AGPL-3.0-only
//! Seed many torrents from one peer on loopback, for measuring VoltGet under
//! load (S8 resource numbers). Nothing here is part of the product: like the
//! test swarm, it is behind the `test-support` feature.
//!
//!   qa_seed_many <folder> <count> [bytes per torrent]
//!
//! Makes `count` single-file torrents of different content, seeds them all
//! from one session (one port), writes each `.torrent` to
//! `<folder>/torrents/`, prints `SEEDING <address> <count>`, and serves until
//! its standard input closes.

use std::io::Read;
use std::time::Duration;

use librqbit::{AddTorrent, AddTorrentOptions};
use voltget_torrent::testing::{make_torrent, seed};

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let root = std::path::PathBuf::from(args.next().ok_or_else(|| anyhow::anyhow!("usage: qa_seed_many <folder> <count> [bytes]"))?);
    let count: usize = args.next().and_then(|s| s.parse().ok()).ok_or_else(|| anyhow::anyhow!("count"))?;
    // Not a whole number of pieces: the test torrent creator writes one hash
    // too many for piece-aligned content.
    let size: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(4 * 1024 * 1024 + 1000);
    let torrents = root.join("torrents");
    std::fs::create_dir_all(&torrents)?;

    let body = |i: usize| -> Vec<u8> { (0..size + i).map(|k| (k as u8).wrapping_mul(31).wrapping_add(i as u8)).collect() };
    let name = |i: usize| format!("load-{i:03}");
    let first = make_torrent(&root.join("data"), &name(0), &[(&format!("{}.bin", name(0)), body(0))]).await?;
    std::fs::write(torrents.join(format!("{}.torrent", name(0))), &first.bytes)?;
    let seeder = seed(first.bytes.clone(), &first.data_dir).await?;
    for i in 1..count {
        let made = make_torrent(&root.join("data"), &name(i), &[(&format!("{}.bin", name(i)), body(i))]).await?;
        std::fs::write(torrents.join(format!("{}.torrent", name(i))), &made.bytes)?;
        seeder
            .session
            .add_torrent(
                AddTorrent::TorrentFileBytes(made.bytes.clone()),
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(made.data_dir.to_string_lossy().into_owned()),
                    ..Default::default()
                }),
            )
            .await?;
    }
    // It serves only what it has hashed.
    for _ in 0..2400 {
        let (n, done) = seeder.session.with_torrents(|it| {
            let all: Vec<bool> = it.into_iter().map(|(_, h)| h.stats().finished).collect();
            (all.len(), all.iter().all(|f| *f))
        });
        if n == count && done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("SEEDING {} {count}", seeder.addr);
    // Serve until the caller closes our standard input.
    tokio::task::spawn_blocking(|| {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
    })
    .await?;
    Ok(())
}
