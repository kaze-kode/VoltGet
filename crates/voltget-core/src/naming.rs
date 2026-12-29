// SPDX-License-Identifier: AGPL-3.0-only
//! Turning untrusted names into safe ones.
//!
//! Three sources want to name the output file: the user, the URL path, and the
//! origin's `Content-Disposition`. Two of those three are attacker-controlled,
//! and the third is only as trustworthy as the shell that passed it in. So they
//! all funnel through [`sanitise_file_name`], and the guarantee it provides is
//! the one the rest of the engine relies on:
//!
//! > `dir.join(sanitise_file_name(anything))` is inside `dir`.
//!
//! This lives in the engine rather than in the application API on purpose. It
//! used to sit in `voltget-app-api`, which was fine while the shell was the only
//! thing that named files — but the engine learns the origin's suggested name
//! during the probe, after the shell has handed over control. A second copy of
//! the rules down here would be a second copy to keep correct, and the one that
//! sees hostile input most often would have been the newer, less-tested one.

use std::path::{Path, PathBuf};

/// Reduce a name to exactly one safe path component.
///
/// Both the frontend's input and a `Content-Disposition` header are untrusted.
/// The guarantee here is narrow and deliberate: the result contains no path
/// separator and is never `.` or `..`, so `dir.join(result)` cannot land
/// outside `dir` whatever was passed in.
pub fn sanitise_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            // Separators first — this is the part that prevents traversal.
            // The rest are characters Windows refuses in a file name.
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            // A direction override turns `invoice<U+202E>fdp.exe` into a name
            // that reads as `invoice.pdf` in VoltGet, in Explorer and in
            // every file dialog — and an origin chooses this name. The
            // archive and torrent paths refuse the same characters outright;
            // here the name is only a suggestion, so it is defused instead.
            c if crate::paths::is_deceptive(c) => '_',
            c => c,
        })
        .collect();

    // Windows silently drops trailing dots and spaces, so "evil.exe. " and
    // "evil.exe" open the same file. Do it here, visibly, rather than let the
    // name the user was shown differ from the name on disk.
    //
    // Leading dots are kept: ".gitignore" is a legitimate name, and trimming
    // both ends would quietly rename it.
    let trimmed = cleaned.trim_start().trim_end_matches(['.', ' ', '\t']);

    // These two survive the character map intact and still name a directory.
    let trimmed = match trimmed {
        "" | "." | ".." => "download",
        other => other,
    };

    // NTFS caps a component at 255 UTF-16 units. Stay well inside it, and cut
    // on a character boundary rather than splitting a multi-byte character.
    // Cut first: what is left can be a device name the whole was not
    // ("LPT9", then spaces past the limit, then anything).
    const MAX: usize = 200;
    let out = cut_to(trimmed, MAX);

    // DOS device names are not files. Opening "NUL" or "COM1" talks to a
    // device, and an extension does not save you — "nul.txt" is still NUL.
    let stem = out.split('.').next().unwrap_or(&out);
    if is_reserved_device_name(stem) {
        // Starting with `_`, it can no longer be one, whatever a cut leaves.
        cut_to(&format!("_{out}"), MAX)
    } else {
        out
    }
}

/// `name` cut to at most `max` bytes on a character boundary, without the
/// trailing dots and spaces a cut can leave ("download" if nothing is left).
fn cut_to(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    let cut = (0..=max).rev().find(|i| name.is_char_boundary(*i)).unwrap_or(0);
    let tidied = name[..cut].trim_end_matches(['.', ' ']);
    if tidied.is_empty() {
        "download".to_string()
    } else {
        tidied.to_string()
    }
}

fn is_reserved_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT")),
            Some(n) if n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9')
        )
}

/// Derive a file name from a URL path.
///
/// The fallback when nothing better is available. Query and fragment are
/// dropped first, because `file.zip?token=abc` is not a name anybody wants,
/// and the segment that is left is percent-decoded: a URL path spells a
/// space `%20`, and `Season%201.zip` is not what the file is called.
///
/// Decoding happens here and sanitising happens in the callers, which is the
/// order that matters and the same one [`destination_with_origin_name`]
/// documents: decoding can produce separators and control characters that
/// are simply not visible in the encoded form, so a sanitiser run first
/// would be inspecting the wrong string. The split on `/` is also done
/// first, so a `%2F` cannot introduce a path separator that is then obeyed.
pub fn file_name_from_url(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let last = without_query
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("download");
    if last.is_empty() {
        "download".to_string()
    } else {
        percent_decode(last)
    }
}

