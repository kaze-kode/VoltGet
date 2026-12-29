// SPDX-License-Identifier: AGPL-3.0-only
//! Mark-of-the-Web: telling Windows a file came from the Internet.
//!
//! Browsers write a `Zone.Identifier` alternate data stream on every file
//! they download. Windows reads it: SmartScreen checks the file before it
//! runs, Office opens its documents in Protected View, and the "this file
//! came from another computer" warning appears. A download manager that
//! does not write it quietly removes all of that from everything it fetches.
//!
//! The stream is written as Windows writes it, as a small INI text:
//!
//! ```text
//! [ZoneTransfer]
//! ZoneId=3
//! ReferrerUrl=https://example.com/
//! HostUrl=https://files.example.com/
//! ```
//!
//! `ZoneId=3` is the Internet zone, for every download: VoltGet does not
//! guess that a server is local or trusted. The two URLs are cut to their
//! scheme and host (see [`crate::redact`]). A signed link's path and query
//! would otherwise be written beside the file for any program to read, and
//! Windows needs only the origin. A source that is not a web or FTP URL
//! (a magnet link, a torrent from its peers) has no URL line at all.
//!
//! **Best effort.** A file system without alternate data streams (FAT32,
//! exFAT, many network shares) cannot hold the mark. Failing the download for
//! that would leave the user with nothing instead of a file without a mark,
//! so the caller logs the error and goes on. Only a regular file is marked:
//! never a directory, and never through a link or junction.
//!
//! **Windows' stream.** An alternate data stream is NTFS's: on any other
//! system `name:Zone.Identifier` is an ordinary file of its own beside the
//! download, which nothing reads, so it is never written there.
//!
//! **Linux.** The origin goes into the file's own extended attributes, as
//! freedesktop.org names them and browsers and file managers write and read
//! them: [`ORIGIN_ATTR`] (`user.xdg.origin.url`) for the host URL and
//! [`REFERRER_ATTR`] (`user.xdg.referrer.url`) for the referrer, each cut to
//! its origin exactly as `HostUrl` is above. There is no zone: Linux has no
//! SmartScreen to read one. A file system without user attributes (FAT,
//! some network shares, an old tmpfs) answers `ENOTSUP`, which is not an
//! error: the file is simply not marked. Other systems: nothing is written,
//! copied or read.

use std::io;
use std::path::Path;

/// Linux: the extended attribute that holds where a download came from.
#[cfg(target_os = "linux")]
pub const ORIGIN_ATTR: &str = "user.xdg.origin.url";

/// Linux: the extended attribute that holds the page that linked to it.
#[cfg(target_os = "linux")]
pub const REFERRER_ATTR: &str = "user.xdg.referrer.url";

/// The mark a download is to carry, given to the engine with its request so
/// the file has it before it takes its name (ENG-067): the stream belongs to
/// the file, not to a name, so a rename or hard link carries it and the
/// finished name never appears without it. The same two URLs [`mark`] takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneMark {
    pub host_url: Option<String>,
    pub referrer: Option<String>,
}

impl ZoneMark {
    /// Write it on `path`; see [`mark`].
    pub fn write(&self, path: &Path) -> io::Result<()> {
        mark(path, self.host_url.as_deref(), self.referrer.as_deref())
    }
}

/// Write the download's origin on `path`: on Linux in its extended
/// attributes (the module docs).
#[cfg(target_os = "linux")]
pub fn mark(path: &Path, host_url: Option<&str>, referrer: Option<&str>) -> io::Result<()> {
    regular_file(path)?;
    for (name, value) in [(ORIGIN_ATTR, host_url.and_then(origin)), (REFERRER_ATTR, referrer.and_then(origin))] {
        let Some(value) = value else { continue };
        // Already marked the same way: leave it, as on Windows (the change
        // time is part of what a scan records).
        if xattr::get(path, name).ok().flatten().as_deref() == Some(value.as_bytes()) {
            continue;
        }
        if !xattr::set(path, name, value.as_bytes())? {
            // No user attributes on this file system: nothing can be marked.
            return Ok(());
        }
    }
    Ok(())
}

