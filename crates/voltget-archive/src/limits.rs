// SPDX-License-Identifier: AGPL-3.0-only
//! What VoltGet will not extract unattended.
//!
//! An archive's listing says how much it will write before anything is
//! written, which is the best opportunity: the checks below are all made
//! against the listing, and a refusal costs nothing.
//!
//! A listing can also say nothing (bzip2) or something untrue (a gzip's size
//! is its own claim), so what is written is held to the same bounds while it
//! is written (`sevenzip`), and the extraction ends at the first one passed.
//!
//! **The numbers, and why they are these numbers.** They are chosen to be
//! invisible to real downloads and decisive against the things that are not
//! real downloads. A 100 GB game in RAR volumes must pass; a 42 KB ZIP that
//! claims to hold 4.5 PB must not.
//!
//! * **64 GiB written.** Above this, VoltGet stops and asks rather than
//!   filling a disk on its own. Large but reachable by hand.
//! * **200 000 files.** Some game and source archives really do hold tens of
//!   thousands; none hold hundreds of thousands, and a file-count bomb holds
//!   millions.
//! * **1000:1 expansion.** Video, audio, photo and game archives sit between
//!   1:1 and 1.1:1; text and logs reach 20:1; a disk image of mostly zeros
//!   can reach the low hundreds. A zip bomb is 10⁶:1 upwards. The threshold
//!   is deliberately far above anything legitimate rather than close to it,
//!   because a false refusal is a support ticket and the bombs are nowhere
//!   near the line. It is only applied above 1 MiB of compressed data, since
//!   a 300-byte archive holding a 1 MB file is a ratio with no meaning.
//! * **Free space, plus 256 MiB.** Windows behaves badly on a full system
//!   volume, so the last quarter-gigabyte is not VoltGet's to spend.
//!
//! **What is not guarded here.** Nesting. A bomb like `42.zip` is dangerous
//! only because each layer contains more archives, and its first layer
//! expands to a few megabytes — under every limit above. VoltGet never
//! extracts an extracted archive, so there is no second layer to reach. That
//! is a property of the design, not a check, which is why it cannot be got
//! around by tuning a number.

use crate::{ArchiveError, ArchiveInfo, ArchiveTask};

/// The bounds an extraction is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_bytes: u64,
    pub max_entries: usize,
    /// Refuse above this many bytes out per byte in.
    pub max_ratio: u64,
    /// Below this much compressed data, the ratio is not meaningful.
    pub ratio_floor: u64,
    /// Space left free on the volume after extraction.
    pub space_margin: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024 * 1024,
            max_entries: 200_000,
            max_ratio: 1000,
            ratio_floor: 1024 * 1024,
            space_margin: 256 * 1024 * 1024,
        }
    }
}

impl Limits {
    /// Check a listing against the bounds, before extraction starts.
    ///
    /// `free` is the space available where the files will land, or `None`
    /// when it could not be read — unknown is not the same as none, and a
    /// failed probe does not refuse the work.
    pub fn check(&self, task: &ArchiveTask, info: &ArchiveInfo, free: Option<u64>) -> Result<(), ArchiveError> {
        let expands_to = info.total_bytes();
        self.bounds(expands_to, info.entries.len(), expands_to, task.compressed_bytes())?;
        if let Some(free) = free {
            let needed = expands_to.saturating_add(self.space_margin);
            if needed > free {
                return Err(ArchiveError::NotEnoughSpace { needed, free });
            }
        }
        Ok(())
    }

