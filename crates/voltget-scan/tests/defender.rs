// SPDX-License-Identifier: AGPL-3.0-only
//! The real Microsoft Defender, on harmless files VoltGet writes itself.
//! Skipped (with a note) on a machine where Defender is not available.
//! No malware, and no test file for one: detection is covered by the
//! parser's tests and by the Core's tests with a scripted scanner.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_scan::defender::Defender;
use voltget_scan::{Fault, MalwareScanner, ScanRequest, Verdict};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-scan-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn defender(dir: &Dir) -> Option<Defender> {
    let d = Defender::discover(dir.0.join("runner"));
    let a = d.availability();
    if !a.available {
        eprintln!("skipped: {} is not available here ({:?})", a.name, a.problem);
        return None;
    }
    Some(d)
}

fn req(path: &std::path::Path, timeout: Duration, cancel: Arc<AtomicBool>) -> ScanRequest<'_> {
    ScanRequest { path, timeout, cancel }
}

#[tokio::test]
async fn clean_files_with_awkward_names_scan_clean() {
    let dir = scratch("clean");
    let Some(d) = defender(&dir) else { return };
    for name in ["plain.txt", "a b (1) & c's.bin", "ملف عربي.txt", "Zoë – ünïcode.dat", "-Scan -File x.txt"] {
        let p = dir.0.join("files").join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("harmless VoltGet test file {name}")).unwrap();
        let v = d.scan(req(&p, Duration::from_secs(120), Arc::default())).await;
        assert_eq!(v, Verdict::Clean, "{name}");
    }
    // A folder is scanned whole, as a multi-file torrent is.
    let v = d.scan(req(&dir.0.join("files"), Duration::from_secs(120), Arc::default())).await;
    assert_eq!(v, Verdict::Clean);
    // Defender's own log went to the runner's private folder, not %TEMP%.
    assert!(dir.0.join("runner").exists());
}

#[tokio::test]
async fn a_missing_file_is_missing_not_clean() {
    let dir = scratch("missing");
    let Some(d) = defender(&dir) else { return };
    let v = d.scan(req(&dir.0.join("not here.bin"), Duration::from_secs(60), Arc::default())).await;
    assert_eq!(v, Verdict::Failed(Fault::Missing));
}

#[tokio::test]
async fn cancel_and_timeout_are_never_clean() {
    let dir = scratch("stop");
    let Some(d) = defender(&dir) else { return };
    let p = dir.0.join("file.bin");
    std::fs::write(&p, vec![7u8; 1024 * 1024]).unwrap();
    let cancel = Arc::new(AtomicBool::new(true));
    assert_eq!(d.scan(req(&p, Duration::from_secs(60), cancel.clone())).await, Verdict::Cancelled);
    cancel.store(false, Ordering::SeqCst);
    let v = d.scan(req(&p, Duration::from_millis(1), cancel)).await;
    assert!(matches!(v, Verdict::Failed(Fault::Timeout)), "{v:?}");
}
