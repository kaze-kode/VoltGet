// SPDX-License-Identifier: AGPL-3.0-only
//! What the user gives VoltGet: a magnet link or a `.torrent` file.
//!
//! Both end up as the same thing — an identity, a name, a tracker list and,
//! when the metadata is already in hand, the files. A magnet often carries no
//! metadata at all, so its files are unknown until the swarm supplies them;
//! that is the one real difference between the two inputs, and it is why
//! `TorrentInfo` is separate from `MagnetLink`.
//!
//! Everything here is read by VoltGet's own strict reader ([`crate::bencode`])
//! before the engine sees a byte, so a hostile torrent is refused in Rust, with
//! bounded cost, rather than inside native code.
//!
//! **Identity.** BitTorrent v1 names a torrent by the SHA-1 of its info
//! dictionary, v2 by its SHA-256; a hybrid torrent has both. [`InfoHashes`]
//! holds whichever exist, and [`InfoHash`] is the one key VoltGet files a
//! torrent under: the v1 hash when there is one (so every key VoltGet ever
//! wrote stays valid), the v2 hash otherwise.

use std::fmt;

use crate::bencode::{self, Limits, Value};
use crate::safety::{check_torrent_path, safe_folder_name, PathRefusal};
use crate::{TorrentError, TorrentResult};

/// The key a torrent is filed under: its v1 hash, or its v2 hash when it has
/// no v1 identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InfoHash {
    V1([u8; 20]),
    V2([u8; 32]),
}

impl InfoHash {
    /// 40 hex characters (v1) or 64 (v2).
    pub fn from_hex(s: &str) -> Option<Self> {
        match s.len() {
            40 => {
                let mut out = [0u8; 20];
                hex::decode_to_slice(s, &mut out).ok()?;
                Some(Self::V1(out))
            }
            64 => {
                let mut out = [0u8; 32];
                hex::decode_to_slice(s, &mut out).ok()?;
                Some(Self::V2(out))
            }
            _ => None,
        }
    }

    pub fn to_hex(self) -> String {
        match self {
            Self::V1(h) => hex::encode(h),
            Self::V2(h) => hex::encode(h),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::V1(h) => h,
            Self::V2(h) => h,
        }
    }

    pub fn is_v1(&self) -> bool {
        matches!(self, Self::V1(_))
    }
}

impl fmt::Display for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl serde::Serialize for InfoHash {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> serde::Deserialize<'de> for InfoHash {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::from_hex(&s).ok_or_else(|| serde::de::Error::custom("not a 40- or 64-character info hash"))
    }
}

/// Every identity a torrent has: v1, v2 or both (hybrid).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct InfoHashes {
    pub v1: Option<[u8; 20]>,
    pub v2: Option<[u8; 32]>,
}

impl InfoHashes {
    /// The key VoltGet files the torrent under. `None` only for an empty set.
    pub fn canonical(&self) -> Option<InfoHash> {
        self.v1.map(InfoHash::V1).or(self.v2.map(InfoHash::V2))
    }

    pub fn contains(&self, h: &InfoHash) -> bool {
        match h {
            InfoHash::V1(x) => self.v1.as_ref() == Some(x),
            InfoHash::V2(x) => self.v2.as_ref() == Some(x),
        }
    }

    /// The same torrent: any identity both sides know is equal, and none differs.
    pub fn same(&self, other: &InfoHashes) -> bool {
        let v1 = match (self.v1, other.v1) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        };
        let v2 = match (self.v2, other.v2) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        };
        !matches!((v1, v2), (Some(false), _) | (_, Some(false)) | (None, None))
    }

    /// The identities of a key alone.
    pub fn of(h: InfoHash) -> Self {
        match h {
            InfoHash::V1(x) => Self { v1: Some(x), v2: None },
            InfoHash::V2(x) => Self { v1: None, v2: Some(x) },
        }
    }
}

/// One file inside a torrent.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TorrentFile {
    /// Path components below the torrent's own folder, already checked.
    pub path: Vec<String>,
    pub length: u64,
    /// A padding file (BEP 47): it aligns the next file to a piece, holds only
    /// zeros, is never written to disk and is never offered to the user. It
    /// keeps its place in the list so file indices match the engine's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pad: bool,
}

impl TorrentFile {
    /// The path as one string, with `/` between components, for display and
    /// for the frontend's tree. Never used to open a file.
    pub fn display_path(&self) -> String {
        self.path.join("/")
    }
}

/// A torrent's metadata: everything needed to show it and to download it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TorrentInfo {
    /// The key it is filed under (see [`InfoHash`]).
    pub info_hash: InfoHash,
    /// The v2 identity of a hybrid torrent, whose key is its v1 hash.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_hex32")]
    pub info_hash_v2: Option<[u8; 32]>,
    /// The torrent's own name, already safe to use as a folder name.
    pub name: String,
    /// In the engine's order, padding files included (see [`TorrentFile::pad`]).
    pub files: Vec<TorrentFile>,
    /// What the real (non-padding) files add up to.
    pub total_bytes: u64,
    pub piece_length: u64,
    pub trackers: Vec<String>,
    /// A single-file torrent: its one file goes straight in the chosen
    /// folder, with no folder of its own.
    pub single_file: bool,
    /// Its info dictionary says it is private: trackers only, no DHT, no peer
    /// exchange, no local discovery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
    /// Web seeds (BEP 19) the torrent names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web_seeds: Vec<String>,
}

/// The most metadata VoltGet reads: 32 MiB is far above any real torrent.
pub const MAX_TORRENT_BYTES: usize = 32 * 1024 * 1024;
/// The most files a torrent may name.
pub const MAX_FILES: usize = 500_000;
/// The largest file libtorrent 2.1 accepts: below `max_num_pieces` blocks of
/// 16 KiB, i.e. one byte under `file_storage::max_file_size` (torrent_info.cpp).
const MAX_FILE_BYTES: u64 = 17_592_186_028_031;
/// The largest piece libtorrent 2.1 accepts (`file_storage::max_piece_size`).
const MAX_PIECE_BYTES: i64 = ((1 << 15) - 1) * 0x4000;
/// The deepest path libtorrent 2.1 reads (`load_torrent_limits::max_directory_depth`).
const MAX_PATH_DEPTH: usize = 100;
/// BitComet's padding files: any path with this in it is padding to libtorrent.
const BITCOMET_PAD: &str = "_____padding_file_";
/// The largest torrent libtorrent 2.1 accepts (`file_storage::max_file_offset`).
const MAX_TOTAL_BYTES: u64 = (1 << 48) - 1;
/// The most pieces the engine loads a torrent with (lt_shim `load_torrent_limits`).
const MAX_PIECES: u64 = 0x20_0000;

impl TorrentInfo {
    /// Every identity this torrent has.
    pub fn hashes(&self) -> InfoHashes {
        let mut h = InfoHashes::of(self.info_hash);
        if self.info_hash_v2.is_some() {
            h.v2 = self.info_hash_v2;
        }
        h
    }

    /// The files a user can see and choose, by index into [`Self::files`].
    pub fn user_files(&self) -> impl Iterator<Item = (usize, &TorrentFile)> {
        self.files.iter().enumerate().filter(|(_, f)| !f.pad)
    }

    /// Read a `.torrent` file's bytes.
    ///
    /// Every path inside is checked before this returns, so a torrent that
    /// reaches the rest of VoltGet cannot write outside its folder.
    pub fn from_bytes(bytes: &[u8]) -> TorrentResult<Self> {
        if bytes.is_empty() {
            return Err(TorrentError::InvalidTorrentFile("the file is empty".into()));
        }
        if bytes.len() > MAX_TORRENT_BYTES {
            return Err(TorrentError::InvalidTorrentFile("it is far larger than any torrent file".into()));
        }
        let top = bencode::decode(bytes, Limits::default()).map_err(|e| TorrentError::InvalidTorrentFile(e.to_string()))?;
        if top.dict().is_none() {
            return Err(TorrentError::InvalidTorrentFile("it is not a torrent".into()));
        }
        let info = top.get("info").ok_or_else(|| TorrentError::InvalidTorrentFile("it has no info section".into()))?;
        let mut parsed = Self::from_info(info, &bytes[info.span.clone()])?;
        // A v2 torrent file's piece layers, when it has them, must be the ones
        // its files' roots say: libtorrent refuses the torrent otherwise
        // (`torrent_invalid_piece_layer`). Without them it is fine: they come
        // from peers, as for a magnet link. Not a dictionary: ignored, as
        // libtorrent does.
        if info.get("meta version").and_then(Value::int) == Some(2) {
            if let (Some(layers), Some(tree)) = (top.get("piece layers"), info.get("file tree")) {
                if layers.dict().is_some() {
                    check_piece_layers(layers, tree, parsed.piece_length)?;
                }
            }
        }

        let mut trackers: Vec<String> = Vec::new();
        if let Some(a) = top.get("announce").and_then(Value::str) {
            push_tracker(&mut trackers, a.to_string());
        }
        if let Some(tiers) = top.get("announce-list").and_then(Value::list) {
            for tier in tiers {
                for t in tier.list().unwrap_or_default() {
                    if let Some(u) = t.str() {
                        push_tracker(&mut trackers, u.to_string());
                    }
                }
            }
        }
        parsed.trackers = trackers;
        // `url-list` is a string or a list of strings (BEP 19).
        let mut seeds = Vec::new();
        match top.get("url-list") {
            Some(v) if v.str().is_some() => push_web_seed(&mut seeds, v.str().unwrap_or_default()),
            Some(v) => {
                for s in v.list().unwrap_or_default() {
                    if let Some(u) = s.str() {
                        push_web_seed(&mut seeds, u);
                    }
                }
            }
            None => {}
        }
        parsed.web_seeds = seeds;
        Ok(parsed)
    }

    /// Read an info dictionary alone — what a peer sends for a magnet link.
    /// `raw` is its exact bytes, from which the identity is computed.
    pub fn from_info_bytes(raw: &[u8]) -> TorrentResult<Self> {
        let info = bencode::decode(raw, Limits::default()).map_err(|e| TorrentError::InvalidTorrentFile(e.to_string()))?;
        Self::from_info(&info, raw)
    }

