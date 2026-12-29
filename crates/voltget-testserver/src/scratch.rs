// SPDX-License-Identifier: AGPL-3.0-only
//! Cleaning up after a test that wrote to a real directory.
//!
//! Two things get in the way on Windows. A Core that is still finishing a
//! save holds its state file open, and the directory cannot be removed while
//! it does. And a save that was already under way when the test ended writes
//! the state file again *after* the removal, recreating the directory behind
//! us. Both are settled by removing, waiting for the Core to fall quiet, and
//! removing again if anything came back.

use std::path::Path;
use std::time::Duration;

/// Remove a directory a test created, and keep it removed.
///
/// Best effort: a directory that will not go is left rather than the test
/// being failed for it.
pub fn remove_dir(dir: &Path) {
    for _ in 0..20 {
        let _ = std::fs::remove_dir_all(dir);
        std::thread::sleep(Duration::from_millis(25));
        if !dir.exists() {
            return;
        }
    }
}
