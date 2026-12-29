// SPDX-License-Identifier: AGPL-3.0-only
//! Deciding what a finished file is.
//!
//! Three questions, in order, and the order is the point:
//!
//! 1. **What does the name claim?** A name with no archive extension is not
//!    an archive, and is not read. This is the false-positive guard: a
//!    download manager that extracts a `.bin` because its first two bytes
//!    happen to be `PK` is worse than one that misses an oddly-named ZIP.
//! 2. **What is its role in a set?** `Season.part1.rar` and `Season.7z.001`
//!    start a set; `Season.part2.rar`, `Season.r00` and `Season.7z.002` are
//!    inside one and must never start an extraction of their own. This is
//!    decided by the name alone, because every RAR volume carries the RAR
//!    signature and the bytes cannot tell you which one is first.
//! 3. **What is it really?** The first volume's leading bytes decide the
//!    format, and can overrule the extension — a `.zip` that is a RAR is
//!    extracted as a RAR, and a `.zip` that is a JPEG is not extracted at
//!    all. The extension proposes; the bytes dispose.
//!
//! [`group`] does all three for a whole job at once, which is what the Core
//! calls: a torrent holding `Game.part1.rar` … `Game.part3.rar` and a
//! `readme.txt` comes back as exactly one task.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::{ArchiveFormat, ArchiveTask};

/// What a file is, by its name alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// Nothing here. Never read, never extracted.
    NotAnArchive,
    /// An archive in one file.
    Archive { format: ArchiveFormat, stem: String },
    /// The first file of a set. The others are found beside it.
    FirstVolume { format: ArchiveFormat, stem: String, scheme: VolumeScheme },
    /// Part of a set, but not the first. Extraction starts from the first
    /// volume or not at all.
    SecondaryVolume { stem: String, scheme: VolumeScheme, index: u32 },
}

/// How a multi-volume set numbers its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VolumeScheme {
    /// `name.7z.001`, `name.zip.001`, `name.tar.001` — a raw split of any
    /// archive, numbered from 001.
    Split,
    /// `name.part1.rar`, `name.part01.rar` — RAR's own numbering.
    RarPart,
    /// `name.rar` then `name.r00`, `name.r01` — RAR's older numbering.
    RarOld,
    /// `name.zip` then `name.z01`, `name.z02` — a spanned ZIP.
    ZipSpan,
}

/// Extensions that make a file worth reading, and what they claim to be.
const EXTENSIONS: &[(&str, ArchiveFormat)] = &[
    (".zip", ArchiveFormat::Zip),
    (".7z", ArchiveFormat::SevenZip),
    (".rar", ArchiveFormat::Rar),
    (".tar", ArchiveFormat::Tar),
    (".tar.gz", ArchiveFormat::Gzip),
    (".tgz", ArchiveFormat::Gzip),
    (".gz", ArchiveFormat::Gzip),
    (".tar.bz2", ArchiveFormat::Bzip2),
    (".tbz2", ArchiveFormat::Bzip2),
    (".tbz", ArchiveFormat::Bzip2),
    (".bz2", ArchiveFormat::Bzip2),
    (".tar.xz", ArchiveFormat::Xz),
    (".txz", ArchiveFormat::Xz),
    (".xz", ArchiveFormat::Xz),
];

/// Leading bytes that settle what a file actually is.
const SIGNATURES: &[(&[u8], ArchiveFormat)] = &[
    (b"7z\xbc\xaf\x27\x1c", ArchiveFormat::SevenZip),
    (b"Rar!\x1a\x07", ArchiveFormat::Rar),
    (b"PK\x03\x04", ArchiveFormat::Zip),
    (b"PK\x05\x06", ArchiveFormat::Zip),
    (b"PK\x07\x08", ArchiveFormat::Zip),
    (b"\x1f\x8b", ArchiveFormat::Gzip),
    (b"BZh", ArchiveFormat::Bzip2),
    (b"\xfd7zXZ\x00", ArchiveFormat::Xz),
];

/// How much of a file [`sniff`] reads: enough for the longest signature and
/// for tar's `ustar` marker at offset 257.
const SNIFF_BYTES: usize = 265;

/// The format a file's own bytes say it is.
///
/// `None` for anything unrecognised, including a file too short to tell.
pub fn sniff(path: &Path) -> Option<ArchiveFormat> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = vec![0u8; SNIFF_BYTES];
    let mut filled = 0;
    while filled < head.len() {
        match f.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    head.truncate(filled);
    sniff_bytes(&head)
}