/// Give `to` the same origin `from` carries, as for the files extracted from
/// a marked archive. A `from` with none gives nothing.
#[cfg(target_os = "linux")]
pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut marks = Vec::new();
    for name in [ORIGIN_ATTR, REFERRER_ATTR] {
        if let Some(value) = xattr::get(from, name)? {
            // Read from disk, so checked like anything else read from disk:
            // small, one line of text.
            if value.len() > xattr::MAX_VALUE || std::str::from_utf8(&value).is_err() || value.contains(&b'\n') {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "the archive's origin mark is not one"));
            }
            marks.push((name, value));
        }
    }
    if marks.is_empty() {
        return Ok(());
    }
    regular_file(to)?;
    for (name, value) in marks {
        if xattr::get(to, name).ok().flatten().as_deref() == Some(&value[..]) {
            continue;
        }
        if !xattr::set(to, name, &value)? {
            return Ok(());
        }
    }
    Ok(())
}

/// The origin on `path`, if it has one: one `attribute=value` line each.
/// For tests and diagnostics.
#[cfg(target_os = "linux")]
pub fn read(path: &Path) -> io::Result<Option<String>> {
    let mut text = String::new();
    for name in [ORIGIN_ATTR, REFERRER_ATTR] {
        if let Some(value) = xattr::get(path, name)? {
            text.push_str(&format!("{name}={}\n", String::from_utf8_lossy(&value)));
        }
    }
    Ok((!text.is_empty()).then_some(text))
}

/// Only a regular file is marked: never a folder, never through a link.
#[cfg(target_os = "linux")]
fn regular_file(path: &Path) -> io::Result<()> {
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "only a regular file is marked"));
    }
    Ok(())
}

/// The file's own extended attributes, never a link's target's.
#[cfg(target_os = "linux")]
mod xattr {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// The longest value read or carried on.
    pub(super) const MAX_VALUE: usize = 4096;

    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path with a NUL byte"))
    }

    fn c_name(name: &str) -> io::Result<CString> {
        CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "an attribute name with a NUL byte"))
    }

    /// The file system keeps no user attributes here.
    fn unsupported(e: &io::Error) -> bool {
        // ENOTSUP and EOPNOTSUPP are the same number on Linux.
        e.raw_os_error() == Some(libc::ENOTSUP)
    }

    /// Set `name` to `value`. `Ok(false)`: the file system has no user
    /// attributes, which is not an error.
    pub(super) fn set(path: &Path, name: &str, value: &[u8]) -> io::Result<bool> {
        let (p, n) = (c_path(path)?, c_name(name)?);
        // SAFETY: NUL-terminated path and name that outlive the call, and a
        // pointer and length that describe the same slice.
        let rc = unsafe { libc::lsetxattr(p.as_ptr(), n.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
        if rc == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        if unsupported(&e) {
            Ok(false)
        } else {
            Err(e)
        }
    }

    /// `name`'s value. Not set, no such file, or no user attributes on this
    /// file system: `None`.
    pub(super) fn get(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
        let (p, n) = (c_path(path)?, c_name(name)?);
        let mut buf = vec![0u8; MAX_VALUE];
        // SAFETY: the buffer and its length describe the same allocation.
        let rc = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if rc >= 0 {
            buf.truncate(rc as usize);
            return Ok(Some(buf));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENODATA) | Some(libc::ENOENT) => Ok(None),
            Some(libc::ERANGE) => Err(io::Error::new(io::ErrorKind::InvalidData, "the file's origin attribute is too long to be one")),
            _ if unsupported(&e) => Ok(None),
            _ => Err(e),
        }
    }
}

/// Write the Internet-zone mark on `path`.
#[cfg(not(target_os = "linux"))]
pub fn mark(path: &Path, host_url: Option<&str>, referrer: Option<&str>) -> io::Result<()> {
    let mut text = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    if let Some(r) = referrer.and_then(origin) {
        text.push_str(&format!("ReferrerUrl={r}\r\n"));
    }
    if let Some(h) = host_url.and_then(origin) {
        text.push_str(&format!("HostUrl={h}\r\n"));
    }
    write_stream(path, text.as_bytes())
}

