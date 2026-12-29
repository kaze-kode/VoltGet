// SPDX-License-Identifier: AGPL-3.0-only
//! What an archive is allowed to write, checked before anything is written.
//!
//! The rules are [`voltget_core::paths`] — the same ones a torrent's file
//! list goes through. What is specific to archives is *why* they have to be
//! applied here rather than left to the engine, and the answer is that 7-Zip
//! does not refuse a hostile entry, it rewrites it:
//!
//! | in the archive            | what 7-Zip writes      |
//! |---------------------------|------------------------|
//! | `..\..\escaped.txt`       | `escaped.txt`          |
//! | `C:\Windows\Temp\abs.txt` | `C_\Windows\Temp\abs.txt` |
//! | `\etc\passwd`             | `etc\passwd`           |
//! | `evil<U+202E>gpj.exe`     | `evil<U+202E>gpj.exe`  |
//!
//! Three of those are contained, and all four are silent: the file on disk is
//! not the file the archive named, and nothing says so. The last one is not
//! even contained in the sense that matters — the override is written
//! through intact, so Explorer, VoltGet and every file dialog show the user
//! `evilexe.jpg`.
//!
//! So VoltGet reads the listing first and refuses the archive whole if any
//! entry is one of these. Refusing rather than skipping is deliberate, and is
//! the same choice the torrent code makes: a file silently missing from an
//! extraction is a bug report; a file silently written somewhere else, or
//! under a name that reads as something else, is an incident.
//!
//! A link entry — a symlink, a reparse point, a hard link — is refused
//! for a different reason. Every other entry is inert once written; a link
//! still points somewhere, and 7-Zip *will* create it. This was tried: a
//! `.tar` holding a symlink to `C:/Windows/System32` produced a live reparse
//! point inside the output folder, and a `.tar` holding a hard link produced
//! a second name over bytes the extraction never wrote.
//!
//! The two are not defended the same way, because the engine does not treat
//! them the same way. Extraction passes `-snl-`, so a symlink needs both the
//! refusal and the switch to fail. Hard links have no working equivalent:
//! `-snh-` is accepted on the command line and changes nothing, which was
//! measured rather than assumed. 7-Zip 22.01 does refuse a link target that
//! leaves the tree on its own initiative — `Dangerous link path was
//! ignored` — but that is its choice and not a contract, so VoltGet does
//! not lean on it. [`verify_contained`] counts names afterwards instead.

use voltget_core::paths::{self, PathRefusal};

use crate::{ArchiveError, ArchiveInfo};

/// Check every entry. The archive is usable only if all of them are.
///
/// Returns the vetted components of each non-directory entry, in order, so a
/// caller that wants to know what will land does not have to split the paths
/// a second time with slightly different rules.
pub fn vet(info: &ArchiveInfo) -> Result<Vec<Vec<String>>, ArchiveError> {
    let mut out = Vec::with_capacity(info.entries.len());
    for entry in &info.entries {
        if entry.is_link {
            return Err(ArchiveError::UnsafeEntry(PathRefusal::Link.to_string()));
        }
        let components = paths::vet_entry(&entry.path).map_err(|r| ArchiveError::UnsafeEntry(r.to_string()))?;
        if !entry.is_dir {
            out.push(components);
        }
    }
    Ok(out)
}

