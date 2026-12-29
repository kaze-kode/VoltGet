// SPDX-License-Identifier: AGPL-3.0-only
//! Where files named by somebody else are allowed to land.
//!
//! A torrent's file list, an archive's entry list and a provider's file names
//! all come from whoever made them, which is to say from nobody VoltGet
//! trusts. A path may try to leave the folder the user chose (`..`), name an
//! absolute location (`C:\Windows\System32`, `/etc`), name a Windows device
//! (`CON`, `LPT1`), carry characters Windows cannot store at all, or read as
//! a different name than it is. None of that is written to disk: a container
//! holding such a path is refused whole, before a byte is written, rather
//! than quietly renamed into something that looked close enough.
//!
//! Refusing the container rather than dropping the offending entry is
//! deliberate. A file silently missing from a download is a bug report; a
//! file silently written somewhere else is an incident. It matters most for
//! archives, because 7-Zip *does* quietly rewrite such paths — `..\..\x`
//! becomes `x`, `C:\Windows\x` becomes `C_\Windows\x` — so what lands on
//! disk is not what the archive said, and nothing reports the difference.
//!
//! This lives in the engine crate because three callers need exactly the same
//! answer, and a second copy of the rules would be a second copy to keep
//! correct.

/// Why a path from an untrusted source cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathRefusal {
    /// No components at all.
    Empty,
    /// `C:\…`, `\\server\share`, `/etc/…`: a location, not a relative path.
    Absolute,
    /// A `..` or `.` component: it would leave, or blur, the destination.
    Traversal,
    /// A character Windows cannot store in a name.
    InvalidCharacter(char),
    /// `CON`, `NUL`, `COM1`… — a device, whatever the extension.
    ReservedName(String),
    /// Ends in a space or a dot: Windows silently trims those, so two
    /// different torrent entries could become the same file.
    TrailingSpaceOrDot,
    /// One component, or the whole path, longer than Windows accepts.
    TooLong,
    /// A symlink, reparse point or hard link entry: VoltGet writes files only.
    /// A link is the one entry that can point outside the destination after
    /// it has been written, so it is never created.
    Link,
}

impl std::fmt::Display for PathRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("a file in it has no name"),
            Self::Absolute => f.write_str("a file in it names an absolute location"),
            Self::Traversal => f.write_str("a file in it would be written outside the destination folder"),
            Self::InvalidCharacter(c) => write!(f, "a file in it contains {c:?}, which cannot be part of a file name"),
            Self::ReservedName(n) => write!(f, "a file in it is called {n}, which Windows reserves for a device"),
            Self::TrailingSpaceOrDot => f.write_str("a file in it ends in a space or a dot"),
            Self::TooLong => f.write_str("a file in it has a name that is too long"),
            Self::Link => f.write_str("it contains a link rather than a file"),
        }
    }
}

/// The longest single name Windows accepts, and a whole-path bound that keeps
/// the joined destination inside the API limit with room for the user's folder.
const MAX_COMPONENT: usize = 255;
const MAX_PATH: usize = 4096;

/// Names Windows resolves to a device rather than a file, in any folder and
/// with any extension.
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3",
    "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Whether this component is a Windows device name (`con`, `NUL.txt`, …).
fn is_reserved(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component).trim_end();
    RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r))
}

/// Check one path component — a folder or file name from the torrent.
fn check_component(component: &str) -> Result<(), PathRefusal> {
    if component.is_empty() {
        return Err(PathRefusal::Empty);
    }
    if component == ".." || component == "." {
        return Err(PathRefusal::Traversal);
    }
    if component.len() > MAX_COMPONENT {
        return Err(PathRefusal::TooLong);
    }
    // `:` catches a drive letter or an NTFS alternate data stream; the
    // separators catch a component that is really several.
    if let Some(c) = component.chars().find(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\') || (*c as u32) < 0x20) {
        return Err(PathRefusal::InvalidCharacter(c));
    }
    // A bidirectional override turns `evil<U+202E>gpj.exe` into something
    // that reads as `evil.exe.jpg` wherever it is shown — in VoltGet, in
    // Explorer, in a file dialog. The name is not what it looks like, which
    // is the whole trick, so a name containing one is refused. Zero-width
    // characters go with them: in a file name they exist only to make two
    // different names look identical.
    if let Some(c) = component.chars().find(|c| is_deceptive(*c)) {
        return Err(PathRefusal::InvalidCharacter(c));
    }
    if component.ends_with(' ') || component.ends_with('.') {
        return Err(PathRefusal::TrailingSpaceOrDot);
    }
    if is_reserved(component) {
        return Err(PathRefusal::ReservedName(component.to_string()));
    }
    Ok(())
}