/// [`sniff`], against bytes already in hand. Split out so it can be tested
/// without a file system.
pub fn sniff_bytes(head: &[u8]) -> Option<ArchiveFormat> {
    if let Some((_, f)) = SIGNATURES.iter().find(|(sig, _)| head.starts_with(sig)) {
        return Some(*f);
    }
    // A tar has no signature at the start; POSIX and GNU both write `ustar`
    // at 257, inside the first entry's header. A pre-POSIX tar has nothing
    // at all to recognise, and is not extracted — see `docs/ARCHIVES.md`.
    if head.len() >= 262 && &head[257..262] == b"ustar" {
        return Some(ArchiveFormat::Tar);
    }
    None
}

/// What a file's name says it is. Reads nothing.
pub fn classify(path: &Path) -> Role {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return Role::NotAnArchive,
    };
    classify_name(name)
}

/// [`classify`], on the file name alone.
///
/// Matching ignores case; the stem keeps the case the file has, because it
/// becomes the name of the folder the user ends up looking at.
pub fn classify_name(name: &str) -> Role {
    // `to_ascii_lowercase` changes no byte's length, so an index found in
    // the lowercase copy is the same index in the original.
    let lower = name.to_ascii_lowercase();
    let keep = |len: usize| name[..len].to_string();

    // `name.7z.001` and friends: a raw split, whose first part carries the
    // whole archive's signature and whose rest are just bytes.
    if let Some((head_len, index)) = split_suffix(&lower) {
        // Only when what is in front of it looks like an archive: a
        // `photos.001` from some other numbering scheme is not one.
        if let Some((stem_len, format)) = extension_of(&lower[..head_len]) {
            return if index == 1 {
                Role::FirstVolume { format, stem: keep(stem_len), scheme: VolumeScheme::Split }
            } else {
                Role::SecondaryVolume { stem: keep(stem_len), scheme: VolumeScheme::Split, index }
            };
        }
        return Role::NotAnArchive;
    }

    // `name.part1.rar` … `name.part12.rar`.
    if let Some(rest) = lower.strip_suffix(".rar") {
        if let Some((stem_len, index)) = rar_part(rest) {
            return if index == 1 {
                Role::FirstVolume { format: ArchiveFormat::Rar, stem: keep(stem_len), scheme: VolumeScheme::RarPart }
            } else {
                Role::SecondaryVolume { stem: keep(stem_len), scheme: VolumeScheme::RarPart, index }
            };
        }
    }

    // `name.r00`, `name.r01` …: the continuation of an older `name.rar`.
    if let Some((stem_len, index)) = numbered_suffix(&lower, 'r') {
        return Role::SecondaryVolume { stem: keep(stem_len), scheme: VolumeScheme::RarOld, index: index + 2 };
    }
    // `name.z01`, `name.z02` …: the earlier pieces of a spanned `name.zip`,
    // which is the unusual one — in a ZIP span the *last* file is the `.zip`.
    if let Some((stem_len, index)) = numbered_suffix(&lower, 'z') {
        return Role::SecondaryVolume { stem: keep(stem_len), scheme: VolumeScheme::ZipSpan, index: index + 1 };
    }

    match extension_of(&lower) {
        Some((stem_len, format)) => Role::Archive { format, stem: keep(stem_len) },
        None => Role::NotAnArchive,
    }
}

/// The length of `head` and the `n` from `head.001`, when the tail is
/// exactly three digits.
fn split_suffix(lower: &str) -> Option<(usize, u32)> {
    let (head, tail) = lower.rsplit_once('.')?;
    if tail.len() != 3 || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = tail.parse().ok()?;
    (n >= 1 && !head.is_empty()).then_some((head.len(), n))
}

/// The stem's length and the `n` from `name.part03`, RAR's numbering.
fn rar_part(rest: &str) -> Option<(usize, u32)> {
    let (stem, part) = rest.rsplit_once(".part")?;
    if part.is_empty() || part.len() > 4 || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = part.parse().ok()?;
    (n >= 1 && !stem.is_empty()).then_some((stem.len(), n))
}

