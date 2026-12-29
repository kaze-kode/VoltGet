// SPDX-License-Identifier: AGPL-3.0-only
//! `route_fetch <folder>` — downloads by a Core on this computer's own
//! adapters and routes, for `packaging/linux/qa/vpn-route.py` (A-01): which
//! way they leave while a VPN is up. One command a line on standard input:
//!
//! * an address, or the path of a `.torrent` file: downloaded, and one line
//!   printed with how it ended, the bytes and the adapters that carried them;
//! * `exclude <adapter>`: unticked, as in Options (without a name: none is);
//! * `adapters`: what Options would list.
//!
//! A fresh Core for the whole run, so what a VPN does between two lines is
//! met by a VoltGet that was already running.

use std::io::BufRead;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, InterfacePolicy, TorrentRequest, VoltGetCore};

#[tokio::main]
async fn main() {
    let Some(folder) = std::env::args().nth(1).map(std::path::PathBuf::from) else {
        eprintln!("usage: route_fetch <folder>  (commands on standard input)");
        std::process::exit(2);
    };
    let limit = Duration::from_secs(std::env::var("ROUTE_FETCH_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(60));
    let state = folder.join(".state");
    std::fs::create_dir_all(&state).unwrap();
    let mut cfg = CoreConfig::new(state, folder.clone());
    cfg.helpers = None;
    let core = VoltGetCore::start(cfg).await.expect("core");
    println!("READY");
    let (tx, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    while let Some(line) = lines.recv().await {
        let line = line.trim();
        if line == "adapters" {
            for i in core.list_interfaces() {
                println!("ADAPTER {} {} usable={} default={}", i.name, i.kind, i.usable, i.eligible_by_default);
            }
            println!("END");
        } else if let Some(name) = line.strip_prefix("exclude") {
            let excluded: Vec<u32> = core.list_interfaces().into_iter().filter(|i| i.name == name.trim()).map(|i| i.id).collect();
            let policy = InterfacePolicy { excluded: excluded.clone(), ..Default::default() };
            println!("EXCLUDED {excluded:?} {:?}", core.set_interface_policy(policy).await.map_err(|e| e.to_string()));
        } else if !line.is_empty() {
            println!("{}", fetch(&core, line, &folder, limit).await);
        }
    }
    let _ = core.shutdown().await;
}

async fn fetch(core: &VoltGetCore, what: &str, folder: &std::path::Path, limit: Duration) -> String {
    let mut req = CreateDownloadRequest::new(what, folder.to_string_lossy());
    if what.ends_with(".torrent") {
        let bytes = std::fs::read(what).expect("a .torrent file");
        let info = voltget_torrent::TorrentInfo::from_bytes(&bytes).expect("a readable .torrent file");
        req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), folder.to_string_lossy());
        req.torrent = Some(TorrentRequest { torrent_file: Some(bytes), files: None });
    }
    let id = match core.create_download(req).await {
        Ok(id) => id,
        Err(e) => return format!("RESULT refused: {e}"),
    };
    let deadline = Instant::now() + limit;
    loop {
        let d = core.get_download(id).await.expect("its record");
        let over = Instant::now() > deadline;
        if d.summary.state.is_terminal() || over {
            let by: Vec<String> = d.per_interface.iter().map(|i| format!("{}:{}", i.interface_name, i.bytes)).collect();
            let error = d.summary.error.as_ref().map(|e| e.message.clone()).unwrap_or_default();
            let _ = core.cancel(id).await;
            return format!("RESULT {:?}{} bytes={} by=[{}] {error}", d.summary.state, if over { " (time is up)" } else { "" }, d.summary.downloaded_bytes, by.join(","));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
