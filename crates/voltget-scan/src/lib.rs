// SPDX-License-Identifier: AGPL-3.0-only
//! Post-download malware scanning, through a scanner already on the machine.
//!
//! VoltGet is not an antivirus. It has no signatures and no heuristics and
//! uploads nothing; it asks the scanner Windows already has — Microsoft
//! Defender first — to look at a file VoltGet has finished writing, and
//! reports what that scanner said. Nothing here decides a file is safe:
//! [`Verdict::Clean`] means only "this scanner reported no threat in this
//! scan".
//!
//! The Core sees [`MalwareScanner`] and [`Verdict`] and nothing else. How a
//! scanner is found, which program it runs, its switches, exit codes and
//! output all stop inside its adapter ([`defender`]). A failure is never a
//! clean result, and "no scanner" is its own answer ([`Fault::Unavailable`]),
//! never a pass.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub mod custom;
pub mod defender;
#[cfg(feature = "test-support")]
pub mod testing;

/// A boxed future, so [`MalwareScanner`] stays object-safe.
pub type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Whether a scanner can be used, and what to call it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
    /// The scanner's name as the user knows it ("Microsoft Defender").
    pub name: String,
    pub available: bool,
    /// Why not, in a sentence, when it is not.
    pub problem: Option<String>,
}

/// Why a scan did not produce a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    /// There is no scanner to ask, or it is turned off.
    Unavailable,
    /// The scanner was not allowed to read the file.
    AccessDenied,
    /// The file was not there to scan (and no scanner removed it).
    Missing,
    /// The scanner ran and failed, or could not be started.
    ProcessFailed,
    /// The scanner did not finish in time and was stopped.
    Timeout,
    /// The scanner said something this adapter does not recognise.
    Unknown,
}

/// What one scan found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The scanner reported no threat.
    Clean,
    /// The scanner reported a threat. `removed` when the scanner (or the
    /// system's real-time protection) has already taken the file away.
    Threat { name: Option<String>, removed: bool },
    /// No verdict.
    Failed(Fault),
    /// Stopped by VoltGet: the download was removed, or the app closed.
    Cancelled,
}

/// One scan to run.
#[derive(Debug, Clone)]
pub struct ScanRequest<'a> {
    /// A local file or folder VoltGet has finished writing. Never a URL.
    pub path: &'a Path,
    pub timeout: Duration,
    pub cancel: Arc<AtomicBool>,
}

/// A malware scanner VoltGet can ask.
pub trait MalwareScanner: Send + Sync {
    /// A stable id for logs ("defender").
    fn id(&self) -> &'static str;
    fn availability(&self) -> Availability;
    fn scan<'a>(&'a self, req: ScanRequest<'a>) -> Fut<'a, Verdict>;
    /// After a threat: has the scanner itself (or the system's real-time
    /// protection) since removed or quarantined `path`? Real-time protection
    /// often acts a few seconds after it detects. Only a scanner that can
    /// tell answers yes; a file the user deleted is not "removed" by it.
    fn was_removed<'a>(&'a self, path: &'a Path) -> Fut<'a, bool> {
        let _ = path;
        Box::pin(async { false })
    }
}

/// No scanner on this platform or machine: every scan says so, and none
/// passes.
pub struct NoScanner {
    pub reason: String,
}

impl MalwareScanner for NoScanner {
    fn id(&self) -> &'static str {
        "none"
    }
    fn availability(&self) -> Availability {
        Availability { name: String::new(), available: false, problem: Some(self.reason.clone()) }
    }
    fn scan<'a>(&'a self, _req: ScanRequest<'a>) -> Fut<'a, Verdict> {
        Box::pin(async { Verdict::Failed(Fault::Unavailable) })
    }
}

/// How long a scan of `bytes` may take before it is stopped: two minutes,
/// plus a second for every 8 MiB, up to three hours. A fixed small limit
/// would fail a legitimate scan of a large file; no limit would let a hung
/// scanner hold its slot for ever.
pub fn timeout_for(bytes: u64) -> Duration {
    const BASE: u64 = 120;
    const PER_SECOND: u64 = 8 * 1024 * 1024;
    const MOST: u64 = 3 * 60 * 60;
    Duration::from_secs((BASE + bytes / PER_SECOND).min(MOST))
}

/// A threat name fit to keep and show: the scanner's family name only
/// ("Virus:DOS/EICAR_Test_File"), in the characters such names use, and
/// short. Anything else a scanner prints (paths, machine details) is not
/// kept.
pub fn threat_name(raw: &str) -> Option<String> {
    // Scanner family names have no spaces; anything after the first one is
    // not the name.
    let name: String = raw
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '!' | '.' | '_' | '-' | '#' | '@'))
        .take(96)
        .collect();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timeout_grows_with_the_file_and_is_bounded() {
        assert_eq!(timeout_for(0), Duration::from_secs(120));
        assert_eq!(timeout_for(8 * 1024 * 1024 * 60), Duration::from_secs(180));
        assert!(timeout_for(50 * 1024 * 1024 * 1024) > Duration::from_secs(60 * 60));
        assert_eq!(timeout_for(u64::MAX), Duration::from_secs(3 * 60 * 60));
    }

    #[test]
    fn a_threat_name_keeps_the_name_and_nothing_else() {
        assert_eq!(threat_name(" Virus:DOS/EICAR_Test_File ").as_deref(), Some("Virus:DOS/EICAR_Test_File"));
        assert_eq!(threat_name("HackTool:Win32/Passview!MSR").as_deref(), Some("HackTool:Win32/Passview!MSR"));
        assert_eq!(threat_name(r"Trojan C:\Users\me\secret.exe").as_deref(), Some("Trojan"));
        assert_eq!(threat_name("   "), None);
        assert_eq!(threat_name(&"A".repeat(500)).map(|s| s.len()), Some(96));
    }

    #[tokio::test]
    async fn no_scanner_never_passes_a_file() {
        let s = NoScanner { reason: "none here".into() };
        assert!(!s.availability().available);
        let req = ScanRequest { path: Path::new("C:/x.bin"), timeout: Duration::from_secs(1), cancel: Arc::default() };
        assert_eq!(s.scan(req).await, Verdict::Failed(Fault::Unavailable));
    }
}