/// The stem's length and the `n` from `name.r07` or `name.z07`: a letter
/// then two digits.
fn numbered_suffix(lower: &str, letter: char) -> Option<(usize, u32)> {
    let (stem, tail) = lower.rsplit_once('.')?;
    let mut chars = tail.chars();
    if chars.next()? != letter {
        return None;
    }
    let digits: String = chars.collect();
    if digits.len() != 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = digits.parse().ok()?;
    (!stem.is_empty()).then_some((stem.len(), n))
}

/// The longest archive extension `lower` ends with, and the length of what
/// is in front of it.
fn extension_of(lower: &str) -> Option<(usize, ArchiveFormat)> {
    EXTENSIONS
        .iter()
        .filter(|(ext, _)| lower.len() > ext.len() && lower.ends_with(*ext))
        .max_by_key(|(ext, _)| ext.len())
        .map(|(ext, format)| (lower.len() - ext.len(), *format))
}

/// Every file on disk that belongs to the same set as `first`, in order.
///
/// A multi-volume set is very often **not** one download: six parts of a RAR
/// are six links, and the job that finishes first knows about exactly one of
/// them. So the set is read from the folder rather than from whoever asked,
/// and it is read again when extraction starts, because a part that had not
/// arrived when the first one finished will have arrived by then.
///
/// `first` itself is always included, so this never returns an empty list for
/// a file that exists.
pub fn siblings(first: &Path) -> Vec<PathBuf> {
    let Some(dir) = first.parent() else { return vec![first.to_path_buf()] };
    let (stem, scheme) = match classify(first) {
        Role::FirstVolume { stem, scheme, .. } => (stem.to_ascii_lowercase(), scheme),
        // Not part of a set: it is the whole archive.
        _ => return vec![first.to_path_buf()],
    };
    let mut found: Vec<(u32, PathBuf)> = vec![(1, first.to_path_buf())];
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![first.to_path_buf()] };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == first {
            continue;
        }
        if let Role::SecondaryVolume { stem: s, scheme: sc, index } = classify(&path) {
            if sc == scheme && s.to_ascii_lowercase() == stem && same_numbering(first, &path) {
                found.push((index, path));
            }
        }
    }
    found.sort();
    found.dedup_by(|a, b| a.0 == b.0);
    found.into_iter().map(|(_, p)| p).collect()
}

/// Whether `path` is a file of the same multi-volume set as `first`.
///
/// By name, not by what is on disk, because the question this answers is
/// "is something else still writing part of this set" — and a part that has
/// not arrived yet is exactly the case that matters. `first` is one of its
/// own set; a file in another folder never is.
pub fn same_set(first: &Path, path: &Path) -> bool {
    if first == path {
        return true;
    }
    if first.parent() != path.parent() {
        return false;
    }
    let (stem, scheme) = match classify(first) {
        Role::FirstVolume { stem, scheme, .. } => (stem.to_ascii_lowercase(), scheme),
        _ => return false,
    };
    match classify(path) {
        Role::SecondaryVolume { stem: s, scheme: sc, .. } => sc == scheme && s.to_ascii_lowercase() == stem && same_numbering(first, path),
        Role::FirstVolume { stem: s, scheme: sc, .. } => sc == scheme && s.to_ascii_lowercase() == stem && same_numbering(first, path),
        _ => false,
    }
}

/// Whether two volume names are numbered alike: the same name, ignoring
/// case, with the last run of digits masked by its width. `x.part1.rar` and
/// `x.part01.rar` are two sets, and so are `x.zip.001` and `x.7z.002`. The
/// set's list is the list deleted after extraction, so a file the user
/// already had must not join it by a name that only looks related (audit
/// run 3).
fn same_numbering(a: &Path, b: &Path) -> bool {
    fn mask(p: &Path) -> Option<String> {
        let name = p.file_name()?.to_str()?.to_ascii_lowercase();
        let bytes = name.as_bytes();
        let end = bytes.iter().rposition(u8::is_ascii_digit)? + 1;
        let start = bytes[..end].iter().rposition(|b| !b.is_ascii_digit()).map_or(0, |i| i + 1);
        Some(format!("{}{}{}", &name[..start], "#".repeat(end - start), &name[end..]))
    }
    mask(a).is_some_and(|m| Some(m) == mask(b))
}

