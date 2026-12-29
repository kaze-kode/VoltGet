// SPDX-License-Identifier: AGPL-3.0-only
//! A yt-dlp stand-in for tests only (built with `test-support`), for
//! ENG-083's playlist listing: a real process the Core starts through its
//! approved-helper check and its confinement, as it would yt-dlp.
//!
//! `--ignore-config --version` prints [`VERSION`]. Any other run writes its
//! arguments, one per line, to `args.txt` beside the executable, and the
//! proxy variables of its environment (`name=value`) to `env.txt`. It prints
//! `listing.json` from there when the page (the last argument) names a
//! playlist (`list=`), else a single video's answer: `video.json` from there
//! when it exists, else a plain one. A run asked to download a format (`-f`)
//! writes `download-args.txt` and `download-env.txt` instead, and no file.

use std::io::Write;

const VERSION: &str = "2099.01.01-fake";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["--ignore-config", "--version"] {
        println!("{VERSION}");
        return;
    }
    let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) else {
        std::process::exit(70);
    };
    let run = if args.iter().any(|a| a == "-f") { "download-" } else { "" };
    let proxies: Vec<String> = std::env::vars().filter(|(k, _)| k.to_ascii_lowercase().ends_with("_proxy")).map(|(k, v)| format!("{k}={v}")).collect();
    // The arguments last: a test waits for them.
    if std::fs::write(dir.join(format!("{run}env.txt")), proxies.join("\n")).is_err() || std::fs::write(dir.join(format!("{run}args.txt")), args.join("\n")).is_err() {
        std::process::exit(71);
    }
    if !run.is_empty() {
        return;
    }
    let page = args.last().map(String::as_str).unwrap_or("");
    let out = if page.contains("list=") {
        std::fs::read(dir.join("listing.json")).unwrap_or_default()
    } else {
        std::fs::read(dir.join("video.json"))
            .unwrap_or_else(|_| br#"{"_type":"video","id":"one","title":"One video","webpage_url":"https://videos.example/watch?v=one"}"#.to_vec())
    };
    let _ = std::io::stdout().write_all(&out);
}