/// The name a download is saved under when its origin suggests none: the last
/// address it was redirected to names the file, as a browser names it
/// (`…/7z2408-x64.exe`, not the `/download` link or the `?product=` query that
/// led there). The address the download was given keeps its own name only
/// when the last one names nothing better: no extension there while the given
/// one has one, as a CDN's opaque object id does. Not sanitised (the callers
/// sanitise, after decoding).
pub fn name_after_redirects(requested_url: &str, final_url: &str) -> String {
    let given = file_name_from_url(requested_url);
    let landed = file_name_from_url(final_url);
    if has_extension(&landed) || !has_extension(&given) {
        landed
    } else {
        given
    }
}

/// A short alphanumeric extension: `.exe`, `.tar.gz`'s `.gz`, not `.com/x` or a trailing dot.
fn has_extension(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && (1..=10).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Percent-decode, but only where doing so is unambiguous.
///
/// Two things are deliberately left alone. A `%` that does not begin a
/// well-formed triple is a literal `%`, because plenty of names contain one
/// and were never encoded at all. And a triple sequence that does not come
/// out as UTF-8 is left in its encoded form rather than replaced with `?`
/// characters: an unreadable name is worse than an ugly one, and the bytes
/// are at least still recoverable from it.
fn percent_decode(name: &str) -> String {
    if !name.contains('%') {
        return name.to_string();
    }
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| {
                let hex = |b: u8| (b as char).to_digit(16);
                Some((hex(bytes[i + 1])? * 16 + hex(bytes[i + 2])?) as u8)
            })
            .flatten();
        match decoded {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| name.to_string())
}

/// Re-point `destination` at a name the origin suggested, keeping the directory.
///
/// Only the file name moves. The parent is taken from the destination the
/// caller already chose and is never derived from the header, so an origin
/// cannot redirect the write anywhere — the worst it can do is pick a different
/// name inside a directory the user already selected.
///
/// Sanitisation happens here, *after* the header has been decoded. That order
/// is the whole point: percent-decoding can produce separators, control
/// characters and reserved device names that simply are not visible in the
/// encoded form, so a sanitiser applied before decoding would be inspecting the
/// wrong string.
pub fn destination_with_origin_name(destination: &Path, suggested: &str) -> PathBuf {
    let safe = sanitise_file_name(suggested);
    match destination.parent() {
        Some(dir) => dir.join(safe),
        // A bare relative name with no parent: `Path::parent` gives `""`,
        // so this arm only fires for a root path, where keeping what we
        // have beats writing to the root of a volume.
        None => destination.to_path_buf(),
    }
}

/// Whether something already lives at `path`: a file (finished, partial, or
/// the user's own), or a resume manifest for one. A new download is not
/// pointed at such a path: it would finish beside what is there, under
/// another name than the one the user was shown.
pub fn path_in_use(path: &Path) -> bool {
    path.exists()
        || crate::partial::part_path(path).exists()
        || crate::resume::ResumeStore::for_destination(path).manifest_path().exists()
}

/// Whether anything at all is at `path`, a link that leads nowhere included.
pub fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `name (n).ext`, the way browsers number a second copy. A `.tar.*` archive
/// keeps its double extension together: `backup (1).tar.gz`.
pub fn numbered(path: &Path, n: u32) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    let split = lower
        .find(".tar.")
        .filter(|&i| i > 0)
        .or_else(|| lower.rfind('.').filter(|&i| i > 0));
    let (stem, ext) = match split {
        Some(i) => name.split_at(i),
        None => (name.as_str(), ""),
    };
    path.with_file_name(format!("{stem} ({n}){ext}"))
}

