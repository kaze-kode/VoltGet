// SPDX-License-Identifier: AGPL-3.0-only
//! Every raw Win32 call VoltGet makes with a path takes one past the old
//! 260-character `MAX_PATH` (ENG-064). The standard library's file calls
//! already did; these did not, so a deep enough download folder lost its
//! free-space check, its volume (and with it a staging folder on that
//! volume), the no-replace rename used where hard links are not supported,
//! and the hiding and owner-only protection of a staging folder.
#![cfg(windows)]

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use voltget_core::{disk, partial, storage};

struct Deep {
    top: PathBuf,
    dir: PathBuf,
}

impl Drop for Deep {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.top);
    }
}

/// A folder whose own path is past 260 characters.
fn deep(tag: &str) -> Deep {
    let top = std::env::temp_dir().join(format!("voltget-long-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&top);
    let mut dir = top.clone();
    while dir.as_os_str().len() < 280 {
        dir.push("a folder level of some length");
    }
    std::fs::create_dir_all(&dir).unwrap();
    Deep { top, dir }
}

fn len(p: &Path) -> usize {
    p.as_os_str().len()
}

#[test]
fn free_space_is_known_for_a_deep_folder() {
    let d = deep("free");
    assert!(len(&d.dir) > 260);
    let free = disk::free_space(&d.dir);
    assert!(free.is_some_and(|f| f > 0), "{free:?} at {} characters", len(&d.dir));
    // Of the same volume as a short path on it.
    assert!(disk::free_space(&std::env::temp_dir()).is_some());
}

#[test]
fn a_deep_folder_s_volume_is_its_volume_in_the_ordinary_form() {
    let d = deep("volume");
    let short = storage::volume_root(&std::env::temp_dir()).expect("the temp folder's volume");
    assert_eq!(storage::volume_root(&d.dir), Some(short.clone()), "at {} characters", len(&d.dir));
    assert_eq!(storage::volume_root(&d.dir.join("not yet there.bin")), Some(short));
}

#[test]
fn the_no_replace_rename_works_at_any_length() {
    let d = deep("rename");
    let from = d.dir.join("payload.part");
    let to = d.dir.join(format!("{}.bin", "n".repeat(40)));
    std::fs::write(&from, b"every byte").unwrap();
    partial::rename_no_replace(&from, &to).unwrap_or_else(|e| panic!("{e} at {} characters", len(&to)));
    assert_eq!(std::fs::read(&to).unwrap(), b"every byte");
    assert!(!from.exists());
    // And still never replaces.
    std::fs::write(&from, b"other").unwrap();
    let e = partial::rename_no_replace(&from, &to).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&to).unwrap(), b"every byte");
}

#[test]
fn a_deep_staging_folder_is_hidden_and_kept_to_its_owner() {
    let d = deep("staging");
    let staging = d.dir.join(".voltget");
    std::fs::create_dir_all(&staging).unwrap();
    storage::hide(&staging).unwrap_or_else(|e| panic!("hide: {e} at {} characters", len(&staging)));
    const HIDDEN: u32 = 0x2;
    assert!(std::fs::metadata(&staging).unwrap().file_attributes() & HIDDEN != 0);
    storage::restrict_to_owner(&staging).unwrap_or_else(|e| panic!("restrict: {e} at {} characters", len(&staging)));
    // Still usable by its owner.
    std::fs::write(staging.join("1.part"), b"x").unwrap();
}
