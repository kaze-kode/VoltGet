// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase C: the engine's parsers of untrusted input, fuzzed
//! (`test-support/fuzz/mutate.rs`; `FUZZ_ITERS` cases per target).
//!
//! Each target states what may come out, not only that nothing panics:
//! * `Content-Range`: a parsed range lies inside its total, and round-trips;
//! * `Content-Disposition` and URL names: once sanitised, exactly one path
//!   component inside the folder, never `.`/`..`, no separator, control or
//!   direction-override character, no trailing dot or space, at most 200 bytes;
//! * persisted resume state (manifest + written journal), corrupted at will:
//!   what loads is canonical, inside the resource, and counts each byte once;
//! * a request built from any address string does not panic.
//!
//! And one check against Windows itself: a sanitised name, created in an empty
//! folder, is one ordinary file of that name there (not a device, not a stream).

#[path = "../../../test-support/fuzz/mutate.rs"]
mod mutate;

use std::path::{Component, Path, PathBuf};

use voltget_core::naming::{file_name_from_url, sanitise_file_name};
use voltget_core::probe::content_disposition::suggested_file_name;
use voltget_core::probe::identity::{parse_content_range, ResourceIdentity, Validator};
use voltget_core::resume::{BootStamp, ResumeManifest, ResumeStore};
use voltget_core::scheduler::{ByteRange, RangeSet};
use voltget_core::session::DownloadRequest;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// What `sanitise_file_name` promises, checked on its output.
fn assert_safe_component(name: &str, from: &str) {
    let dir = Path::new("C:\\proof\\dir");
    let joined = dir.join(name);
    assert_eq!(joined.parent(), Some(dir), "{from:?} -> {name:?} left the folder");
    let parts: Vec<Component> = Path::new(name).components().collect();
    assert!(matches!(parts.as_slice(), [Component::Normal(_)]), "{from:?} -> {name:?} is not one plain component");
    assert!(name != "." && name != "..", "{from:?} -> {name:?}");
    assert!(!name.is_empty(), "{from:?} -> empty name");
    for c in name.chars() {
        assert!(!matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'), "{from:?} -> {name:?} keeps {c:?}");
        assert!((c as u32) >= 0x20, "{from:?} -> {name:?} keeps a control character");
        assert!(!voltget_core::paths::is_deceptive(c), "{from:?} -> {name:?} keeps a deceptive character {c:?}");
    }
    assert!(!name.ends_with('.') && !name.ends_with(' '), "{from:?} -> {name:?} ends in a dot or space");
    assert!(name.len() <= 200, "{from:?} -> {} bytes", name.len());
}

const NAME_DICT: &[&[u8]] = &[
    b"..", b"/", b"\\", b"CON", b"nul", b"COM1", b"LPT9", b"COM\xc2\xb9", b"CONIN$", b"CONOUT$", b".txt", b" ", b".",
    b"\xe2\x80\xae", b"\xe2\x81\xa6", b"%2F", b"%2e%2e", b"%00", b"%E2%80%AE", b"\x00", b":stream", b"::$DATA",
    b"\xd8\xb9\xd8\xb1\xd8\xa8\xd9\x8a", b"\xe6\x97\xa5\xe6\x9c\xac", b"\xf0\x9f\x98\x80", b"e\xcc\x81",
];

#[test]
fn content_range_parses_only_ranges_inside_their_total() {
    let seeds: &[&[u8]] = &[b"bytes 0-99/100", b"bytes 100-199/1000", b"bytes */1000", b"bytes 0-0/1", b"bytes 5-4/10", b" bytes  1 - 2 / 3 "];
    mutate::fuzz("content-range", seeds, &[b"bytes", b"-", b"/", b"*", b" "], 4096, |b| {
        let s = text(b);
        match parse_content_range(&s) {
            Some(cr) => {
                assert!(cr.range.start < cr.range.end, "{s:?} gave an empty range {cr:?}");
                assert!(cr.range.end <= cr.total, "{s:?} gave a range past its total {cr:?}");
                let again = format!("bytes {}-{}/{}", cr.range.start, cr.range.end - 1, cr.total);
                assert_eq!(parse_content_range(&again), Some(cr), "{s:?} does not round-trip");
                true
            }
            None => false,
        }
    });
}

#[test]
fn content_disposition_names_are_safe_once_sanitised() {
    let seeds: &[&[u8]] = &[
        b"attachment; filename=\"report.pdf\"",
        b"attachment; filename*=UTF-8''%E2%82%AC%20rates.txt",
        b"inline; filename=\"a.zip\"; filename*=utf-8''b%20c.zip",
        b"attachment; filename=\"..\\\\..\\\\evil.exe\"",
        b"attachment; filename*=iso-8859-1'en'%A3%20rates",
        b"attachment; filename=CON.txt",
    ];
    let mut dict = NAME_DICT.to_vec();
    dict.extend_from_slice(&[b"filename=", b"filename*=", b"UTF-8''", b"; ", b"\""]);
    mutate::fuzz("content-disposition", seeds, &dict, 4096, |b| {
        let Ok(hv) = http::HeaderValue::from_bytes(b) else { return false };
        match suggested_file_name(Some(&hv)) {
            Some(raw) => {
                let safe = sanitise_file_name(&raw);
                assert_safe_component(&safe, &raw);
                assert_eq!(sanitise_file_name(&safe), safe, "sanitising {raw:?} twice changed it");
                true
            }
            None => false,
        }
    });
}

#[test]
fn any_name_sanitises_to_one_safe_component() {
    let seeds: &[&[u8]] = &[b"report.pdf", b"..", b"a/b\\c:d", b"CON", b"com1.txt", b"x. . .", b"   lead", b".gitignore", b"invoice\xe2\x80\xaefdp.exe"];
    mutate::fuzz("sanitise", seeds, NAME_DICT, 2048, |b| {
        let raw = text(b);
        let safe = sanitise_file_name(&raw);
        assert_safe_component(&safe, &raw);
        assert_eq!(sanitise_file_name(&safe), safe, "sanitising {raw:?} twice changed it");
        true
    });
}

/// What `paths::vet_entry` promises for an archive's or a torrent's entry:
/// components that, joined under any folder, stay inside it and name
/// ordinary files Windows stores as written.
#[test]
fn vetted_entry_paths_stay_inside_and_are_storable() {
    let seeds: &[&[u8]] = &[b"sub\\file.txt", b"a/b/c.bin", b"..\\..\\escape.txt", b"C:\\Windows\\x", b"\\\\server\\share\\x", b"/etc/passwd", b"dir/CON.txt", b"x. ", b"evil\xe2\x80\xaegpj.exe", b"a//b"];
    mutate::fuzz("vet-entry", seeds, NAME_DICT, 4096, |b| {
        let raw = text(b);
        match voltget_core::paths::vet_entry(&raw) {
            Ok(parts) => {
                assert!(!parts.is_empty(), "{raw:?} vetted to nothing");
                let root = Path::new("C:\\proof\\root");
                let mut joined = root.to_path_buf();
                for p in &parts {
                    assert_eq!(sanitise_like_vet(p), Ok(()), "{raw:?} kept component {p:?}");
                    joined.push(p);
                }
                assert!(joined.starts_with(root), "{raw:?} left the root: {}", joined.display());
                assert_eq!(joined.components().count(), root.components().count() + parts.len(), "{raw:?} components merged or split on join");
                true
            }
            Err(_) => false,
        }
    });
}

/// A vetted component: one plain name Windows stores exactly.
fn sanitise_like_vet(p: &str) -> Result<(), String> {
    if p.is_empty() || p == "." || p == ".." {
        return Err("empty or dot".into());
    }
    if let Some(c) = p.chars().find(|&c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) < 0x20 || voltget_core::paths::is_deceptive(c)) {
        return Err(format!("character {c:?}"));
    }
    if p.ends_with('.') || p.ends_with(' ') {
        return Err("trailing dot or space".into());
    }
    let parts: Vec<Component> = Path::new(p).components().collect();
    if !matches!(parts.as_slice(), [Component::Normal(_)]) {
        return Err("not one plain component".into());
    }
    Ok(())
}

