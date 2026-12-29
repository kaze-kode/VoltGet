// SPDX-License-Identifier: AGPL-3.0-only
//! Program 06 benchmark driver: one real download through the product Core,
//! exactly as the desktop app runs it (`CoreConfig::new` defaults: the
//! machine's adapters, Volt Boost Automatic, the shared connection permits;
//! the desktop shell adds only its local API, cloud apps, helpers and scanner),
//! with its own state and download folders so nothing of a real user's
//! VoltGet is read or written. Not part of the app: built only with
//! `--release --features load-harness`. A binary, not a test or an example,
//! so it links the Core exactly as the app does: no dev-dependency, no test
//! feature.
//!
//!   voltget-p06-drive http      (P06_URL, P06_DIR, P06_STATE, P06_NAME, [P06_PIN], [P06_JSON],
//!                                [P06_RESUME]: continue the download already in P06_STATE after a kill)
//!   voltget-p06-drive torrent   (P06_TORRENT, P06_DIR, P06_STATE, [P06_MW], [P06_EXCLUDE], [P06_STATUS],
//!                                [P06_RESUME], [P06_SEED_S], [P06_JSON])
//!
//! An external runner times it, watches the adapters' counters and hashes the
//! file; the exit code is 0 only for a completed download.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, VoltGetCore};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn epoch_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
}

fn main() {
    // Diagnosis only: the engine's own log on stderr when VOLTGET_LOG names a filter.
    if let Ok(filter) = std::env::var("VOLTGET_LOG") {
        tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::new(filter)).with_writer(std::io::stderr).init();
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let mode = std::env::args().nth(1).unwrap_or_default();
    let ok = match mode.as_str() {
        "http" => rt.block_on(http_get()),
        "torrent" => rt.block_on(torrent_get()),
        "media" => rt.block_on(media_get()),
        _ => {
            eprintln!("usage: voltget-p06-drive http|torrent|media (configured by P06_* variables)");
            std::process::exit(2);
        }
    };
    std::process::exit(if ok { 0 } else { 1 });
}