    /// The bounds that do not ask the disk, for `bytes` in `found` files,
    /// listed or already written. `unpacked` of them are what the archive's
    /// `compressed` bytes expanded to.
    pub(crate) fn bounds(&self, bytes: u64, found: usize, unpacked: u64, compressed: u64) -> Result<(), ArchiveError> {
        if bytes > self.max_bytes {
            return Err(ArchiveError::TooLarge { expands_to: bytes, limit: self.max_bytes });
        }
        if found > self.max_entries {
            return Err(ArchiveError::TooManyEntries { found, limit: self.max_entries });
        }
        if compressed >= self.ratio_floor {
            let ratio = unpacked / compressed.max(1);
            if ratio > self.max_ratio {
                return Err(ArchiveError::Suspicious { ratio });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArchiveEntry, ArchiveFormat};
    use std::path::PathBuf;

    /// A task whose volumes do not exist, so `compressed_bytes` is 0 and the
    /// ratio check is skipped; the tests that want a ratio write real files.
    fn task() -> ArchiveTask {
        ArchiveTask { format: ArchiveFormat::Zip, volumes: vec![PathBuf::from("nowhere.zip")], stem: "nowhere".into() }
    }

    fn info(count: usize, each: u64) -> ArchiveInfo {
        ArchiveInfo {
            entries: (0..count)
                .map(|i| ArchiveEntry { path: format!("f{i}"), is_dir: false, is_link: false, size: each, encrypted: false })
                .collect(),
            ..ArchiveInfo::default()
        }
    }

    #[test]
    fn an_ordinary_archive_passes_every_bound() {
        let l = Limits::default();
        // 40 files of 100 MB: a normal large download.
        assert_eq!(l.check(&task(), &info(40, 100 * 1024 * 1024), Some(100 * 1024 * 1024 * 1024)), Ok(()));
    }

    #[test]
    fn size_file_count_and_space_each_refuse_on_their_own() {
        let l = Limits::default();
        assert!(matches!(
            l.check(&task(), &info(1, 65 * 1024 * 1024 * 1024), None),
            Err(ArchiveError::TooLarge { .. })
        ));
        assert!(matches!(
            l.check(&task(), &info(200_001, 1), None),
            Err(ArchiveError::TooManyEntries { found: 200_001, .. })
        ));
        // Ten gigabytes to write, one gigabyte free.
        assert!(matches!(
            l.check(&task(), &info(1, 10 * 1024 * 1024 * 1024), Some(1024 * 1024 * 1024)),
            Err(ArchiveError::NotEnoughSpace { .. })
        ));
        // Unknown free space is not a refusal.
        assert_eq!(l.check(&task(), &info(1, 10 * 1024 * 1024 * 1024), None), Ok(()));
    }

    #[test]
    fn a_bomb_is_caught_by_its_ratio_and_a_small_archive_is_not() {
        let dir = std::env::temp_dir().join(format!("voltget-archive-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l = Limits::default();

        // 2 MiB in, claiming 8 GiB out: 4096:1.
        let bomb = dir.join("bomb.zip");
        std::fs::write(&bomb, vec![0u8; 2 * 1024 * 1024]).unwrap();
        let t = ArchiveTask { format: ArchiveFormat::Zip, volumes: vec![bomb], stem: "bomb".into() };
        assert!(matches!(
            l.check(&t, &info(1, 8 * 1024 * 1024 * 1024), None),
            Err(ArchiveError::Suspicious { .. })
        ));

        // The same ratio under the floor means nothing and is allowed: a
        // 300-byte archive of a 1 MB file is an ordinary archive.
        let tiny = dir.join("tiny.zip");
        std::fs::write(&tiny, vec![0u8; 300]).unwrap();
        let t = ArchiveTask { format: ArchiveFormat::Zip, volumes: vec![tiny], stem: "tiny".into() };
        assert_eq!(l.check(&t, &info(1, 1024 * 1024), None), Ok(()));

        // A 100:1 text archive over the floor is well inside the bound.
        let logs = dir.join("logs.zip");
        std::fs::write(&logs, vec![0u8; 8 * 1024 * 1024]).unwrap();
        let t = ArchiveTask { format: ArchiveFormat::Zip, volumes: vec![logs], stem: "logs".into() };
        assert_eq!(l.check(&t, &info(1, 800 * 1024 * 1024), None), Ok(()));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