/// Give `to` the same mark `from` carries, as Windows does for the files
/// extracted from a marked archive. A `from` with no mark gives nothing: the
/// user may have removed it on purpose, and inventing one is not VoltGet's
/// call.
#[cfg(not(target_os = "linux"))]
pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if !cfg!(windows) {
        return Ok(());
    }
    let zone = match std::fs::read(stream_of(from)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    // Read from disk, so it is checked like anything else read from disk:
    // small, and text.
    if zone.len() > 4096 || std::str::from_utf8(&zone).is_err() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the archive's zone mark is not one"));
    }
    write_stream(to, &zone)
}

/// The mark on `path`, if it has one. For tests and diagnostics.
#[cfg(not(target_os = "linux"))]
pub fn read(path: &Path) -> io::Result<Option<String>> {
    if !cfg!(windows) {
        return Ok(None);
    }
    match std::fs::read(stream_of(path)) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(not(target_os = "linux"))]
fn write_stream(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if !cfg!(windows) {
        return Ok(());
    }
    // `symlink_metadata`: a link or junction is not followed and marked in
    // place of what it points at.
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "only a regular file is marked"));
    }
    // Already marked the same way: leave it. Writing the stream moves the
    // file's change time, which is part of what a scan records about it, so
    // marking twice would make a clean scan look like a changed file.
    if std::fs::read(stream_of(path)).is_ok_and(|now| now == bytes) {
        return Ok(());
    }
    std::fs::write(stream_of(path), bytes)
}

#[cfg(not(target_os = "linux"))]
fn stream_of(path: &Path) -> std::ffi::OsString {
    let mut s = path.as_os_str().to_owned();
    s.push(":Zone.Identifier");
    s
}

/// A URL's origin, for a mark: `scheme://host/`, for web and FTP URLs only.
fn origin(url: &str) -> Option<String> {
    let lower = url.trim().to_ascii_lowercase();
    if !["http://", "https://", "ftp://", "ftps://"].iter().any(|s| lower.starts_with(s)) {
        return None;
    }
    let cut = crate::redact::urls(url.trim());
    let cut = cut.trim_end_matches('…').trim_end_matches('/');
    // One line of an INI file: nothing that could start another.
    if cut.contains(['\r', '\n']) || cut.ends_with("://") {
        return None;
    }
    Some(format!("{cut}/"))
}

