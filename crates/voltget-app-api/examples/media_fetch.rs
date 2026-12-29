// SPDX-License-Identifier: AGPL-3.0-only
//! `media_fetch <stream url> <folder>` — VoltGet's own media path (the Core's
//! native HLS/DASH engine, FFmpeg finishing, verification) on one address,
//! for the stream-engine comparison (`scripts/bench-streams.mjs`, P10). Best
//! quality, the default audio, nothing else asked. Helpers from
//! `VOLTGET_DEV_HELPERS`; a loopback adapter, as the tests use. Exit 0 when
//! the download completed; its file is in `<folder>`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, MediaKind, MediaQuality, MediaRequest, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_helpers::resolve::DevCache;
use voltget_helpers::Helpers;

#[tokio::main]
async fn main() {
    let mut a = std::env::args().skip(1);
    let (Some(url), Some(folder)) = (a.next(), a.next()) else {
        eprintln!("usage: media_fetch <stream url> <folder>");
        std::process::exit(2);
    };
    let folder = std::path::PathBuf::from(folder);
    let state = folder.join(".state");
    std::fs::create_dir_all(&state).unwrap();
    let mut cfg = CoreConfig::new(state.clone(), folder.clone());
    cfg.interfaces = InterfaceSource::Fixed(vec![NetInterface {
        id: InterfaceId::new(1),
        ipv6_if_index: 1,
        name: "Loopback".into(),
        description: "loopback for local fixtures".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }]);
    cfg.helpers = DevCache::from_env().map(|c| Arc::new(Helpers::new(Box::new(c), state.join("helper-check"))));
    let core = VoltGetCore::start(cfg).await.expect("core");
    let req = CreateDownloadRequest { media: Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best)), ..CreateDownloadRequest::new(url, folder.to_string_lossy()) };
    let id = match core.create_download(req).await {
        Ok(id) => id,
        Err(e) => {
            eprintln!("refused: {e}");
            std::process::exit(1);
        }
    };
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let d = core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            println!("{:?} {}", d.summary.state, d.summary.destination);
            if let Some(e) = &d.summary.error {
                eprintln!("error: {}", e.message);
            }
            if let Some(o) = &d.media_output {
                println!("output: {o:?}");
            }
            let _ = core.shutdown().await;
            std::process::exit(if d.summary.state == DownloadState::Completed { 0 } else { 1 });
        }
        if Instant::now() > deadline {
            eprintln!("timed out in {:?}", d.summary.state);
            std::process::exit(1);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
