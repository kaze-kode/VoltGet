// SPDX-License-Identifier: AGPL-3.0-only
//! Fill a scratch VoltGet state directory with many queued downloads, for
//! checking the desktop table with a large library.
//!
//!   cargo run -p voltget-app-api --example qa_seed -- <data-dir> <count>
//!
//! Point the app at the same directory with VOLTGET_DEV_DATA (debug builds
//! only). Nothing is downloaded: every entry is created without starting.
//! Development only; never run against real user data.

use voltget_app_api::batch::BatchRequest;
use voltget_app_api::{CoreConfig, VoltGetCore};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let dir = std::path::PathBuf::from(args.next().expect("data dir"));
    let count: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(1000);
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let core = VoltGetCore::start(CoreConfig::new(dir.join("state"), &downloads)).await.expect("core");
    let names = ["ubuntu", "report", "video", "podcast", "archive", "setup", "dataset", "photos", "backup", "slides"];
    let exts = ["iso", "pdf", "mkv", "mp3", "zip", "exe", "csv", "jpg", "7z", "pptx"];
    let mut made = 0;
    while made < count {
        let n = (count - made).min(1000);
        let text: String = (made..made + n)
            .map(|i| format!("https://downloads.example.invalid/{}/{}-{i}.{}\n", i % 37, names[i % names.len()], exts[i % exts.len()]))
            .collect();
        let r = core
            .create_batch(BatchRequest { text, destination_dir: String::new(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None })
            .await
            .expect("batch");
        made += r.items.len();
    }
    core.shutdown().await.unwrap();
    println!("{made} downloads in {}", dir.display());
}
