// SPDX-License-Identifier: AGPL-3.0-only
//! The payload: VoltGet's files inside the setup, and the manifest that says
//! what they are.
//!
//! ```text
//! "VGPAYLD1"  u32 LE manifest length  manifest (JSON)  blob blob blob …
//! ```
//!
//! Each file is its own zstd frame, so each is decompressed, counted and
//! hashed on its own, and a file is placed only after its SHA-256 and size
//! match the manifest. The manifest names the version (the one authority the
//! UI, the uninstall entry and the install record all read), and the stage
//! each file belongs to.
//!
//! A payload is checked as a whole before anything is installed: every path
//! is a plain relative path inside the install folder, no two paths collide
//! on a case-insensitive file system, every blob lies inside the payload, and
//! every file has a stage. A file the packer cannot place in a stage stops
//! the build: a new DLL in a release needs a decision, not a default.

use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::scope::check_component;
use crate::Stage;

pub const MAGIC: &[u8; 8] = b"VGPAYLD1";
pub const FORMAT: u32 = 1;
pub const PRODUCT: &str = "VoltGet";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub product: String,
    /// The application's version (its Cargo.toml, checked against
    /// VoltGet.exe's version resource by the packer).
    pub version: String,
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Relative to the install folder, `/`-separated.
    pub path: String,
    pub stage: Stage,
    pub size: u64,
    pub sha256: String,
    /// The blob's offset from the end of the manifest, and its length.
    pub offset: u64,
    pub compressed: u64,
}

impl Manifest {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// The longest relative path, in characters, as Windows will write it.
    pub fn longest_path(&self) -> usize {
        self.files.iter().map(|f| f.path.chars().count()).max().unwrap_or(0)
    }

    pub fn file(&self, path: &str) -> Option<&FileEntry> {
        self.files.iter().find(|f| f.path.eq_ignore_ascii_case(path))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadError {
    NotAPayload,
    Format(String),
    BadPath(String),
    Duplicate(String),
    OutOfBounds(String),
    /// A file's content does not match the manifest.
    Corrupt(String),
    UnknownFile(String),
    Io(String),
}

impl std::fmt::Display for PayloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PayloadError::NotAPayload => write!(f, "the setup's payload is missing or damaged"),
            PayloadError::Format(m) => write!(f, "the setup's payload is damaged: {m}"),
            PayloadError::BadPath(p) => write!(f, "the setup's payload names an unsafe path: {p}"),
            PayloadError::Duplicate(p) => write!(f, "the setup's payload names {p} twice"),
            PayloadError::OutOfBounds(p) => write!(f, "the setup's payload is truncated at {p}"),
            PayloadError::Corrupt(p) => write!(f, "{p} in the setup does not match its checksum"),
            PayloadError::UnknownFile(p) => write!(f, "{p} is not part of any install stage"),
            PayloadError::Io(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for PayloadError {}

/// The stage a shipped file belongs to. `None` for anything not listed: the
/// packer refuses it, so the inventory is always a decision.
pub fn stage_for(path: &str) -> Option<Stage> {
    let p = path.to_ascii_lowercase();
    match p.as_str() {
        "voltget.exe" => Some(Stage::CoreEngine),
        "voltget-cli.exe" => Some(Stage::NetworkLayer),
        "voltget-nm-host.exe" => Some(Stage::BrowserIntegration),
        "notification-icon.png" | "uninstall.exe" | "third-party-notices.txt" => Some(Stage::SystemIntegration),
        _ if p.starts_with("extension/") => Some(Stage::BrowserIntegration),
        // The media helpers (scripts/media-bundle.json) VoltGet runs, with
        // their licences and notice: media\ beside VoltGet.exe, where the app
        // looks for them (voltget-helpers, `Installed::beside_exe`).
        _ if p.starts_with("media/") => Some(Stage::CoreEngine),
        _ => None,
    }
}

/// A relative path that stays inside the install folder: `/`-separated plain
/// names, each one Windows accepts. No `..`, no drive, no stream (`a:b`).
pub fn check_relative(path: &str) -> Result<(), PayloadError> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return Err(PayloadError::BadPath(path.into()));
    }
    for c in path.split('/') {
        check_component(c).map_err(|_| PayloadError::BadPath(path.into()))?;
    }
    Ok(())
}

/// A parsed payload over its bytes (the setup's embedded section, or a file
/// read by tests and the packer).
pub struct Payload<'a> {
    pub manifest: Manifest,
    blobs: &'a [u8],
}

