// SPDX-License-Identifier: AGPL-3.0-only
//! What a test run really executed, for the gate report.
//!
//! A real-media test that cannot find its helper fails ([`crate::resolve::DevCache::required`]);
//! one that runs records the exact binary it used here, so a report can name
//! the FFmpeg build (version, SHA-256, configuration) behind every pass. A
//! result with no recorded identity is not evidence of real output.
//!
//! Recording is on only when `VOLTGET_EVIDENCE_DIR` names a directory (the
//! gate runner sets it); otherwise these calls do nothing.

use std::io::Write;
use std::path::PathBuf;

use crate::resolve::HelperBinary;

/// The evidence directory, when a gate asked for one.
pub fn dir() -> Option<PathBuf> {
    let d = PathBuf::from(std::env::var_os("VOLTGET_EVIDENCE_DIR")?);
    (d.is_absolute() && d.is_dir()).then_some(d)
}

/// Append one JSON line naming `binary` (and, for FFmpeg, its configure line)
/// to `helpers.jsonl` in the evidence directory.
pub fn record(binary: &HelperBinary, configuration: Option<&str>) {
    let Some(d) = dir() else { return };
    let test_binary = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let line = serde_json::json!({
        "kind": binary.kind.display_name(),
        "version": binary.version,
        "sha256": binary.sha256,
        "path": binary.path.display().to_string(),
        "configuration": configuration,
        "test_binary": test_binary,
    });
    // One record, one write, one writer at a time: tests run in parallel
    // threads, and `writeln!` writes in pieces that other threads' records
    // could land between.
    static ONE_WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let record = format!("{line}\n");
    let _held = ONE_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(d.join("helpers.jsonl")) {
        let _ = f.write_all(record.as_bytes());
    }
}
