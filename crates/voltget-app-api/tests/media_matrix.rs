// SPDX-License-Identifier: AGPL-3.0-only
//! Round 93: the video compatibility matrix, VoltGet's side.
//!
//! Each case is what a browser saw on a real page (its address, the frame's
//! address, and the media requests the extension's own `classify` kept: see
//! `test-support/media-matrix/capture.mjs`), fed to the Core as the extension
//! would send it. For each case it measures:
//!
//! * analysis: time, state, engine (native or site reader), the qualities
//!   offered and the recommended one;
//! * with `VOLTGET_MATRIX_DOWNLOAD=1`, the recommended choice downloaded:
//!   time to the first useful byte, total time, bytes, throughput, and the
//!   finishing time after the last byte (FFmpeg combining or remuxing).
//!
//! It uses the public internet, so it is `#[ignore]`d and runs only with
//! `--ignored`, `VOLTGET_MATRIX_IN` (the cases, JSON), `VOLTGET_MATRIX_OUT`
//! (one JSON line per case) and `VOLTGET_DEV_HELPERS` (yt-dlp, FFmpeg).
//! Nothing here claims support for a site beyond the cases it ran.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use voltget_app_api::{CoreConfig, MediaAnalyzeRequest, MediaCandidate, MediaCandidateKind, MediaChoice, VoltGetCore};
use voltget_helpers::resolve::DevCache;
use voltget_helpers::Helpers;

#[derive(Deserialize)]
struct Case {
    name: String,
    page_url: String,
    #[serde(default)]
    frame_url: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    candidates: Vec<Cand>,
    #[serde(default)]
    user_agent: Option<String>,
}

#[derive(Deserialize)]
struct Cand {
    url: String,
    kind: String,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

fn kind(k: &str) -> Option<MediaCandidateKind> {
    Some(match k {
        "hls" => MediaCandidateKind::Hls,
        "dash" => MediaCandidateKind::Dash,
        "video" => MediaCandidateKind::Video,
        "audio" => MediaCandidateKind::Audio,
        _ => return None,
    })
}

fn scratch() -> PathBuf {
    let d = std::env::temp_dir().join(format!("voltget-matrix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    d
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "public internet: VOLTGET_MATRIX_IN, VOLTGET_MATRIX_OUT, VOLTGET_DEV_HELPERS and --ignored (round 93)"]
async fn video_compatibility_matrix() {
    let input = std::env::var("VOLTGET_MATRIX_IN").expect("VOLTGET_MATRIX_IN: the cases");
    let out = std::env::var("VOLTGET_MATRIX_OUT").expect("VOLTGET_MATRIX_OUT: where the results go");
    let download = std::env::var("VOLTGET_MATRIX_DOWNLOAD").as_deref() == Ok("1");
    let max_secs: u64 = std::env::var("VOLTGET_MATRIX_MAX_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(180);
    let cases: Vec<Case> = serde_json::from_str(&std::fs::read_to_string(&input).unwrap()).unwrap();
    let dir = scratch();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.helpers = Some(Arc::new(Helpers::new(Box::new(DevCache::required()), dir.join("verify"))));
    let core = VoltGetCore::start(cfg).await.unwrap();
    // The helpers' first check, outside every measurement (an installed
    // VoltGet does it at start).
    let t = Instant::now();
    let _ = core.media_helpers().await;
    let helper_check_ms = t.elapsed().as_millis();
    let mut lines = Vec::new();
    lines.push(json!({ "helper_check_ms": helper_check_ms }).to_string());

    for c in cases {
        let frame = c.frame_url.clone().unwrap_or_else(|| c.page_url.clone());
        let req = MediaAnalyzeRequest {
            page_url: frame.clone(),
            page_title: c.title.clone(),
            candidates: c
                .candidates
                .iter()
                .filter_map(|x| kind(&x.kind).map(|k| MediaCandidate { url: x.url.clone(), kind: k, mime: x.mime.clone(), size: x.size, cookie: None }))
                .take(30)
                .collect(),
            user_agent: c.user_agent.clone(),
            embedder_url: (frame != c.page_url).then(|| c.page_url.clone()),
            ..Default::default()
        };
        let t = Instant::now();
        let analysis = core.analyze_media(req).await;
        let analyze_ms = t.elapsed().as_millis();
        let mut row = json!({ "name": c.name, "page": c.page_url, "frame": frame, "candidates": c.candidates.len(), "analyze_ms": analyze_ms });
        let a = match analysis {
            Ok(a) => a,
            Err(e) => {
                row["state"] = json!("error");
                row["reason"] = json!(e.to_string());
                eprintln!("{row}");
                lines.push(row.to_string());
                continue;
            }
        };
        let heights: Vec<Value> = a.video.iter().map(|v| v["height"].clone()).collect();
        let rec = a.video.iter().find(|v| v["recommended"] == json!(true)).or(a.video.first()).or(a.audio.first()).cloned();
        row["state"] = json!(a.state);
        row["engine"] = json!(a.engine);
        row["reason"] = json!(a.reason);
        row["video_choices"] = json!(a.video.len());
        row["audio_choices"] = json!(a.audio.len());
        row["heights"] = json!(heights);
        row["recommended"] = rec.as_ref().map(|r| r["label"].clone()).unwrap_or(Value::Null);
        row["subtitles"] = json!(a.subtitles.len());
        if download {
            if let Some(r) = rec {
                let choice = MediaChoice { option_id: r["id"].as_str().unwrap().to_string(), start: true, ..Default::default() };
                let t0 = Instant::now();
                match core.create_media_download(&a.analysis_id, choice).await {
                    Err(e) => row["download"] = json!({ "error": e.to_string() }),
                    Ok(id) => {
                        let mut first: Option<u128> = None;
                        let mut last_growth = t0;
                        let mut last_bytes = 0u64;
                        let deadline = t0 + Duration::from_secs(max_secs);
                        let d = loop {
                            let d = core.get_download(id).await.unwrap();
                            let b = d.summary.downloaded_bytes;
                            if b > 0 && first.is_none() {
                                first = Some(t0.elapsed().as_millis());
                            }
                            if b > last_bytes {
                                last_bytes = b;
                                last_growth = Instant::now();
                            }
                            if d.summary.state.is_terminal() || Instant::now() > deadline {
                                break d;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        };
                        let total = t0.elapsed();
                        let path = PathBuf::from(&d.summary.destination);
                        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        let transfer_ms = last_growth.duration_since(t0).as_millis().saturating_sub(first.unwrap_or(0)).max(1);
                        row["download"] = json!({
                            "state": d.summary.state,
                            "error": d.summary.error,
                            "first_byte_ms": first,
                            "total_ms": total.as_millis(),
                            "file_bytes": bytes,
                            "useful_bytes": last_bytes,
                            "throughput_mbps": (last_bytes as f64 * 8.0 / 1e6) / (transfer_ms as f64 / 1000.0),
                            "finish_after_last_byte_ms": Instant::now().duration_since(last_growth).as_millis(),
                            "file": path.file_name().map(|n| n.to_string_lossy().into_owned()),
                        });
                        if !d.summary.state.is_terminal() {
                            let _ = core.cancel(id).await;
                        }
                    }
                }
            }
        }
        eprintln!("{row}");
        lines.push(row.to_string());
        std::fs::write(&out, lines.join("\n") + "\n").unwrap();
    }
    std::fs::write(&out, lines.join("\n") + "\n").unwrap();
    core.shutdown().await.unwrap();
}