/// Check what actually landed: every file under `root` is under `root`.
///
/// The second half of the guarantee. [`vet`] decides what may be written and
/// runs before the engine; this runs after it, and would catch an engine that
/// wrote somewhere the listing never mentioned. Following a reparse point out
/// of the tree is the case it is really for, so the walk does not follow
/// them — it reports one instead.
pub fn verify_contained(root: &std::path::Path) -> Result<(), ArchiveError> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            // A folder that cannot be read cannot be checked, and an
            // unverifiable extraction is not a successful one.
            Err(e) => return Err(ArchiveError::Engine(e.to_string())),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !paths::is_contained(root, &path) {
                return Err(ArchiveError::UnsafeEntry(PathRefusal::Traversal.to_string()));
            }
            // `symlink_metadata` describes the link itself, so a reparse
            // point is seen rather than silently followed to its target.
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => return Err(ArchiveError::Engine(e.to_string())),
            };
            if meta.file_type().is_symlink() {
                return Err(ArchiveError::UnsafeEntry(PathRefusal::Link.to_string()));
            }
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            // A file an extraction wrote has exactly one name. A second one
            // means a hard link, which `vet` refuses from the listing —
            // this is the other half, because unlike a symlink there is no
            // engine switch that would also have to fail. A count that
            // cannot be taken is left alone: it is not evidence of anything.
            if voltget_core::disk::link_count(&path).is_some_and(|names| names > 1) {
                return Err(ArchiveError::UnsafeEntry(PathRefusal::Link.to_string()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ArchiveEntry;

    fn entry(path: &str) -> ArchiveEntry {
        ArchiveEntry { path: path.into(), is_dir: false, is_link: false, size: 1, encrypted: false }
    }

    fn info(entries: Vec<ArchiveEntry>) -> ArchiveInfo {
        ArchiveInfo { entries, ..ArchiveInfo::default() }
    }

    #[test]
    fn an_ordinary_archive_passes() {
        let i = info(vec![
            entry("readme.txt"),
            entry(r"Season 1\ep 01.mkv"),
            entry("مجلد/ملف.txt"),
            entry("日本語/ファイル.txt"),
            entry("with space/a b c.txt"),
        ]);
        let vetted = vet(&i).expect("safe");
        assert_eq!(vetted.len(), 5);
        assert_eq!(vetted[1], vec!["Season 1".to_string(), "ep 01.mkv".to_string()]);
    }

    #[test]
    fn the_four_things_seven_zip_would_have_rewritten_are_refused() {
        for path in [r"..\..\escaped.txt", "../../escaped.txt", r"C:\Windows\Temp\abs.txt", r"\etc\passwd"] {
            let e = vet(&info(vec![entry("ok.txt"), entry(path)])).unwrap_err();
            assert!(matches!(e, ArchiveError::UnsafeEntry(_)), "{path} should be refused, got {e:?}");
        }
        let deceptive = format!("evil{}gpj.exe", '\u{202e}');
        assert!(matches!(vet(&info(vec![entry(&deceptive)])), Err(ArchiveError::UnsafeEntry(_))));
    }

    #[test]
    fn a_link_entry_is_refused_whatever_it_points_at() {
        let mut link = entry("harmless-looking");
        link.is_link = true;
        let e = vet(&info(vec![entry("real.txt"), link])).unwrap_err();
        assert_eq!(e, ArchiveError::UnsafeEntry("it contains a link rather than a file".into()));
    }

    #[test]
    fn one_bad_entry_refuses_the_whole_archive() {
        // Not "extract the good ones and skip that": the user would get a
        // folder that is missing a file and be told nothing.
        let i = info(vec![entry("a.txt"), entry("b.txt"), entry(r"..\c.txt"), entry("d.txt")]);
        assert!(vet(&i).is_err());
    }

    #[test]
    fn a_second_name_for_the_same_bytes_fails_verification() {
        // The other half of the hard-link defence, checked against a real
        // one rather than a description: `vet` never saw this listing, so
        // only the count of names on disk can catch it.
        let root = std::env::temp_dir().join(format!("voltget-archive-hard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("real.txt"), b"payload").unwrap();
        assert_eq!(verify_contained(&root), Ok(()), "one name each is fine");

        let made = std::fs::hard_link(root.join("real.txt"), root.join("copy.txt")).is_ok();
        if made {
            assert_eq!(
                verify_contained(&root),
                Err(ArchiveError::UnsafeEntry(PathRefusal::Link.to_string())),
                "two names over one set of bytes is refused"
            );
        } else {
            // Some filesystems will not make one. Nothing to assert then.
            eprintln!("skipped: this filesystem would not create a hard link");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_of_ordinary_files_verifies() {
        let root = std::env::temp_dir().join(format!("voltget-archive-vet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("sub").join("b.txt"), b"b").unwrap();
        assert_eq!(verify_contained(&root), Ok(()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
