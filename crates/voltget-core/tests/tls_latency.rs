// SPDX-License-Identifier: AGPL-3.0-only
//! What the Windows certificate checks (ENG-051) cost on real origins: time
//! to the first response byte of a fresh connection, webpki alone against
//! webpki + Windows, alternating, on public download hosts.
//!
//! Live and opt-in: `VOLTGET_LIVE_TLS=<output .tsv>` (and optionally
//! `VOLTGET_LIVE_ADAPTER`, `VOLTGET_TLS_ROUNDS`). "Cold" is each origin's
//! first connection in this process (the verifier has no kept answer;
//! Windows' own URL cache is the machine's and is not cleared). "Warm" is
//! every later one.
#![cfg(feature = "test-trust-roots")]

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::net::context::LocalDestinations;
use voltget_core::net::InterfaceClient;

const ORIGINS: &[&str] = &[
    "https://speed.cloudflare.com/__down?bytes=1",
    "https://download.mozilla.org/?product=firefox-latest&os=win64&lang=en-US",
    "https://www.7-zip.org/a/7z2408-x64.exe",
    "https://github.com/git-for-windows/git/releases",
    "https://dl.google.com/chrome/install/latest/chrome_installer.exe",
    "https://releases.ubuntu.com/",
    "https://cdn.kernel.org/pub/linux/kernel/",
    "https://www.python.org/ftp/python/",
    "https://nodejs.org/dist/",
    "https://download.visualstudio.microsoft.com/",
    "https://www.videolan.org/vlc/",
    "https://download.documentfoundation.org/libreoffice/stable/",
];

async fn first_byte(c: &InterfaceClient, url: &str) -> Result<Duration, String> {
    let mut req = http::Request::get(url).header(http::header::RANGE, "bytes=0-0").body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    req.extensions_mut().insert(LocalDestinations::Deny);
    let t0 = Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(30), c.send(req)).await.map_err(|_| "timeout".to_string())?.map_err(|e| e.to_string())?;
    let took = t0.elapsed();
    drop(r);
    Ok(took)
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((p / 100.0) * (v.len() - 1) as f64).round() as usize;
    v[i.min(v.len() - 1)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "live: VOLTGET_LIVE_TLS=<out.tsv>"]
async fn windows_certificate_checks_cost_on_real_origins() {
    let Ok(out) = std::env::var("VOLTGET_LIVE_TLS") else { return };
    let rounds: usize = std::env::var("VOLTGET_TLS_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let adapters = voltget_core::interfaces::enumerate().expect("adapters");
    let wanted = std::env::var("VOLTGET_LIVE_ADAPTER").ok();
    let adapter = Arc::new(
        adapters
            .into_iter()
            .filter(|a| a.is_usable() && a.has_gateway)
            .find(|a| wanted.as_deref().is_none_or(|w| a.name.eq_ignore_ascii_case(w)))
            .expect("a usable adapter"),
    );
    let checked = voltget_core::net::tls::client_config().unwrap();
    let plain = voltget_core::net::tls::client_config_webpki_only().unwrap();
    let client = |tls: &Arc<rustls::ClientConfig>| InterfaceClient::new(adapter.clone(), tls.clone(), Default::default(), Arc::new(AtomicU64::new(0)));

    // (origin, arm, round, ms or error); round 0 is the cold one.
    let mut rows: Vec<(String, &str, usize, Result<f64, String>)> = Vec::new();
    for (i, origin) in ORIGINS.iter().enumerate() {
        // The name resolved once first, so neither arm pays for DNS.
        let _ = first_byte(&client(&plain), origin).await;
        for round in 0..=rounds {
            // Alternate which arm goes first, origin by origin and round by round.
            let order: [(&str, &Arc<rustls::ClientConfig>); 2] = if (i + round) % 2 == 0 { [("webpki", &plain), ("windows", &checked)] } else { [("windows", &checked), ("webpki", &plain)] };
            for (arm, tls) in order {
                let r = first_byte(&client(tls), origin).await.map(|d| d.as_secs_f64() * 1000.0);
                rows.push((origin.to_string(), arm, round, r));
            }
        }
    }
    let mut tsv = String::from("origin\tarm\tround\tfirst_byte_ms\terror\n");
    for (o, arm, round, r) in &rows {
        match r {
            Ok(ms) => tsv.push_str(&format!("{o}\t{arm}\t{round}\t{ms:.1}\t\n")),
            Err(e) => tsv.push_str(&format!("{o}\t{arm}\t{round}\t\t{}\n", e.replace('\t', " "))),
        }
    }
    let stat = |arm: &str, cold: bool| {
        let mut v: Vec<f64> = rows.iter().filter(|r| r.1 == arm && (r.2 == 0) == cold).filter_map(|r| r.3.clone().ok()).collect();
        let n = v.len();
        (n, pct(&mut v, 50.0), pct(&mut v, 95.0), pct(&mut v, 99.0), v.last().copied().unwrap_or(f64::NAN))
    };
    let mut summary = String::new();
    for cold in [true, false] {
        for arm in ["webpki", "windows"] {
            let (n, p50, p95, p99, max) = stat(arm, cold);
            summary.push_str(&format!("{} {arm}: n={n} p50={p50:.1} p95={p95:.1} p99={p99:.1} max={max:.1} ms\n", if cold { "cold" } else { "warm" }));
        }
    }
    let (_, _, w95, _, _) = stat("webpki", false);
    let (_, _, c95, _, _) = stat("windows", false);
    let (_, _, cw95, cw99, cwmax) = stat("webpki", true);
    let (_, _, cc95, cc99, ccmax) = stat("windows", true);
    summary.push_str(&format!(
        "p95 regression: warm {:+.1} ms, cold {:+.1} ms; cold p99 {:+.1} ms; worst cold {:+.1} ms; Windows checks {:?} (started, not in time)\n",
        c95 - w95,
        cc95 - cw95,
        cc99 - cw99,
        ccmax - cwmax,
        voltget_core::net::certs::counters()
    ));
    let errors = rows.iter().filter(|r| r.3.is_err()).count();
    summary.push_str(&format!("errors: {errors} of {}\n", rows.len()));
    std::fs::write(&out, tsv).unwrap();
    std::fs::write(format!("{out}.summary.txt"), &summary).unwrap();
    println!("{summary}");
}
