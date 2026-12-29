// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent Creator: a `.torrent` for a file or folder the user shares.
//!
//! libtorrent lists and hashes the files (hybrid v1+v2 by default, or v1 or v2
//! only); VoltGet decides what is allowed in and what counts as a success:
//!
//! * the input is checked first — a source that exists, a piece size libtorrent
//!   accepts (a power of two, 16 KiB to 128 MiB, or its own choice), tracker and
//!   web seed addresses of the right kinds;
//! * the files are only read, and must be the same files, of the same sizes and
//!   times, after hashing as before: a file that changed meanwhile would make a
//!   torrent nobody can complete, so the result is refused instead;
//! * the result is read back by VoltGet's own reader and by libtorrent's, and
//!   both must find the files that were listed, the same identities, and what
//!   was asked for (private flag, trackers, web seeds);
//! * no address that may carry a secret (a tracker passkey, a login, a
//!   signed or tokenised URL) is ever written into it: such a request is
//!   refused (`share::carries_secret`).
//!
//! Hashing is blocking work; [`create_torrent`] runs it on a blocking thread and
//! reports progress through a [`CreateProgress`] that can also cancel it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;

use crate::input::TorrentInfo;
use crate::{TorrentError, TorrentResult};

pub use voltget_torrent_lt::CreateProgress;

/// Which identities the torrent gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentFormat {
    /// v1 and v2 both (BEP 52 hybrid): readable by every client.
    #[default]
    Hybrid,
    V1,
    V2,
}

/// What to make a torrent of, and how.
#[derive(Debug, Clone, Default)]
pub struct CreateOptions {
    /// The file or folder to share.
    pub source: PathBuf,
    pub format: TorrentFormat,
    /// Bytes per piece; `None` lets libtorrent choose from the size.
    pub piece_size: Option<u32>,
    pub private: bool,
    /// Tracker tiers, in order; each tier a list of addresses.
    pub trackers: Vec<Vec<String>>,
    pub web_seeds: Vec<String>,
    pub comment: Option<String>,
}

/// A torrent made and checked.
#[derive(Debug, Clone)]
pub struct Created {
    pub bytes: Bytes,
    pub info: TorrentInfo,
}

pub const MIN_PIECE: u32 = 16 * 1024;
pub const MAX_PIECE: u32 = 128 * 1024 * 1024;
const MAX_URLS: usize = 50;
const MAX_COMMENT: usize = 4096;
const CREATOR: &str = "VoltGet";

/// One file of the source as it was before hashing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    /// Components below the shared folder; for a single file, its name.
    path: Vec<String>,
    len: u64,
    modified: Option<SystemTime>,
}

/// Check what was asked for, before anything is read.
pub fn validate(opts: &CreateOptions) -> TorrentResult<()> {
    let bad = |m: &str| Err(TorrentError::Engine(m.to_string()));
    if !opts.source.is_absolute() {
        return bad("the file or folder to share must be a full path");
    }
    let meta = std::fs::metadata(&opts.source).map_err(|_| TorrentError::Engine("the file or folder to share is not there".into()))?;
    if !meta.is_file() && !meta.is_dir() {
        return bad("only a file or a folder can be shared");
    }
    if let Some(p) = opts.piece_size {
        if !p.is_power_of_two() || !(MIN_PIECE..=MAX_PIECE).contains(&p) {
            return bad("the piece size must be a power of two from 16 KiB to 128 MiB");
        }
    }
    let trackers: Vec<&String> = opts.trackers.iter().flatten().collect();
    if trackers.len() > MAX_URLS || opts.web_seeds.len() > MAX_URLS {
        return bad("at most 50 trackers and 50 web seeds");
    }
    let has_host = |u: &url::Url| u.host_str().is_some_and(|h| !h.is_empty());
    for t in trackers {
        if !url::Url::parse(t).is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "udp") && has_host(&u)) {
            return Err(TorrentError::Engine(format!("not a tracker address: {}", voltget_core::redact::urls(t))));
        }
    }
    for w in &opts.web_seeds {
        if !url::Url::parse(w).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && has_host(&u)) {
            return Err(TorrentError::Engine(format!("not a web seed address: {}", voltget_core::redact::urls(w))));
        }
    }
    // VoltGet never writes an address that may carry a secret into a file:
    // a torrent made with one is refused, not made with it left in or out.
    if opts.trackers.iter().flatten().any(|t| crate::share::carries_secret(t)) {
        return bad("a tracker address carries a secret (a passkey, a login or a signed query); VoltGet does not write such an address into a torrent");
    }
    if opts.web_seeds.iter().any(|w| crate::share::carries_secret(w)) {
        return bad("a web seed address carries a secret (a login, a token or a signed query); VoltGet does not write such an address into a torrent");
    }
    if opts.comment.as_ref().is_some_and(|c| c.len() > MAX_COMMENT || c.chars().any(|ch| ch.is_control() && ch != '\n' && ch != '\r')) {
        return bad("the comment is too long or holds control characters");
    }
    Ok(())
}