#[cfg(all(test, not(windows)))]
mod elsewhere {
    /// Off Windows the stream's name is a file name: nothing is made beside
    /// the download. On Linux the origin is in the file's own attributes
    /// (when its file system keeps them), cut to its origin; elsewhere
    /// nothing is read as a mark.
    #[test]
    fn no_file_is_made_beside_a_download_where_there_are_no_streams() {
        let dir = std::env::temp_dir().join(format!("voltget-motw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("setup.bin");
        std::fs::write(&file, b"x").unwrap();
        let other = dir.join("other.bin");
        std::fs::write(&other, b"y").unwrap();
        super::mark(&file, Some("https://files.example.com/a?token=1"), None).unwrap();
        super::copy(&file, &other).unwrap();
        let mark = super::read(&file).unwrap();
        if cfg!(target_os = "linux") {
            assert!(mark.as_deref().is_none_or(|m| m == "user.xdg.origin.url=https://files.example.com/\n"), "{mark:?}");
            assert_eq!(super::read(&other).unwrap(), mark, "the copy carries what the original has");
        } else {
            assert_eq!(mark, None);
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, vec!["other.bin", "setup.bin"], "nothing beside the files themselves");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::path::Path;

    /// Whether `dir`'s file system keeps user attributes.
    fn keeps_attributes(dir: &Path) -> bool {
        let probe = dir.join("probe");
        std::fs::write(&probe, b"").unwrap();
        let kept = xattr::set(&probe, "user.voltget.probe", b"1").unwrap_or(false);
        let _ = std::fs::remove_file(&probe);
        kept
    }

    #[test]
    fn a_download_carries_its_origin_in_the_xdg_attributes_and_hands_it_on() {
        let dir = std::env::temp_dir().join(format!("voltget-motw-xattr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if !keeps_attributes(&dir) {
            eprintln!("skipped: {} keeps no user extended attributes", dir.display());
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let file = dir.join("setup.bin");
        std::fs::write(&file, b"MZ").unwrap();
        mark(&file, Some("https://alice:pw@cdn.example.com/f/setup.bin?sig=SECRET"), Some("https://www.example.com/page?q=SECRET")).unwrap();
        assert_eq!(xattr::get(&file, ORIGIN_ATTR).unwrap().as_deref(), Some(&b"https://cdn.example.com/"[..]));
        assert_eq!(xattr::get(&file, REFERRER_ATTR).unwrap().as_deref(), Some(&b"https://www.example.com/"[..]));
        let text = read(&file).unwrap().expect("marked");
        assert_eq!(text, "user.xdg.origin.url=https://cdn.example.com/\nuser.xdg.referrer.url=https://www.example.com/\n");
        assert!(!text.contains("SECRET") && !text.contains("alice") && !text.contains("pw@"));
        assert_eq!(std::fs::read(&file).unwrap(), b"MZ", "the file itself is untouched");
        // Marking again the same way is not an error, and changes nothing.
        mark(&file, Some("https://cdn.example.com/other"), None).unwrap();
        assert_eq!(read(&file).unwrap().as_deref(), Some(text.as_str()));

        // A torrent has no URL: no attribute.
        let peers = dir.join("from-peers.bin");
        std::fs::write(&peers, b"x").unwrap();
        mark(&peers, Some("magnet:?xt=urn:btih:abc&dn=x"), None).unwrap();
        assert_eq!(read(&peers).unwrap(), None);

        // Extracted files carry the archive's origin; an unmarked archive gives none.
        let extracted = dir.join("inside.txt");
        std::fs::write(&extracted, b"y").unwrap();
        copy(&file, &extracted).unwrap();
        assert_eq!(read(&extracted).unwrap(), read(&file).unwrap());
        let untouched = dir.join("untouched.txt");
        std::fs::write(&untouched, b"w").unwrap();
        copy(&peers, &untouched).unwrap();
        assert_eq!(read(&untouched).unwrap(), None);

        // Never a folder, never through a link.
        let link = dir.join("link.bin");
        std::os::unix::fs::symlink(&peers, &link).unwrap();
        assert!(mark(&link, Some("https://example.com/"), None).is_err());
        assert_eq!(read(&peers).unwrap(), None, "the link's target is untouched");
        assert!(mark(&dir, Some("https://example.com/"), None).is_err());
        // A file that is not there has no mark, and is no error to ask about.
        assert_eq!(read(&dir.join("gone.bin")).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_downloaded_file_is_marked_as_from_the_internet_with_origins_only() {
        let dir = std::env::temp_dir().join(format!("voltget-motw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("setup.exe");
        std::fs::write(&file, b"MZ").unwrap();
        mark(&file, Some("https://cdn.example.com/f/setup.exe?sig=SECRET"), Some("https://www.example.com/page?q=SECRET")).unwrap();
        let zone = read(&file).unwrap().expect("marked");
        assert!(zone.starts_with("[ZoneTransfer]\r\nZoneId=3\r\n"), "{zone}");
        assert!(zone.contains("HostUrl=https://cdn.example.com/\r\n"), "{zone}");
        assert!(zone.contains("ReferrerUrl=https://www.example.com/\r\n"), "{zone}");
        assert!(!zone.contains("SECRET"));
        assert_eq!(std::fs::read(&file).unwrap(), b"MZ", "the file itself is untouched");

        // A torrent has no URL line, and is still from the Internet.
        let other = dir.join("from-peers.bin");
        std::fs::write(&other, b"x").unwrap();
        mark(&other, Some("magnet:?xt=urn:btih:abc&dn=x"), None).unwrap();
        assert_eq!(read(&other).unwrap().unwrap(), "[ZoneTransfer]\r\nZoneId=3\r\n");

        // Extracted files carry the archive's mark; an unmarked archive gives none.
        let extracted = dir.join("inside.txt");
        std::fs::write(&extracted, b"y").unwrap();
        copy(&file, &extracted).unwrap();
        assert_eq!(read(&extracted).unwrap(), read(&file).unwrap());
        let plain = dir.join("plain.zip");
        std::fs::write(&plain, b"z").unwrap();
        let untouched = dir.join("untouched.txt");
        std::fs::write(&untouched, b"w").unwrap();
        copy(&plain, &untouched).unwrap();
        assert_eq!(read(&untouched).unwrap(), None);

        // A folder is never marked.
        assert!(mark(&dir, Some("https://example.com/"), None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
