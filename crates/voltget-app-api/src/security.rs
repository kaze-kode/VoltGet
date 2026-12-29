// SPDX-License-Identifier: AGPL-3.0-only
//! The Security Center (B15): what VoltGet already knows about the safety
//! of what it downloaded, in one place. See `docs/SECURITY-CENTER.md`.
//!
//! It adds no detection of its own and replaces no antivirus. Every entry
//! is evidence VoltGet holds: the scanner's verdicts, a checksum that did
//! not match, an archive entry refused, a redirect or an address refused, a
//! file whose content says it is a program while its name says otherwise,
//! and finished files that do not carry the mark of the web.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::journal::{EventKind, JournalEvent, JournalQuery};
use crate::{CoreState, DownloadState, ErrorCode, ScanState, SecurityLevel};

/// Finished files looked at for the mark of the web, newest first.
const MARK_CHECK_LIMIT: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityItem {
    pub id: u64,
    pub name: String,
    /// The code the UI says it with: a scan state, an error code, an archive
    /// fault, or `executable_content` / `no_mark`.
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SecurityOverview {
    pub threats: Vec<SecurityItem>,
    pub awaiting_scan: Vec<SecurityItem>,
    pub scan_failures: Vec<SecurityItem>,
    pub checksum_failures: Vec<SecurityItem>,
    /// Refused for safety: an HTTPS-to-HTTP redirect, an address inside
    /// this computer, a torrent path that would escape its folder.
    pub refused: Vec<SecurityItem>,
    /// Archive entries refused, and archives that expand like a bomb.
    pub archive_findings: Vec<SecurityItem>,
    /// Content that is a Windows program under a name that is not one.
    pub disguised: Vec<SecurityItem>,
    /// Finished files without the mark of the web (a drive that cannot
    /// hold one, or a file copied away and back).
    pub unmarked: Vec<SecurityItem>,
    pub recent: Vec<JournalEvent>,
    /// How many finished files were checked for the mark.
    pub marks_checked: usize,
}

const PROGRAM_TYPES: &[&str] = &["application/x-msdownload", "application/vnd.microsoft.portable-executable", "application/x-dosexec", "application/x-msdos-program", "application/x-msi"];
const PROGRAM_EXTENSIONS: &[&str] = &["exe", "msi", "dll", "scr", "com", "cpl", "sys", "msix", "appx", "bat", "cmd", "ps1"];

/// Off Windows, also these (I5): what a Linux desktop runs, or hands to an
/// installer, when it is opened. Windows' lists stay as they were there.
const UNIX_PROGRAM_TYPES: &[&str] = &[
    "application/x-executable",
    "application/x-elf",
    "application/x-sharedlib",
    "application/x-pie-executable",
    "application/x-shellscript",
    "application/x-sh",
    "text/x-shellscript",
    "application/x-desktop",
    "application/vnd.appimage",
    "application/x-iso9660-appimage",
    "application/java-archive",
    "application/x-java-archive",
    "application/vnd.debian.binary-package",
    "application/x-debian-package",
    "application/x-rpm",
    "application/x-redhat-package-manager",
    "text/x-python",
    "text/x-script.python",
    "application/x-python-code",
    "text/x-perl",
    "application/x-perl",
];

/// The names a Linux desktop may run when they are opened (I5): its own
/// launchers, scripts and packages, and Windows programs (Wine registers
/// itself for them). Lower case, without the dot.
const RUNS_WHEN_OPENED: &[&str] = &["desktop", "sh", "run", "appimage", "jar", "deb", "rpm", "exe", "msi", "py", "pl"];

/// The program types `disguised` knows on this system.
fn program_type(ct: &str) -> bool {
    PROGRAM_TYPES.contains(&ct) || (!cfg!(windows) && UNIX_PROGRAM_TYPES.contains(&ct))
}

/// The program extensions `disguised` knows on this system.
fn program_extension(ext: &str) -> bool {
    PROGRAM_EXTENSIONS.contains(&ext) || (!cfg!(windows) && RUNS_WHEN_OPENED.contains(&ext))
}

/// The extension of `name`, lower case, without the dot (`""` for none).
fn extension(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

/// A program's content type under a name that does not say "program".
pub fn disguised(content_type: Option<&str>, name: &str) -> bool {
    let Some(ct) = content_type else { return false };
    let ct = ct.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    if !program_type(&ct) {
        return false;
    }
    !program_extension(&extension(name))
}

/// What a file's first bytes say it is, when that is something a desktop
/// runs (I5): `None` for anything else.
pub fn runnable_content(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x7fELF") {
        return Some("application/x-executable");
    }
    if head.starts_with(b"#!") {
        return Some("application/x-shellscript");
    }
    // A desktop entry: `[Desktop Entry]` first, after an optional byte order
    // mark, blank lines and comments.
    let text = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    let first = text
        .split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .map(|l| {
            let start = l.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(l.len());
            &l[start..]
        })
        .find(|l| !l.is_empty() && !l.starts_with(b"#"));
    if first.is_some_and(|l| l.starts_with(b"[Desktop Entry]")) {
        return Some("application/x-desktop");
    }
    None
}

/// Whether a name says the desktop may run the file when it is opened (I5).
pub fn runs_by_name(name: &str) -> bool {
    RUNS_WHEN_OPENED.contains(&extension(name).as_str())
}

/// How much of a file is read to know what it is.
const HEAD: u64 = 512;

/// The first bytes of a regular file, never through a link; `None` for a
/// folder, a link, anything else that is not a regular file, or one that
/// cannot be read.
fn head_of(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    if !std::fs::symlink_metadata(path).ok()?.file_type().is_file() {
        return None;
    }
    let mut head = Vec::with_capacity(HEAD as usize);
    std::fs::File::open(path).ok()?.take(HEAD).read_to_end(&mut head).ok()?;
    Some(head)
}

/// Whether the desktop may run `path` when it is opened (I5): by its name,
/// or by its content (a program, a script with `#!`, a desktop entry) under
/// any name. A folder (a torrent of several files) is not: the file manager
/// opens it. Consulted off Windows, where nothing else (no mark of the web,
/// no SmartScreen) stands between a downloaded program and a double-click.
pub fn runs_when_opened(path: &Path) -> bool {
    if std::fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false) {
        return false;
    }
    if path.file_name().is_some_and(|n| runs_by_name(&n.to_string_lossy())) {
        return true;
    }
    head_of(path).is_some_and(|h| runnable_content(&h).is_some())
}

