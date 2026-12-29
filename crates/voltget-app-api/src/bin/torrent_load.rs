// SPDX-License-Identifier: AGPL-3.0-only
//! The Core under torrent load, for the S8 resource numbers (built with
//! `--release --features load-harness`; a driver samples this process from
//! outside at each marker). Not part of the app. A binary, not an example,
//! so it links the Core exactly as the app does: no dev-dependency, no test
//! feature.
//!
//!   torrent_load <work folder> <peer address> <.torrent folder> <count> <download cap B/s>
//!
//! Starts a Core of its own (its own state and download folders, the DHT,
//! local discovery and trackers off, the one peer given), then prints, in order:
//!   `PID <pid>`
//!   `CORE_READY <ms>`                  the Core started; no torrent, no engine
//!   `MARK idle0`                       held 15 s for sampling
//! and when `count` > 0:
//!   `ENGINE_READY <ms>`                first torrent added → the engine listening
//!   `MARK downloading`                 as many downloading as the default queue runs
//!                                      (4 at a time; the rest wait, as in the app), under
//!                                      the cap; held 20 s
//!   `COMPLETE <s>`                     cap lifted; all completed (and verified)
//!   `MARK idle`                        held 20 s for sampling
//! then `DONE` and a clean shutdown.

use std::time::{Duration, Instant};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

macro_rules! ensure {
    ($c:expr, $($m:tt)+) => {
        if !$c {
            return Err(format!($($m)+).into());
        }
    };
}

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_torrent::TorrentInfo;

fn hold(label: &str, secs: u64) {
    println!("MARK {label}");
    std::thread::sleep(Duration::from_secs(secs));
    println!("END {label}");
    // Still here while the driver reads the window's end.
    std::thread::sleep(Duration::from_secs(3));
}

#[tokio::main]
async fn main() -> Res<()> {
    let a: Vec<String> = std::env::args().collect();
    ensure!(a.len() == 6, "usage: torrent_load <work> <peer> <torrents dir> <count> <cap B/s>");
    let work = std::path::PathBuf::from(&a[1]);
    let peer: std::net::SocketAddr = a[2].parse()?;
    let torrents = std::path::PathBuf::from(&a[3]);
    let count: usize = a[4].parse()?;
    let cap: u64 = a[5].parse()?;
    println!("PID {}", std::process::id());

    let t0 = Instant::now();
    let mut cfg = CoreConfig::new(work.join("state"), work.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![peer];
    std::fs::create_dir_all(work.join("downloads"))?;
    let core = VoltGetCore::start(cfg).await?;
    println!("CORE_READY {}", t0.elapsed().as_millis());
    tokio::task::spawn_blocking(|| hold("idle0", 15)).await?;

    if count > 0 {
        let mut files: Vec<_> = std::fs::read_dir(&torrents)?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "torrent")).collect();
        files.sort();
        ensure!(files.len() >= count, "only {} torrents in {}", files.len(), torrents.display());
        core.set_global_limit(Some(cap)).await?;
        let mut ids = Vec::new();
        let t1 = Instant::now();
        let mut engine_ready = None;
        for f in files.iter().take(count) {
            let bytes = std::fs::read(f)?;
            let info = TorrentInfo::from_bytes(&bytes)?;
            let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
            req.torrent = Some(TorrentRequest { torrent_file: Some(bytes), files: None });
            ids.push(core.create_download(req).await?);
            if engine_ready.is_none() {
                while core.torrent_listen_port().await.is_none() {
                    ensure!(t1.elapsed() < Duration::from_secs(60), "the engine never started");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                engine_ready = Some(t1.elapsed());
                println!("ENGINE_READY {}", t1.elapsed().as_millis());
            }
        }
        // As many moving as the default queue runs at once (the rest wait,
        // as they would in the app) before the window starts.
        let runs_at_once = core.snapshot().await.queues.first().map(|q| q.max_active as usize).unwrap_or(1);
        let want = ids.len().min(runs_at_once);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let mut moving = 0;
            let mut seen = Vec::new();
            for id in &ids {
                let s = core.get_download(*id).await.ok_or("a download went missing")?.summary;
                if s.state == DownloadState::Downloading && s.downloaded_bytes > 0 {
                    moving += 1;
                }
                seen.push(format!("{:?}/{:?}/{}", s.state, s.torrent.as_ref().map(|t| t.phase), s.downloaded_bytes));
            }
            if moving >= want {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!("only {moving} of {want} moving: {}", seen.join(", ")).into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tokio::task::spawn_blocking(|| hold("downloading", 20)).await?;
        core.set_global_limit(None).await?;
        let t2 = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            let mut done = 0;
            for id in &ids {
                if core.get_download(*id).await.ok_or("a download went missing")?.summary.state == DownloadState::Completed {
                    done += 1;
                }
            }
            if done == ids.len() {
                break;
            }
            ensure!(Instant::now() < deadline, "only {done} of {} completed", ids.len());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        println!("COMPLETE {:.1}", t2.elapsed().as_secs_f64());
        tokio::task::spawn_blocking(|| hold("idle", 20)).await?;
    }
    println!("DONE");
    core.shutdown().await?;
    Ok(())
}
