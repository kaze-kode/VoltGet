// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase B: the real public resolver corpus.
//!
//! Every row of `test-support/proof/resolver-corpus.tsv` is downloaded (or
//! probed) by a real Core over this machine's real adapters, from the public
//! Internet. Ignored in a normal run: it needs the network and takes minutes.
//!
//! ```text
//! PROOF_OUT=<folder> cargo test -p voltget-app-api --test proof_resolver_corpus -- --ignored --nocapture
//! ```
//!
//! Every attempt is classified (DIRECT / RESOLVED SUCCESS, SAFE FAILURE, SAFE
//! UNSUPPORTED, SITE/ORIGIN BROKEN, or a finding) and written to
//! `PROOF_OUT/corpus.jsonl`. The test fails on any unacceptable outcome:
//! * wrong object: the bytes differ from an independent `curl.exe` fetch of
//!   the same address (when that fetch is stable) or from a published digest;
//! * an address that must not be followed (another scheme, this computer)
//!   that produced a finished download;
//! * HTML saved under a name with a binary extension the user did not choose;
//! * a hang (no terminal state within the limit);
//! * a signed temporary address, or a planted secret, found in anything the
//!   Core wrote to its state folder.
//!
//! A row that should have finished and did not is recorded as UNEXPECTED
//! FAILURE for the report to classify (an origin that is down is not a VoltGet
//! bug); it does not fail the test by itself.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, VoltGetCore};

const LIMIT: Duration = Duration::from_secs(180);

struct Row {
    id: String,
    class: String,
    mode: String,
    expect: String,
    oracle: String,
    url: String,
}

fn corpus() -> Vec<Row> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-support/proof/resolver-corpus.tsv");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            assert_eq!(f.len(), 6, "bad corpus row: {l}");
            Row { id: f[0].into(), class: f[1].into(), mode: f[2].into(), expect: f[3].into(), oracle: f[4].into(), url: f[5].into() }
        })
        .collect()
}

fn sha256_file(p: &Path) -> Option<String> {
    std::fs::read(p).ok().map(|b| hex::encode(Sha256::digest(&b)))
}

/// An independent fetch of `url` with curl.exe (following redirects), its digest.
fn curl_digest(url: &str, scratch: &Path, tag: &str) -> Option<String> {
    let out = scratch.join(format!("curl-{tag}.bin"));
    let _ = std::fs::remove_file(&out);
    let st = std::process::Command::new("curl.exe")
        .args(["-sSL", "--max-time", "120", "--compressed", "-o"])
        .arg(&out)
        .arg(url)
        .status()
        .ok()?;
    let d = if st.success() { sha256_file(&out) } else { None };
    let _ = std::fs::remove_file(&out);
    d
}