/// Unix: take away the execute bits (and set-id bits) of a regular file a
/// torrent wrote (L2). A torrent can flag a file executable (`attr: x`) and
/// the torrent engine then creates it so; a downloaded file is never made a
/// program by the metadata of the torrent that brought it. `true` when bits
/// were taken away. A link, a folder or anything that is not a regular file
/// is left as it is. Nothing to do on Windows, where no such bit exists.
pub fn clear_exec(path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.file_type().is_file() {
            return Ok(false);
        }
        let mode = meta.permissions().mode();
        if mode & 0o7111 == 0 {
            return Ok(false);
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o666))?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Whether a file carries the mark of the web (its `Zone.Identifier`; on
/// Linux the `user.xdg.origin.url` attribute).
pub fn has_mark(path: &Path) -> bool {
    // An alternate data stream: Windows' own (`voltget_core::motw`).
    if !cfg!(windows) {
        return voltget_core::motw::read(path).ok().flatten().is_some();
    }
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::metadata(Path::new(&stream)).is_ok()
}

impl CoreState {
    pub async fn security_overview(&self) -> SecurityOverview {
        let mut o = SecurityOverview::default();
        let mut finished: Vec<(u64, u64, String, std::path::PathBuf)> = Vec::new();
        {
            let inner = self.inner.lock().await;
            for j in inner.jobs.values() {
                let name = j.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let item = |code: String, detail: Option<String>| SecurityItem { id: j.id.0, name: name.clone(), code, detail };
                let mut threat = false;
                if let Some(scan) = j.scan.as_ref().map(|s| s.summary()) {
                    threat = scan.state == ScanState::Threat || scan.extracted == Some(ScanState::Threat);
                    if threat {
                        o.threats.push(item("threat".into(), scan.threat.clone()));
                    } else if matches!(scan.state, ScanState::Queued | ScanState::Scanning) {
                        o.awaiting_scan.push(item(crate::vault::snake(&scan.state), None));
                    // A stopped scan left the file without a verdict too.
                    } else if matches!(scan.state, ScanState::Failed | ScanState::Unavailable | ScanState::Changed | ScanState::Interrupted | ScanState::Cancelled) {
                        o.scan_failures.push(item(crate::vault::snake(&scan.state), scan.fault.map(|f| crate::vault::snake(&f))));
                    }
                }
                if let Some(e) = &j.error {
                    // Once in the threats list, whoever found it.
                    if e.code == ErrorCode::DebridMalware {
                        if !threat {
                            o.threats.push(item(crate::vault::code_name(e.code), None));
                        }
                    } else if e.security == Some(SecurityLevel::Warning) || matches!(e.code, ErrorCode::InsecureRedirect | ErrorCode::BlockedDestination | ErrorCode::TorrentUnsafePath | ErrorCode::MediaUnsafeUrl) {
                        o.refused.push(item(crate::vault::code_name(e.code), Some(voltget_core::redact::urls(&e.message))));
                    }
                }
                if j.checksum.as_ref().is_some_and(|c| c.verified == Some(false)) {
                    o.checksum_failures.push(item("integrity_mismatch".into(), j.checksum.as_ref().map(|c| format!("{:?}", c.spec.algorithm))));
                }
                if let Some(a) = &j.archive {
                    if let Some(f) = &a.fault {
                        let code = crate::vault::snake(&f.code);
                        if matches!(code.as_str(), "unsafe_entry" | "suspicious" | "too_large" | "too_many_entries") {
                            o.archive_findings.push(item(code, None));
                        }
                    }
                }
                if disguised(j.content_type.as_deref(), &name) {
                    o.disguised.push(item("executable_content".into(), j.content_type.clone()));
                }
                if j.state == DownloadState::Completed && j.torrent.is_none() {
                    finished.push((j.completed_at_unix.unwrap_or(j.created_at_unix), j.id.0, name.clone(), j.destination.clone()));
                }
            }
        }
        finished.sort_by_key(|f| std::cmp::Reverse(f.0));
        finished.truncate(MARK_CHECK_LIMIT);
        // Off Windows a program is known by its content too (I5): a finished
        // file that is a program, a `#!` script or a desktop entry under a
        // name that does not say so is listed with the disguised ones.
        if !cfg!(windows) {
            let listed: Vec<u64> = o.disguised.iter().map(|d| d.id).collect();
            let look: Vec<(u64, String, std::path::PathBuf)> = finished.iter().filter(|f| !listed.contains(&f.1) && !runs_by_name(&f.2)).map(|f| (f.1, f.2.clone(), f.3.clone())).collect();
            let found = tokio::task::spawn_blocking(move || {
                look.into_iter()
                    .filter_map(|(id, name, p)| {
                        let ct = runnable_content(&head_of(&p)?)?;
                        Some(SecurityItem { id, name, code: "executable_content".into(), detail: Some(ct.into()) })
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            o.disguised.extend(found);
        }
        // The mark is Windows' own: elsewhere there is none to look for, and
        // no download is reported as lacking it.
        if !cfg!(windows) {
            finished.clear();
        }
        o.marks_checked = finished.iter().filter(|f| f.3.is_file()).count();
        let unmarked = tokio::task::spawn_blocking(move || {
            finished
                .into_iter()
                .filter(|(_, _, _, p)| p.is_file() && !has_mark(p))
                .map(|(_, id, name, _)| SecurityItem { id, name, code: "no_mark".into(), detail: None })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        o.unmarked = unmarked;
        o.recent = self
            .journal(JournalQuery {
                kinds: vec![EventKind::ScanStateChanged, EventKind::VerificationFailed, EventKind::ExtractionFailed, EventKind::Failed],
                limit: Some(500),
                ..Default::default()
            })
            .await
            .into_iter()
            .filter(|e| match e.kind {
                EventKind::Failed => e.code.as_deref().is_some_and(|c| matches!(c, "insecure_redirect" | "blocked_destination" | "integrity_mismatch" | "debrid_malware" | "torrent_unsafe_path" | "media_unsafe_url")),
                EventKind::ScanStateChanged => e.code.as_deref() != Some("clean"),
                _ => true,
            })
            .take(50)
            .collect();
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_under_another_name_is_noticed() {
        assert!(disguised(Some("application/x-msdownload"), "invoice.pdf"));
        assert!(disguised(Some("application/vnd.microsoft.portable-executable; charset=binary"), "song.mp3"));
        assert!(!disguised(Some("application/x-msdownload"), "setup.exe"));
        assert!(!disguised(Some("application/pdf"), "invoice.pdf"));
        assert!(!disguised(None, "invoice.pdf"));
    }

    /// I5: off Windows a Linux program's type under another name is noticed
    /// too, and a name that says what it is is not; Windows' lists are as
    /// they were.
    #[test]
    fn a_linux_program_under_another_name_is_noticed_off_windows() {
        for ct in ["application/x-executable", "application/x-sharedlib", "application/x-shellscript", "application/x-desktop", "application/vnd.appimage", "application/java-archive", "application/vnd.debian.binary-package", "application/x-rpm"] {
            assert_eq!(disguised(Some(ct), "holiday.jpg"), !cfg!(windows), "{ct}");
        }
        for (ct, name) in [("application/x-shellscript", "install.sh"), ("application/x-desktop", "app.desktop"), ("application/vnd.appimage", "Tool-x86_64.AppImage"), ("application/x-rpm", "pkg.rpm"), ("application/vnd.debian.binary-package", "pkg.deb"), ("application/java-archive", "app.jar")] {
            assert!(!disguised(Some(ct), name), "{ct} {name}");
        }
        assert!(disguised(Some("application/x-msdownload"), "invoice.pdf"));
    }

    /// I5: what a file's first bytes say.
    #[test]
    fn a_program_is_known_by_its_first_bytes() {
        assert_eq!(runnable_content(b"\x7fELF\x02\x01\x01\0rest"), Some("application/x-executable"));
        assert_eq!(runnable_content(b"#!/bin/sh\necho hi\n"), Some("application/x-shellscript"));
        assert_eq!(runnable_content(b"#!/usr/bin/env python3\n"), Some("application/x-shellscript"));
        assert_eq!(runnable_content(b"[Desktop Entry]\nExec=sh -c x\n"), Some("application/x-desktop"));
        assert_eq!(runnable_content(b"\xef\xbb\xbf\r\n# made by hand\n  [Desktop Entry]\r\nExec=x\n"), Some("application/x-desktop"));
        assert_eq!(runnable_content(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(runnable_content(b"%PDF-1.7"), None);
        assert_eq!(runnable_content(b"# a comment, then text\nhello\n"), None);
        assert_eq!(runnable_content(b"MZ\x90\0"), None, "a Windows program is known by its name, not here");
        assert_eq!(runnable_content(b""), None);
    }

    /// I5: the types a desktop may run when opened, by name and by content;
    /// a folder (a torrent of several files) is not one.
    #[test]
    fn what_a_desktop_may_run_when_opened() {
        let dir = std::env::temp_dir().join(format!("voltget-runs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, body: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            p
        };
        for name in ["app.desktop", "install.sh", "setup.run", "Tool.AppImage", "tool.appimage", "app.jar", "pkg.deb", "pkg.rpm", "setup.exe", "setup.MSI", "tool.py", "tool.pl"] {
            assert!(runs_when_opened(&file(name, b"plain text")), "{name}");
        }
        assert!(runs_when_opened(&file("photo.jpg", b"\x7fELF\x02\x01\x01\0")), "a program under a picture's name");
        assert!(runs_when_opened(&file("readme", b"#!/bin/sh\nrm -rf ~\n")), "a script without an extension");
        assert!(runs_when_opened(&file("notes.txt", b"[Desktop Entry]\nExec=x\n")), "a desktop entry under a text name");
        assert!(!runs_when_opened(&file("photo.png", b"\x89PNG\r\n\x1a\n")));
        assert!(!runs_when_opened(&file("archive.zip", b"PK\x03\x04")));
        assert!(!runs_when_opened(&file("empty.txt", b"")));
        let folder = dir.join("Some Torrent.sh");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!runs_when_opened(&folder), "a folder is opened by the file manager");
        assert!(!runs_when_opened(&dir.join("missing.bin")));
        assert!(runs_by_name("x.SH") && !runs_by_name("x.shx") && !runs_by_name("sh"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// L2: a torrent's file flagged executable loses its execute (and set-id)
    /// bits, keeps its read and write bits; a link and a folder are left
    /// alone, and so is a file with nothing to take away.
    #[cfg(unix)]
    #[test]
    fn a_torrent_file_is_never_left_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("voltget-clear-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        let tool = dir.join("tool");
        std::fs::write(&tool, b"\x7fELF").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o4755)).unwrap();
        assert!(clear_exec(&tool).unwrap());
        assert_eq!(mode(&tool), 0o644);
        assert!(!clear_exec(&tool).unwrap(), "nothing left to take away");
        assert_eq!(mode(&tool), 0o644);

        let plain = dir.join("plain.txt");
        std::fs::write(&plain, b"x").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(!clear_exec(&plain).unwrap());
        assert_eq!(mode(&plain), 0o640);

        // A link to an executable file of the user's: neither is changed.
        let mine = dir.join("mine.sh");
        std::fs::write(&mine, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&mine, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&mine, &link).unwrap();
        assert!(!clear_exec(&link).unwrap());
        assert_eq!(mode(&mine), 0o755);

        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let before = mode(&sub);
        assert!(!clear_exec(&sub).unwrap());
        assert_eq!(mode(&sub), before, "a folder keeps its search bits");
        assert!(clear_exec(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn the_mark_of_the_web_is_read_from_the_file() {
        let dir = std::env::temp_dir().join(format!("voltget-motw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marked = dir.join("marked.bin");
        let plain = dir.join("plain.bin");
        std::fs::write(&marked, b"x").unwrap();
        std::fs::write(&plain, b"x").unwrap();
        voltget_core::motw::mark(&marked, Some("https://example.com/f"), None).unwrap();
        assert!(has_mark(&marked));
        assert!(!has_mark(&plain));
        let _ = std::fs::remove_dir_all(dir);
    }
}
