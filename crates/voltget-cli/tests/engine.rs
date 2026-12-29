// SPDX-License-Identifier: AGPL-3.0-only
//! The engine commands (`interfaces`, `probe`, `get`, `diag`, `bench`) and
//! the uninstaller's `remove-staging`, through the real binary: every way the
//! command line can be wrong is refused with exit 2 before anything runs, an
//! adapter that does not exist is exit 1, and `interfaces --json` is JSON.
//!
//! Hermetic on purpose: nothing here downloads. What a real transfer over
//! this machine's adapters does depends on those adapters, which a test
//! cannot choose — that part stays a manual check (`docs/CLI.md`).

use std::path::Path;
use std::process::Command;

/// Run `voltget` with `args`: exit code, stdout, stderr.
fn voltget(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_voltget-cli"))
        .args(args)
        // Quiet logging, whatever the environment says.
        .env("VOLTGET_LOG", "warn")
        .output()
        .expect("the binary runs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("voltget-cli-engine-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const URL: &str = "http://example.invalid/file.bin";

#[test]
fn nothing_or_help_prints_the_usage_and_is_a_usage_error() {
    for args in [&[][..], &["help"], &["--help"], &["-h"]] {
        let (code, out, err) = voltget(args);
        assert_eq!(code, 2, "{args:?}");
        assert!(out.is_empty(), "usage goes to standard error, not output: {out}");
        assert!(err.contains("USAGE"), "{args:?}: {err}");
        assert!(err.contains("get") && err.contains("--out"), "the engine commands are listed: {err}");
    }
}

#[test]
fn an_unknown_command_is_a_usage_error() {
    let (code, _, err) = voltget(&["frobnicate"]);
    assert_eq!(code, 2);
    assert!(err.contains("unknown command"), "{err}");
}

#[test]
fn every_malformed_engine_command_is_refused_before_anything_runs() {
    let out_file = scratch("malformed").join("never.bin");
    let out = out_file.to_string_lossy().into_owned();
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["probe"], "USAGE"),
        (vec!["get"], "USAGE"),
        (vec!["diag"], "USAGE"),
        (vec!["bench"], "USAGE"),
        (vec!["get", URL], "-o/--out is required"),
        (vec!["diag", URL], "-o/--out is required"),
        (vec!["bench", URL], "-o/--out is required"),
        (vec!["get", URL, "-o"], "--out needs a value"),
        (vec!["get", URL, "-o", &out, "-i"], "--interface needs a value"),
        (vec!["get", URL, "-o", &out, "--sha256"], "--sha256 needs a value"),
        (vec!["get", URL, "-o", &out, "--cookie"], "--cookie needs a value"),
        // A misspelt option is refused, never ignored.
        (vec!["get", URL, "-o", &out, "--sha265", "00"], "unknown option"),
        (vec!["bench", URL, "--output", &out], "unknown option"),
        // Round 97 (C4): what bench would ignore is refused.
        (vec!["bench", URL, "-o", &out, "--json"], "not available for bench"),
        (vec!["bench", URL, "-o", &out, "--report", &out], "not available for bench"),
        (vec!["probe", URL, "--bogus"], "unknown option"),
        (vec!["probe", URL, "-i", "Ethernet"], "unknown option"),
        (vec!["remove-staging"], "USAGE"),
        (vec!["remove-staging", "--data"], "USAGE"),
    ];
    for (args, says) in cases {
        let (code, stdout, err) = voltget(&args);
        assert_eq!(code, 2, "{args:?}: {err}");
        assert!(err.contains(says), "{args:?} should say {says:?}: {err}");
        assert!(stdout.is_empty(), "{args:?} printed {stdout}");
    }
    assert!(!out_file.exists(), "nothing was written");
    let _ = std::fs::remove_dir_all(out_file.parent().unwrap());
}