/// The first of `path`, `path (1)`, `path (2)` … for which `taken` is false.
///
/// Gives up after 9999 and returns the last candidate, which `taken` still
/// rejects; the caller treats that as a collision it cannot resolve.
pub fn first_free(path: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    if !taken(path) {
        return path.to_path_buf();
    }
    let mut last = path.to_path_buf();
    for n in 1..=9999 {
        last = numbered(path, n);
        if !taken(&last) {
            return last;
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Found by the final gate's fuzzing (50,000 cases): a name that becomes a
    /// device name only once it is cut to length (`LPT9`, then spaces past
    /// the limit) was checked before the cut and came out as `LPT9`.
    #[test]
    fn a_name_cut_to_length_never_becomes_a_device_name() {
        for device in ["LPT9", "con", "Nul.txt", "COM1.tar"] {
            let raw = format!("{device}{}x", " ".repeat(400));
            let safe = sanitise_file_name(&raw);
            let stem = safe.split('.').next().unwrap();
            assert!(!is_reserved_device_name(stem), "{raw:?} became {safe:?}");
            assert!(safe.len() <= 200, "{} bytes", safe.len());
            assert_eq!(sanitise_file_name(&safe), safe, "not idempotent for {raw:?}");
        }
    }

    #[test]
    fn a_second_copy_is_numbered_like_a_browser_would() {
        let p = Path::new("C:/dl/report.pdf");
        assert_eq!(numbered(p, 1), Path::new("C:/dl/report (1).pdf"));
        assert_eq!(numbered(Path::new("C:/dl/README"), 2), Path::new("C:/dl/README (2)"));
        assert_eq!(numbered(Path::new("C:/dl/backup.tar.gz"), 1), Path::new("C:/dl/backup (1).tar.gz"));
        // A leading dot is part of the name, not an extension.
        assert_eq!(numbered(Path::new("C:/dl/.env"), 1), Path::new("C:/dl/.env (1)"));
        let taken = [Path::new("C:/dl/report.pdf").to_path_buf(), Path::new("C:/dl/report (1).pdf").to_path_buf()];
        assert_eq!(first_free(p, |c| taken.iter().any(|t| t == c)), Path::new("C:/dl/report (2).pdf"));
        assert_eq!(first_free(Path::new("C:/dl/new.bin"), |_| false), Path::new("C:/dl/new.bin"));
    }

    #[test]
    fn a_partial_download_counts_as_in_use_even_before_its_file_exists() {
        let dir = std::env::temp_dir().join(format!("voltget-naming-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("movie.mkv");
        assert!(!path_in_use(&file));
        std::fs::write(&file, b"done").unwrap();
        assert!(path_in_use(&file), "a finished file");
        std::fs::remove_file(&file).unwrap();
        let store = crate::resume::ResumeStore::for_destination(&file);
        std::fs::write(store.manifest_path(), b"{}").unwrap();
        assert!(path_in_use(&file), "a resume manifest without its data file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_names_come_from_the_url_path() {
        assert_eq!(file_name_from_url("https://a.example/dir/f.bin"), "f.bin");
        assert_eq!(
            file_name_from_url("https://a.example/dir/f.bin?token=x#frag"),
            "f.bin"
        );
        assert_eq!(file_name_from_url("https://a.example/dir/"), "dir");
    }

    #[test]
    fn a_url_path_is_percent_decoded_before_it_becomes_a_name() {
        // A URL path spells a space `%20`. Left alone it shows the user
        // `Season%201.zip`, and an archive of that name extracts into a
        // folder called `Season%201` as well.
        assert_eq!(file_name_from_url("https://a.example/Season%201.zip"), "Season 1.zip");
        assert_eq!(file_name_from_url("https://a.example/d/%D9%85%D9%84%D9%81.zip"), "\u{645}\u{644}\u{641}.zip");
        assert_eq!(file_name_from_url("https://a.example/a%2Bb%26c.bin"), "a+b&c.bin");

        // A `%` that begins nothing is a `%`. Names really do contain them,
        // and they were never encoded.
        assert_eq!(file_name_from_url("https://a.example/100%.zip"), "100%.zip");
        assert_eq!(file_name_from_url("https://a.example/50%zz.zip"), "50%zz.zip");
        assert_eq!(file_name_from_url("https://a.example/trailing%2.zip"), "trailing%2.zip");
        assert_eq!(file_name_from_url("https://a.example/ends-with%"), "ends-with%");
        // `%2525` decodes once, not twice.
        assert_eq!(file_name_from_url("https://a.example/a%2525b"), "a%25b");

        // Bytes that are not UTF-8 stay encoded rather than becoming `?`.
        assert_eq!(file_name_from_url("https://a.example/caf%E9.zip"), "caf%E9.zip");

        // And decoding cannot smuggle a separator through: it happens after
        // the split on `/`, and the callers sanitise after that again.
        assert_eq!(file_name_from_url("https://a.example/a%2F..%2Fb.zip"), "a/../b.zip");
        assert_eq!(sanitise_file_name(&file_name_from_url("https://a.example/a%2F..%2Fb.zip")), "a_.._b.zip");
        assert_eq!(sanitise_file_name(&file_name_from_url("https://a.example/%2E%2E%2F%2E%2E%2Fpasswd")), ".._.._passwd");
        // The property, rather than the spelling: one component, always.
        for encoded in ["%2E%2E%2F%2E%2E%2Fpasswd", "%2E%2E%5C%2E%2E%5Cwin.ini", "a%2Fb", "%2F%2F%2F"] {
            let out = sanitise_file_name(&file_name_from_url(&format!("https://a.example/{encoded}")));
            assert_eq!(std::path::Path::new(&out).components().count(), 1, "{encoded} -> {out}");
        }
        assert_eq!(sanitise_file_name(&file_name_from_url("https://a.example/%00evil")), "_evil");
        assert_eq!(sanitise_file_name(&file_name_from_url("https://a.example/NUL%2Etxt")), "_NUL.txt");
    }

    #[test]
    fn sanitising_removes_every_path_separator() {
        // The property that matters: whatever goes in, exactly one path
        // component comes out.
        for hostile in ["../../etc/passwd", "..\\..\\windows\\system32", "C:\\evil.exe", "/etc/shadow", "....//....//x", "a\0b", "  ", "...", ".", "..", ""] {
            let out = sanitise_file_name(hostile);
            assert!(!out.is_empty(), "{hostile:?} produced an empty name");
            assert!(!out.contains('/') && !out.contains('\\'), "{hostile:?} -> {out:?} still contains a separator");
            assert!(out != "." && out != "..", "{hostile:?} -> {out:?}");
            let base = Path::new("C:\\downloads");
            assert_eq!(base.join(&out).components().count(), base.components().count() + 1, "{hostile:?} -> {out:?}");
        }
        assert_eq!(sanitise_file_name("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(sanitise_file_name("C:\\evil.exe"), "C__evil.exe");
        assert_eq!(sanitise_file_name("normal name.bin"), "normal name.bin");
    }

    #[test]
    fn sanitising_keeps_legitimate_names_intact() {
        assert_eq!(sanitise_file_name(".gitignore"), ".gitignore");
        assert_eq!(sanitise_file_name("archive.tar.gz"), "archive.tar.gz");
        assert_eq!(sanitise_file_name("رسالة.pdf"), "رسالة.pdf");
        assert_eq!(sanitise_file_name("日本語.mkv"), "日本語.mkv");
        assert_eq!(sanitise_file_name("Mötley Crüe – 01.flac"), "Mötley Crüe – 01.flac");
    }

    #[test]
    fn a_name_that_reads_as_something_else_is_defused() {
        // The same characters `paths::check_component` refuses for an entry
        // inside an archive. A name an origin supplies cannot be refused
        // without refusing the download, so each one becomes an underscore
        // and the name reads as what it is.
        assert_eq!(sanitise_file_name("invoice\u{202e}fdp.exe"), "invoice_fdp.exe");
        assert_eq!(sanitise_file_name("a\u{2066}b\u{2069}c.bin"), "a_b_c.bin");
        assert_eq!(sanitise_file_name("zero\u{200b}width.txt"), "zero_width.txt");
        assert_eq!(sanitise_file_name("\u{feff}bom.txt"), "_bom.txt");
        for c in ['\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2069}'] {
            let out = sanitise_file_name(&format!("a{c}b.txt"));
            assert!(!out.chars().any(crate::paths::is_deceptive), "{c:?} survived as {out:?}");
        }
    }

    #[test]
    fn reserved_device_names_are_defused() {
        assert_eq!(sanitise_file_name("CON"), "_CON");
        assert_eq!(sanitise_file_name("nul.txt"), "_nul.txt");
        assert_eq!(sanitise_file_name("COM1"), "_COM1");
        assert_eq!(sanitise_file_name("LPT9.dat"), "_LPT9.dat");
        // Not reserved — only COM1..COM9 and LPT1..LPT9 are.
        assert_eq!(sanitise_file_name("COM10"), "COM10");
        assert_eq!(sanitise_file_name("console.log"), "console.log");
    }

    #[test]
    fn trailing_dots_and_spaces_are_removed() {
        assert_eq!(sanitise_file_name("evil.exe. . "), "evil.exe");
        assert_eq!(sanitise_file_name("report.pdf "), "report.pdf");
    }

    #[test]
    fn a_very_long_name_is_cut_on_a_character_boundary() {
        let long = "م".repeat(400);
        let out = sanitise_file_name(&long);
        assert!(out.len() <= 200);
        // The real assertion: it is still valid UTF-8 with no partial char.
        assert!(out.chars().all(|c| c == 'م'));
    }

    /// A downloads folder of the system the test runs on (`\\` separates
    /// folders on Windows only).
    fn downloads() -> std::path::PathBuf {
        std::path::PathBuf::from(if cfg!(windows) { "C:\\Users\\me\\Downloads" } else { "/home/me/Downloads" })
    }

    #[test]
    fn an_origin_name_can_only_change_the_name_not_the_directory() {
        let folder = downloads();
        let dest = &folder.join("from-url.bin");

        let moved = destination_with_origin_name(dest, "report.pdf");
        assert_eq!(moved, folder.join("report.pdf"));

        // The header cannot climb out, whatever it contains. These arrive here
        // already reduced to a segment by the Content-Disposition parser; this
        // asserts the second line of defence holds even if it did not.
        for hostile in [
            "../../../../Windows/System32/evil.dll",
            "..\\..\\evil.exe",
            "C:\\Windows\\evil.exe",
            "/etc/passwd",
            "..",
            ".",
            "",
        ] {
            let got = destination_with_origin_name(dest, hostile);
            assert_eq!(got.parent(), Some(folder.as_path()), "{hostile:?} escaped the directory");
            let name = got.file_name().unwrap().to_string_lossy();
            assert!(!name.contains('/') && !name.contains('\\'), "{name}");
            assert!(name != ".." && name != ".", "{name}");
        }
    }

    #[test]
    fn an_origin_name_is_sanitised_after_it_is_decoded() {
        let folder = downloads();
        let dest = &folder.join("from-url.bin");
        // What a decoded `filename*=UTF-8''%2E%2E%2Fevil.exe` looks like by the
        // time it reaches this function if the parser were ever bypassed.
        let got = destination_with_origin_name(dest, "../evil.exe");
        assert_eq!(
            got,
            folder.join(".._evil.exe"),
            "the separator must be neutralised, not obeyed"
        );
        // Reserved device names survive decoding too.
        let got = destination_with_origin_name(dest, "NUL.txt");
        assert_eq!(got.file_name().unwrap(), "_NUL.txt");
    }

    #[test]
    fn a_redirect_names_the_file_unless_it_names_nothing_better() {
        let n = name_after_redirects;
        assert_eq!(n("https://sf.example/projects/x/files/7z.exe/download", "https://mirror.example/x/7z2408-x64.exe?viasf=1"), "7z2408-x64.exe");
        assert_eq!(n("https://dl.example/?product=stub&os=win", "https://cdn.example/pub/Firefox%20Installer.exe"), "Firefox Installer.exe");
        // An opaque object id does not replace a real name.
        assert_eq!(n("https://h.example/files/report.pdf", "https://cdn.example/objects/9f8e7d6c"), "report.pdf");
        // Neither has an extension: the last address, as a browser.
        assert_eq!(n("https://h.example/latest", "https://h.example/build-1234"), "build-1234");
        // No redirect: the given address's name.
        assert_eq!(n("https://h.example/a/file.zip", "https://h.example/a/file.zip"), "file.zip");
        assert!(!has_extension("download.") && !has_extension(".gitignore") && has_extension("a.tar.gz"));
    }
}