impl<'a> Payload<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Payload<'a>, PayloadError> {
        if bytes.len() < 12 || &bytes[..8] != MAGIC {
            return Err(PayloadError::NotAPayload);
        }
        let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let end = 12usize.checked_add(len).filter(|e| *e <= bytes.len()).ok_or(PayloadError::NotAPayload)?;
        let manifest: Manifest = serde_json::from_slice(&bytes[12..end]).map_err(|e| PayloadError::Format(e.to_string()))?;
        let blobs = &bytes[end..];
        validate(&manifest, blobs.len() as u64)?;
        Ok(Payload { manifest, blobs })
    }

    fn blob(&self, f: &FileEntry) -> &'a [u8] {
        // In bounds: `validate` checked every entry.
        &self.blobs[f.offset as usize..(f.offset + f.compressed) as usize]
    }

    /// Decompress one file into `out`, counting each written chunk with
    /// `progress`, and fail unless its size and SHA-256 are the manifest's.
    /// The caller writes to a staging file and places it only on `Ok`.
    pub fn extract(&self, f: &FileEntry, out: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> Result<(), PayloadError> {
        let mut dec = zstd::stream::read::Decoder::with_buffer(self.blob(f)).map_err(|e| PayloadError::Format(e.to_string()))?;
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            let n = dec.read(&mut buf).map_err(|_| PayloadError::Corrupt(f.path.clone()))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > f.size {
                return Err(PayloadError::Corrupt(f.path.clone()));
            }
            hash.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(|e| PayloadError::Io(format!("writing {}: {e}", f.path)))?;
            progress(n as u64);
        }
        if total != f.size || hex::encode(hash.finalize()) != f.sha256 {
            return Err(PayloadError::Corrupt(f.path.clone()));
        }
        Ok(())
    }

    /// Every file decompresses to its manifest size and hash. The setup runs
    /// this before the first file is placed.
    pub fn verify_all(&self) -> Result<(), PayloadError> {
        for f in &self.manifest.files {
            self.extract(f, &mut std::io::sink(), &mut |_| {})?;
        }
        Ok(())
    }
}

fn validate(m: &Manifest, blobs_len: u64) -> Result<(), PayloadError> {
    if m.format != FORMAT {
        return Err(PayloadError::Format(format!("format {}", m.format)));
    }
    if m.product != PRODUCT || m.version.is_empty() || !m.version.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        return Err(PayloadError::Format("product or version".into()));
    }
    if m.files.is_empty() || m.file("VoltGet.exe").is_none() || m.file("uninstall.exe").is_none() {
        return Err(PayloadError::Format("VoltGet.exe and uninstall.exe are required".into()));
    }
    let mut seen = std::collections::HashSet::new();
    for f in &m.files {
        check_relative(&f.path)?;
        if !seen.insert(f.path.to_lowercase()) {
            return Err(PayloadError::Duplicate(f.path.clone()));
        }
        if stage_for(&f.path) != Some(f.stage) {
            return Err(PayloadError::UnknownFile(f.path.clone()));
        }
        if f.sha256.len() != 64 || !f.sha256.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
            return Err(PayloadError::Format(format!("hash of {}", f.path)));
        }
        let end = f.offset.checked_add(f.compressed).ok_or_else(|| PayloadError::OutOfBounds(f.path.clone()))?;
        if end > blobs_len {
            return Err(PayloadError::OutOfBounds(f.path.clone()));
        }
    }
    // A folder and a file of the same name cannot both exist.
    for f in &m.files {
        let as_dir = format!("{}/", f.path.to_lowercase());
        if m.files.iter().any(|g| g.path.to_lowercase().starts_with(&as_dir)) {
            return Err(PayloadError::BadPath(f.path.clone()));
        }
    }
    Ok(())
}