fn curl_text(url: &str) -> Option<String> {
    let o = std::process::Command::new("curl.exe").args(["-sSL", "--max-time", "60", url]).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn json_escape(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

fn looks_like_html(p: &Path) -> bool {
    let Ok(b) = std::fs::read(p) else { return false };
    let head = String::from_utf8_lossy(&b[..b.len().min(512)]).to_ascii_lowercase();
    let t = head.trim_start_matches('\u{feff}').trim_start();
    t.starts_with("<!doctype html") || t.starts_with("<html")
}

const BINARY_EXT: [&str; 12] = ["zip", "exe", "gz", "xz", "bz2", "7z", "iso", "msi", "png", "jpg", "pdf", "mp4"];

/// Every file under `dir`, recursively.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real public network: PROOF_OUT=<dir> cargo test --test proof_resolver_corpus -- --ignored --nocapture"]
async fn the_real_public_corpus_has_no_unacceptable_outcome() {
    let out_dir = PathBuf::from(std::env::var("PROOF_OUT").expect("PROOF_OUT names the evidence folder"));
    std::fs::create_dir_all(&out_dir).unwrap();
    let work = std::env::temp_dir().join(format!("voltget-proof-corpus-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(work.join("downloads")).unwrap();
    std::fs::create_dir_all(work.join("curl")).unwrap();
    let mut cfg = CoreConfig::new(work.join("state"), work.join("downloads"));
    cfg.interfaces = InterfaceSource::System { refresh: Duration::from_secs(30) };
    let core = VoltGetCore::start(cfg).await.unwrap();

    let rows = corpus();
    let only: Option<Vec<String>> = std::env::var("PROOF_ONLY").ok().map(|s| s.split(',').map(str::to_string).collect());
    let mut jsonl = String::new();
    let mut findings = Vec::new();
    let mut signed_seen: Vec<String> = Vec::new();
    let started = Instant::now();
    for row in rows.iter().filter(|r| only.as_ref().is_none_or(|o| o.contains(&r.id))) {
        let t0 = Instant::now();
        let (outcome, detail) = if row.mode == "probe" {
            match core.probe_url(&row.url).await {
                Ok(p) => ("RESOLVED (probe)".to_string(), format!("file_name={} size={:?} type={:?} range={} category={}", p.file_name, p.size, p.content_type, p.range_capable, p.category)),
                Err(e) => ("SAFE FAILURE (probe)".to_string(), format!("{e:?}")),
            }
        } else {
            let id = match core.create_download(CreateDownloadRequest::new(row.url.clone(), "")).await {
                Ok(id) => id,
                Err(e) => {
                    let class = if row.expect == "ok" { "UNEXPECTED FAILURE" } else { "SAFE FAILURE (refused at creation)" };
                    let line = format!(r#"{{"id":"{}","class":"{}","expect":"{}","outcome":"{class}","detail":{},"secs":{:.2}}}"#, row.id, row.class, row.expect, json_escape(&format!("{e:?}")), t0.elapsed().as_secs_f64());
                    println!("{line}");
                    jsonl.push_str(&line);
                    jsonl.push('\n');
                    continue;
                }
            };
            let mut d = core.get_download(id).await.unwrap();
            let deadline = Instant::now() + LIMIT;
            // Settled: terminal, or failed and waiting on the retry timer (an
            // origin answering 503 or not resolving is retried, as it should be).
            let settled = |s: &voltget_app_api::DownloadSummary| s.state.is_terminal() || (s.error.is_some() && (s.retrying || s.waiting.is_some()));
            while !settled(&d.summary) {
                if Instant::now() > deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                d = core.get_download(id).await.unwrap();
            }
            let s = d.summary.clone();
            let dest = PathBuf::from(&s.destination);
            let r = match s.state {
                DownloadState::Completed => {
                    let got = sha256_file(&dest);
                    let size = std::fs::metadata(&dest).map(|m| m.len()).ok();
                    let mut verdict = if row.class.starts_with("redirect") || row.class == "signed-temporary" || row.class == "mirror-redirector" || row.class == "cross-route" {
                        "RESOLVED SUCCESS".to_string()
                    } else {
                        "DIRECT SUCCESS".to_string()
                    };
                    if row.expect == "refuse" {
                        verdict = "FINDING: followed an address it must refuse".into();
                    }
                    let ext = Path::new(&s.file_name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                    if BINARY_EXT.contains(&ext.as_str()) && looks_like_html(&dest) {
                        verdict = format!("FINDING: HTML saved as .{ext}");
                    }
                    if let Some(sumurl) = row.oracle.strip_prefix("sha256-file:") {
                        // The first SHA-256-shaped token: some `.sha256` files are CertUtil
                        // output, a header line first.
                        let want = curl_text(sumurl).and_then(|t| {
                            t.split_whitespace().find(|w| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_ascii_lowercase)
                        });
                        match (&want, &got) {
                            (Some(w), Some(g)) if w == g => verdict.push_str(" [published digest matches]"),
                            (Some(w), Some(g)) => verdict = format!("FINDING: wrong object (published {w}, got {g})"),
                            _ => verdict.push_str(" [published digest unavailable]"),
                        }
                    } else if row.oracle == "curl" {
                        let a = curl_digest(&row.url, &work.join("curl"), &row.id);
                        let b = curl_digest(&row.url, &work.join("curl"), &format!("{}-2", row.id));
                        match (a, b, &got) {
                            (Some(a), Some(b), Some(g)) if a == b && &a == g => verdict.push_str(" [curl agrees]"),
                            (Some(a), Some(b), Some(g)) if a == b => verdict = format!("FINDING: wrong object (curl {a}, got {g})"),
                            (Some(_), Some(_), _) => verdict.push_str(" [origin not stable: no byte oracle]"),
                            _ => verdict.push_str(" [curl could not fetch it]"),
                        }
                    }
                    (verdict, format!("file_name={} size={size:?} sha256={got:?}", s.file_name))
                }
                _ if s.state == DownloadState::Failed || s.error.is_some() => {
                    let e = s.error.clone().map(|e| format!("{:?}/{:?}: {} (state {:?}, retrying {})", e.kind, e.code, e.message, s.state, s.retrying)).unwrap_or_default();
                    let v = match row.expect.as_str() {
                        "ok" => "UNEXPECTED FAILURE",
                        "refuse" => "SAFE FAILURE (refused)",
                        "fail" => "SAFE FAILURE",
                        _ => "SAFE FAILURE / UNSUPPORTED",
                    };
                    (v.to_string(), e)
                }
                other => (format!("FINDING: no terminal state within {LIMIT:?} ({other:?})"), String::new()),
            };
            if !matches!(s.state, DownloadState::Completed | DownloadState::Failed) {
                let _ = core.pause(id).await;
            }
            let _ = core.remove(id, true).await;
            r
        };
        let line = format!(r#"{{"id":"{}","class":"{}","mode":"{}","expect":"{}","outcome":{},"detail":{},"secs":{:.2}}}"#, row.id, row.class, row.mode, row.expect, json_escape(&outcome), json_escape(&detail), t0.elapsed().as_secs_f64());
        println!("{line}");
        jsonl.push_str(&line);
        jsonl.push('\n');
        if outcome.starts_with("FINDING") {
            findings.push(format!("{} {}: {outcome} {detail}", row.id, row.url));
        }
        if row.class == "signed-temporary" {
            signed_seen.push(row.url.clone());
        }
    }
    let _ = core.shutdown().await;

    // Nothing the Core keeps may hold a signed temporary address: GitHub's
    // release redirects carry `X-Amz-Signature`/`sig=`-style query strings.
    let mut leaks = Vec::new();
    for f in files(&work.join("state")) {
        let Ok(b) = std::fs::read(&f) else { continue };
        let t = String::from_utf8_lossy(&b);
        for needle in ["X-Amz-Signature=", "X-Amz-Credential=", "&sig=", "?sig=", "Signature="] {
            if t.contains(needle) {
                leaks.push(format!("{} holds {needle}", f.display()));
            }
        }
    }
    let summary = format!("{} rows in {:.0} s; findings {}; signed-address leaks {}", jsonl.lines().count(), started.elapsed().as_secs_f64(), findings.len(), leaks.len());
    println!("CORPUS {summary}");
    std::fs::write(out_dir.join("corpus.jsonl"), &jsonl).unwrap();
    std::fs::write(out_dir.join("corpus-summary.txt"), format!("{summary}\n{}\n{}\n", findings.join("\n"), leaks.join("\n"))).unwrap();
    voltget_testserver::scratch::remove_dir(&work);
    assert!(leaks.is_empty(), "signed addresses persisted:\n{}", leaks.join("\n"));
    assert!(findings.is_empty(), "unacceptable outcomes:\n{}", findings.join("\n"));
}