    fn from_info(info: &Value<'_>, raw: &[u8]) -> TorrentResult<Self> {
        let bad = |m: &str| TorrentError::InvalidTorrentFile(m.to_string());
        if info.dict().is_none() {
            return Err(bad("its info section is not a dictionary"));
        }
        let piece_length = info.get("piece length").and_then(Value::int).ok_or_else(|| bad("it gives no piece length"))?;
        if piece_length <= 0 || piece_length > MAX_PIECE_BYTES {
            return Err(bad("its piece length is impossible"));
        }
        let piece_length = piece_length as u64;
        // A name is required, and must not be empty or only dots and
        // separators (libtorrent refuses the torrent otherwise:
        // `torrent_missing_name`). One that is not text keeps the fallback.
        let name_bytes = info.get("name.utf-8").and_then(Value::bytes).or_else(|| info.get("name").and_then(Value::bytes)).ok_or_else(|| bad("it has no name"))?;
        if name_bytes.iter().all(|b| matches!(b, b'.' | b'/' | b'\\')) {
            return Err(bad("it has no name"));
        }
        // A `name.utf-8` that is not text, or a single file's name that is
        // not: libtorrent would write the file under its own cleaned-up
        // reading of those bytes, not the name VoltGet checked, showed and
        // marked as downloaded (SEC-08). Refused; VoltGet may refuse more
        // than libtorrent, never accept more.
        if info.get("name.utf-8").is_some_and(|n| n.str().is_none()) {
            return Err(bad("its name is not text"));
        }
        let single = info.get("files").and_then(Value::list).is_none() && info.get("length").is_some();
        let text_name = info.get("name.utf-8").and_then(Value::str).or_else(|| info.get("name").and_then(Value::str));
        if single && text_name.is_none() {
            return Err(bad("its file's name is not text"));
        }
        let name_raw = text_name.unwrap_or("torrent");
        let name = safe_folder_name(name_raw, "torrent");
        // Any non-zero number, as libtorrent reads it (O-TOR-D5).
        let private = info.get("private").and_then(Value::int).is_some_and(|v| v != 0);

        let has_v1 = info.get("pieces").is_some();
        // libtorrent's reading of the version (torrent_info.cpp): a missing or
        // non-number one is -1; above 2 is unknown; from 1 up, the info section
        // must be canonical bencode (keys sorted, none twice); a file tree
        // without version 2 is refused.
        let meta_version = info.get("meta version").map_or(-1, |v| v.int().unwrap_or(-1));
        if meta_version > 2 {
            return Err(bad("its metadata version is unknown"));
        }
        if meta_version > 0 && !canonical(info) {
            return Err(bad("its info section is not canonical bencode"));
        }
        let v2 = meta_version == 2;
        if !v2 && info.get("file tree").and_then(Value::dict).is_some() {
            return Err(bad("it has v2 files but does not say it is v2"));
        }
        if !has_v1 && !v2 {
            return Err(bad("it is neither a v1 nor a v2 torrent"));
        }
        // A v1 file list makes v1 piece hashes required, v2 or not (libtorrent:
        // `need_v1_hash`): a hybrid that lost them is refused, not read as v2.
        let v1_listed = info.get("files").and_then(Value::list).is_some() || info.get("length").is_some();
        if v1_listed && info.get("pieces").and_then(Value::bytes).is_none() {
            return Err(bad("its v1 file list has no piece hashes"));
        }

        let v1_files = if has_v1 { Some(v1_files(info, name_raw)?) } else { None };
        let v2_files = if v2 {
            if !piece_length.is_power_of_two() || piece_length < 16 * 1024 {
                return Err(bad("a v2 torrent's piece length must be a power of two of at least 16 KiB"));
            }
            let tree = info.get("file tree").ok_or_else(|| bad("a v2 torrent without a file tree"))?;
            let mut out = Vec::new();
            walk_tree(tree, &mut Vec::new(), &mut out)?;
            // Once, over the whole tree: checked at every node, the cost grew
            // with the square of the files (audit run 3). With the padding
            // libtorrent lays out between them (`.pad/<size>`).
            let laid = with_v2_padding(&out, piece_length);
            let entries: Vec<(&[String], bool, u64)> = laid.iter().map(|f| (&f.path[..], f.pad, f.length)).collect();
            refuse_duplicates(&entries)?;
            if out.is_empty() {
                return Err(bad("it names no files"));
            }
            Some(out)
        } else {
            None
        };

        let (files, single_file) = match (&v1_files, &v2_files) {
            (Some((v1, single)), Some(v2)) => {
                // Hybrid: the two descriptions must be of the same files, in
                // order, at the same offsets (libtorrent's `files_compatible`).
                if !files_compatible(v1, &with_v2_padding(v2, piece_length), *single, name_raw) {
                    return Err(bad("its v1 and v2 descriptions disagree"));
                }
                (v1.clone(), *single)
            }
            (Some((v1, single)), None) => (v1.clone(), *single),
            (None, Some(v2)) => {
                let single = v2.len() == 1 && v2[0].path.len() == 1;
                (with_v2_padding(v2, piece_length), single)
            }
            (None, None) => unreachable!(),
        };
        if files.len() > MAX_FILES {
            return Err(bad("it names too many files"));
        }
        let total_bytes: u64 = files.iter().filter(|f| !f.pad).try_fold(0u64, |a, f| a.checked_add(f.length)).ok_or_else(|| bad("its sizes overflow"))?;
        if total_bytes == 0 {
            return Err(bad("every file in it is empty"));
        }
        let laid_out: u64 = files.iter().try_fold(0u64, |a, f| a.checked_add(f.length)).ok_or_else(|| bad("its sizes overflow"))?;
        if laid_out > MAX_TOTAL_BYTES || laid_out.div_ceil(piece_length) > MAX_PIECES {
            return Err(bad("it is larger than any torrent can be"));
        }
        if has_v1 {
            let pieces = info.get("pieces").and_then(Value::bytes).ok_or_else(|| bad("its piece hashes are not bytes"))?;
            let layout: u64 = files.iter().try_fold(0u64, |a, f| a.checked_add(f.length)).ok_or_else(|| bad("its sizes overflow"))?;
            if pieces.len() % 20 != 0 || (pieces.len() / 20) as u64 != layout.div_ceil(piece_length) {
                return Err(bad("its piece hashes do not cover its content"));
            }
        }

        let hashes = InfoHashes {
            v1: has_v1.then(|| sha1(raw)),
            v2: v2.then(|| sha256(raw)),
        };
        let info_hash = hashes.canonical().ok_or_else(|| bad("it has no identity"))?;
        Ok(Self {
            info_hash,
            info_hash_v2: if info_hash.is_v1() { hashes.v2 } else { None },
            name,
            files,
            total_bytes,
            piece_length,
            trackers: Vec::new(),
            single_file,
            private,
            web_seeds: Vec::new(),
        })
    }
}

/// The v1 file list: `files` when it is a list, otherwise `length` (one file),
/// in libtorrent's order of precedence (a torrent with both is read as the
/// list by both). Paths checked.
fn v1_files(info: &Value<'_>, name: &str) -> TorrentResult<(Vec<TorrentFile>, bool)> {
    let bad = |m: &str| TorrentError::InvalidTorrentFile(m.to_string());
    if let (None, Some(len)) = (info.get("files").and_then(Value::list), info.get("length")) {
        let length = len.int().filter(|l| *l >= 0 && (*l as u64) <= MAX_FILE_BYTES).ok_or_else(|| bad("a file's size is impossible"))? as u64;
        refuse_link(info)?;
        // Its one file would be a padding file to libtorrent (BitComet's name).
        if name.contains(BITCOMET_PAD) {
            return Err(bad("its only file is a padding file"));
        }
        let path = vec![name.to_string()];
        check_torrent_path(&path).map_err(unsafe_path)?;
        return Ok((vec![TorrentFile { path, length, pad: false }], true));
    }
    let list = info.get("files").and_then(Value::list).ok_or_else(|| bad("it names no files"))?;
    if list.is_empty() {
        return Err(bad("it names no files"));
    }
    if list.len() > MAX_FILES {
        return Err(bad("it names too many files"));
    }
    let mut files = Vec::with_capacity(list.len());
    // Each entry's name as libtorrent reads it, padding files' included.
    let mut names: Vec<Vec<String>> = Vec::with_capacity(list.len());
    for entry in list {
        let length = entry.get("length").and_then(Value::int).filter(|l| *l >= 0 && (*l as u64) <= MAX_FILE_BYTES).ok_or_else(|| bad("a file's size is impossible"))? as u64;
        let attr = entry.get("attr").and_then(Value::bytes).unwrap_or_default();
        // A link is refused whatever else it claims to be: libtorrent reads a
        // "padding" link as an empty link (and a hybrid's lists then differ).
        refuse_link(entry)?;
        let comps = entry
            .get("path.utf-8")
            .and_then(Value::list)
            .or_else(|| entry.get("path").and_then(Value::list))
            .ok_or_else(|| bad("a file has no path"))?;
        // libtorrent's limit on a path's depth (`max_directory_depth`).
        if comps.len() > MAX_PATH_DEPTH {
            return Err(bad("a file's path is too deep"));
        }
        // A padding file: so marked, or BitComet's old convention, a path with
        // `_____padding_file_` in it (the torrent's name included) — libtorrent
        // treats those as padding, so VoltGet must too, or the engine's own
        // reading of the torrent differs and it is refused.
        let bitcomet = name.contains(BITCOMET_PAD) || comps.iter().any(|c| c.bytes().is_some_and(|b| b.windows(BITCOMET_PAD.len()).any(|w| w == BITCOMET_PAD.as_bytes())));
        let pad = attr.contains(&b'p') || bitcomet;
        // A padding file is never written: its name is not the torrent's to
        // choose (and never reaches a list or a path). Its path must still be
        // a list of strings, as libtorrent requires of every file. libtorrent
        // keeps that name, though, as its sanitiser reads it, and a file or
        // folder of that name is renamed out of its way (`refuse_duplicates`).
        let path = if pad {
            let mut given = Vec::with_capacity(comps.len());
            for c in comps {
                given.push(engine_element(c.bytes().ok_or_else(|| bad("a file name is not text"))?));
            }
            if given.is_empty() {
                // libtorrent's own name for an unnamed padding file.
                given = vec![".pad".to_string(), length.to_string()];
            }
            names.push(given);
            vec![".pad".to_string(), length.to_string()]
        } else {
            let mut path = Vec::with_capacity(comps.len());
            for c in comps {
                let c = c.str().ok_or_else(|| bad("a file name is not text"))?;
                path.push(c.to_string());
            }
            check_torrent_path(&path).map_err(unsafe_path)?;
            names.push(path.clone());
            path
        };
        files.push(TorrentFile { path, length, pad });
    }
    if files.iter().all(|f| f.pad) {
        return Err(bad("it names no files"));
    }
    let entries: Vec<(&[String], bool, u64)> = names.iter().zip(&files).map(|(n, f)| (&n[..], f.pad, f.length)).collect();
    refuse_duplicates(&entries)?;
    Ok((files, false))
}

/// The v2 file tree, depth first in the order written (BEP 52).
fn walk_tree(node: &Value<'_>, at: &mut Vec<String>, out: &mut Vec<TorrentFile>) -> TorrentResult<()> {
    let bad = |m: &str| TorrentError::InvalidTorrentFile(m.to_string());
    let entries = node.dict().ok_or_else(|| bad("its file tree is malformed"))?;
    for (key, child) in entries {
        if key.is_empty() {
            // A file: its properties live under the empty key, alone. A node
            // that is a file and a folder too is refused (libtorrent:
            // `extract_files2` reads it as a folder with an empty name).
            if at.is_empty() || entries.len() != 1 {
                return Err(bad("its file tree is malformed"));
            }
            let length = child.get("length").and_then(Value::int).filter(|l| *l >= 0 && (*l as u64) <= MAX_FILE_BYTES).ok_or_else(|| bad("a file's size is impossible"))? as u64;
            refuse_link(child)?;
            // As libtorrent: a piece root of 32 bytes, not all zero; and a v2
            // file is never padding (`torrent_invalid_pad_file`).
            if length > 0 && child.get("pieces root").and_then(Value::bytes).is_none_or(|r| r.len() != 32 || r.iter().all(|b| *b == 0)) {
                return Err(bad("a v2 file has no valid piece root"));
            }
            if child.get("attr").and_then(Value::bytes).is_some_and(|a| a.contains(&b'p')) {
                return Err(bad("a v2 file is marked as padding"));
            }
            check_torrent_path(at).map_err(unsafe_path)?;
            out.push(TorrentFile { path: at.clone(), length, pad: false });
            if out.len() > MAX_FILES {
                return Err(bad("it names too many files"));
            }
            continue;
        }
        let name = std::str::from_utf8(key).map_err(|_| bad("a file name is not text"))?;
        at.push(name.to_string());
        walk_tree(child, at, out)?;
        at.pop();
    }
    // Duplicates are refused once the whole tree is read (`from_info`).
    Ok(())
}

/// A v2 torrent's files as the engine lays them out: each file fills whole
/// pieces, so a padding file follows any that does not end on a piece
/// boundary -- the last one too (libtorrent 2.1 pads it; a list without that
/// entry is refused by the engine's cross-check, so every v2-only torrent
/// whose last file was not piece-aligned could not be added).
fn with_v2_padding(files: &[TorrentFile], piece: u64) -> Vec<TorrentFile> {
    let mut out = Vec::with_capacity(files.len() * 2);
    for f in files {
        out.push(f.clone());
        let tail = f.length % piece;
        if tail != 0 {
            let pad = piece - tail;
            out.push(TorrentFile { path: vec![".pad".into(), pad.to_string()], length: pad, pad: true });
        }
    }
    out
}

fn refuse_link(entry: &Value<'_>) -> TorrentResult<()> {
    let attr = entry.get("attr").and_then(Value::bytes).unwrap_or_default();
    if attr.contains(&b'l') || entry.get("symlink path").is_some() {
        return Err(TorrentError::UnsafePath(PathRefusal::Link.to_string()));
    }
    Ok(())
}