#[test]
fn an_adapter_that_does_not_exist_is_a_failure_not_a_fallback() {
    let dir = scratch("no-adapter");
    let out = dir.join("never.bin");
    for cmd in ["get", "diag", "bench"] {
        let (code, _, err) = voltget(&[cmd, URL, "-o", &out.to_string_lossy(), "-i", "no adapter is called this"]);
        assert_eq!(code, 1, "{cmd}: {err}");
        assert!(err.contains("no adapter named"), "{cmd}: {err}");
    }
    assert!(!out.exists(), "nothing was written");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A-02: `bench` downloads the same file again and again, and deletes it in
/// between. A file that was there before is not its own: it is refused before
/// anything else is looked at, and left as it is.
#[test]
fn a_bench_never_deletes_a_file_that_was_there_before() {
    let dir = scratch("bench-theirs");
    let out = dir.join("theirs.bin");
    std::fs::write(&out, b"the user's own").unwrap();
    let (code, _, err) = voltget(&["bench", URL, "-o", &out.to_string_lossy(), "-i", "no adapter is called this"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(std::fs::read(&out).unwrap(), b"the user's own");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Round 97 (C1): a bench whose every run failed is a failure (exit 1), not
/// an empty table and success. The same adapter named twice passes the
/// "needs 2 adapters" check; nothing listens on the discard port, so every
/// run is refused at once and nothing is downloaded.
#[test]
fn a_bench_whose_runs_all_failed_exits_1() {
    let (_, list, _) = voltget(&["interfaces", "--json"]);
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    let Some(name) = list
        .as_array()
        .unwrap()
        .iter()
        .find(|a| {
            a.get("has_gateway").and_then(|g| g.as_bool()) == Some(true)
                && a.get("ipv4").and_then(|v| v.as_array()).is_some_and(|v| !v.is_empty())
        })
        .and_then(|a| a.get("name").and_then(|n| n.as_str()).map(str::to_string))
    else {
        eprintln!("no usable adapter on this machine; skipped");
        return;
    };
    let dir = scratch("bench-fail");
    let out = dir.join("never.bin");
    let t0 = std::time::Instant::now();
    let (code, _, err) = voltget(&["bench", "http://127.0.0.1:9/x.bin", "-o", &out.to_string_lossy(), "-i", &name, "-i", &name]);
    if err.contains("is not usable") {
        eprintln!("{name} is not usable here; skipped: {err}");
        return;
    }
    assert_eq!(code, 1, "every run failed, yet: {err}");
    assert!(err.contains("FAILED"), "{err}");
    eprintln!("bench with every run refused took {:?}", t0.elapsed());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn interfaces_as_json_is_a_list_of_adapters() {
    let (code, out, err) = voltget(&["interfaces", "--json"]);
    assert_eq!(code, 0, "{err}");
    let list: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
    let list = list.as_array().expect("a list");
    // Every Windows machine has at least the loopback adapter.
    assert!(!list.is_empty());
    for a in list {
        assert!(a.get("name").is_some_and(|n| n.is_string()), "{a}");
        assert!(a.get("kind").is_some(), "{a}");
    }

    // The table: a header and one row per adapter.
    let (code, table, _) = voltget(&["interfaces"]);
    assert_eq!(code, 0);
    assert!(table.lines().next().is_some_and(|h| h.contains("NAME") && h.contains("USABLE")), "{table}");
    assert_eq!(table.lines().count(), list.len() + 1, "{table}");
}

#[test]
fn remove_staging_on_a_data_folder_with_nothing_recorded_removes_nothing() {
    let dir = scratch("staging");
    std::fs::write(dir.join("keep.txt"), b"the user's").unwrap();
    let (code, out, err) = voltget(&["remove-staging", "--data", &dir.to_string_lossy()]);
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty(), "nothing to report: {out}");
    assert!(Path::new(&dir.join("keep.txt")).is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `voltget-cli ... | head`: the reader goes away first. That ended in a panic ("failed printing to stdout").
#[test]
fn a_reader_that_goes_away_is_no_crash() {
    let dir = scratch("closed-pipe");
    let exe = env!("CARGO_BIN_EXE_voltget-cli");
    let run = |args: &[&str], close_out: bool| {
        let mut c = std::process::Command::new(exe);
        c.args(args).stdin(std::process::Stdio::null());
        let log = dir.join("other.txt");
        let other = std::fs::File::create(&log).unwrap();
        // Closed at once, long before the program has started and can print.
        let pipe = std::process::Stdio::piped();
        if close_out { c.stdout(pipe).stderr(other) } else { c.stderr(pipe).stdout(other) };
        let mut child = c.spawn().unwrap();
        drop((child.stdout.take(), child.stderr.take()));
        (child.wait().unwrap().code(), std::fs::read_to_string(&log).unwrap())
    };
    let (code, err) = run(&["--version"], true);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("panicked"), "{err}");
    let (code, err) = run(&["interfaces"], true);
    assert!(matches!(code, Some(0 | 1)) && !err.contains("panicked"), "{code:?} {err}");
    // The usage, on a closed standard error.
    assert_eq!(run(&["help"], false).0, Some(2));
    let _ = std::fs::remove_dir_all(dir);
}

/// Every command in the usage is written with the name this program runs under, the control commands too.
#[test]
fn a_control_usage_error_names_the_program() {
    let (code, _, err) = voltget(&["limit"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("  voltget-cli add <url|magnet>") && !err.contains("  voltget add"), "{err}");
}