/// The archives in a finished job, as tasks to extract.
///
/// `files` is everything the job produced. A set's other volumes are found
/// beside its first one with [`siblings`], because they are very often not
/// part of the same job.
///
/// Secondary volumes never become tasks. A set whose first volume is absent
/// produces nothing at all: extraction that cannot start is better than one
/// that starts and fails halfway.
pub fn group(files: &[PathBuf]) -> Vec<ArchiveTask> {
    /// One folder, one folded stem, one numbering scheme.
    type SetKey = (PathBuf, String, VolumeScheme);
    /// The stem as its first volume spells it, and the volumes by index.
    type Volumes = (String, Vec<(u32, PathBuf)>);

    // Sets, keyed by the folder and stem they belong to, so two archives of
    // the same name in different folders stay apart.
    // Keyed on the folder and the folded stem, so `GAME.part2.rar` joins
    // `Game.part1.rar`; the stem kept for display is the first volume's own.
    let mut sets: BTreeMap<SetKey, Volumes> = BTreeMap::new();
    let mut singles: Vec<(ArchiveFormat, String, PathBuf)> = Vec::new();

    for path in files {
        let dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
        match classify(path) {
            Role::NotAnArchive => {}
            Role::Archive { format, stem } => singles.push((format, stem, path.clone())),
            Role::FirstVolume { stem, scheme, .. } => {
                let entry = sets.entry((dir, stem.to_ascii_lowercase(), scheme)).or_default();
                entry.0 = stem;
                entry.1.push((1, path.clone()));
            }
            Role::SecondaryVolume { stem, scheme, index } => {
                let entry = sets.entry((dir, stem.to_ascii_lowercase(), scheme)).or_default();
                if entry.0.is_empty() {
                    entry.0 = stem;
                }
                entry.1.push((index, path.clone()));
            }
        }
    }

    // A spanned ZIP and an old-style RAR keep their first volume under a
    // plain extension, so it arrived in `singles`. Move it across.
    for ((dir, stem, scheme), (_, volumes)) in &mut sets {
        let head = match scheme {
            VolumeScheme::RarOld => Some(format!("{stem}.rar")),
            VolumeScheme::ZipSpan => Some(format!("{stem}.zip")),
            _ => None,
        };
        let Some(head) = head else { continue };
        if let Some(i) = singles.iter().position(|(_, _, p)| {
            p.parent().unwrap_or(Path::new("")) == dir
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(&head))
        }) {
            let (_, _, path) = singles.remove(i);
            volumes.push((1, path));
        }
    }

    let mut tasks = Vec::new();
    for (_, (stem, mut volumes)) in sets {
        volumes.sort();
        // No first volume: nothing to open, so nothing is offered. The Core
        // reports the set as incomplete rather than starting an extraction
        // that is certain to fail.
        let Some((1, first)) = volumes.first().cloned() else { continue };
        let Some(format) = sniff(&first) else { continue };
        // The folder is the authority on what the set holds, not the job.
        tasks.push(ArchiveTask { format, volumes: siblings(&first), stem });
    }
    for (claimed, stem, path) in singles {
        // The bytes decide. A `.zip` that is really a RAR is extracted as a
        // RAR; a `.zip` that is really a JPEG is not extracted at all.
        let Some(format) = sniff(&path) else { continue };
        let _ = claimed;
        tasks.push(ArchiveTask { format, volumes: vec![path], stem });
    }
    tasks.sort_by(|a, b| a.volumes.cmp(&b.volumes));
    tasks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_archive_is_recognised_by_its_extension() {
        assert_eq!(
            classify_name("Movie.zip"),
            Role::Archive { format: ArchiveFormat::Zip, stem: "Movie".into() }
        );
        assert_eq!(
            classify_name("Bundle.TAR.GZ"),
            Role::Archive { format: ArchiveFormat::Gzip, stem: "Bundle".into() },
            "the double extension is taken together, and case does not matter"
        );
        assert_eq!(
            classify_name("Bundle.tgz"),
            Role::Archive { format: ArchiveFormat::Gzip, stem: "Bundle".into() }
        );
        assert_eq!(classify_name("Movie.mkv"), Role::NotAnArchive);
        assert_eq!(classify_name("readme.txt"), Role::NotAnArchive);
        assert_eq!(classify_name(".zip"), Role::NotAnArchive, "an extension with no name is not a file we act on");
    }

    #[test]
    fn a_secondary_volume_never_starts_an_extraction() {
        for name in ["Game.part2.rar", "Game.part02.rar", "Game.r00", "Game.7z.002", "Game.zip.017", "Game.z01"] {
            assert!(
                matches!(classify_name(name), Role::SecondaryVolume { .. }),
                "{name} should be a secondary volume"
            );
        }
        for name in ["Game.part1.rar", "Game.part01.rar", "Game.part001.rar", "Game.7z.001", "Game.zip.001"] {
            assert!(
                matches!(classify_name(name), Role::FirstVolume { .. }),
                "{name} should be a first volume"
            );
        }
    }

    #[test]
    fn numbering_that_is_not_a_volume_scheme_is_left_alone() {
        // `.001` after something that is not an archive extension.
        assert_eq!(classify_name("photos.001"), Role::NotAnArchive);
        assert_eq!(classify_name("backup.7z.0001"), Role::NotAnArchive, "four digits is not the scheme");
        // `part` with no number, and a number with no `part`.
        assert_eq!(
            classify_name("Game.part.rar"),
            Role::Archive { format: ArchiveFormat::Rar, stem: "Game.part".into() }
        );
        assert_eq!(classify_name("Game.r0"), Role::NotAnArchive);
        assert_eq!(classify_name("Game.r001"), Role::NotAnArchive);
    }

    #[test]
    fn a_part_that_has_not_arrived_yet_still_belongs_to_the_set() {
        let dir = Path::new(r"C:\dl");
        let first = dir.join("Game.part1.rar");
        for name in ["Game.part2.rar", "Game.part6.rar", "GAME.part3.rar"] {
            assert!(same_set(&first, &dir.join(name)), "{name}");
        }
        assert!(same_set(&first, &first), "a set contains its own first volume");
        // Another set, another folder, another scheme, and something else
        // entirely.
        assert!(!same_set(&first, &dir.join("Other.part2.rar")));
        assert!(!same_set(&first, &Path::new(r"C:\elsewhere").join("Game.part2.rar")));
        assert!(!same_set(&first, &dir.join("Game.7z.002")));
        assert!(!same_set(&first, &dir.join("readme.nfo")));
        // A plain archive is a set of one and nothing else joins it.
        assert!(!same_set(&dir.join("Movie.zip"), &dir.join("Movie.z01")));
    }

    #[test]
    fn the_bytes_decide_the_format() {
        assert_eq!(sniff_bytes(b"PK\x03\x04rest"), Some(ArchiveFormat::Zip));
        assert_eq!(sniff_bytes(b"7z\xbc\xaf\x27\x1c\x00"), Some(ArchiveFormat::SevenZip));
        assert_eq!(sniff_bytes(b"Rar!\x1a\x07\x01\x00"), Some(ArchiveFormat::Rar));
        assert_eq!(sniff_bytes(b"\x1f\x8b\x08"), Some(ArchiveFormat::Gzip));
        assert_eq!(sniff_bytes(b"BZh9"), Some(ArchiveFormat::Bzip2));
        assert_eq!(sniff_bytes(b"\xfd7zXZ\x00\x00"), Some(ArchiveFormat::Xz));
        assert_eq!(sniff_bytes(b"\xff\xd8\xff\xe0 a jpeg"), None);
        assert_eq!(sniff_bytes(b"PK"), None, "too short to be sure");

        let mut tar = vec![0u8; 512];
        tar[257..262].copy_from_slice(b"ustar");
        assert_eq!(sniff_bytes(&tar), Some(ArchiveFormat::Tar));
    }

    // Audit run 3 (RC2 c374b0d0): lead voltget-archive:detect:siblings/name-only-set-membership-drives-delete-after-extract. Written to fail on RC2 and pass once fixed.
    #[test]
    fn a_downloaded_first_part_never_claims_the_users_own_set() {
        let d = std::env::temp_dir().join(format!("voltget-detect-sets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for n in ["Backup.part01.rar", "Backup.part02.rar", "Backup.part03.rar", "Backup.7z.002"] {
            std::fs::write(d.join(n), b"the user's own file").unwrap();
        }
        let rar = d.join("Backup.part1.rar");
        std::fs::write(&rar, b"Rar!\x1a\x07\x00").unwrap();
        let zip = d.join("Backup.zip.001");
        std::fs::write(&zip, b"PK\x03\x04").unwrap();
        let (r, z) = (siblings(&rar), siblings(&zip));
        let _ = std::fs::remove_dir_all(&d);
        // These lists become the delete-after-extract list.
        assert_eq!(r, vec![rar], "part1 takes the parts of the user's part01 set");
        assert_eq!(z, vec![zip], "a .zip.001 takes a .7z.002");
    }
}