async fn http_get() -> bool {
    // W4 (resume after an interruption): with P06_RESUME=1 the download already in `P06_STATE` is continued, as
    // the app continues it after a restart (an active job comes back `Paused` with its progress on disk).
    let resume = var("P06_RESUME").as_deref() == Some("1");
    let url = if resume { var("P06_URL").unwrap_or_default() } else { var("P06_URL").expect("P06_URL") };
    let dir = PathBuf::from(var("P06_DIR").expect("P06_DIR"));
    let state = PathBuf::from(var("P06_STATE").expect("P06_STATE"));
    let name = if resume { var("P06_NAME").unwrap_or_default() } else { var("P06_NAME").expect("P06_NAME") };
    let pin: Option<u32> = var("P06_PIN").map(|p| p.parse().expect("P06_PIN is an adapter's ifIndex"));
    let limit = Duration::from_secs(var("P06_TIMEOUT_S").map(|s| s.parse().unwrap()).unwrap_or(50 * 60));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let began = Instant::now();
    eprintln!("P06 EVENT start {}", epoch_ms());
    let core = VoltGetCore::start(CoreConfig::new(state.clone(), dir.clone())).await.unwrap();
    let mut resumed_from: Option<u64> = None;
    let id = if resume {
        let all = core.list_downloads().await;
        assert_eq!(all.len(), 1, "one download to resume");
        let s = &all[0];
        resumed_from = Some(s.downloaded_bytes);
        eprintln!("P06 EVENT found {} {:?} at {} bytes", epoch_ms(), s.state, s.downloaded_bytes);
        // The timed window of this half starts at the resume request, as the app's does at the user's Resume.
        eprintln!("P06 EVENT add {}", epoch_ms());
        if !s.state.is_terminal() {
            core.resume(s.id).await.unwrap();
        }
        s.id
    } else {
        let mut req = CreateDownloadRequest::new(url, dir.to_string_lossy());
        req.file_name = Some(name);
        req.policy.interfaces.pinned = pin;
        // The app's Core is already running when a download is added: the timed window starts here.
        eprintln!("P06 EVENT add {}", epoch_ms());
        core.create_download(req).await.unwrap()
    };
    eprintln!("P06 EVENT created {}", epoch_ms());

    let mut timeline: Vec<(u128, u64)> = Vec::new();
    // Volt Boost as it ran: connections allowed and in flight, wire speed,
    // and its last level change with the reason (diagnosis only).
    let mut boost: Vec<serde_json::Value> = Vec::new();
    let mut first_byte: Option<u128> = None;
    let mut last_sample = Instant::now() - Duration::from_secs(1);
    let detail = loop {
        let d = core.get_download(id).await.unwrap();
        let s = &d.summary;
        if first_byte.is_none() && s.downloaded_bytes > 0 {
            first_byte = Some(began.elapsed().as_millis());
            eprintln!("P06 EVENT first_byte {}", epoch_ms());
        }
        if last_sample.elapsed() >= Duration::from_millis(250) {
            timeline.push((began.elapsed().as_millis(), s.downloaded_bytes));
            if let Some(b) = &d.volt_boost {
                boost.push(serde_json::json!({
                    "t_ms": began.elapsed().as_millis(), "state": format!("{:?}", b.state),
                    "active": b.active_connections, "target": b.target_connections, "segments": b.active_segments,
                    "useful_bps": b.useful_bps, "wire_bps": b.wire_bps,
                    "last_change": b.last_change.as_ref().map(|c| serde_json::json!({ "from": c.from, "to": c.to, "reason": c.reason, "ago_ms": c.ago_ms })),
                }));
            }
            last_sample = Instant::now();
        }
        if s.state.is_terminal() {
            timeline.push((began.elapsed().as_millis(), s.downloaded_bytes));
            break d;
        }
        assert!(began.elapsed() < limit, "no end within {limit:?}: {:?} at {} bytes", s.state, s.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let finished_ms = began.elapsed().as_millis();
    eprintln!("P06 EVENT terminal {} {:?}", epoch_ms(), detail.summary.state);

    let report = serde_json::json!({
        "state": format!("{:?}", detail.summary.state),
        "completed": detail.summary.state == DownloadState::Completed,
        "error": detail.summary.error.as_ref().map(|e| format!("{e:?}")),
        "destination": detail.summary.destination,
        "total_bytes": detail.summary.total_bytes,
        "downloaded_bytes": detail.summary.downloaded_bytes,
        "first_byte_ms": first_byte,
        "terminal_ms": finished_ms,
        "transfer_millis": detail.transfer_millis,
        "sha256_engine": detail.sha256,
        "range_capable": detail.range_capable,
        "segmentation_note": detail.segmentation_note,
        "resumed_from_bytes": resumed_from,
        "resumed_bytes_verified": detail.resumed_bytes,
        "final_url": detail.final_url,
        "content_type": detail.content_type,
        "validator": detail.validator,
        "multi_link_active_at_end": detail.multi_link_active,
        "per_interface": detail.per_interface,
        "volt_boost": detail.volt_boost,
        "retries": detail.retries.len(),
        "timeline_ms_bytes": timeline,
        "volt_boost_timeline": boost,
    });
    if let Some(path) = var("P06_JSON") {
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    core.shutdown().await.unwrap();
    detail.summary.state == DownloadState::Completed
}

/// An HLS playlist or DASH manifest through the product Core's media job, as
/// the app downloads a stream (best quality): `P06_URL`, `P06_DIR`,
/// `P06_STATE`, `P06_NAME`, `P06_HELPERS` (a `media\` folder of approved
/// helpers), [`P06_JSON`], [`P06_TIMEOUT_S`]. The report splits
/// the time into transfer (first byte to the first finishing phase) and
/// finishing (combining, checking), with bytes and segments every 250 ms.
/// `VOLTGET_LOG=voltget_app_api::media_pace=debug` logs each change of the
/// segment pace's level on stderr.
async fn media_get() -> bool {
    use voltget_app_api::{CoreEvent, MediaKind, MediaQuality, MediaRequest};
    let url = var("P06_URL").expect("P06_URL");
    let dir = PathBuf::from(var("P06_DIR").expect("P06_DIR"));
    let state = PathBuf::from(var("P06_STATE").expect("P06_STATE"));
    let name = var("P06_NAME").expect("P06_NAME");
    let limit = Duration::from_secs(var("P06_TIMEOUT_S").map(|s| s.parse().unwrap()).unwrap_or(50 * 60));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let began = Instant::now();
    eprintln!("P06 EVENT start {}", epoch_ms());
    let mut cfg = CoreConfig::new(state.clone(), dir.clone());
    // The app's bundled helpers (`media\` beside VoltGet.exe): FFmpeg joins
    // a stream's separate video and audio, as in the app.
    if let Some(media) = var("P06_HELPERS") {
        cfg.helpers = Some(std::sync::Arc::new(voltget_helpers::Helpers::new(
            Box::new(voltget_helpers::resolve::Bundled::new(media)),
            state.join("helper-check"),
        )));
    }
    let core = VoltGetCore::start(cfg).await.unwrap();
    // The helpers' first check, outside the timed window (the app does it at start).
    let _ = core.media_helpers().await;
    let mut events = core.subscribe_events();
    let added = began.elapsed().as_millis();
    eprintln!("P06 EVENT add {}", epoch_ms());
    // `P06_PAGE`: as the browser's video tab does it. The page and the
    // manifest its player loaded (`P06_URL`, of kind `P06_KIND`, hls or dash)
    // are analysed, and the recommended choice is downloaded.
    let mut analysis: Option<serde_json::Value> = None;
    let id = if let Some(page) = var("P06_PAGE") {
        let kind = var("P06_KIND").unwrap_or_else(|| "hls".into());
        let areq: voltget_app_api::MediaAnalyzeRequest =
            serde_json::from_value(serde_json::json!({ "page_url": page, "candidates": [{ "url": url, "kind": kind }] })).unwrap();
        let t = Instant::now();
        let a = core.analyze_media(areq).await.unwrap();
        let rec = a
            .video
            .iter()
            .find(|c| c.get("recommended").and_then(serde_json::Value::as_bool) == Some(true))
            .or(a.video.first())
            .cloned()
            .unwrap_or_else(|| panic!("no video choice: {:?} {:?}", a.state, a.reason));
        eprintln!("P06 EVENT analysed {} engine={} {}", epoch_ms(), a.engine, rec);
        analysis = Some(serde_json::json!({ "ms": t.elapsed().as_millis(), "engine": a.engine, "state": format!("{:?}", a.state), "recommended": rec, "video": a.video }));
        let choice: voltget_app_api::MediaChoice = serde_json::from_value(serde_json::json!({
            "option_id": rec["id"], "destination_dir": dir.to_string_lossy(), "file_name": name,
        }))
        .unwrap();
        core.create_media_download(&a.analysis_id, choice).await.unwrap()
    } else {
        let mut req = CreateDownloadRequest::new(url, dir.to_string_lossy());
        req.file_name = Some(name);
        req.media = Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best));
        core.create_download(req).await.unwrap()
    };

    let mut timeline: Vec<serde_json::Value> = Vec::new();
    let mut phases: Vec<serde_json::Value> = Vec::new();
    let mut first_byte: Option<u128> = None;
    let mut finishing: Option<u128> = None;
    let mut last_sample: Option<u128> = None;
    loop {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(CoreEvent::DownloadProgress(p))) if p.id == id => {
                let t = began.elapsed().as_millis();
                if first_byte.is_none() && p.downloaded_bytes > 0 {
                    first_byte = Some(t);
                }
                if last_sample.is_none_or(|l| t >= l + 250) {
                    let seg = p.segments.map(|s| (s.done, s.total));
                    timeline.push(serde_json::json!([t, p.downloaded_bytes, seg.map(|s| s.0), seg.map(|s| s.1), p.speed_bps]));
                    last_sample = Some(t);
                }
            }
            Ok(Ok(CoreEvent::DownloadStateChanged { id: i, state: s, reason })) if i == id => {
                let t = began.elapsed().as_millis();
                if finishing.is_none() && s == DownloadState::Verifying {
                    finishing = Some(t);
                }
                phases.push(serde_json::json!({ "t_ms": t, "state": format!("{s:?}"), "reason": reason }));
            }
            Ok(Ok(CoreEvent::MediaPhase { id: i, phase, .. })) if i == id => {
                phases.push(serde_json::json!({ "t_ms": began.elapsed().as_millis(), "phase": format!("{phase:?}") }));
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            _ => {}
        }
        let d = core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            break;
        }
        assert!(began.elapsed() < limit, "no end within {limit:?}");
    }
    let finished_ms = began.elapsed().as_millis();
    let detail = core.get_download(id).await.unwrap();
    eprintln!("P06 EVENT terminal {} {:?}", epoch_ms(), detail.summary.state);
    let transfer_ms = match (first_byte, finishing) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    let report = serde_json::json!({
        "state": format!("{:?}", detail.summary.state),
        "completed": detail.summary.state == DownloadState::Completed,
        "error": detail.summary.error.as_ref().map(|e| format!("{e:?}")),
        "destination": detail.summary.destination,
        "downloaded_bytes": detail.summary.downloaded_bytes,
        "added_ms": added,
        "first_byte_ms": first_byte,
        "finishing_ms": finishing,
        "terminal_ms": finished_ms,
        "transfer_ms": transfer_ms,
        "analysis": analysis,
        "phases": phases,
        "timeline_ms_bytes_done_total_speed": timeline,
    });
    if let Some(path) = var("P06_JSON") {
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    core.shutdown().await.unwrap();
    detail.summary.state == DownloadState::Completed
}