#[test]
fn url_derived_names_are_safe_once_sanitised() {
    let seeds: &[&[u8]] = &[b"https://h/a/b/file.zip?x=1#f", b"https://h/", b"https://h/%2e%2e/%2F", b"https://h/dir/Season%201.mkv", b"ftp://h/x%00y"];
    mutate::fuzz("url-name", seeds, NAME_DICT, 2048, |b| {
        let raw = file_name_from_url(&text(b));
        assert_safe_component(&sanitise_file_name(&raw), &raw);
        true
    });
}

#[test]
fn a_request_from_any_address_string_never_panics() {
    let seeds: &[&[u8]] = &[b"https://example.com/f.bin", b"http://[::1]:8080/x", b"ftp://u:p@h/f", b"https://xn--bcher-kva.example/", b"http://127.0.0.1:0/", b"file:///C:/x", b"https://h:99999/"];
    mutate::fuzz("request-url", seeds, &[b"://", b"@", b"[", b"]", b":", b"%", b"#", b"?", b"xn--"], 2048, |b| {
        DownloadRequest::new(text(b), "C:\\proof\\out.bin").is_ok()
    });
}

/// A boot every case's journal and load agree on.
const BOOT: BootStamp = BootStamp { boot_id: Some(7), boot_unix_ms: 1_000 };

fn seed_state(dir: &Path, size: u64, committed: &[(u64, u64)], written: &[(u64, u64)], mirror: &[(u64, u64)]) -> Vec<u8> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let dest = dir.join("f.bin");
    let store = ResumeStore::for_destination(&dest);
    let identity = ResourceIdentity {
        final_url: "https://example.com/f.bin".into(),
        size,
        validator: Validator::Strong("\"v1\"".into()),
        content_type: None,
        range_capable: true,
    };
    let mut m = ResumeManifest::new("dl-1", "https://example.com/f.bin", identity, dest.clone());
    let set = |v: &[(u64, u64)]| RangeSet::from_unsorted(v.iter().map(|&(a, b)| ByteRange::new(a, b)).collect());
    m.set_committed(set(committed));
    m.mirror_written = set(mirror);
    rt.block_on(store.save(&m)).unwrap();
    rt.block_on(store.save_written_from(&m, &set(written), &set(mirror), BOOT)).unwrap();
    let mut blob = std::fs::read(store.manifest_path()).unwrap();
    blob.push(0);
    blob.extend(std::fs::read(store.written_path()).unwrap());
    for p in store.written_paths() {
        let _ = std::fs::remove_file(p);
    }
    blob
}