/// Characters whose only effect on a file name is to make it read as
/// something it is not: the bidirectional overrides and isolates, the
/// zero-width spaces and joiners, and the byte-order mark.
///
/// Public because there are two answers to finding one, and both need the
/// same question. A path *inside* an archive or a torrent is refused, since
/// it has to be exact for the download to mean anything. A name *for* a
/// download is a suggestion from an origin, so it is defused rather than
/// refused — see [`crate::naming::sanitise_file_name`]. What must not
/// differ between the two is which characters count as deceptive.
pub fn is_deceptive(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// Check a relative path from an untrusted source, component by component.
///
/// On success the path may be joined to the user's folder: every component is
/// a plain name, none of them climbs, and the result cannot be anything but a
/// file under that folder.
pub fn check_relative_path(components: &[String]) -> Result<(), PathRefusal> {
    if components.is_empty() {
        return Err(PathRefusal::Empty);
    }
    // A leading empty or root-ish component is how an absolute path arrives
    // once it has been split: "/etc/passwd" and "C:\x" both start with one.
    if components[0].starts_with('/') || components[0].starts_with('\\') || looks_like_drive(&components[0]) {
        return Err(PathRefusal::Absolute);
    }
    if components.iter().map(|c| c.len() + 1).sum::<usize>() > MAX_PATH {
        return Err(PathRefusal::TooLong);
    }
    for c in components {
        check_component(c)?;
    }
    Ok(())
}

/// Check a relative path from a torrent's file list.
///
/// A torrent's files are written by the torrent engine, which reads the same
/// metadata for itself, so the rules here are the general ones and the
/// engine's own on top of them: a name libtorrent would write differently
/// from how it reads here is refused, never normalised to libtorrent's
/// version (audit run 3, F27).
///
/// libtorrent 2.1.2 builds every path element with
/// `sanitize_append_path_element` (src/torrent_info.cpp:163-329). What it
/// does to a component the general rules let through:
/// * drops U+061C and U+2060-U+2064 (`filter_path_character`, :94-114; the
///   rest of its list is already [`is_deceptive`] here);
/// * writes `_` for DEL and the C1 controls U+0080-U+009F
///   (`valid_path_character`, :69-92; C0 and Windows' own are refused here);
/// * cuts a name once 240 have been written -- characters on Windows, bytes
///   elsewhere -- keeping only a `.extension` found in its last 9 bytes, and
///   dropping what lies between (:264-287).
///
/// Its other rewrites -- an empty name, `.` and `..`, trailing dots and
/// spaces, `/`, `\`, NUL and C0, `?<>"|*:` -- touch only names the general
/// rules refuse; its device-name rule is not built on Windows (UNC paths),
/// and an element that is not UTF-8 never reaches here. Duplicate names
/// are the torrent reader's to refuse (`refuse_duplicates` there).
///
/// A name of more than 240 is refused even when libtorrent would happen to
/// write it whole (a dot straight after the 240th): one rule that is easy
/// to see is worth more than the few names it costs.
pub fn check_torrent_path(components: &[String]) -> Result<(), PathRefusal> {
    check_relative_path(components)?;
    for c in components {
        if let Some(ch) = c.chars().find(|ch| engine_rewrites(*ch)) {
            return Err(PathRefusal::InvalidCharacter(ch));
        }
        if engine_length(c) > ENGINE_MAX_COMPONENT {
            return Err(PathRefusal::TooLong);
        }
    }
    Ok(())
}

/// The longest name libtorrent writes as it is (`sanitize_append_path_element`).
const ENGINE_MAX_COMPONENT: usize = 240;

/// A name's length as libtorrent counts it towards its 240: in characters in
/// its Windows build, in bytes in every other.
fn engine_length(component: &str) -> usize {
    if cfg!(windows) {
        component.chars().count()
    } else {
        component.len()
    }
}

/// Characters libtorrent drops from a name, or writes as `_`, that the
/// general rules do not already refuse.
fn engine_rewrites(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{2060}'..='\u{2064}' | '\u{7f}'..='\u{9f}')
}

/// `C:` or `C:\…`: a drive-relative or absolute Windows path.
fn looks_like_drive(component: &str) -> bool {
    let b = component.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// The longest folder name made outside Windows: the 255 bytes a Linux name
/// may have, less room for the " (1)" of a name already taken.
const FOLDER_MAX_BYTES: usize = 240;

/// Make an untrusted name usable as the folder its files go in.
///
/// The name is a suggestion, not an instruction: anything that
/// cannot be a folder is replaced, so a hostile name becomes a dull one
/// rather than a refusal — unlike the file paths inside, which must be exact
/// for the download to mean anything.
///
/// Windows counts a name's characters, Linux its bytes: there a name in
/// Arabic or Chinese is cut at [`FOLDER_MAX_BYTES`], between characters.
pub fn safe_folder_name(name: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(name.len().min(MAX_COMPONENT));
    for c in name.chars() {
        if out.chars().count() >= MAX_COMPONENT || (!cfg!(windows) && out.len() + c.len_utf8() > FOLDER_MAX_BYTES) {
            break;
        }
        match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\' => out.push('_'),
            c if (c as u32) < 0x20 => out.push('_'),
            c => out.push(c),
        }
    }
    let trimmed = out.trim().trim_end_matches('.').trim();
    if trimmed.is_empty() || is_reserved(trimmed) {
        return fallback.to_string();
    }
    trimmed.to_string()
}

/// Check one entry path written the way an archive or a listing writes it:
/// as a single string, with either separator, and possibly absolute.
///
/// On success the components may be joined to the user's folder. This is the
/// entry point for anything whose paths arrive already joined — 7-Zip's
/// listing writes `sub\file.txt`, `..\..\escape.txt` and `C:\Windows\x` all
/// the same way, and only the first of those may be written.
pub fn vet_entry(raw: &str) -> Result<Vec<String>, PathRefusal> {
    if raw.trim().is_empty() {
        return Err(PathRefusal::Empty);
    }
    // A leading separator is a root — `\x`, `/etc/passwd`, `\\server\share`.
    // Splitting would turn it into an empty first component and lose the fact.
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(PathRefusal::Absolute);
    }
    let first = raw.split(['/', '\\']).next().unwrap_or(raw);
    if looks_like_drive(first) {
        return Err(PathRefusal::Absolute);
    }
    // An empty component means a doubled separator: `a//b` and `a\\b` are
    // not two different names for one file, they are a malformed path.
    let components: Vec<String> = raw.split(['/', '\\']).map(str::to_string).collect();
    check_relative_path(&components)?;
    Ok(components)
}

