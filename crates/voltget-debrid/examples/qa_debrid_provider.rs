// SPDX-License-Identifier: AGPL-3.0-only
//! A stand-in debrid provider, for looking at the app by hand.
//!
//! ```text
//! cargo run -p voltget-debrid --features test-support --example qa_debrid_provider
//! ```
//!
//! It prints the API base URL and the token. Start VoltGet with
//! `VOLTGET_DEV_DEBRID_API` set to that URL (a debug build only), connect the
//! token in Options → Integrations, and the whole flow — the hoster list, a
//! link unrestricted, a magnet fetched remotely, files chosen, bytes landing
//! on disk — works with no account and no Internet.
//!
//! `--slow N` makes the torrent take N polls to become ready, which is the
//! uncached case and the only way to see the Preparing state by hand.
//!
//! `--host <addr>` binds somewhere other than loopback. A running VoltGet
//! binds every socket to a real adapter and so cannot reach 127.0.0.1 at
//! all; pointing this at the machine's own LAN address is the only way to
//! drive the real app. It opens a port on the local network for as long as
//! it runs, which is why it is not the default.

use std::time::Duration;

use voltget_debrid::testing::{payload, MockProvider, MockTorrentSpec};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let slow = args
        .iter()
        .position(|a| a == "--slow")
        .and_then(|i| args.get(i + 1))
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0);

    // Files big enough that a transfer is visible, small enough to be quick.
    let spec = MockTorrentSpec {
        name: "Season 1".into(),
        files: vec![
            ("Season 1/episode 1.bin".into(), payload(3 * 1024 * 1024, 11)),
            ("Season 1/episode 2.bin".into(), payload(5 * 1024 * 1024, 22)),
            ("Season 1/extras/notes.txt".into(), payload(4 * 1024, 33)),
        ],
        polls_before_ready: slow,
        polls_in_metadata: if slow > 0 { 2 } else { 0 },
    };
    let host = args
        .iter()
        .position(|a| a == "--host")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".to_string());

    let mock = MockProvider::with_spec(spec);
    mock.set_link_payload("payload.bin", payload(8 * 1024 * 1024, 44));
    let server = mock.serve_on(&host).await?;

    println!("api base : {}", server.base);
    println!("token    : {}", MockProvider::TOKEN);
    println!("link     : {}", server.hoster_link());
    println!("magnet   : magnet:?xt=urn:btih:{}&dn=Season%201", "0123456789abcdef".repeat(2) + "01234567");
    println!();
    println!("set VOLTGET_DEV_DEBRID_API={}", server.base);
    println!("(uncached torrent: pass --slow 8)");

    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}
