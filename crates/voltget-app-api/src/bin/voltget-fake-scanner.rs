// SPDX-License-Identifier: AGPL-3.0-only
//! A command-line antivirus scanner for tests only (built with
//! `test-support`), for ENG-077's custom scanner: a real process the Core
//! starts as it would a vendor's, answering by exit code.
//!
//! Run as `voltget-fake-scanner /scan --file=<path>`. What the file holds
//! picks the answer: `FAKE-THREAT` exits 3 (the test's "threat" code),
//! `FAKE-REMOVE` deletes the file and exits 3, `FAKE-ODD` exits 9 (a code
//! the test did not list), `FAKE-HANG` never answers; anything else exits
//! 0. It refuses to scan (exit 64-67) when the arguments or the environment
//! are not what the confined runner promises.

use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("/scan") || args.len() != 2 {
        // The path must arrive as one argument, whatever it contains.
        exit(64);
    }
    let Some(path) = args[1].strip_prefix("--file=") else { exit(64) };
    // A cleared environment, with the system folders put back (Windows), or
    // with the runner's own folder as the home (elsewhere).
    if std::env::var_os("USERPROFILE").is_some() || std::env::var_os("PATH").is_some() || std::env::var_os("USER").is_some() {
        exit(65);
    }
    if cfg!(windows) && std::env::var_os("SystemRoot").is_none() {
        exit(66);
    }
    if cfg!(target_os = "linux") && std::env::var_os("HOME") != std::env::var_os("TMPDIR") {
        exit(66);
    }
    let Ok(body) = std::fs::read(path) else { exit(67) };
    let has = |needle: &[u8]| body.windows(needle.len()).any(|w| w == needle);
    if has(b"FAKE-HANG") {
        std::thread::sleep(std::time::Duration::from_secs(600));
    }
    if has(b"FAKE-REMOVE") {
        let _ = std::fs::remove_file(path);
        exit(3);
    }
    if has(b"FAKE-THREAT") {
        println!("{path}: infected");
        exit(3);
    }
    if has(b"FAKE-ODD") {
        exit(9);
    }
    println!("{path}: ok");
}