/// Two files with one name — even differing only in case — would write into
/// each other on Windows; and libtorrent renames one of them on its own.
///
/// libtorrent 2.1.2's `resolve_duplicate_filenames`
/// (src/resolve_duplicate_filenames.cpp:51-201) renames a file (`a.1.exe`)
/// whose path, in ASCII case, is that of a folder in the torrent or of an
/// earlier file, padding files included under the names the torrent gives
/// them (as its sanitiser reads them: [`engine_element`]); only two padding
/// files of one name and one size may share it. A
/// renamed file is written somewhere VoltGet never named, and the shim then
/// skips its flattening, so every file is (audit run 3, F27). Refused here
/// in any case, not ASCII only.
///
/// `entries`: every entry of the file list in order, by the name libtorrent
/// reads for it, whether it is padding, and its size.
fn refuse_duplicates(entries: &[(&[String], bool, u64)]) -> TorrentResult<()> {
    use std::collections::hash_map::DefaultHasher;
    use std::collections::{HashMap, HashSet};
    use std::hash::{Hash, Hasher};
    // Each path's lower-cased components hashed one after another: every
    // folder on the way and the file itself in one pass, so a deep tree costs
    // its length, not its square (audit run 3, item 26). Two paths sharing a
    // hash by chance refuse a good torrent, never pass a bad one.
    fn walk(path: &[String], at: &mut dyn FnMut(usize, u64)) {
        let mut h = DefaultHasher::new();
        for (i, c) in path.iter().enumerate() {
            c.to_lowercase().hash(&mut h);
            at(i, h.clone().finish());
        }
    }
    let mut folders = HashSet::new();
    for (path, _, _) in entries {
        let last = path.len().saturating_sub(1);
        walk(path, &mut |i, h| {
            if i < last {
                folders.insert(h);
            }
        });
    }
    let mut files: HashMap<u64, (bool, u64)> = HashMap::new();
    for (path, pad, len) in entries {
        let mut key = None;
        walk(path, &mut |_, h| key = Some(h));
        let Some(key) = key else { continue };
        if folders.contains(&key) {
            return Err(TorrentError::UnsafePath("a file in it has the name of a folder in it".into()));
        }
        match files.get(&key) {
            None => {
                files.insert(key, (*pad, *len));
            }
            Some((other_pad, other_len)) if *pad && *other_pad && len == other_len => {}
            Some(_) => return Err(TorrentError::UnsafePath("two files in it would have the same name".into())),
        }
    }
    Ok(())
}

/// libtorrent 2.1.2's reading of one element of a v1 file's path
/// (`sanitize_append_path_element` with `force_element`,
/// src/torrent_info.cpp:163-329, over `parse_utf8_codepoint`,
/// src/utf8.cpp:26-152), for the build VoltGet links (Windows: UNC paths,
/// so no device-name rule). Only ever a padding file's name, for
/// [`refuse_duplicates`] to compare as libtorrent does: a real file's name
/// must already be one libtorrent reads as it is (`check_torrent_path`), and
/// nothing VoltGet writes is named by this.
fn engine_element(raw: &[u8]) -> String {
    /// `parse_utf8_codepoint`: a code point (or -1) and the bytes it took.
    fn codepoint(s: &[u8]) -> (i32, usize) {
        let b = s[0];
        let len = if b < 0x80 {
            return (i32::from(b), 1);
        } else if b >> 5 == 0b110 {
            2
        } else if b >> 4 == 0b1110 {
            3
        } else if b >> 3 == 0b11110 {
            4
        } else if b >> 2 == 0b111110 {
            5
        } else {
            return (-1, 1);
        };
        if len > s.len() {
            return (-1, s.len());
        }
        if len > 4 {
            return (-1, len);
        }
        let mut ch = i32::from(b & [0, 0x7f, 0x1f, 0x0f, 0x07][len]);
        for &c in &s[1..len] {
            if !(0x80..=0xbf).contains(&c) {
                return (-1, len);
            }
            ch = (ch << 6) + i32::from(c & 0x3f);
        }
        let overlong = match len {
            2 => ch < 0x80,
            3 => ch < 0x800,
            _ => ch < 0x10000,
        };
        if overlong || ch > 0x10ffff || (0xd800..=0xdfff).contains(&ch) {
            return (-1, len);
        }
        (ch, len)
    }
    // `filter_path_character`: dropped.
    let dropped = |c: i32| matches!(c, 0x061c | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2064 | 0x2066..=0x2069 | 0xfeff | 0x2f | 0x5c | 0);
    // `valid_path_character`: anything else is written `_`.
    let valid = |c: i32| {
        if c < 32 || c == 0x7f || (0x80..=0x9f).contains(&c) {
            return false;
        }
        c > 127 || !(cfg!(any(windows, target_os = "android")) && b"?<>\"|\x08*:".contains(&(c as u8)))
    };
    if raw.is_empty() {
        return "_".into();
    }
    let mut out: Vec<u8> = Vec::with_capacity(raw.len());
    let (mut added, mut dots, mut chars, mut found_extension) = (0usize, 0usize, 0usize, false);
    let mut i = 0;
    while i < raw.len() {
        let (c, len) = codepoint(&raw[i..]);
        if c >= 0 && dropped(c) {
            i += len;
            continue;
        }
        if c < 0 || !valid(c) {
            out.push(b'_');
            added += 1;
            chars += 1;
            i += len;
            continue;
        }
        out.extend_from_slice(&raw[i..i + len]);
        if c == i32::from(b'.') {
            dots += 1;
        }
        added += len;
        chars += 1;
        // At 240 (characters on Windows, bytes elsewhere): carry on from an
        // extension's dot in the last 9 bytes, or stop.
        if (if cfg!(windows) { chars } else { added }) >= 240 && !found_extension {
            let floor = (raw.len() as isize - 10).max(i as isize);
            let dot = (floor + 1..raw.len() as isize).rev().find(|j| raw[*j as usize] == b'.');
            match dot {
                None => break,
                Some(d) => {
                    found_extension = true;
                    i = d as usize;
                    continue;
                }
            }
        }
        i += len;
    }
    if added == dots && added <= 2 {
        return "_".into();
    }
    if cfg!(windows) {
        while out.last().is_some_and(|b| *b == b' ' || *b == b'.') {
            out.pop();
        }
        if out.is_empty() {
            return "_".into();
        }
    }
    // Only whole code points were copied: it is UTF-8.
    String::from_utf8(out).unwrap_or_else(|_| "_".into())
}

fn unsafe_path(e: PathRefusal) -> TorrentError {
    TorrentError::UnsafePath(e.to_string())
}

fn sha1(b: &[u8]) -> [u8; 20] {
    let d = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, b);
    let mut out = [0u8; 20];
    out.copy_from_slice(d.as_ref());
    out
}

/// Every dictionary in `v` has its keys strictly in order (sorted, none
/// twice): what libtorrent requires of a v2 or hybrid info section
/// (`has_soft_error`).
fn canonical(v: &Value<'_>) -> bool {
    if let Some(entries) = v.dict() {
        entries.windows(2).all(|w| w[0].0 < w[1].0) && entries.iter().all(|(_, child)| canonical(child))
    } else if let Some(items) = v.list() {
        items.iter().all(canonical)
    } else {
        true
    }
}

/// libtorrent's `files_compatible` for a hybrid: the v1 list (padding
/// included) and the v2 layout (each file padded to a piece; a padding entry
/// at the very end dropped when that is the only difference) have as many
/// entries, the same total, and at every index the same real (non-empty,
/// non-padding) file: size, path and offset.
fn files_compatible(v1: &[TorrentFile], v2: &[TorrentFile], single: bool, name: &str) -> bool {
    let mut v2 = v2.to_vec();
    if v2.len() == v1.len() + 1 {
        if let Some(i) = v2.iter().rposition(|f| f.length > 0) {
            if v2[i].pad {
                v2.remove(i);
            }
        }
    }
    let total = |fs: &[TorrentFile]| fs.iter().map(|f| f.length).sum::<u64>();
    if v1.len() != v2.len() || total(v1) != total(&v2) {
        return false;
    }
    let (mut at1, mut at2) = (0u64, 0u64);
    for (a, b) in v1.iter().zip(&v2) {
        let (ra, rb) = (!a.pad && a.length > 0, !b.pad && b.length > 0);
        if ra != rb {
            return false;
        }
        if ra && (a.length != b.length || at1 != at2 || !(a.path == b.path || (single && b.path == [name.to_string()]))) {
            return false;
        }
        at1 += a.length;
        at2 += b.length;
    }
    true
}

/// Each v2 file's size and pieces root (a tree `walk_tree` accepted).
fn v2_roots(node: &Value<'_>, out: &mut Vec<([u8; 32], u64)>) {
    for (key, child) in node.dict().unwrap_or_default() {
        if key.is_empty() {
            let length = child.get("length").and_then(Value::int).unwrap_or(0).max(0) as u64;
            if let Some(root) = child.get("pieces root").and_then(Value::bytes).and_then(|r| <[u8; 32]>::try_from(r).ok()) {
                out.push((root, length));
            }
        } else {
            v2_roots(child, out);
        }
    }
}

/// libtorrent's check of a torrent file's `piece layers` (load_torrent.cpp
/// `parse_piece_layers`): every entry names, by its pieces root, a file larger
/// than a piece that no other entry named, holds exactly one SHA-256 per piece
/// of it, and those hashes make up the root (the tree padded with the root of
/// an all-zero piece).
fn check_piece_layers(layers: &Value<'_>, tree: &Value<'_>, piece: u64) -> TorrentResult<()> {
    let bad = || TorrentError::InvalidTorrentFile("a piece layer does not match its file".into());
    let mut roots = Vec::new();
    v2_roots(tree, &mut roots);
    let mut open: std::collections::HashMap<[u8; 32], u64> = std::collections::HashMap::new();
    for (root, length) in roots {
        if length > piece {
            open.entry(root).or_insert(length);
        }
    }
    let pad = merkle_pad((piece / BLOCK).max(1));
    for (key, layer) in layers.dict().unwrap_or_default() {
        let layer = layer.bytes().ok_or_else(bad)?;
        let root = <[u8; 32]>::try_from(*key).map_err(|_| bad())?;
        if layer.len() % 32 != 0 {
            return Err(bad());
        }
        let length = open.remove(&root).ok_or_else(bad)?;
        if layer.len() as u64 != length.div_ceil(piece) * 32 {
            return Err(bad());
        }
        let leaves: Vec<[u8; 32]> = layer.chunks_exact(32).map(|c| <[u8; 32]>::try_from(c).expect("32 bytes")).collect();
        if merkle_root(&leaves, pad) != root {
            return Err(bad());
        }
    }
    Ok(())
}

/// A v2 block: 16 KiB.
const BLOCK: u64 = 16 * 1024;

/// The root of a subtree of `blocks` all-zero block hashes (BEP 52 padding).
fn merkle_pad(blocks: u64) -> [u8; 32] {
    let (mut h, mut n) = ([0u8; 32], 1u64);
    while n < blocks {
        h = sha256_pair(&h, &h);
        n *= 2;
    }
    h
}

/// The Merkle root of `leaves`, padded with `pad` to a power of two.
fn merkle_root(leaves: &[[u8; 32]], pad: [u8; 32]) -> [u8; 32] {
    let mut level: Vec<[u8; 32]> = leaves.to_vec();
    level.resize(leaves.len().max(1).next_power_of_two(), pad);
    while level.len() > 1 {
        level = level.chunks_exact(2).map(|p| sha256_pair(&p[0], &p[1])).collect();
    }
    level[0]
}

fn sha256_pair(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut both = [0u8; 64];
    both[..32].copy_from_slice(a);
    both[32..].copy_from_slice(b);
    sha256(&both)
}

fn sha256(b: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, b);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Keep a tracker URL once, in the order the torrent lists it, and only if it
/// is a scheme trackers actually use.
fn push_tracker(into: &mut Vec<String>, url: String) {
    let url = url.trim().to_string();
    let ok = ["http://", "https://", "udp://", "ws://", "wss://"].iter().any(|s| url.starts_with(s));
    if ok && !into.contains(&url) {
        into.push(url);
    }
}

/// Keep a web seed once, and only an http(s) URL.
fn push_web_seed(into: &mut Vec<String>, url: &str) {
    let url = url.trim();
    let ok = url.starts_with("http://") || url.starts_with("https://");
    if ok && !into.iter().any(|u| u == url) {
        into.push(url.to_string());
    }
}