fn canonical(set: &RangeSet) -> bool {
    set.as_slice().windows(2).all(|w| w[0].end < w[1].start) && set.iter().all(|r| r.start < r.end)
}

#[test]
fn corrupted_resume_state_loads_canonical_or_not_at_all() {
    let dir: PathBuf = std::env::temp_dir().join(format!("voltget-proof-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let seeds = [
        seed_state(&dir, 1000, &[(0, 100), (200, 300)], &[(100, 150)], &[]),
        seed_state(&dir, 10_000, &[(0, 4096)], &[(4096, 9000)], &[(1000, 2000)]),
        seed_state(&dir, 1 << 40, &[], &[(0, 1 << 30)], &[(0, 1 << 20)]),
    ];
    let seed_refs: Vec<&[u8]> = seeds.iter().map(Vec::as_slice).collect();
    let dict: &[&[u8]] = &[b"\"start\":", b"\"end\":", b"},{", b"[]", b"\"committed\":", b"\"mirror_written\":", b"\"written\":", b"18446744073709551615", b"\x00"];
    let work = dir.clone();
    let stats = mutate::fuzz("resume-state", &seed_refs, dict, 1 << 16, move |b| {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let store = ResumeStore::for_destination(work.join("f.bin"));
        for p in store.written_paths() {
            let _ = std::fs::remove_file(p);
        }
        let (manifest, journal) = match b.iter().position(|&x| x == 0) {
            Some(i) => (&b[..i], &b[i + 1..]),
            None => (b, &[][..]),
        };
        std::fs::write(store.manifest_path(), manifest).unwrap();
        if !journal.is_empty() {
            std::fs::write(store.written_path(), journal).unwrap();
        }
        match rt.block_on(store.load_with_written(Some(BOOT))) {
            Ok(Some(m)) => {
                let size = m.identity.size;
                assert!(canonical(&m.committed), "committed not canonical: {:?}", m.committed);
                assert_eq!(m.committed.total_bytes(), m.bytes_committed, "byte total disagrees");
                if let Some(last) = m.committed.iter().last() {
                    assert!(last.end <= size, "commits byte {} of a {size}-byte resource", last.end);
                }
                assert!(canonical(&m.mirror_written), "mirror_written not canonical: {:?}", m.mirror_written);
                true
            }
            Ok(None) | Err(_) => false,
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    assert!(stats.accepted > 0, "no mutated state ever loaded: the target is not reaching the loader");
}

/// Names Windows treats specially, each with endings that have mattered.
fn device_like_names() -> Vec<String> {
    let stems = [
        "CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM9", "LPT0", "LPT1", "LPT9", "COM\u{b9}", "COM\u{b2}", "COM\u{b3}", "LPT\u{b9}",
        "LPT\u{b2}", "LPT\u{b3}", "CONIN$", "CONOUT$", "CLOCK$", "con", "Nul", "a",
    ];
    let ends = ["", ".txt", " .txt", ". .txt", ".tar.gz", " ", ".", ":x", "::$DATA", " (1).txt"];
    stems.iter().flat_map(|s| ends.iter().map(move |e| format!("{s}{e}"))).collect()
}

#[test]
#[cfg(windows)]
fn every_sanitised_device_like_name_is_one_ordinary_file() {
    use std::io::Write;
    let root = std::env::temp_dir().join(format!("voltget-proof-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut failures = Vec::new();
    // Every name either rule lets through: the sanitiser's output, and an
    // entry name `vet_entry` accepts as it is.
    let mut names: Vec<(String, String)> = device_like_names().into_iter().map(|raw| (sanitise_file_name(&raw), raw)).collect();
    names.extend(device_like_names().into_iter().filter_map(|raw| match voltget_core::paths::vet_entry(&raw) {
        Ok(parts) if parts.len() == 1 => Some((parts[0].clone(), format!("vet_entry {raw:?}"))),
        _ => None,
    }));
    for (i, (safe, raw)) in names.into_iter().enumerate() {
        let dir = root.join(format!("{i}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(&safe);
        let made = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).and_then(|mut f| f.write_all(b"x"));
        let listed: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        let ok = made.is_ok() && listed.len() == 1 && listed[0] == safe && std::fs::metadata(&path).map(|m| m.is_file() && m.len() == 1).unwrap_or(false);
        if !ok {
            failures.push(format!("{raw:?} -> {safe:?}: created {:?}, folder holds {listed:?}", made.err().map(|e| e.to_string())));
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(failures.is_empty(), "sanitised names Windows does not treat as one ordinary file:\n{}", failures.join("\n"));
}