/// Whether a relative path, joined to `root`, still lies under `root`.
///
/// A second, independent check for after a path has been built: `vet_entry`
/// decides what may be written, and this decides that what was written is
/// where it was meant to go. Both are cheap, and an escape has to defeat two
/// different rules rather than one.
pub fn is_contained(root: &std::path::Path, candidate: &std::path::Path) -> bool {
    let normal = |p: &std::path::Path| -> Option<std::path::PathBuf> {
        let mut out = std::path::PathBuf::new();
        for c in p.components() {
            match c {
                std::path::Component::ParentDir => {
                    // Refuse rather than pop: popping would accept a path
                    // that only stays inside by cancelling itself out.
                    return None;
                }
                std::path::Component::CurDir => {}
                other => out.push(other.as_os_str()),
            }
        }
        Some(out)
    };
    match (normal(root), normal(candidate)) {
        (Some(r), Some(c)) => c.starts_with(&r) && c != r,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_reads_as_something_else_is_refused() {
        // `evil<U+202E>gpj.exe` is shown as `evilexe.jpg` by anything that
        // honours the override, Explorer included.
        let deceptive = format!("evil{}gpj.exe", '\u{202e}');
        assert!(matches!(check_relative_path(&[deceptive]), Err(PathRefusal::InvalidCharacter(_))));
        // Two names that look identical and are not.
        let invisible = format!("a{}b.bin", '\u{200b}');
        assert!(matches!(check_relative_path(&[invisible]), Err(PathRefusal::InvalidCharacter(_))));
        // Ordinary non-Latin names are not deceptive and stay usable.
        assert!(check_relative_path(&["الموسم 1".to_string(), "حلقة.mkv".to_string()]).is_ok());
        assert!(check_relative_path(&["日本語のファイル.mkv".to_string()]).is_ok());
    }

    fn path(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_ordinary_relative_path_is_allowed() {
        assert_eq!(check_relative_path(&path(&["video.mkv"])), Ok(()));
        assert_eq!(check_relative_path(&path(&["Season 1", "ep 01.mkv"])), Ok(()));
        assert_eq!(check_relative_path(&path(&["مجلد", "ملف.txt"])), Ok(()), "not everything is ASCII");
        assert_eq!(check_relative_path(&path(&["a.b.c", "..hidden"])), Ok(()), "dots inside a name are fine");
    }

    #[test]
    fn a_path_that_would_leave_the_download_folder_is_refused() {
        assert_eq!(check_relative_path(&path(&["..", "escape.txt"])), Err(PathRefusal::Traversal));
        assert_eq!(check_relative_path(&path(&["a", "..", "..", "b"])), Err(PathRefusal::Traversal));
        assert_eq!(check_relative_path(&path(&["."])), Err(PathRefusal::Traversal));
        // Separators inside one component: "a/../b" arrives as a single part.
        assert_eq!(check_relative_path(&path(&["a/../b"])), Err(PathRefusal::InvalidCharacter('/')));
        assert_eq!(check_relative_path(&path(&["a\\..\\b"])), Err(PathRefusal::InvalidCharacter('\\')));
    }

    #[test]
    fn an_absolute_path_is_refused_in_either_notation() {
        assert_eq!(check_relative_path(&path(&["/etc", "passwd"])), Err(PathRefusal::Absolute));
        assert_eq!(check_relative_path(&path(&["C:", "Windows", "System32"])), Err(PathRefusal::Absolute));
        assert_eq!(check_relative_path(&path(&["C:\\Windows"])), Err(PathRefusal::Absolute));
        assert_eq!(check_relative_path(&path(&["\\\\server", "share"])), Err(PathRefusal::Absolute));
    }

    #[test]
    fn windows_names_that_cannot_be_stored_are_refused() {
        assert_eq!(check_relative_path(&path(&["a\u{0}b"])), Err(PathRefusal::InvalidCharacter('\u{0}')));
        assert_eq!(check_relative_path(&path(&["what?.txt"])), Err(PathRefusal::InvalidCharacter('?')));
        assert_eq!(check_relative_path(&path(&["file.txt:stream"])), Err(PathRefusal::InvalidCharacter(':')));
        assert_eq!(check_relative_path(&path(&["trailing "])), Err(PathRefusal::TrailingSpaceOrDot));
        assert_eq!(check_relative_path(&path(&["trailing."])), Err(PathRefusal::TrailingSpaceOrDot));
        assert_eq!(check_relative_path(&path(&["NUL"])), Err(PathRefusal::ReservedName("NUL".into())));
        assert_eq!(check_relative_path(&path(&["con.txt"])), Err(PathRefusal::ReservedName("con.txt".into())));
        assert_eq!(check_relative_path(&path(&["COM9"])), Err(PathRefusal::ReservedName("COM9".into())));
        // Not reserved: a longer word that merely starts with one.
        assert_eq!(check_relative_path(&path(&["console.log"])), Ok(()));
        assert_eq!(check_relative_path(&path(&[&"a".repeat(256)])), Err(PathRefusal::TooLong));
        assert_eq!(check_relative_path(&[]), Err(PathRefusal::Empty));
        assert_eq!(check_relative_path(&path(&[""])), Err(PathRefusal::Empty));
    }

    // Audit run 3, F27 (voltget-torrent:engine:multi-file-path-divergence-unchecked).
    // Written to fail on b5c3e438 and pass once fixed. The shapes are the
    // rewrites of libtorrent 2.1.2's `sanitize_append_path_element`
    // (src/torrent_info.cpp:163-329) that the general rules let through.
    #[test]
    fn a_torrent_name_the_engine_would_cut_short_is_refused() {
        // The audit's example: 255 bytes, written by libtorrent as the first
        // 240 characters, `AAA….exe`, while VoltGet showed `….exeBBB…`.
        let audit = format!("{}.exe{}", "A".repeat(236), "B".repeat(15));
        assert_eq!(audit.len(), 255);
        assert_eq!(check_torrent_path(&path(&["a.bin"])).and(check_torrent_path(std::slice::from_ref(&audit))), Err(PathRefusal::TooLong));
        assert_eq!(check_torrent_path(&["sub".to_string(), audit]), Err(PathRefusal::TooLong), "in a folder too");
        // One character past the engine's 240: cut, extension or not.
        assert_eq!(check_torrent_path(&["a".repeat(241)]), Err(PathRefusal::TooLong));
        assert_eq!(check_torrent_path(&[format!("{}.x", "a".repeat(239))]), Err(PathRefusal::TooLong));
        // Its extension rule moves the end of a long name up against the cut:
        // `aaa…x.exe` is written `aaa….exe`, `aaa….tar.gz` as `aaa….ta.gz`.
        assert_eq!(check_torrent_path(&[format!("{}x.exe", "a".repeat(240))]), Err(PathRefusal::TooLong));
        assert_eq!(check_torrent_path(&[format!("{}.tar.gz", "a".repeat(237))]), Err(PathRefusal::TooLong));
        // A folder name is cut the same way.
        assert_eq!(check_torrent_path(&["d".repeat(250), "a.bin".to_string()]), Err(PathRefusal::TooLong));
    }

    #[test]
    fn a_torrent_name_with_a_character_the_engine_drops_or_replaces_is_refused() {
        // Dropped by libtorrent (`filter_path_character`), so `x.exe<U+2060>`
        // would be written as `x.exe`.
        for c in ['\u{061c}', '\u{2060}', '\u{2061}', '\u{2064}'] {
            assert_eq!(check_torrent_path(&[format!("x.exe{c}")]), Err(PathRefusal::InvalidCharacter(c)), "U+{:04X}", c as u32);
            assert_eq!(check_torrent_path(&[format!("a{c}b"), "x.bin".to_string()]), Err(PathRefusal::InvalidCharacter(c)), "U+{:04X} in a folder", c as u32);
        }
        // Replaced with `_` (`valid_path_character`): DEL and the C1 controls.
        for c in ['\u{7f}', '\u{80}', '\u{85}', '\u{9f}'] {
            assert_eq!(check_torrent_path(&[format!("a{c}b.exe")]), Err(PathRefusal::InvalidCharacter(c)), "U+{:04X}", c as u32);
        }
    }

    #[test]
    fn torrent_names_the_engine_writes_as_they_are_stay_allowed() {
        assert_eq!(check_torrent_path(&path(&["video.mkv"])), Ok(()));
        assert_eq!(check_torrent_path(&path(&["Season 1", "ep 01.mkv"])), Ok(()));
        assert_eq!(check_torrent_path(&path(&["مجلد", "ملف.txt"])), Ok(()));
        assert_eq!(check_torrent_path(&path(&["日本語のファイル.mkv"])), Ok(()));
        assert_eq!(check_torrent_path(&path(&["a.b.c", "..hidden"])), Ok(()));
        // U+00A0 and U+00AD are neither dropped nor replaced by the engine.
        assert_eq!(check_torrent_path(&path(&["a\u{a0}b\u{ad}c.txt"])), Ok(()));
        // Long, and written whole: exactly the engine's 240 characters.
        assert_eq!(check_torrent_path(&["a".repeat(240)]), Ok(()));
        assert_eq!(check_torrent_path(&[format!("{}.mkv", "a".repeat(236))]), Ok(()));
        // The general rules still hold.
        assert_eq!(check_torrent_path(&path(&["..", "x"])), Err(PathRefusal::Traversal));
        assert_eq!(check_torrent_path(&path(&["NUL.txt"])), Err(PathRefusal::ReservedName("NUL.txt".into())));
        assert_eq!(check_torrent_path(&["a".repeat(256)]), Err(PathRefusal::TooLong));
        // An archive's entries are not the torrent engine's to rename: the
        // general rule is as it was.
        assert_eq!(check_relative_path(&[format!("{}.exe{}", "A".repeat(236), "B".repeat(15))]), Ok(()));
    }

    /// Windows: libtorrent counts characters, not bytes, towards its 240.
    #[cfg(windows)]
    #[test]
    fn a_long_torrent_name_is_measured_in_characters_as_the_engine_does() {
        // 85 three-byte characters: 255 bytes, 85 characters, written whole.
        assert_eq!(check_torrent_path(&["語".repeat(85)]), Ok(()));
        // 120 two-byte characters: 240 bytes and characters to spare.
        assert_eq!(check_torrent_path(&["م".repeat(120)]), Ok(()));
        // 241 characters in 251 bytes: within Windows' 255, cut by libtorrent.
        let mixed = format!("{}{}", "語".repeat(5), "a".repeat(236));
        assert_eq!((mixed.chars().count(), mixed.len()), (241, 251));
        assert_eq!(check_torrent_path(&[mixed]), Err(PathRefusal::TooLong));
    }

    /// Elsewhere libtorrent counts bytes.
    #[cfg(not(windows))]
    #[test]
    fn a_long_torrent_name_is_measured_in_bytes_as_the_engine_does() {
        assert_eq!(check_torrent_path(&["語".repeat(85)]), Err(PathRefusal::TooLong));
        assert_eq!(check_torrent_path(&["語".repeat(80)]), Ok(()));
    }

    #[test]
    fn an_untrusted_name_becomes_a_dull_folder_rather_than_a_refusal() {
        assert_eq!(safe_folder_name("Ubuntu 24.04", "torrent"), "Ubuntu 24.04");
        assert_eq!(safe_folder_name("../../etc", "torrent"), ".._.._etc");
        assert_eq!(safe_folder_name("C:\\Windows", "torrent"), "C__Windows");
        assert_eq!(safe_folder_name("name.  ", "torrent"), "name");
        assert_eq!(safe_folder_name("   ", "torrent"), "torrent");
        assert_eq!(safe_folder_name("", "archive"), "archive");
        assert_eq!(safe_folder_name("PRN", "torrent"), "torrent");
        assert_eq!(safe_folder_name(&"x".repeat(300), "torrent").chars().count(), if cfg!(windows) { 255 } else { FOLDER_MAX_BYTES });
    }

    /// A name Windows can store and Linux cannot: cut between characters, and
    /// the folder can be made, also as the second of its name.
    #[test]
    fn a_long_folder_name_in_another_script_can_be_made() {
        for (name, bytes) in [("م".repeat(200), 2), ("語".repeat(120), 3), (format!("a{}", "م".repeat(200)), 2)] {
            let got = safe_folder_name(&name, "torrent");
            assert!(name.starts_with(&got) && !got.is_empty());
            if cfg!(windows) {
                assert_eq!(got, name);
            } else {
                assert!(got.len() <= FOLDER_MAX_BYTES && got.len() + bytes > FOLDER_MAX_BYTES, "{} bytes", got.len());
            }
            let at = std::env::temp_dir().join(format!("voltget-folder-name-{}", std::process::id()));
            std::fs::create_dir_all(at.join(format!("{got} (1)"))).expect("the folder can be made");
            let _ = std::fs::remove_dir_all(&at);
        }
    }

    #[test]
    fn an_entry_written_as_one_string_is_split_and_checked() {
        assert_eq!(vet_entry("sub/file.txt"), Ok(vec!["sub".into(), "file.txt".into()]));
        assert_eq!(vet_entry(r"sub\file.txt"), Ok(vec!["sub".into(), "file.txt".into()]));
        assert_eq!(vet_entry("ملف.txt"), Ok(vec!["ملف.txt".into()]));
        // The three shapes 7-Zip's own listing produces for a hostile entry.
        assert_eq!(vet_entry(r"..\..\escaped.txt"), Err(PathRefusal::Traversal));
        assert_eq!(vet_entry("../../escaped.txt"), Err(PathRefusal::Traversal));
        assert_eq!(vet_entry(r"C:\Windows\Temp\abs.txt"), Err(PathRefusal::Absolute));
        assert_eq!(vet_entry(r"\etc\passwd"), Err(PathRefusal::Absolute));
        assert_eq!(vet_entry("/etc/passwd"), Err(PathRefusal::Absolute));
        assert_eq!(vet_entry(r"\server\share\x"), Err(PathRefusal::Absolute));
        assert_eq!(vet_entry(""), Err(PathRefusal::Empty));
        assert_eq!(vet_entry("   "), Err(PathRefusal::Empty));
        assert_eq!(vet_entry("a//b"), Err(PathRefusal::Empty), "a doubled separator is malformed");
        // The name 7-Zip prints as `evil_gpj.exe` and writes with the
        // override intact.
        assert!(matches!(vet_entry(&format!("evil{}gpj.exe", '\u{202e}')), Err(PathRefusal::InvalidCharacter(_))));
    }

    #[test]
    fn containment_is_checked_again_once_a_path_is_built() {
        let root = std::path::Path::new(r"C:\Users\me\Downloads\out");
        assert!(is_contained(root, &root.join("a").join("b.txt")));
        assert!(!is_contained(root, root), "the root itself is not a file in it");
        assert!(!is_contained(root, std::path::Path::new(r"C:\Users\me\Downloads\other\b.txt")));
        assert!(!is_contained(root, std::path::Path::new(r"C:\Windows\System32\b.dll")));
        // A path that only stays inside by cancelling itself out is refused,
        // not normalised into an answer.
        assert!(!is_contained(root, &root.join("..").join("out").join("b.txt")));
        // A sibling whose name merely starts with the root's.
        assert!(!is_contained(root, std::path::Path::new(r"C:\Users\me\Downloads\outside\b.txt")));
    }
}