impl TorrentInfo {
    /// The canonical magnet link for this torrent: its identity, its name and
    /// the trackers it came with. A `.torrent` file's download carries one of
    /// these as its source, so every torrent row has a link to copy.
    pub fn magnet(&self) -> MagnetLink {
        MagnetLink {
            info_hash: self.info_hash,
            hashes: self.hashes(),
            display_name: Some(self.name.clone()),
            trackers: self.trackers.clone(),
            select_only: None,
            web_seeds: Vec::new(),
            peers: Vec::new(),
        }
    }
}

/// A magnet link, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MagnetLink {
    /// The key the torrent is filed under.
    pub info_hash: InfoHash,
    /// Every identity the link names (`btih`, `btmh` or both).
    pub hashes: InfoHashes,
    /// The `dn` field: what to call it until the real metadata arrives.
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    /// The `so` field: files the link itself asks for.
    pub select_only: Option<Vec<usize>>,
    /// The `ws` fields: web seeds.
    pub web_seeds: Vec<String>,
    /// The `x.pe` fields: peers to try, by address only (never looked up).
    pub peers: Vec<std::net::SocketAddr>,
}

impl MagnetLink {
    /// Parse and check a magnet URI.
    ///
    /// `btih` in either form (40 hex or 32 base32 characters) and `btmh`
    /// (a SHA-256 multihash, `1220` + 64 hex) are accepted, together for a
    /// hybrid torrent.
    pub fn parse(uri: &str) -> TorrentResult<Self> {
        let trimmed = uri.trim();
        if !is_magnet(trimmed) {
            return Err(TorrentError::InvalidMagnet("that is not a magnet link".into()));
        }
        let bad = |m: &str| TorrentError::InvalidMagnet(m.to_string());
        let query = &trimmed[8..];
        let mut hashes = InfoHashes::default();
        let (mut name, mut trackers, mut seeds, mut peers, mut so) = (None, Vec::new(), Vec::new(), Vec::new(), None);
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = urldecode(v).ok_or_else(|| bad("the link is not correctly encoded"))?;
            match k {
                "xt" | "xt.1" | "xt.2" => {
                    if let Some(h) = v.strip_prefix("urn:btih:") {
                        let h = parse_btih(h).ok_or_else(|| bad("its v1 info hash is not valid"))?;
                        if hashes.v1.is_some_and(|x| x != h) {
                            return Err(bad("it names two different torrents"));
                        }
                        hashes.v1 = Some(h);
                    } else if let Some(h) = v.strip_prefix("urn:btmh:") {
                        let h = parse_btmh(h).ok_or_else(|| bad("its v2 info hash is not valid"))?;
                        if hashes.v2.is_some_and(|x| x != h) {
                            return Err(bad("it names two different torrents"));
                        }
                        hashes.v2 = Some(h);
                    }
                }
                "dn" => name = Some(v.trim().to_string()).filter(|n| !n.is_empty()),
                "tr" => push_tracker(&mut trackers, v),
                "ws" => push_web_seed(&mut seeds, &v),
                "x.pe" => {
                    if let Ok(a) = v.parse::<std::net::SocketAddr>() {
                        if !peers.contains(&a) {
                            peers.push(a);
                        }
                    }
                }
                "so" => so = parse_select_only(&v),
                _ => {}
            }
        }
        let info_hash = hashes.canonical().ok_or_else(|| bad("it names no torrent"))?;
        Ok(Self { info_hash, hashes, display_name: name, trackers, select_only: so, web_seeds: seeds, peers })
    }

    /// The link as VoltGet stores and shows it: the identities, the name and
    /// the trackers, in one canonical order. A `.torrent` file's job gets one
    /// of these too, so every torrent row has a source the user can copy.
    pub fn to_uri(&self) -> String {
        let mut s = String::from("magnet:?");
        let mut first = true;
        let mut sep = |s: &mut String| {
            if !first {
                s.push('&');
            }
            first = false;
        };
        if let Some(h) = self.hashes.v1 {
            sep(&mut s);
            s.push_str("xt=urn:btih:");
            s.push_str(&hex::encode(h));
        }
        if let Some(h) = self.hashes.v2 {
            sep(&mut s);
            s.push_str("xt=urn:btmh:1220");
            s.push_str(&hex::encode(h));
        }
        if let Some(n) = &self.display_name {
            s.push_str("&dn=");
            s.push_str(&urlencode(n));
        }
        for t in &self.trackers {
            s.push_str("&tr=");
            s.push_str(&urlencode(t));
        }
        for w in &self.web_seeds {
            s.push_str("&ws=");
            s.push_str(&urlencode(w));
        }
        s
    }

    /// The name to show before the metadata arrives.
    pub fn provisional_name(&self) -> String {
        match &self.display_name {
            Some(n) => safe_folder_name(n, "torrent"),
            None => self.info_hash.to_hex(),
        }
    }
}

fn parse_btih(h: &str) -> Option<[u8; 20]> {
    let mut out = [0u8; 20];
    match h.len() {
        40 => hex::decode_to_slice(h, &mut out).ok().map(|_| out),
        32 => base32(h).filter(|v| v.len() == 20).map(|v| {
            out.copy_from_slice(&v);
            out
        }),
        _ => None,
    }
}

/// `1220` (SHA-256, 32 bytes) followed by the hash in hex.
fn parse_btmh(h: &str) -> Option<[u8; 32]> {
    let hex64 = h.strip_prefix("1220")?;
    if hex64.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex64, &mut out).ok().map(|_| out)
}

/// RFC 4648 base32, upper or lower case, no padding.
fn base32(s: &str) -> Option<Vec<u8>> {
    let mut bits: u64 = 0;
    let mut n = 0u32;
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    for c in s.bytes() {
        let v = match c.to_ascii_uppercase() {
            b'A'..=b'Z' => c.to_ascii_uppercase() - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        bits = (bits << 5) | u64::from(v);
        n += 5;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
            bits &= (1 << n) - 1;
        }
    }
    Some(out)
}

/// `so=0,2,4-6`: file indices, at most 100 000 of them.
fn parse_select_only(v: &str) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for part in v.split(',') {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
                if b < a || b - a > 100_000 {
                    return None;
                }
                out.extend(a..=b);
            }
            None => out.push(part.trim().parse().ok()?),
        }
        if out.len() > 100_000 {
            return None;
        }
    }
    out.sort_unstable();
    out.dedup();
    (!out.is_empty()).then_some(out)
}

fn urldecode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Whether text is a magnet link, for routing input without parsing it.
pub fn is_magnet(text: &str) -> bool {
    text.trim_start().get(..8).is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"))
}

/// Percent-encode everything a magnet field may not carry raw.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            b' ' => out.push_str("%20"),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

