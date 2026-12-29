// SPDX-License-Identifier: AGPL-3.0-only
//! Paths for the raw Win32 calls, at any length (ENG-064).
//!
//! The standard library's file calls take a path past the old 260-character
//! `MAX_PATH`: it turns a long one into the verbatim `\\?\` form itself. A raw
//! Win32 call (`MoveFileExW`, `GetDiskFreeSpaceExW`, `GetVolumePathNameW`,
//! `SetFileAttributesW`, `SetFileSecurityW`) does not, and VoltGet is not
//! marked long-path aware, so one failed for a download whose folder is deep
//! enough. Those calls take their path from [`wide`] instead, which does what
//! the standard library does: a path that could pass the limit is made
//! absolute and normalised first (a verbatim path is taken literally, so `.`
//! and `..` must be gone), then given the prefix. Shorter paths are passed
//! exactly as before.

#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

/// The length from which the standard library makes a path verbatim: 260
/// less room for a folder's own 8.3 file name. Below it, nothing changes.
#[cfg(windows)]
const VERBATIM_FROM: usize = 248;

/// `path` as a NUL-terminated wide string for a Win32 call, in the verbatim
/// form when it could pass `MAX_PATH`.
#[cfg(windows)]
pub fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let verbatim = |u: &[u16]| u.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]) || u.starts_with(&[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16]);
    let out = if units.len() < VERBATIM_FROM || verbatim(&units) {
        units
    } else {
        match std::path::absolute(path) {
            Ok(full) => {
                let full: Vec<u16> = full.as_os_str().encode_wide().collect();
                if verbatim(&full) {
                    full
                } else if full.starts_with(&[b'\\' as u16, b'\\' as u16]) {
                    // `\\server\share\…` is `\\?\UNC\server\share\…`.
                    r"\\?\UNC\".encode_utf16().chain(full[2..].iter().copied()).collect()
                } else {
                    r"\\?\".encode_utf16().chain(full).collect()
                }
            }
            // As before: the call reports what is wrong with it.
            Err(_) => units,
        }
    };
    out.into_iter().chain(Some(0)).collect()
}

/// A path a Win32 call gave back, in the ordinary form when the call was
/// given the verbatim one: `\\?\C:\x` is `C:\x`, `\\?\UNC\s\x` is `\\s\x`.
/// Anything else, a volume GUID path among them, is left as it is.
pub fn ordinary(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else { return path };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn text(w: &[u16]) -> String {
        String::from_utf16(&w[..w.len() - 1]).unwrap()
    }

    #[test]
    fn a_short_path_is_passed_as_it_was() {
        assert_eq!(text(&wide(Path::new(r"C:\Users\a\file.bin"))), r"C:\Users\a\file.bin");
        assert_eq!(text(&wide(Path::new(r"relative\x"))), r"relative\x");
        assert_eq!(*wide(Path::new("x")).last().unwrap(), 0);
    }

    #[test]
    fn a_long_path_is_made_verbatim_after_it_is_normalised() {
        let deep = format!(r"C:\{}\..\kept\{}", "a".repeat(200), "b".repeat(80));
        assert_eq!(text(&wide(Path::new(&deep))), format!(r"\\?\C:\kept\{}", "b".repeat(80)));
        let share = format!(r"\\server\share\{}", "c".repeat(260));
        assert_eq!(text(&wide(Path::new(&share))), format!(r"\\?\UNC\server\share\{}", "c".repeat(260)));
        let already = format!(r"\\?\D:\{}", "d".repeat(300));
        assert_eq!(text(&wide(Path::new(&already))), already);
    }

    #[test]
    fn a_verbatim_answer_is_given_back_in_the_ordinary_form() {
        assert_eq!(ordinary(PathBuf::from(r"\\?\C:\")), PathBuf::from(r"C:\"));
        assert_eq!(ordinary(PathBuf::from(r"\\?\UNC\server\share\")), PathBuf::from(r"\\server\share\"));
        assert_eq!(ordinary(PathBuf::from(r"C:\Mounted\")), PathBuf::from(r"C:\Mounted\"));
        let guid = PathBuf::from(r"\\?\Volume{0b5c3a4e-0000-0000-0000-100000000000}\");
        assert_eq!(ordinary(guid.clone()), guid);
    }
}
