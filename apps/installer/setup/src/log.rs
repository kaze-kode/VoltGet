// SPDX-License-Identifier: AGPL-3.0-only
//! Setup's diagnostic log: `%TEMP%\VoltGet-Setup.log`.
//!
//! Operations and outcomes only. An install handles no credential, token or
//! secret, so none can reach it; the user's profile path is written as
//! `%USERPROFILE%` so the log does not carry the account name.

use std::io::Write;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

fn mask(s: &str) -> String {
    match std::env::var("USERPROFILE") {
        Ok(p) if !p.is_empty() => {
            let lower = s.to_lowercase();
            let pl = p.to_lowercase();
            let mut out = String::new();
            let mut i = 0;
            while let Some(at) = lower[i..].find(&pl) {
                out.push_str(&s[i..i + at]);
                out.push_str("%USERPROFILE%");
                i += at + p.len();
            }
            out.push_str(&s[i..]);
            out
        }
        _ => s.to_string(),
    }
}

pub fn line(msg: &str) {
    let _g = LOCK.lock();
    let path = std::env::temp_dir().join("VoltGet-Setup.log");
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{secs} [{}] {}", std::process::id(), mask(msg));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_profile_path_is_masked() {
        let p = std::env::var("USERPROFILE").unwrap();
        let m = super::mask(&format!(r"folder {p}\AppData\Local\Programs\VoltGet"));
        assert!(m.starts_with(r"folder %USERPROFILE%\AppData"), "{m}");
    }
}