/// A torrent through the product Core (its default session: DHT, local
/// discovery and trackers as the app has them), from a `.torrent` file.
///
/// `P06_TORRENT` the `.torrent`; `P06_MW=1` Torrent Multi-WAN on;
/// `P06_EXCLUDE` adapters (ifIndex, comma-separated) the global policy leaves
/// out; `P06_STATUS` a file rewritten every second with progress, per-adapter
/// credit and the Multi-WAN plan (for runs an owner unplugs a link in);
/// `P06_RESUME=1` continue the download already in `P06_STATE` (after a kill);
/// `P06_SEED_S` keep seeding this long after completion; `P06_SOCKS` (host:port)
/// with `P06_SOCKS_AT` (bytes): set that SOCKS5 proxy once the download has
/// that many bytes (PM-13: a proxy set while Multi-WAN torrents run);
/// `P06_LIMIT_BPS` the download's own speed limit (the app's per-download
/// limit), so a run lasts long enough for a link to be unplugged by hand.
async fn torrent_get() -> bool {
    let dir = PathBuf::from(var("P06_DIR").expect("P06_DIR"));
    let state = PathBuf::from(var("P06_STATE").expect("P06_STATE"));
    let limit = Duration::from_secs(var("P06_TIMEOUT_S").map(|s| s.parse().unwrap()).unwrap_or(50 * 60));
    let seed_for = Duration::from_secs(var("P06_SEED_S").map(|s| s.parse().unwrap()).unwrap_or(0));
    let multi_wan = var("P06_MW").as_deref() == Some("1");
    let excluded: Vec<u32> = var("P06_EXCLUDE").map(|s| s.split(',').map(|x| x.trim().parse().unwrap()).collect()).unwrap_or_default();
    let resume = var("P06_RESUME").as_deref() == Some("1");
    let socks: Option<(String, u16)> = var("P06_SOCKS").map(|s| {
        let (h, p) = s.rsplit_once(':').expect("P06_SOCKS is host:port");
        (h.to_string(), p.parse().expect("a port"))
    });
    let socks_at: u64 = var("P06_SOCKS_AT").map(|s| s.parse().unwrap()).unwrap_or(0);
    let mut socks_set = false;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let began = Instant::now();
    eprintln!("P06 EVENT start {}", epoch_ms());
    let core = VoltGetCore::start(CoreConfig::new(state.clone(), dir.clone())).await.unwrap();
    core.set_torrent_multi_wan(multi_wan).await.unwrap();
    if !excluded.is_empty() {
        core.set_interface_policy(voltget_app_api::InterfacePolicy { excluded: excluded.clone(), ..Default::default() }).await.unwrap();
    }
    let id = if resume {
        let all = core.list_downloads().await;
        assert_eq!(all.len(), 1, "one download to resume");
        eprintln!("P06 EVENT resumed {} at {} bytes", epoch_ms(), all[0].downloaded_bytes);
        all[0].id
    } else {
        let bytes = std::fs::read(var("P06_TORRENT").expect("P06_TORRENT")).unwrap();
        let info = voltget_torrent::TorrentInfo::from_bytes(&bytes).unwrap();
        let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), dir.to_string_lossy());
        req.torrent = Some(voltget_app_api::TorrentRequest { torrent_file: Some(bytes), files: None });
        req.policy.limit_bps = var("P06_LIMIT_BPS").map(|s| s.parse().expect("bytes per second"));
        eprintln!("P06 EVENT add {}", epoch_ms());
        core.create_download(req).await.unwrap()
    };
    eprintln!("P06 EVENT created {}", epoch_ms());

    let mut timeline: Vec<serde_json::Value> = Vec::new();
    let mut first_byte: Option<u128> = None;
    let mut completed_ms: Option<u128> = None;
    let mut last_sample = Instant::now() - Duration::from_secs(2);
    let detail = loop {
        let d = core.get_download(id).await.unwrap();
        let s = &d.summary;
        if first_byte.is_none() && s.downloaded_bytes > 0 {
            first_byte = Some(began.elapsed().as_millis());
            eprintln!("P06 EVENT first_byte {}", epoch_ms());
        }
        let done = s.state == DownloadState::Completed;
        if let Some((host, port)) = socks.as_ref().filter(|_| !socks_set && s.downloaded_bytes >= socks_at) {
            let input = voltget_app_api::ProxyInput { kind: voltget_app_api::ProxyKind::Socks5, host: host.clone(), port: *port, username: None, password: None, windows_sign_in: false, plain_http_via_get: false };
            core.set_proxy(Some(input)).await.unwrap();
            socks_set = true;
            eprintln!("P06 EVENT proxy_set {} at {} bytes", epoch_ms(), s.downloaded_bytes);
        }
        if done && completed_ms.is_none() {
            completed_ms = Some(began.elapsed().as_millis());
            eprintln!("P06 EVENT completed {}", epoch_ms());
        }
        if last_sample.elapsed() >= Duration::from_secs(1) {
            let plan = core.torrent_multi_wan_plan().await;
            let row = serde_json::json!({
                "t_ms": began.elapsed().as_millis(), "epoch_ms": epoch_ms(), "state": format!("{:?}", s.state),
                "bytes": s.downloaded_bytes, "total": s.total_bytes, "speed_bps": s.speed_bps,
                "per_interface": d.per_interface, "plan": plan.map(|p| p.iter().map(|(a, n)| (a.is_ipv4(), *n)).collect::<Vec<_>>()),
                "uploaded": d.torrent.as_ref().map(|t| t.uploaded_bytes),
                // Swarm traffic diagnostics (Phase G): what the wire carried against the file.
                "peers": d.torrent.as_ref().map(|t| t.peers_connected), "seeds": d.torrent.as_ref().map(|t| t.seeds_connected),
                "wire_bytes": d.torrent.as_ref().map(|t| t.wire_downloaded_bytes),
                "redundant_bytes": d.torrent.as_ref().map(|t| t.redundant_bytes), "failed_bytes": d.torrent.as_ref().map(|t| t.failed_bytes),
            });
            if let Some(path) = var("P06_STATUS") {
                let _ = std::fs::write(path, serde_json::to_vec_pretty(&row).unwrap());
            }
            timeline.push(row);
            last_sample = Instant::now();
        }
        let seeded_enough = completed_ms.is_some_and(|c| began.elapsed().as_millis() >= c + seed_for.as_millis());
        if (done && seeded_enough) || (s.state.is_terminal() && !done) {
            break d;
        }
        assert!(began.elapsed() < limit, "no end within {limit:?}: {:?} at {} bytes", s.state, s.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    eprintln!("P06 EVENT terminal {} {:?}", epoch_ms(), detail.summary.state);
    let report = serde_json::json!({
        "state": format!("{:?}", detail.summary.state),
        "completed": completed_ms.is_some(),
        "error": detail.summary.error.as_ref().map(|e| format!("{e:?}")),
        "destination": detail.summary.destination,
        "total_bytes": detail.summary.total_bytes,
        "downloaded_bytes": detail.summary.downloaded_bytes,
        "first_byte_ms": first_byte,
        "completed_ms": completed_ms,
        "multi_wan": multi_wan,
        "excluded": excluded,
        "per_interface": detail.per_interface,
        "uploaded_bytes": detail.torrent.as_ref().map(|t| t.uploaded_bytes),
        "wire_bytes": detail.torrent.as_ref().map(|t| t.wire_downloaded_bytes),
        "redundant_bytes": detail.torrent.as_ref().map(|t| t.redundant_bytes),
        "failed_bytes": detail.torrent.as_ref().map(|t| t.failed_bytes),
        "peers_at_end": detail.torrent.as_ref().map(|t| t.peers_connected),
        "seeds_at_end": detail.torrent.as_ref().map(|t| t.seeds_connected),
        "timeline": timeline,
    });
    if let Some(path) = var("P06_JSON") {
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    core.shutdown().await.unwrap();
    completed_ms.is_some()
}