mod opt_hex32 {
    pub fn serialize<S: serde::Serializer>(v: &Option<[u8; 32]>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(h) => s.serialize_some(&hex::encode(h)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
        use serde::Deserialize;
        let Some(s) = Option::<String>::deserialize(d)? else { return Ok(None) };
        let mut out = [0u8; 32];
        hex::decode_to_slice(&s, &mut out).map_err(serde::de::Error::custom)?;
        Ok(Some(out))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const HASH: &str = "4d479660992273955aa9d4dd047eb04f80164d9a";

    // ── building torrents by hand ──────────────────────────────────────
    //
    // A `.torrent` is bencode, and the interesting cases here are the ones
    // no real tool would produce: a path that climbs out, a Windows device,
    // a truncated file. Writing the bytes directly is the only way to get
    // them, and it is little more than string building.

    pub fn b_str(s: &str) -> Vec<u8> {
        let mut v = format!("{}:", s.len()).into_bytes();
        v.extend_from_slice(s.as_bytes());
        v
    }

    pub fn b_bytes(b: &[u8]) -> Vec<u8> {
        let mut v = format!("{}:", b.len()).into_bytes();
        v.extend_from_slice(b);
        v
    }

    pub fn b_int(i: u64) -> Vec<u8> {
        format!("i{i}e").into_bytes()
    }

    pub fn b_list(items: Vec<Vec<u8>>) -> Vec<u8> {
        let mut v = b"l".to_vec();
        for i in items {
            v.extend_from_slice(&i);
        }
        v.push(b'e');
        v
    }

    /// Pairs must already be in the order bencode requires: sorted by key.
    pub fn b_dict(pairs: Vec<(&str, Vec<u8>)>) -> Vec<u8> {
        let mut v = b"d".to_vec();
        for (k, val) in pairs {
            v.extend_from_slice(&b_str(k));
            v.extend_from_slice(&val);
        }
        v.push(b'e');
        v
    }

    /// One file, `length` bytes, in one piece.
    fn single_file_torrent(name: &str, length: u64) -> Vec<u8> {
        let pieces = length.div_ceil(16384).max(1) as usize;
        let info = b_dict(vec![
            ("length", b_int(length)),
            ("name", b_str(name)),
            ("piece length", b_int(16384)),
            ("pieces", b_bytes(&vec![7u8; 20 * pieces])),
        ]);
        b_dict(vec![("announce", b_str("udp://tracker.example:80")), ("info", info)])
    }

    /// A folder of files, each given as its own path components.
    fn multi_file_torrent(name: &str, files: &[(&[&str], u64)]) -> Vec<u8> {
        let entries: Vec<Vec<u8>> = files
            .iter()
            .map(|(path, len)| {
                b_dict(vec![
                    ("length", b_int(*len)),
                    ("path", b_list(path.iter().map(|p| b_str(p)).collect())),
                ])
            })
            .collect();
        let total: u64 = files.iter().map(|(_, l)| *l).sum();
        let pieces = total.div_ceil(16384).max(1) as usize;
        let info = b_dict(vec![
            ("files", b_list(entries)),
            ("name", b_str(name)),
            ("piece length", b_int(16384)),
            ("pieces", b_bytes(&vec![9u8; 20 * pieces])),
        ]);
        b_dict(vec![
            ("announce", b_str("http://tracker.example/announce")),
            (
                "announce-list",
                b_list(vec![
                    b_list(vec![b_str("http://tracker.example/announce")]),
                    b_list(vec![b_str("udp://other.example:6969"), b_str("not a url")]),
                ]),
            ),
            ("info", info),
        ])
    }

    /// A v2 file entry for the file tree.
    fn v2_leaf(length: u64) -> Vec<u8> {
        let mut props = vec![("length", b_int(length))];
        if length > 0 {
            props.push(("pieces root", b_bytes(&[5u8; 32])));
        }
        b_dict(vec![("", b_dict(props))])
    }

    /// A dictionary with byte-string keys (sorted here, as bencode requires).
    fn b_dict_raw(mut pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut v = b"d".to_vec();
        for (k, val) in pairs {
            v.extend_from_slice(&b_bytes(&k));
            v.extend_from_slice(&val);
        }
        v.push(b'e');
        v
    }

    /// VoltGet and libtorrent read `t` alike: both accept it or both refuse it.
    fn agree(t: &[u8]) -> bool {
        let ours = TorrentInfo::from_bytes(t).is_ok();
        let theirs = voltget_torrent_lt::parse_torrent(t).is_ok();
        assert_eq!(ours, theirs, "VoltGet {} what libtorrent {}", if ours { "accepts" } else { "refuses" }, if theirs { "accepts" } else { "refuses" });
        ours
    }

    /// A v2 torrent of one file of `pieces` 32 KiB pieces (two blocks each),
    /// its pieces root made from `layer`, with `layers` as its piece layers.
    fn v2_with_layers(layer: &[[u8; 32]], length: u64, layers: Option<Vec<u8>>) -> Vec<u8> {
        let root = merkle_root(layer, merkle_pad(2));
        let leaf = b_dict(vec![("", b_dict(vec![("length", b_int(length)), ("pieces root", b_bytes(&root))]))]);
        let info = b_dict(vec![("file tree", b_dict(vec![("f.bin", leaf)])), ("meta version", b_int(2)), ("name", b_str("v2")), ("piece length", b_int(32 * 1024))]);
        let mut top = vec![("info", info)];
        if let Some(l) = layers {
            top.push(("piece layers", l));
        }
        b_dict(top)
    }

    #[test]
    fn a_v2_torrent_file_s_piece_layers_must_make_up_its_files_roots_as_libtorrent_reads_them() {
        let layer: Vec<[u8; 32]> = (1..=3u8).map(|i| [i; 32]).collect();
        let length = 3 * 32 * 1024 - 100;
        let root = merkle_root(&layer, merkle_pad(2));
        let flat: Vec<u8> = layer.iter().flatten().copied().collect();
        // Right: accepted by both.
        assert!(agree(&v2_with_layers(&layer, length, Some(b_dict_raw(vec![(root.to_vec(), b_bytes(&flat))])))));
        // None at all: accepted (they come from peers).
        assert!(agree(&v2_with_layers(&layer, length, None)));
        // Not a dictionary: ignored by both.
        assert!(agree(&v2_with_layers(&layer, length, Some(b_int(7)))));
        // One hash changed: refused by both.
        let mut flipped = flat.clone();
        flipped[40] ^= 1;
        assert!(!agree(&v2_with_layers(&layer, length, Some(b_dict_raw(vec![(root.to_vec(), b_bytes(&flipped))])))));
        // A piece short, or not whole hashes: refused.
        assert!(!agree(&v2_with_layers(&layer, length, Some(b_dict_raw(vec![(root.to_vec(), b_bytes(&flat[..64]))])))));
        assert!(!agree(&v2_with_layers(&layer, length, Some(b_dict_raw(vec![(root.to_vec(), b_bytes(&flat[..95]))])))));
        // A root that is no file's: refused.
        assert!(!agree(&v2_with_layers(&layer, length, Some(b_dict_raw(vec![(vec![9u8; 32], b_bytes(&flat))])))));
        // The pad is a zero piece's root, not zero: a layer whose padding the
        // reader got wrong would not match.
        let wrong_pad = merkle_root(&layer, [0u8; 32]);
        assert_ne!(wrong_pad, root);
    }

    /// A hybrid of two files (40 000 and 5 000 bytes, 16 KiB pieces): v1 list
    /// with a padding file of `pads[0]` bytes after the first (and of
    /// `pads[1]` after the second, if given); v2 tree.
    fn hybrid(pads: &[u64], v1_names: [&str; 2]) -> Vec<u8> {
        let leaf = |len: u64| b_dict(vec![("", b_dict(vec![("length", b_int(len)), ("pieces root", b_bytes(&[5u8; 32]))]))]);
        let tree = b_dict(vec![("a.bin", leaf(40_000)), ("b.bin", leaf(5_000))]);
        let file = |len: u64, name: &str, attr: Option<&str>| {
            let mut e = Vec::new();
            if let Some(a) = attr {
                e.push(("attr", b_str(a)));
            }
            e.push(("length", b_int(len)));
            e.push(("path", b_list(vec![b_str(name)])));
            b_dict(e)
        };
        let mut files = vec![file(40_000, v1_names[0], None), file(pads[0], "1", Some("p")), file(5_000, v1_names[1], None)];
        if let Some(tail) = pads.get(1) {
            files.push(file(*tail, "2", Some("p")));
        }
        let files = b_list(files);
        let pieces = (40_000 + pads.iter().sum::<u64>() + 5_000).div_ceil(16384) as usize;
        let info = b_dict(vec![
            ("file tree", tree),
            ("files", files),
            ("meta version", b_int(2)),
            ("name", b_str("hy")),
            ("piece length", b_int(16384)),
            ("pieces", b_bytes(&vec![3u8; 20 * pieces])),
        ]);
        b_dict(vec![("info", info)])
    }

    #[test]
    fn a_hybrid_s_two_file_lists_must_match_entry_for_entry_as_libtorrent_reads_them() {
        // Padded exactly as v2 lays it out: read by both.
        assert!(agree(&hybrid(&[49_152 - 40_000], ["a.bin", "b.bin"])));
        // Padding that puts the second file at another offset: refused by both.
        assert!(!agree(&hybrid(&[9_000], ["a.bin", "b.bin"])));
        // The same entries, sizes and total as v2's layout (a, padding, b,
        // padding), the padding split otherwise: only b.bin's offset differs.
        // Refused by both (libtorrent compares each real file's offset).
        assert!(agree(&hybrid(&[49_152 - 40_000, 65_536 - 49_152 - 5_000], ["a.bin", "b.bin"])));
        assert!(!agree(&hybrid(&[4_576, 65_536 - 40_000 - 4_576 - 5_000], ["a.bin", "b.bin"])));
        // Another name in the v1 list: refused by both.
        assert!(!agree(&hybrid(&[49_152 - 40_000], ["a.bin", "c.bin"])));
    }

    #[test]
    fn the_metadata_version_and_canonical_bencode_rules_are_libtorrent_s() {
        let v1_info = |extra: Vec<(&str, Vec<u8>)>| {
            let mut e = vec![("length", b_int(20_000))];
            e.extend(extra);
            e.push(("name", b_str("x.bin")));
            e.push(("piece length", b_int(16384)));
            e.push(("pieces", b_bytes(&[1u8; 40])));
            e.sort_by(|a, b| a.0.cmp(b.0));
            b_dict(vec![("info", b_dict(e))])
        };
        assert!(agree(&v1_info(vec![])));
        // An unknown metadata version: refused, v1 hashes or not.
        assert!(!agree(&v1_info(vec![("meta version", b_int(3))])));
        // v2 files without saying version 2: refused.
        assert!(!agree(&v1_info(vec![("file tree", b_dict(vec![("x.bin", v2_leaf(20_000))]))])));
        // A non-number version reads as none: a plain v1 torrent.
        assert!(agree(&v1_info(vec![("meta version", b_str("two"))])));
        // Keys out of order: libtorrent minds only from version 1 up.
        let unsorted = |mv: Option<u64>| {
            let mut info = b"d".to_vec();
            info.extend_from_slice(&b_str("name"));
            info.extend_from_slice(&b_str("x.bin"));
            info.extend_from_slice(&b_str("length"));
            info.extend_from_slice(&b_int(20_000));
            if let Some(v) = mv {
                info.extend_from_slice(&b_str("meta version"));
                info.extend_from_slice(&b_int(v));
            }
            info.extend_from_slice(&b_str("piece length"));
            info.extend_from_slice(&b_int(16384));
            info.extend_from_slice(&b_str("pieces"));
            info.extend_from_slice(&b_bytes(&[1u8; 40]));
            info.push(b'e');
            let mut t = b"d".to_vec();
            t.extend_from_slice(&b_str("info"));
            t.extend_from_slice(&info);
            t.push(b'e');
            t
        };
        assert!(agree(&unsorted(None)), "v1: libtorrent reads unsorted keys");
        assert!(!agree(&unsorted(Some(1))), "version 1 and up: refused");
    }

    /// libtorrent treats any non-zero `private` flag as private: so does
    /// VoltGet, which seals such a torrent's trackers and hands it no peer
    /// from a search (O-TOR-D5).
    #[test]
    fn a_private_flag_libtorrent_honours_is_private_here_too() {
        for (flag, private) in [(0u64, false), (1, true), (2, true), (7, true)] {
            let info = b_dict(vec![
                ("length", b_int(10)),
                ("name", b_str("p")),
                ("piece length", b_int(16384)),
                ("pieces", b_bytes(&[7u8; 20])),
                ("private", b_int(flag)),
            ]);
            let t = b_dict(vec![("announce", b_str("https://tracker.example/announce")), ("info", info)]);
            assert_eq!(TorrentInfo::from_bytes(&t).unwrap().private, private, "private={flag}");
        }
    }

    #[test]
    fn sizes_beyond_libtorrent_s_limits_are_refused_at_its_exact_bounds() {
        let one = |len: u64| {
            let pl = MAX_PIECE_BYTES as u64;
            let pieces = len.div_ceil(pl) as usize;
            b_dict(vec![("info", b_dict(vec![("length", b_int(len)), ("name", b_str("big.bin")), ("piece length", b_int(pl)), ("pieces", b_bytes(&vec![1u8; 20 * pieces]))]))])
        };
        assert!(agree(&one(MAX_FILE_BYTES)), "the largest file libtorrent takes");
        assert!(!agree(&one(MAX_FILE_BYTES + 1)), "one byte more");
        // The whole torrent: 16 of the largest files fit, 17 do not.
        let many = |n: usize| {
            let files: Vec<Vec<u8>> = (0..n).map(|i| b_dict(vec![("length", b_int(MAX_FILE_BYTES)), ("path", b_list(vec![b_str(&format!("f{i:02}"))]))])).collect();
            let pl = MAX_PIECE_BYTES as u64;
            let pieces = (MAX_FILE_BYTES * n as u64).div_ceil(pl) as usize;
            b_dict(vec![("info", b_dict(vec![("files", b_list(files)), ("name", b_str("many")), ("piece length", b_int(pl)), ("pieces", b_bytes(&vec![1u8; 20 * pieces]))]))])
        };
        assert!(agree(&many(16)));
        assert!(!agree(&many(17)));
        // The largest piece libtorrent takes, and one byte more.
        let piece = |pl: u64| b_dict(vec![("info", b_dict(vec![("length", b_int(pl)), ("name", b_str("p.bin")), ("piece length", b_int(pl)), ("pieces", b_bytes(&[1u8; 20]))]))]);
        assert!(agree(&piece(MAX_PIECE_BYTES as u64)));
        assert!(!agree(&piece(MAX_PIECE_BYTES as u64 + 1)));
    }

    #[test]
    fn a_padding_file_s_own_name_never_reaches_the_file_list() {
        let files = b_list(vec![
            b_dict(vec![("length", b_int(16384)), ("path", b_list(vec![b_str("a.bin")]))]),
            b_dict(vec![("attr", b_str("p")), ("length", b_int(100)), ("path", b_list(vec![b_str("..\u{0}\u{202e}")]))]),
            b_dict(vec![("length", b_int(100)), ("path", b_list(vec![b_str("b.bin")]))]),
        ]);
        let t = b_dict(vec![("info", b_dict(vec![("files", files), ("name", b_str("p")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))]))]);
        let info = TorrentInfo::from_bytes(&t).expect("read");
        assert_eq!(info.files[1].path, vec![".pad".to_string(), "100".to_string()]);
        assert!(info.files[1].pad);
    }

    #[test]
    fn a_file_list_comes_before_a_length_as_libtorrent_reads_it() {
        // A list of two files and, beside it, a `length`: both read the list.
        let files = b_list(vec![
            b_dict(vec![("length", b_int(70_001)), ("path", b_list(vec![b_str("a.bin")]))]),
            b_dict(vec![("length", b_int(5_000)), ("path", b_list(vec![b_str("b.txt")]))]),
        ]);
        let t = b_dict(vec![("info", b_dict(vec![("files", files), ("length", b_int(70_001)), ("name", b_str("Pack")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 100]))]))]);
        let ours = TorrentInfo::from_bytes(&t).expect("read");
        let theirs = voltget_torrent_lt::parse_torrent(&t).expect("libtorrent reads it");
        assert_eq!((ours.files.len() as u64, ours.total_bytes), (theirs.files, theirs.total_bytes));
        assert!(!ours.single_file);
    }

    #[test]
    fn a_v2_file_marked_as_padding_or_with_a_zero_root_is_refused_as_libtorrent_does() {
        let v2 = |leaf: Vec<u8>| b_dict(vec![("info", b_dict(vec![("file tree", b_dict(vec![("x.bin", b_dict(vec![("", leaf)]))])), ("meta version", b_int(2)), ("name", b_str("v2")), ("piece length", b_int(16384))]))]);
        assert!(agree(&v2(b_dict(vec![("length", b_int(70_001)), ("pieces root", b_bytes(&[5u8; 32]))]))));
        assert!(!agree(&v2(b_dict(vec![("attr", b_str("p")), ("length", b_int(70_001)), ("pieces root", b_bytes(&[5u8; 32]))]))));
        assert!(!agree(&v2(b_dict(vec![("length", b_int(70_001)), ("pieces root", b_bytes(&[0u8; 32]))]))));
    }

    #[test]
    fn a_path_deeper_than_libtorrent_reads_is_refused_at_its_exact_bound() {
        let deep = |n: usize| {
            let mut comps: Vec<Vec<u8>> = (0..n - 1).map(|i| b_str(&format!("d{i}"))).collect();
            comps.push(b_str("f.bin"));
            let files = b_list(vec![b_dict(vec![("length", b_int(20_000)), ("path", b_list(comps))])]);
            b_dict(vec![("info", b_dict(vec![("files", files), ("name", b_str("deep")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))]))])
        };
        assert!(agree(&deep(MAX_PATH_DEPTH)));
        assert!(!agree(&deep(MAX_PATH_DEPTH + 1)));
    }

    #[test]
    fn bitcomet_padding_files_are_padding_as_libtorrent_reads_them() {
        // A real file, BitComet's padding to the piece boundary, a real file.
        let pad_name = "_____padding_file_0_if you see this file, please update to BitComet 0.85 or above____";
        let files = b_list(vec![
            b_dict(vec![("length", b_int(40_000)), ("path", b_list(vec![b_str("a.bin")]))]),
            b_dict(vec![("length", b_int(9_152)), ("path", b_list(vec![b_str(pad_name)]))]),
            b_dict(vec![("length", b_int(5_000)), ("path", b_list(vec![b_str("b.bin")]))]),
        ]);
        let t = b_dict(vec![("info", b_dict(vec![("files", files), ("name", b_str("old")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 80]))]))]);
        let ours = TorrentInfo::from_bytes(&t).expect("read");
        assert!(ours.files[1].pad, "BitComet's padding is padding");
        let theirs = voltget_torrent_lt::parse_torrent(&t).expect("libtorrent reads it");
        assert_eq!((ours.files.iter().filter(|f| !f.pad).count() as u64, ours.total_bytes), (theirs.files, theirs.total_bytes));
        // A single file that is all padding: refused.
        let single = b_dict(vec![("info", b_dict(vec![("length", b_int(20_000)), ("name", b_str(pad_name)), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))]))]);
        assert!(TorrentInfo::from_bytes(&single).is_err());
    }

    #[test]
    fn a_v2_node_that_is_both_a_file_and_a_folder_is_refused_as_libtorrent_does() {
        let leaf = |len: u64| b_dict(vec![("length", b_int(len)), ("pieces root", b_bytes(&[5u8; 32]))]);
        let v2 = |tree: Vec<u8>| b_dict(vec![("info", b_dict(vec![("file tree", tree), ("meta version", b_int(2)), ("name", b_str("v2")), ("piece length", b_int(16384))]))]);
        // Found by the fuzzer: `x.bin` holds its file and a folder `x.bin`.
        let both = b_dict(vec![("x.bin", b_dict(vec![("", leaf(70_001)), ("x.bin", b_dict(vec![]))]))]);
        assert!(!agree(&v2(both)));
        // An empty folder beside a file: read by both.
        let empty_dir = b_dict(vec![("d", b_dict(vec![])), ("x.bin", b_dict(vec![("", leaf(70_001))]))]);
        assert!(agree(&v2(empty_dir)));
    }

    #[test]
    fn a_padding_entry_that_is_also_a_link_is_refused() {
        // Found by the fuzzer: libtorrent reads it as an empty link, so a
        // hybrid's two lists differ; VoltGet refuses links in any case.
        let files = b_list(vec![
            b_dict(vec![("length", b_int(16384)), ("path", b_list(vec![b_str("a.bin")]))]),
            b_dict(vec![("attr", b_str("lp")), ("length", b_int(100)), ("path", b_list(vec![b_str(".pad"), b_str("100")]))]),
            b_dict(vec![("length", b_int(100)), ("path", b_list(vec![b_str("b.bin")]))]),
        ]);
        let t = b_dict(vec![("info", b_dict(vec![("files", files), ("name", b_str("p")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))]))]);
        assert!(TorrentInfo::from_bytes(&t).is_err());
        // In a hybrid, libtorrent refuses it as well.
        let leaf = |len: u64| b_dict(vec![("", b_dict(vec![("length", b_int(len)), ("pieces root", b_bytes(&[5u8; 32]))]))]);
        let tree = b_dict(vec![("a.bin", leaf(40_000)), ("b.bin", leaf(5_000))]);
        let v1 = b_list(vec![
            b_dict(vec![("length", b_int(40_000)), ("path", b_list(vec![b_str("a.bin")]))]),
            b_dict(vec![("attr", b_str("lp")), ("length", b_int(9_152)), ("path", b_list(vec![b_str(".pad"), b_str("9152")]))]),
            b_dict(vec![("length", b_int(5_000)), ("path", b_list(vec![b_str("b.bin")]))]),
        ]);
        let info = b_dict(vec![("file tree", tree), ("files", v1), ("meta version", b_int(2)), ("name", b_str("hy")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[3u8; 80]))]);
        assert!(!agree(&b_dict(vec![("info", info)])));
    }

    #[test]
    fn a_padding_file_whose_path_is_not_text_is_refused_as_libtorrent_does() {
        let files = b_list(vec![
            b_dict(vec![("length", b_int(16384)), ("path", b_list(vec![b_str("a.bin")]))]),
            b_dict(vec![("attr", b_str("p")), ("length", b_int(100)), ("path", b_list(vec![b_int(5)]))]),
            b_dict(vec![("length", b_int(100)), ("path", b_list(vec![b_str("b.bin")]))]),
        ]);
        let t = b_dict(vec![("info", b_dict(vec![("files", files), ("name", b_str("p")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))]))]);
        assert!(!agree(&t));
    }

    #[test]
    fn a_hybrid_whose_v1_half_has_no_piece_hashes_is_refused_as_libtorrent_does() {
        let leaf = b_dict(vec![("", b_dict(vec![("length", b_int(40_000)), ("pieces root", b_bytes(&[5u8; 32]))]))]);
        let files = b_list(vec![b_dict(vec![("length", b_int(40_000)), ("path", b_list(vec![b_str("f.bin")]))])]);
        let info = b_dict(vec![("file tree", b_dict(vec![("f.bin", leaf)])), ("files", files), ("meta version", b_int(2)), ("name", b_str("hy")), ("piece length", b_int(16384))]);
        assert!(!agree(&b_dict(vec![("info", info)])));
    }

    /// SEC-08: the name VoltGet checks is the name the file is written as.
    #[test]
    fn a_name_libtorrent_would_read_differently_is_refused() {
        let info = |extra: Vec<(&'static str, Vec<u8>)>| {
            let mut i = vec![("length", b_int(20_000)), ("name", b_str("readme.txt")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))];
            i.extend(extra);
            i.sort_by(|a, b| a.0.cmp(b.0));
            b_dict(vec![("info", b_dict(i))])
        };
        assert!(TorrentInfo::from_bytes(&info(vec![])).is_ok());
        // A name.utf-8 that is not text beside a harmless name.
        assert!(TorrentInfo::from_bytes(&info(vec![("name.utf-8", b_bytes(&[b'a', 0xff, b'.', b'e', b'x', b'e']))])).is_err());
        // A text name.utf-8 is the one used, by both.
        let t = TorrentInfo::from_bytes(&info(vec![("name.utf-8", b_str("notes.txt"))])).unwrap();
        assert_eq!(t.files[0].path, vec!["notes.txt".to_string()]);
    }

    #[test]
    fn a_torrent_without_a_usable_name_is_refused_as_libtorrent_does() {
        let with_name = |name: Option<Vec<u8>>| {
            let mut info = vec![("length", b_int(20_000))];
            if let Some(n) = name {
                info.push(("name", n));
            }
            info.push(("piece length", b_int(16384)));
            info.push(("pieces", b_bytes(&[1u8; 40])));
            b_dict(vec![("info", b_dict(info))])
        };
        assert!(!agree(&with_name(None)), "no name");
        assert!(!agree(&with_name(Some(b_str("")))), "empty");
        assert!(agree(&with_name(Some(b_str("ok.bin")))));
        // Only dots and separators: refused by both. Text around dots: read
        // by both.
        for n in [&b".."[..], b".", b"/"] {
            assert!(!agree(&with_name(Some(b_bytes(n)))), "{:?}", String::from_utf8_lossy(n));
        }
        assert!(agree(&with_name(Some(b_bytes(b"..x")))));
        // SEC-08: a single file whose name is not UTF-8 is refused by
        // VoltGet: libtorrent would store it under its own reading.
        assert!(TorrentInfo::from_bytes(&with_name(Some(b_bytes(&[0xff, 0xfe, b'x'])))).is_err());
        // Only spaces: libtorrent reads it (it cleans names its own way); a
        // single file of that name cannot be stored on Windows, so VoltGet's
        // path check refuses it. VoltGet may refuse more, never accept more.
        for n in [&b" . "[..], b" "] {
            let t = with_name(Some(b_bytes(n)));
            assert!(TorrentInfo::from_bytes(&t).is_err(), "{:?}", String::from_utf8_lossy(n));
        }
    }

    #[test]
    fn a_single_file_torrent_reads_as_one_file() {
        let info = TorrentInfo::from_bytes(&single_file_torrent("ubuntu.iso", 4096)).unwrap();
        assert_eq!(info.name, "ubuntu.iso");
        assert!(info.single_file);
        assert_eq!(info.files.len(), 1);
        assert_eq!(info.files[0].display_path(), "ubuntu.iso");
        assert_eq!(info.files[0].length, 4096);
        assert_eq!(info.total_bytes, 4096);
        assert_eq!(info.piece_length, 16384);
        assert_eq!(info.trackers, vec!["udp://tracker.example:80"]);
        assert_eq!(info.info_hash.to_hex().len(), 40);
        assert!(info.info_hash_v2.is_none());
    }

    #[test]
    fn the_identity_is_the_hash_of_the_info_dictionary_as_written() {
        let bytes = single_file_torrent("a.bin", 4096);
        let info = TorrentInfo::from_bytes(&bytes).unwrap();
        let top = bencode::decode(&bytes, Limits::default()).unwrap();
        let raw = &bytes[top.get("info").unwrap().span.clone()];
        assert_eq!(info.info_hash, InfoHash::V1(sha1(raw)));
        assert_eq!(TorrentInfo::from_info_bytes(raw).unwrap().info_hash, info.info_hash, "a peer's info dict gives the same identity");
    }

    #[test]
    fn a_multi_file_torrent_keeps_its_folders_and_order() {
        let bytes = multi_file_torrent(
            "Season 1",
            &[(&["ep01.mkv"], 20_000), (&["extras", "behind the scenes.mkv"], 5_000)],
        );
        let info = TorrentInfo::from_bytes(&bytes).unwrap();
        assert_eq!(info.name, "Season 1");
        assert!(!info.single_file);
        assert_eq!(info.files.len(), 2);
        assert_eq!(info.files[0].display_path(), "ep01.mkv");
        assert_eq!(info.files[1].display_path(), "extras/behind the scenes.mkv");
        assert_eq!(info.files[1].path, vec!["extras", "behind the scenes.mkv"]);
        assert_eq!(info.total_bytes, 25_000);
        // Announce and announce-list, each kept once, and nothing that is not a URL.
        assert_eq!(info.trackers, vec!["http://tracker.example/announce", "udp://other.example:6969"]);
    }

    #[test]
    fn a_torrent_that_would_write_outside_its_folder_is_refused() {
        let cases: Vec<(&str, &[&str])> = vec![
            ("climbing out", &["..", "..", "autoexec.bat"]),
            ("an absolute path", &["C:", "Windows", "System32", "drivers", "etc", "hosts"]),
            ("a unix absolute path", &["/etc", "passwd"]),
            ("a device", &["CON"]),
            ("a stream", &["notes.txt:secret"]),
        ];
        for (what, path) in cases {
            let bytes = multi_file_torrent("hostile", &[(path, 1000)]);
            let e = TorrentInfo::from_bytes(&bytes).unwrap_err();
            assert!(
                matches!(e, TorrentError::UnsafePath(_) | TorrentError::InvalidTorrentFile(_)),
                "{what} must be refused, got {e:?}"
            );
        }
        // A name that is merely awkward is not a refusal: it becomes a folder.
        let ok = TorrentInfo::from_bytes(&multi_file_torrent("../../etc", &[(&["a.bin"], 10)])).unwrap();
        assert_eq!(ok.name, ".._.._etc");
    }

    #[test]
    fn two_files_that_windows_would_merge_are_refused() {
        let bytes = multi_file_torrent("dup", &[(&["A.txt"], 10), (&["a.TXT"], 10)]);
        assert!(matches!(TorrentInfo::from_bytes(&bytes), Err(TorrentError::UnsafePath(_))));
    }

    #[test]
    fn a_file_that_is_not_a_torrent_is_refused_without_panicking() {
        for bad in [
            b"".to_vec(),
            b"not bencode at all".to_vec(),
            b"d4:infod4:name4:teseee".to_vec(),
            single_file_torrent("a.bin", 4096)[..20].to_vec(),
            single_file_torrent("a.bin", 0),
            {
                // Valid bencode, but the pieces do not cover the content.
                let info = b_dict(vec![("length", b_int(10_000_000)), ("name", b_str("a")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 20]))]);
                b_dict(vec![("info", info)])
            },
            {
                let mut v = single_file_torrent("a.bin", 4096);
                v.push(b'x');
                v
            },
        ] {
            let e = TorrentInfo::from_bytes(&bad);
            assert!(e.is_err(), "must be refused: {:?}", &bad[..bad.len().min(24)]);
        }
    }

    #[test]
    fn padding_files_keep_their_place_but_are_not_the_users() {
        let entries = vec![
            b_dict(vec![("length", b_int(10_000)), ("path", b_list(vec![b_str("a.bin")]))]),
            b_dict(vec![("attr", b_str("p")), ("length", b_int(6_384)), ("path", b_list(vec![b_str(".pad"), b_str("6384")]))]),
            b_dict(vec![("length", b_int(5_000)), ("path", b_list(vec![b_str("b.bin")]))]),
        ];
        let info = b_dict(vec![("files", b_list(entries)), ("name", b_str("padded")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))]);
        let t = TorrentInfo::from_bytes(&b_dict(vec![("info", info)])).unwrap();
        assert_eq!(t.files.len(), 3);
        assert!(t.files[1].pad);
        assert_eq!(t.total_bytes, 15_000, "padding is not the user's content");
        assert_eq!(t.user_files().map(|(i, _)| i).collect::<Vec<_>>(), vec![0, 2]);
    }

    #[test]
    fn a_v2_torrent_is_read_and_named_by_its_sha256() {
        let tree = b_dict(vec![("dir", b_dict(vec![("a.bin", v2_leaf(20_000)), ("b.bin", v2_leaf(100))]))]);
        let info = b_dict(vec![("file tree", tree), ("meta version", b_int(2)), ("name", b_str("v2")), ("piece length", b_int(16384))]);
        let bytes = b_dict(vec![("info", info.clone())]);
        let t = TorrentInfo::from_bytes(&bytes).unwrap();
        assert_eq!(t.info_hash, InfoHash::V2(sha256(&info)));
        assert_eq!(t.info_hash.to_hex().len(), 64);
        assert_eq!(t.files.iter().filter(|f| !f.pad).map(|f| f.display_path()).collect::<Vec<_>>(), vec!["dir/a.bin", "dir/b.bin"]);
        assert!(t.files[1].pad, "the first file is padded to a piece boundary, as the engine lays it out");
        assert_eq!(t.files[1].length, 32_768 - 20_000);
        assert!(t.files[3].pad, "and so is the last, as libtorrent 2.1 lays it out");
        assert_eq!(t.files[3].length, 16_384 - 100);
        assert_eq!(t.files.len(), 4);
        assert_eq!(t.total_bytes, 20_100);
        // A v2 piece length must be a power of two of at least 16 KiB.
        let odd = b_dict(vec![("file tree", b_dict(vec![("a", v2_leaf(10))])), ("meta version", b_int(2)), ("name", b_str("x")), ("piece length", b_int(20000))]);
        assert!(TorrentInfo::from_bytes(&b_dict(vec![("info", odd)])).is_err());
    }

    #[test]
    fn a_hybrid_has_both_identities_and_its_two_descriptions_must_agree() {
        let tree = b_dict(vec![("a.bin", v2_leaf(20_000)), ("b.bin", v2_leaf(100))]);
        let files = |second: u64| {
            b_list(vec![
                b_dict(vec![("length", b_int(20_000)), ("path", b_list(vec![b_str("a.bin")]))]),
                b_dict(vec![("attr", b_str("p")), ("length", b_int(12_768)), ("path", b_list(vec![b_str(".pad"), b_str("12768")]))]),
                b_dict(vec![("length", b_int(second)), ("path", b_list(vec![b_str("b.bin")]))]),
            ])
        };
        let info = |second: u64| {
            b_dict(vec![
                ("file tree", tree.clone()),
                ("files", files(second)),
                ("meta version", b_int(2)),
                ("name", b_str("hy")),
                ("piece length", b_int(16384)),
                ("pieces", b_bytes(&[3u8; 60])),
            ])
        };
        let good = info(100);
        let t = TorrentInfo::from_bytes(&b_dict(vec![("info", good.clone())])).unwrap();
        assert_eq!(t.info_hash, InfoHash::V1(sha1(&good)), "filed under its v1 identity");
        assert_eq!(t.info_hash_v2, Some(sha256(&good)));
        assert!(t.hashes().same(&InfoHashes { v1: None, v2: Some(sha256(&good)) }), "its v2 magnet is the same torrent");
        let bad = info(101);
        assert!(TorrentInfo::from_bytes(&b_dict(vec![("info", bad)])).is_err(), "disagreeing descriptions are refused");
    }

    #[test]
    fn a_magnet_link_is_read_in_either_hash_form() {
        let m = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{HASH}")).unwrap();
        assert_eq!(m.info_hash.to_hex(), HASH);
        assert_eq!(m.provisional_name(), HASH, "with no name, the hash is what there is");

        // The same hash in base32, as many sites still write it.
        let base32 = "JVDZMYEZEJZZKWVJ2TOQI7VQJ6ABMTM2";
        let m32 = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{base32}")).unwrap();
        assert_eq!(m32.info_hash, m.info_hash);
    }

    #[test]
    fn the_name_and_trackers_are_kept_once_and_in_order() {
        let uri = format!(
            "magnet:?xt=urn:btih:{HASH}&dn=Ubuntu%2024.04%20LTS&tr=udp%3A%2F%2Ftracker.one%3A80&tr=http%3A%2F%2Ftracker.two%2Fann&tr=udp%3A%2F%2Ftracker.one%3A80"
        );
        let m = MagnetLink::parse(&uri).unwrap();
        assert_eq!(m.display_name.as_deref(), Some("Ubuntu 24.04 LTS"));
        assert_eq!(m.trackers, vec!["udp://tracker.one:80", "http://tracker.two/ann"], "the repeat is dropped");
        assert_eq!(m.provisional_name(), "Ubuntu 24.04 LTS");

        // And it comes back out as one canonical link.
        let again = MagnetLink::parse(&m.to_uri()).unwrap();
        assert_eq!(again, m);
    }

    #[test]
    fn a_link_with_nothing_to_download_is_refused() {
        for bad in [
            "",
            "not a link",
            "https://example.com/a.torrent",
            "magnet:?dn=no+hash",
            "magnet:?xt=urn:btih:tooshort",
            "magnet:?xt=urn:sha1:4d479660992273955aa9d4dd047eb04f80164d9a",
            "magnet:?xt=urn:btmh:1114aaaa",
            "magnet:?xt=urn:btih:4d479660992273955aa9d4dd047eb04f80164d9a&xt=urn:btih:0000000000000000000000000000000000000000",
            "magnet:?xt=urn:btih:%ZZ",
        ] {
            assert!(MagnetLink::parse(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn v2_and_hybrid_links_are_read() {
        let v2hex = "caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e";
        let v2 = MagnetLink::parse(&format!("magnet:?xt=urn:btmh:1220{v2hex}")).unwrap();
        assert_eq!(v2.info_hash.to_hex(), v2hex);
        assert!(v2.hashes.v1.is_none());
        let hybrid = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{HASH}&xt=urn:btmh:1220{v2hex}&ws=http%3A%2F%2Fseed.example%2Fa&x.pe=127.0.0.1%3A6881&so=0,2-3")).unwrap();
        assert_eq!(hybrid.info_hash.to_hex(), HASH, "a hybrid is filed under its v1 identity");
        assert_eq!(hybrid.hashes.v2.map(hex::encode).as_deref(), Some(v2hex));
        assert_eq!(hybrid.web_seeds, vec!["http://seed.example/a"]);
        assert_eq!(hybrid.peers, vec!["127.0.0.1:6881".parse().unwrap()]);
        assert_eq!(hybrid.select_only, Some(vec![0, 2, 3]));
        assert!(hybrid.hashes.same(&v2.hashes), "the two links name one torrent");
        let again = MagnetLink::parse(&hybrid.to_uri()).unwrap();
        assert_eq!(again.hashes, hybrid.hashes);
    }

    #[test]
    fn identities_match_only_when_nothing_disagrees() {
        let a = InfoHashes { v1: Some([1; 20]), v2: Some([2; 32]) };
        assert!(a.same(&InfoHashes { v1: Some([1; 20]), v2: None }));
        assert!(a.same(&InfoHashes { v1: None, v2: Some([2; 32]) }));
        assert!(!a.same(&InfoHashes { v1: Some([1; 20]), v2: Some([9; 32]) }), "a disagreeing v2 is another torrent");
        assert!(!a.same(&InfoHashes { v1: Some([9; 20]), v2: None }));
        assert!(!InfoHashes::default().same(&InfoHashes::default()));
    }

    #[test]
    fn an_info_hash_survives_being_written_down() {
        let h = InfoHash::from_hex(HASH).unwrap();
        assert_eq!(h.to_string(), HASH);
        assert_eq!(serde_json::from_str::<InfoHash>(&serde_json::to_string(&h).unwrap()).unwrap(), h);
        let v2 = InfoHash::from_hex(&"ab".repeat(32)).unwrap();
        assert_eq!(serde_json::from_str::<InfoHash>(&serde_json::to_string(&v2).unwrap()).unwrap(), v2);
        assert!(InfoHash::from_hex("nonsense").is_none());
    }

    #[test]
    fn a_stored_torrent_from_before_v2_reads_as_it_was() {
        // What a store written by the librqbit era holds.
        let old = format!(r#"{{"info_hash":"{HASH}","name":"x","files":[{{"path":["x"],"length":5}}],"total_bytes":5,"piece_length":16384,"trackers":[],"single_file":true}}"#);
        let t: TorrentInfo = serde_json::from_str(&old).unwrap();
        assert_eq!(t.info_hash.to_hex(), HASH);
        assert!(!t.private && t.web_seeds.is_empty() && !t.files[0].pad);
        assert_eq!(serde_json::to_string(&t).unwrap(), old, "and writes back the same");
    }

    #[test]
    fn magnet_text_is_recognised_without_being_parsed() {
        assert!(is_magnet("magnet:?xt=urn:btih:x"));
        assert!(is_magnet("  MAGNET:?xt=urn:btih:x"));
        assert!(!is_magnet("magnet"));
        assert!(!is_magnet("https://example.com"));
    }

    // Audit run 3 (lead voltget-torrent:input:walk_tree-quadratic-duplicate-check). Written to fail on 88384489 and pass once fixed.
    /// A wide v2 file tree is checked for duplicate names once, not once per
    /// file: 20,000 files are read in well under the time a quadratic check
    /// takes (about 2e8 lowercased paths), and a duplicate written last, in
    /// another case, is still refused.
    #[test]
    fn a_wide_v2_file_tree_is_checked_for_duplicates_once() {
        let torrent = |dup: bool| {
            let names: Vec<String> = (0..20_000).map(|i| format!("f{i:05}.bin")).collect();
            let mut pairs: Vec<(&str, Vec<u8>)> = Vec::new();
            if dup {
                pairs.push(("ZZ.bin", v2_leaf(1)));
            }
            pairs.extend(names.iter().map(|n| (n.as_str(), v2_leaf(1))));
            if dup {
                pairs.push(("zz.bin", v2_leaf(1)));
            }
            let info = b_dict(vec![("file tree", b_dict(pairs)), ("meta version", b_int(2)), ("name", b_str("wide")), ("piece length", b_int(16384))]);
            b_dict(vec![("info", info)])
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let (plain, with_dup) = (torrent(false), torrent(true));
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let a = TorrentInfo::from_bytes(&plain).map(|t| t.files.len());
            let b = TorrentInfo::from_bytes(&with_dup).map(|t| t.files.len());
            let _ = tx.send((a, b, started.elapsed()));
        });
        let (a, b, took) = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("20,000 v2 files took over 10 s to read");
        assert!(a.is_ok(), "{a:?}");
        assert!(matches!(b, Err(TorrentError::UnsafePath(_))), "a duplicate in another case: {b:?}");
        assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    }

    // Audit run 3, F27 (voltget-torrent:engine:multi-file-path-divergence-unchecked).
    // Written to fail on b5c3e438 and pass once fixed: each torrent here is
    // one libtorrent 2.1.2 reads, and writes under other names than these.
    /// A v1 file list whose entries are given whole (padding and all).
    fn v1_entries(entries: Vec<Vec<u8>>, total: u64) -> Vec<u8> {
        let pieces = total.div_ceil(16384).max(1) as usize;
        b_dict(vec![("info", b_dict(vec![("files", b_list(entries)), ("name", b_str("pack")), ("piece length", b_int(16384)), ("pieces", b_bytes(&vec![1u8; 20 * pieces]))]))])
    }

    fn v1_file(path: &[&str], len: u64) -> Vec<u8> {
        b_dict(vec![("length", b_int(len)), ("path", b_list(path.iter().map(|p| b_str(p)).collect()))])
    }

    fn v1_pad(path: &[&str], len: u64) -> Vec<u8> {
        b_dict(vec![("attr", b_str("p")), ("length", b_int(len)), ("path", b_list(path.iter().map(|p| b_str(p)).collect()))])
    }

    #[test]
    fn a_file_name_the_engine_would_write_differently_is_refused_in_every_kind_of_torrent() {
        let refused = |t: &[u8], what: &str| assert!(matches!(TorrentInfo::from_bytes(t), Err(TorrentError::UnsafePath(_))), "{what}: {:?}", TorrentInfo::from_bytes(t).map(|i| i.files));
        // The audit's example: shown as `….exeBBB…`, written as `….exe`.
        let cut = format!("{}.exe{}", "A".repeat(236), "B".repeat(15));
        refused(&multi_file_torrent("pack", &[(&["a.bin"], 16384), (&[cut.as_str()], 16384)]), "v1, a file");
        let deep = "d".repeat(241);
        refused(&multi_file_torrent("pack", &[(&[deep.as_str(), "a.bin"], 16384)]), "v1, a folder");
        refused(&single_file_torrent(&cut, 16384), "v1, a single file");
        // A character libtorrent drops (U+2060) or replaces with `_` (U+007F).
        refused(&multi_file_torrent("pack", &[(&["a.bin"], 16384), (&["x.exe\u{2060}"], 16384)]), "v1, a dropped character");
        refused(&multi_file_torrent("pack", &[(&["a\u{7f}b.exe"], 16384)]), "v1, a replaced character");
        refused(&single_file_torrent("x.exe\u{61c}", 16384), "v1, a single file with a dropped character");
        // v2 and hybrid: the same names in a file tree.
        let v2 = |name: &str| b_dict(vec![("info", b_dict(vec![("file tree", b_dict(vec![(name, v2_leaf(70_001)), ("zz.bin", v2_leaf(70_001))])), ("meta version", b_int(2)), ("name", b_str("v2")), ("piece length", b_int(16384))]))]);
        assert!(TorrentInfo::from_bytes(&v2("b.bin")).is_ok(), "the v2 control reads");
        refused(&v2(&cut), "v2, a file");
        refused(&v2("x.exe\u{2060}"), "v2, a dropped character");
        let folder = b_dict(vec![(deep.as_str(), b_dict(vec![("a.bin", v2_leaf(70_001))]))]);
        refused(&b_dict(vec![("info", b_dict(vec![("file tree", folder), ("meta version", b_int(2)), ("name", b_str("v2")), ("piece length", b_int(16384))]))]), "v2, a folder");
        let hybrid = |name: &str| {
            let tree = b_dict(vec![(name, v2_leaf(16384)), ("zz.bin", v2_leaf(16384))]);
            let files = b_list(vec![v1_file(&[name], 16384), v1_file(&["zz.bin"], 16384)]);
            b_dict(vec![("info", b_dict(vec![("file tree", tree), ("files", files), ("meta version", b_int(2)), ("name", b_str("hy")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[3u8; 40]))]))])
        };
        assert!(TorrentInfo::from_bytes(&hybrid("b.bin")).is_ok(), "the hybrid control reads: {:?}", TorrentInfo::from_bytes(&hybrid("b.bin")).err());
        refused(&hybrid(&cut), "hybrid, a file");
        // Long and legal: exactly the 240 characters libtorrent writes whole.
        let long = format!("{}.bin", "n".repeat(236));
        let ok = TorrentInfo::from_bytes(&multi_file_torrent("pack", &[(&[long.as_str()], 16384), (&["الموسم 1", "حلقة.mkv"], 16384)])).expect("long and non-ASCII names read");
        assert_eq!(ok.files[0].path, vec![long]);
    }

    /// libtorrent renames a file whose name another entry already has -- a
    /// folder, or a padding file -- (`resolve_duplicate_filenames`), and then
    /// writes every file of the torrent somewhere VoltGet did not plan.
    #[test]
    fn a_file_the_engine_would_rename_out_of_another_entry_s_way_is_refused() {
        let refused = |t: &[u8], what: &str| assert!(matches!(TorrentInfo::from_bytes(t), Err(TorrentError::UnsafePath(_))), "{what}: {:?}", TorrentInfo::from_bytes(t).map(|i| i.files));
        // A file and a folder of one name, in either order and any case.
        refused(&multi_file_torrent("pack", &[(&["setup.exe"], 16384), (&["setup.exe", "x.bin"], 16384)]), "a file, then a folder of its name");
        refused(&multi_file_torrent("pack", &[(&["Setup.exe", "x.bin"], 16384), (&["setup.EXE"], 16384)]), "a folder, then a file of its name");
        refused(&multi_file_torrent("pack", &[(&["a", "b", "c.bin"], 16384), (&["a", "B"], 16384)]), "deeper");
        let v2 = b_dict(vec![("A", b_dict(vec![("x.bin", v2_leaf(70_001))])), ("a", v2_leaf(70_001))]);
        refused(&b_dict(vec![("info", b_dict(vec![("file tree", v2), ("meta version", b_int(2)), ("name", b_str("v2")), ("piece length", b_int(16384))]))]), "v2");
        // A padding file's own name is never written, but libtorrent counts it:
        // the real file of that name after it is renamed (`setup.1.exe`).
        refused(&v1_entries(vec![v1_pad(&["setup.exe"], 100), v1_file(&["setup.exe"], 16284), v1_file(&["b.bin"], 16384)], 32768), "a padding file, then a file of its name");
        refused(&v1_entries(vec![v1_file(&["setup.exe"], 16284), v1_pad(&["SETUP.EXE"], 100), v1_file(&["b.bin"], 16384)], 32768), "a file, then a padding file of its name");
        refused(&v1_entries(vec![v1_pad(&["setup\u{200b}.exe"], 100), v1_file(&["setup.exe"], 16284)], 16384), "a padding file libtorrent reads as that name");
        refused(&v1_entries(vec![v1_file(&["a.bin"], 16284), v1_pad(&["a.bin", "p"], 100)], 16384), "a padding file in a folder of a file's name");
        refused(&v1_entries(vec![v1_file(&["a.bin"], 16284), v1_pad(&["p"], 100), v1_file(&["b.bin"], 16184), v1_pad(&["p"], 200)], 32768), "two padding files of one name and two sizes");
        // The ordinary shapes stay: padding of one name and size twice, and
        // BitTorrent's own `.pad` folder beside the files.
        let pads = v1_entries(vec![v1_file(&["a.bin"], 16284), v1_pad(&[".pad", "100"], 100), v1_file(&["b.bin"], 16284), v1_pad(&[".pad", "100"], 100), v1_file(&["sub", "c.bin"], 16384)], 49152);
        let ok = TorrentInfo::from_bytes(&pads).expect("ordinary padding reads");
        assert_eq!(ok.files.iter().filter(|f| f.pad).count(), 2);
        assert!(TorrentInfo::from_bytes(&multi_file_torrent("pack", &[(&["a", "b.bin"], 16384), (&["a", "c.bin"], 16384), (&["a.bin"], 16384)])).is_ok(), "files sharing a folder");
        // A padding file's hostile name that libtorrent reads as nothing in
        // the way (`_`) still reads, as before.
        let harmless = v1_entries(vec![v1_file(&["a.bin"], 16284), v1_pad(&["..\u{0}\u{202e}"], 100), v1_file(&["b.bin"], 16384)], 32768);
        assert!(TorrentInfo::from_bytes(&harmless).is_ok(), "{:?}", TorrentInfo::from_bytes(&harmless).err());
    }

    /// `engine_element` against libtorrent itself: each name is a real file's
    /// in a torrent the engine reads, and the engine's own path for it (its
    /// file list, before any rename) must be `pack/` and the port's reading.
    #[test]
    fn the_port_of_libtorrent_s_sanitiser_reads_names_as_libtorrent_does() {
        let mut names: Vec<Vec<u8>> = [
            "..\u{0}\u{202e}", "setup\u{200b}.exe", "x.exe\u{2060}", "\u{61c}a\u{feff}b", "a\u{7f}b\u{85}c", "a:b?c*d|e<f>g\"h", "x.exe ", "x.exe.", "x . .",
            " ", ".", "..", "...", "a/b", "a\\b", "ok.bin", "ملف.txt", "日本語.mkv",
        ]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
        for long in [
            format!("{}.exe{}", "A".repeat(236), "B".repeat(15)),
            format!("{}x.exe", "a".repeat(240)),
            format!("{}.exe", "m".repeat(240)),
            format!("{}.tar.gz", "t".repeat(237)),
            "z".repeat(300),
            "語".repeat(250),
            format!("{}{}", "語".repeat(5), "a".repeat(240)),
            format!("{}.{}", "e".repeat(245), "ab . "),
        ] {
            names.push(long.into_bytes());
        }
        // Not UTF-8: a stray byte, a cut sequence, a five-byte lead, an
        // overlong `/`, a surrogate.
        for bad in [&b"ab\xffcd"[..], b"ab\xc3", b"\xe2\x82", b"\xf8\x88\x80\x80\x80z", b"a\xc0\xafb", b"a\xed\xa0\x80b", b"a\xe2\x28\xa1b"] {
            names.push(bad.to_vec());
        }
        let s = voltget_torrent_lt::LtSession::start(&voltget_torrent_lt::LtConfig {
            listen: vec![std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0))],
            outgoing: vec![std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST)],
            ..Default::default()
        })
        .expect("a session");
        let out = std::env::temp_dir().join(format!("vg-f27-port-{}", std::process::id()));
        let mut wrong = Vec::new();
        for raw in &names {
            let files = b_list(vec![
                b_dict(vec![("length", b_int(16384)), ("path", b_list(vec![b_str("a1.bin")]))]),
                b_dict(vec![("length", b_int(16384)), ("path", b_list(vec![b_bytes(raw)]))]),
            ]);
            let t = b_dict(vec![("info", b_dict(vec![("files", files), ("name", b_str("pack")), ("piece length", b_int(16384)), ("pieces", b_bytes(&[1u8; 40]))]))]);
            let id = s.add(voltget_torrent_lt::LtAdd { torrent: Some(&t), save_path: Some(&out), paused: true, ..Default::default() }).expect("libtorrent reads it");
            let theirs = s.files(id).get(1).map(|f| f.path.clone());
            let _ = s.remove(id, false);
            let ours = format!("pack/{}", engine_element(raw));
            if theirs.as_deref() != Some(ours.as_str()) {
                wrong.push(format!("{:?}: libtorrent {theirs:?}, port {ours:?}", String::from_utf8_lossy(raw)));
            }
        }
        s.close();
        let _ = std::fs::remove_dir_all(&out);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
