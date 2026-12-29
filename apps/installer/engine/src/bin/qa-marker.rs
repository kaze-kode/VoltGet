// SPDX-License-Identifier: AGPL-3.0-only
//! QA only, never shipped: installed in place of VoltGet.exe by
//! qa/native-e2e.ps1, it writes `launched.txt` beside itself saying whether
//! it was started elevated, so "Launch VoltGet runs as the user, never
//! elevated" is checked by the process that was actually launched.

fn main() {
    let elevated = voltget_installer::sys::shell::is_elevated();
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        let _ = std::fs::write(dir.join("launched.txt"), format!("elevated={elevated}\n"));
    }
}