/// Build a payload from a folder laid out as the install folder will be.
/// Every file must map to a stage; the version is the caller's single
/// authority.
pub fn pack(root: &Path, version: &str, level: i32) -> Result<Vec<u8>, PayloadError> {
    let mut paths = Vec::new();
    collect(root, root, &mut paths)?;
    paths.sort_by_key(|p| p.to_lowercase());
    let mut files = Vec::new();
    let mut blobs = Vec::new();
    for rel in paths {
        let stage = stage_for(&rel).ok_or_else(|| PayloadError::UnknownFile(rel.clone()))?;
        check_relative(&rel)?;
        let data = std::fs::read(root.join(rel.replace('/', "\\"))).map_err(|e| PayloadError::Io(format!("{rel}: {e}")))?;
        let compressed = zstd::bulk::compress(&data, level).map_err(|e| PayloadError::Io(e.to_string()))?;
        files.push(FileEntry {
            path: rel,
            stage,
            size: data.len() as u64,
            sha256: hex::encode(Sha256::digest(&data)),
            offset: blobs.len() as u64,
            compressed: compressed.len() as u64,
        });
        blobs.extend_from_slice(&compressed);
    }
    let manifest = Manifest { format: FORMAT, product: PRODUCT.into(), version: version.into(), files };
    validate(&manifest, blobs.len() as u64)?;
    let json = serde_json::to_vec(&manifest).map_err(|e| PayloadError::Format(e.to_string()))?;
    let mut out = Vec::with_capacity(12 + json.len() + blobs.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(&blobs);
    Ok(out)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), PayloadError> {
    let entries = std::fs::read_dir(dir).map_err(|e| PayloadError::Io(format!("{}: {e}", dir.display())))?;
    for e in entries {
        let e = e.map_err(|e| PayloadError::Io(e.to_string()))?;
        let p = e.path();
        let ty = e.file_type().map_err(|e| PayloadError::Io(e.to_string()))?;
        if ty.is_symlink() {
            return Err(PayloadError::BadPath(p.display().to_string()));
        }
        if ty.is_dir() {
            collect(root, &p, out)?;
        } else {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            out.push(rel);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A small payload laid out like the real one.
    pub fn fixture_dir(root: &Path) {
        let files: &[(&str, &[u8])] = &[
            ("VoltGet.exe", b"MZ app"),
            ("voltget-cli.exe", b"MZ cli"),
            ("voltget-nm-host.exe", b"MZ host"),
            ("notification-icon.png", b"\x89PNG"),
            ("uninstall.exe", b"MZ uninstall"),
            ("extension/manifest.json", b"{\"name\":\"VoltGet\"}"),
            ("extension/icons/48.png", b"\x89PNG 48"),
        ];
        for (p, data) in files {
            let path = root.join(p.replace('/', "\\"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
    }

    pub fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-installer-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn fixture_payload(name: &str, version: &str) -> Vec<u8> {
        let d = scratch(name);
        fixture_dir(&d);
        let p = pack(&d, version, 3).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        p
    }

    #[test]
    fn a_payload_round_trips_and_verifies() {
        let bytes = fixture_payload("roundtrip", "1.2.3");
        let p = Payload::parse(&bytes).unwrap();
        assert_eq!(p.manifest.version, "1.2.3");
        assert_eq!(p.manifest.files.len(), 7);
        p.verify_all().unwrap();
        let f = p.manifest.file("extension/manifest.json").unwrap().clone();
        assert_eq!(f.stage, Stage::BrowserIntegration);
        let mut out = Vec::new();
        let mut counted = 0;
        p.extract(&f, &mut out, &mut |n| counted += n).unwrap();
        assert_eq!(out, b"{\"name\":\"VoltGet\"}");
        assert_eq!(counted, f.size);
    }

    #[test]
    fn every_shipped_file_has_a_stage_and_nothing_else_does() {
        assert_eq!(stage_for("VoltGet.exe"), Some(Stage::CoreEngine));
        assert_eq!(stage_for("voltget-cli.exe"), Some(Stage::NetworkLayer));
        assert_eq!(stage_for("voltget-nm-host.exe"), Some(Stage::BrowserIntegration));
        assert_eq!(stage_for("extension/background.js"), Some(Stage::BrowserIntegration));
        assert_eq!(stage_for("uninstall.exe"), Some(Stage::SystemIntegration));
        assert_eq!(stage_for("THIRD-PARTY-NOTICES.txt"), Some(Stage::SystemIntegration));
        for media in ["media/ffmpeg/ffmpeg.exe", "media/ffmpeg/avcodec-63.dll", "media/yt-dlp/yt-dlp.exe", "media/quickjs/qjs.exe", "media/LICENSES/LGPL-3.0.txt", "media/NOTICE.txt", "media/manifest.json"] {
            assert_eq!(stage_for(media), Some(Stage::CoreEngine), "{media}");
        }
        for unknown in ["torrent-rasterbar.dll", "readme.txt", "extension", "media", "sub/VoltGet.exe", "avcodec-63.dll"] {
            assert_eq!(stage_for(unknown), None, "{unknown}");
        }
        let d = scratch("unknown");
        fixture_dir(&d);
        std::fs::write(d.join("surprise.dll"), b"x").unwrap();
        assert_eq!(pack(&d, "1.0.0", 3).err(), Some(PayloadError::UnknownFile("surprise.dll".into())));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_damaged_file_is_never_reported_good() {
        let mut bytes = fixture_payload("corrupt", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let f = p.manifest.file("VoltGet.exe").unwrap().clone();
        let at = bytes.len() - p.blobs.len() + f.offset as usize + f.compressed as usize - 2;
        drop(p);
        bytes[at] ^= 0x55;
        let p = Payload::parse(&bytes).unwrap();
        let err = p.extract(&f, &mut Vec::new(), &mut |_| {}).unwrap_err();
        assert!(matches!(err, PayloadError::Corrupt(ref n) if n == "VoltGet.exe") || matches!(err, PayloadError::Format(_)), "{err:?}");
        assert!(p.verify_all().is_err());
    }

    fn with_manifest(edit: impl Fn(&mut Manifest)) -> Result<(), PayloadError> {
        let bytes = fixture_payload("edit", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let mut m = p.manifest.clone();
        edit(&mut m);
        validate(&m, p.blobs.len() as u64)
    }

    #[test]
    fn a_manifest_cannot_escape_the_install_folder() {
        for bad in ["../evil.exe", "C:/Windows/evil.exe", "/evil.exe", "extension\\x.js", "extension/../../x", "VoltGet.exe:stream", "extension//x", "NUL"] {
            let r = with_manifest(|m| m.files[1].path = bad.into());
            assert!(matches!(r, Err(PayloadError::BadPath(_)) | Err(PayloadError::UnknownFile(_))), "{bad}: {r:?}");
        }
        let r = with_manifest(|m| {
            let mut dup = m.files[0].clone();
            dup.path = dup.path.to_uppercase();
            m.files.push(dup)
        });
        assert!(matches!(r, Err(PayloadError::Duplicate(_))), "{r:?}");
        assert!(matches!(with_manifest(|m| m.files[0].offset = u64::MAX - 1), Err(PayloadError::OutOfBounds(_))));
        assert!(matches!(with_manifest(|m| m.files[0].stage = Stage::FinalConfiguration), Err(PayloadError::UnknownFile(_))));
        assert!(matches!(with_manifest(|m| m.version = "1.0 && calc".into()), Err(PayloadError::Format(_))));
        assert!(matches!(with_manifest(|m| m.files.retain(|f| f.path != "uninstall.exe")), Err(PayloadError::Format(_))));
    }

    #[test]
    fn something_else_is_not_a_payload() {
        assert_eq!(Payload::parse(b"MZ\x90\x00").err(), Some(PayloadError::NotAPayload));
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&1000u32.to_le_bytes());
        assert_eq!(Payload::parse(&b).err(), Some(PayloadError::NotAPayload));
    }
}
