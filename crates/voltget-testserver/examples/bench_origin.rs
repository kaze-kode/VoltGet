// SPDX-License-Identifier: AGPL-3.0-only
//! The origin for the black-box download-manager comparison
//! (`test-support/bench/competitive.mjs`): the same files, served the same
//! way, to any download manager on this machine, on a LAN address.
//!
//!   cargo run --release -p voltget-testserver --example bench_origin -- --host <lan ip> [--port 47700]
//!
//! Commands on stdin, one per line, each answered with one JSON line:
//!
//!   start <scenario>   a fresh origin for one run: {"id", "url", "size", "sha256"}
//!   stats <id>         what that origin saw: requests, ranged requests,
//!                      peak concurrent responses, bytes sent
//!   stop <id>          drop it
//!
//! Scenarios (one constraint each, as in the Volt Boost benchmark):
//!
//!   large     256 MiB, 4 MiB/s per connection
//!   latency   64 MiB, 150 ms before each response, 4 MiB/s per connection
//!   capped    128 MiB, 12 MiB/s for the whole origin
//!   cuts      64 MiB, every response cut after 2 MiB
//!   single    32 MiB, no ranges: one stream
//!
//! Development only. Nothing here reaches outside the machine's own network.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::Duration;

use sha2::{Digest, Sha256};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn behaviour(scenario: &str) -> Option<(Behaviour, bytes::Bytes)> {
    let (len, shape): (usize, fn(&mut Behaviour)) = match scenario {
        "large" => (256 * MIB, |b| b.throttle_bps = Some(4 * MIB as u64)),
        "latency" => (64 * MIB, |b| {
            b.throttle_bps = Some(4 * MIB as u64);
            b.response_delay = Some(Duration::from_millis(150));
        }),
        "capped" => (128 * MIB, |b| b.origin_capacity_bps = Some(12 * MIB as u64)),
        "cuts" => (64 * MIB, |b| {
            b.throttle_bps = Some(4 * MIB as u64);
            b.fail_after_bytes = Some(2 * MIB as u64);
        }),
        "single" => (32 * MIB, |b| {
            b.support_ranges = false;
            b.advertise_accept_ranges = false;
            b.throttle_bps = Some(4 * MIB as u64);
        }),
        _ => return None,
    };
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    shape(&mut b);
    Some((b, body))
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let host: IpAddr = arg("--host").expect("--host <lan ip>").parse().expect("an IP address");
    let mut port: u16 = arg("--port").map(|p| p.parse().unwrap()).unwrap_or(47700);
    let mut origins: BTreeMap<u32, TestOrigin> = BTreeMap::new();
    let mut next = 0u32;
    println!("{}", serde_json::json!({ "ready": true }));

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for l in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    while let Some(l) = rx.recv().await {
        let words: Vec<&str> = l.split_whitespace().collect();
        let answer = match words.as_slice() {
            ["start", scenario] => match behaviour(scenario) {
                Some((b, body)) => {
                    port += 1;
                    let o = TestOrigin::start_on(SocketAddr::new(host, port), b).await?;
                    next += 1;
                    let v = serde_json::json!({
                        "id": next,
                        "url": o.file_url(),
                        "size": body.len(),
                        "sha256": hex::encode(Sha256::digest(&body)),
                    });
                    origins.insert(next, o);
                    v
                }
                None => serde_json::json!({ "error": "unknown scenario" }),
            },
            ["stats", id] => match id.parse::<u32>().ok().and_then(|i| origins.get(&i)) {
                Some(o) => {
                    let s = o.stats();
                    serde_json::json!({
                        "requests": s.total_requests.load(Ordering::Relaxed),
                        "ranged": s.ranged_requests.load(Ordering::Relaxed),
                        "peak": s.peak_concurrency(),
                        "sent": s.lives().iter().map(|l| l.sent).sum::<u64>(),
                    })
                }
                None => serde_json::json!({ "error": "no such origin" }),
            },
            ["stop", id] => {
                let gone = id.parse::<u32>().ok().and_then(|i| origins.remove(&i)).is_some();
                serde_json::json!({ "stopped": gone })
            }
            _ => serde_json::json!({ "error": "start <scenario> | stats <id> | stop <id>" }),
        };
        println!("{answer}");
    }
    Ok(())
}