/// Every file of the source, as libtorrent will list it (sorted by path).
fn look(source: &Path) -> std::io::Result<Vec<Seen>> {
    let meta = std::fs::metadata(source)?;
    if meta.is_file() {
        let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Ok(vec![Seen { path: vec![name], len: meta.len(), modified: meta.modified().ok() }]);
    }
    let mut out = Vec::new();
    let mut stack = vec![(source.to_path_buf(), Vec::<String>::new())];
    while let Some((dir, rel)) = stack.pop() {
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let mut p = rel.clone();
            p.push(e.file_name().to_string_lossy().into_owned());
            let m = std::fs::metadata(e.path())?;
            if m.is_dir() {
                stack.push((e.path(), p));
            } else if m.is_file() {
                out.push(Seen { path: p, len: m.len(), modified: m.modified().ok() });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Make the torrent. Blocking: hashing reads every byte. `progress.cancel`
/// set to non-zero stops it, with [`TorrentError::Cancelled`].
pub fn create_blocking(opts: &CreateOptions, progress: &CreateProgress) -> TorrentResult<Created> {
    validate(opts)?;
    let before = look(&opts.source).map_err(|e| TorrentError::Engine(format!("the files could not be listed: {e}")))?;
    if before.is_empty() {
        return Err(TorrentError::Engine("there is nothing in it to share".into()));
    }
    let spec = voltget_torrent_lt::CreateSpec {
        root: opts.source.clone(),
        piece_size: opts.piece_size.unwrap_or(0),
        v1_only: opts.format == TorrentFormat::V1,
        v2_only: opts.format == TorrentFormat::V2,
        private: opts.private,
        trackers: opts
            .trackers
            .iter()
            .enumerate()
            .flat_map(|(tier, list)| list.iter().map(move |t| (t.clone(), u8::try_from(tier).unwrap_or(u8::MAX))))
            .collect(),
        web_seeds: opts.web_seeds.clone(),
        comment: opts.comment.clone().filter(|c| !c.is_empty()),
        creator: Some(CREATOR.to_string()),
    };
    let bytes = match voltget_torrent_lt::create_torrent(&spec, progress) {
        Ok(b) => b,
        Err(_) if progress.cancel.load(std::sync::atomic::Ordering::Relaxed) != 0 => return Err(TorrentError::Cancelled),
        Err(e) => return Err(TorrentError::Engine(format!("the torrent could not be made: {e}"))),
    };
    // The same files, untouched while they were read.
    let after = look(&opts.source).map_err(|e| TorrentError::Engine(format!("the files could not be listed again: {e}")))?;
    if after != before {
        return Err(TorrentError::Engine("files changed while they were being read; nothing was made".into()));
    }
    verify(&bytes, opts, &before).map(|info| Created { bytes: Bytes::from(bytes), info })
}

/// Read the result back with both readers and hold it to what was asked.
fn verify(bytes: &[u8], opts: &CreateOptions, files: &[Seen]) -> TorrentResult<TorrentInfo> {
    let wrong = |m: String| Err(TorrentError::Engine(format!("the torrent made is not right: {m}")));
    let info = TorrentInfo::from_bytes(bytes).map_err(|e| TorrentError::Engine(format!("the torrent made is not right: {e}")))?;
    let theirs = voltget_torrent_lt::parse_torrent(bytes).map_err(|e| TorrentError::Engine(format!("the torrent made is not right: {e}")))?;
    let listed: Vec<(Vec<String>, u64)> = info.files.iter().filter(|f| !f.pad).map(|f| (f.path.clone(), f.length)).collect();
    let mut listed_sorted = listed.clone();
    listed_sorted.sort();
    let mut expected: Vec<(Vec<String>, u64)> = files.iter().map(|s| (s.path.clone(), s.len)).collect();
    expected.sort();
    if listed_sorted != expected {
        return wrong(format!("it lists {} files where {} were found", listed.len(), expected.len()));
    }
    let hashes = info.hashes();
    if (hashes.v1, hashes.v2) != theirs.identities {
        return wrong("VoltGet and libtorrent read different identities".into());
    }
    if theirs.files != listed.len() as u64 || theirs.total_bytes != expected.iter().map(|e| e.1).sum::<u64>() {
        return wrong("VoltGet and libtorrent read different files".into());
    }
    let want = (opts.format != TorrentFormat::V2, opts.format != TorrentFormat::V1);
    if (hashes.v1.is_some(), hashes.v2.is_some()) != want {
        return wrong("it does not have the identities asked for".into());
    }
    if info.private != opts.private {
        return wrong("its private flag is not what was asked".into());
    }
    let asked: Vec<&String> = opts.trackers.iter().flatten().collect();
    if info.trackers.len() != asked.len() || asked.iter().any(|t| !info.trackers.contains(t)) {
        return wrong("its trackers are not the ones asked for".into());
    }
    if opts.web_seeds.iter().any(|w| !info.web_seeds.contains(w)) {
        return wrong("its web seeds are not the ones asked for".into());
    }
    if let Some(p) = opts.piece_size {
        if info.piece_length != u64::from(p) {
            return wrong("its piece size is not the one asked for".into());
        }
    }
    Ok(info)
}

/// [`create_blocking`] on a blocking thread.
pub async fn create_torrent(opts: CreateOptions, progress: Arc<CreateProgress>) -> TorrentResult<Created> {
    tokio::task::spawn_blocking(move || create_blocking(&opts, &progress))
        .await
        .map_err(|e| TorrentError::Engine(e.to_string()))?
}
