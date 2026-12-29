// SPDX-License-Identifier: AGPL-3.0-only
//! A few realistically named, range-capable, throttled downloads on
//! loopback, for looking at the desktop UI with live transfers.
//!
//!   cargo run -p voltget-testserver --example qa_origin
//!
//! Prints one URL per line and serves until killed. Development only.

use voltget_testserver::{Behaviour, TestOrigin};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    const MIB: usize = 1024 * 1024;
    let files: &[(&str, usize, u64, u16)] = &[
        ("ubuntu-24.04.2-desktop-amd64.iso", 96 * MIB, 3 * MIB as u64, 47301),
        ("Quarterly report 2026.pdf", 3 * MIB, 256 * 1024, 47302),
        ("holiday-video-4k.mkv", 64 * MIB, 2 * MIB as u64, 47303),
        ("podcast-episode-212.mp3", 24 * MIB, 512 * 1024, 47304),
        ("source-archive.tar.gz", 48 * MIB, MIB as u64, 47305),
        ("VoltGetSetup-test.exe", 16 * MIB, 768 * 1024, 47306),
        // For layouts: a name far longer than any window is wide.
        (
            "Annual-Engineering-All-Hands-Recording-2026-Session-Three-Final-Edited-Version-With-Captions.mp4",
            32 * MIB,
            MIB as u64,
            47307,
        ),
    ];
    let mut keep = Vec::new();
    for (name, size, bps, port) in files {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(*size));
        b.throttle_bps = Some(*bps);
        b.content_disposition = Some(format!("attachment; filename=\"{name}\""));
        let origin = TestOrigin::start_on(format!("0.0.0.0:{port}").parse().unwrap(), b).await?;
        println!("{}", origin.file_url());
        keep.push(origin);
    }
    std::future::pending::<()>().await;
    Ok(())
}
