// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent Creator, as the user meets it: make a `.torrent` of a file or
//! folder, save it where they say, and (if asked) share it at once.
//!
//! Making one is a task that runs beside everything else: [`VoltGetCore::create_torrent`]
//! checks the request and returns at once with an id; [`VoltGetCore::torrent_creation`]
//! says how far it got; [`VoltGetCore::cancel_torrent_creation`] stops it. The
//! engine side (`voltget_torrent::create`) hashes the files, refuses a result
//! made of files that changed meanwhile, and reads it back with two readers.
//!
//! The `.torrent` is saved without ever replacing a file: a file of that name
//! already there is refused when asked, and if one appears while hashing, the
//! save fails rather than overwrites it. Shared at once, the torrent becomes
//! a job whose destination is the files themselves: it is checked there (its
//! own pieces, nothing fetched) and then seeds by hand.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use voltget_torrent::create::{CreateOptions, CreateProgress};

pub use voltget_torrent::create::TorrentFormat;

use crate::{ApiResult, CoreApiError, CoreState, CreateDownloadRequest, DownloadId, TorrentRequest};

/// What to make a torrent of, and what to do with it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTorrentRequest {
    /// The file or folder to share (a full path).
    pub source: String,
    /// Where to save the `.torrent` (a full path ending in `.torrent`; never replaced).
    pub output: String,
    #[serde(default)]
    pub format: TorrentFormat,
    /// Bytes per piece; `None`: chosen from the size.
    #[serde(default)]
    pub piece_size: Option<u32>,
    #[serde(default)]
    pub private: bool,
    /// One address per line; a blank line starts the next tier.
    #[serde(default)]
    pub trackers: Vec<String>,
    #[serde(default)]
    pub web_seeds: Vec<String>,
    #[serde(default)]
    pub comment: Option<String>,
    /// Add it to VoltGet and seed it once its files are checked.
    #[serde(default)]
    pub start_seeding: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreationState {
    Hashing,
    Done,
    Failed,
    Cancelled,
}

/// A torrent being made, or made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentCreation {
    pub id: u64,
    pub state: CreationState,
    pub source: String,
    pub output: String,
    pub hashed_pieces: u64,
    pub total_pieces: u64,
    /// Its identity (v1 hex when it has one, else v2).
    pub info_hash: Option<String>,
    /// The download it became, when it was shared at once.
    pub download: Option<DownloadId>,
    pub error: Option<String>,
}

/// The Core's record of one creation.
pub(crate) struct Creation {
    view: TorrentCreation,
    progress: Arc<CreateProgress>,
}

pub(crate) type Creations = std::sync::Mutex<BTreeMap<u64, Creation>>;

/// Lines → tiers: a blank line closes a tier.
fn tiers(lines: &[String]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![Vec::new()];
    for l in lines {
        let l = l.trim();
        if l.is_empty() {
            if out.last().is_some_and(|t| !t.is_empty()) {
                out.push(Vec::new());
            }
        } else if !out.iter().flatten().any(|t| t == l) {
            out.last_mut().expect("never empty").push(l.to_string());
        }
    }
    out.retain(|t| !t.is_empty());
    out
}

fn bad(msg: impl Into<String>) -> CoreApiError {
    CoreApiError::InvalidRequest(msg.into())
}

/// The `.torrent` path the user gave, checked: full, `.torrent`, a folder
/// that exists, and no file of that name.
pub(crate) fn output_path(output: &str) -> ApiResult<PathBuf> {
    let p = PathBuf::from(output.trim());
    if !p.is_absolute() {
        return Err(bad("where to save the torrent must be a full path"));
    }
    if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) {
        return Err(bad("the file to save must end in .torrent"));
    }
    if !p.parent().is_some_and(Path::is_dir) {
        return Err(bad("the folder to save the torrent in is not there"));
    }
    if p.exists() {
        return Err(bad("a file of that name is already there; it is never replaced"));
    }
    Ok(p)
}

/// Write `bytes` at `path` only if nothing is there, never replacing: a
/// temporary file beside it, linked into place (which fails if the name is
/// taken), then removed.
pub(crate) fn save_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("torrent.part-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    linked
}

impl CoreState {
    /// Start making a torrent. Returns at once; see [`Self::torrent_creation`].
    pub async fn create_torrent(&self, req: CreateTorrentRequest) -> ApiResult<u64> {
        let output = output_path(&req.output)?;
        let opts = CreateOptions {
            source: PathBuf::from(req.source.trim()),
            format: req.format,
            piece_size: req.piece_size,
            private: req.private,
            trackers: tiers(&req.trackers),
            web_seeds: req.web_seeds.iter().map(|w| w.trim().to_string()).filter(|w| !w.is_empty()).collect(),
            comment: req.comment.clone().map(|c| c.trim().to_string()).filter(|c| !c.is_empty()),
        };
        voltget_torrent::create::validate(&opts).map_err(|e| bad(e.to_string()))?;
        let me = self.me.upgrade().ok_or_else(|| CoreApiError::Engine("VoltGet is shutting down".into()))?;
        let id = self.next_creation.fetch_add(1, Ordering::Relaxed);
        let progress = Arc::new(CreateProgress::default());
        let view = TorrentCreation {
            id,
            state: CreationState::Hashing,
            source: opts.source.to_string_lossy().into_owned(),
            output: output.to_string_lossy().into_owned(),
            hashed_pieces: 0,
            total_pieces: 0,
            info_hash: None,
            download: None,
            error: None,
        };
        self.creations.lock().expect("creations").insert(id, Creation { view, progress: progress.clone() });
        let share = req.start_seeding;
        tokio::spawn(async move {
            let source = opts.source.clone();
            let result = voltget_torrent::create::create_torrent(opts, progress.clone()).await;
            let outcome: Result<(String, Option<DownloadId>), (CreationState, String)> = match result {
                Err(voltget_torrent::TorrentError::Cancelled) => Err((CreationState::Cancelled, "cancelled".into())),
                Err(e) => Err((CreationState::Failed, e.to_string())),
                Ok(made) => match save_new(&output, &made.bytes) {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        Err((CreationState::Failed, "a file of that name appeared while hashing; it was not replaced".into()))
                    }
                    Err(e) => Err((CreationState::Failed, format!("the torrent could not be saved: {e}"))),
                    Ok(()) => {
                        let hash = made.info.info_hash.to_hex();
                        if share {
                            match me.share_made(&made.bytes, &made.info, &source).await {
                                Ok(d) => Ok((hash, Some(d))),
                                Err(e) => Err((CreationState::Failed, format!("saved, but it could not be shared: {e}"))),
                            }
                        } else {
                            Ok((hash, None))
                        }
                    }
                },
            };
            let mut all = me.creations.lock().expect("creations");
            if let Some(c) = all.get_mut(&id) {
                match outcome {
                    Ok((hash, download)) => {
                        c.view.state = CreationState::Done;
                        c.view.info_hash = Some(hash);
                        c.view.download = download;
                    }
                    Err((state, why)) => {
                        c.view.state = state;
                        c.view.error = Some(why);
                    }
                }
            }
        });
        Ok(id)
    }

    /// How a torrent being made is getting on.
    pub async fn torrent_creation(&self, id: u64) -> ApiResult<TorrentCreation> {
        let all = self.creations.lock().expect("creations");
        let c = all.get(&id).ok_or_else(|| bad("no such torrent being made"))?;
        let mut v = c.view.clone();
        v.hashed_pieces = c.progress.hashed.load(Ordering::Relaxed).max(0) as u64;
        v.total_pieces = c.progress.total.load(Ordering::Relaxed).max(0) as u64;
        Ok(v)
    }

    /// Every torrent made or being made since VoltGet started, oldest first.
    pub async fn torrent_creations(&self) -> Vec<TorrentCreation> {
        let ids: Vec<u64> = self.creations.lock().expect("creations").keys().copied().collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Ok(v) = self.torrent_creation(id).await {
                out.push(v);
            }
        }
        out
    }

    /// Stop making a torrent. Nothing is saved.
    pub async fn cancel_torrent_creation(&self, id: u64) -> ApiResult<()> {
        let all = self.creations.lock().expect("creations");
        let c = all.get(&id).ok_or_else(|| bad("no such torrent being made"))?;
        if c.view.state != CreationState::Hashing {
            return Err(bad("it is no longer being made"));
        }
        c.progress.cancel.store(1, Ordering::Relaxed);
        Ok(())
    }

    /// Stop every creation (VoltGet is closing).
    pub(crate) fn cancel_all_creations(&self) {
        for c in self.creations.lock().expect("creations").values() {
            c.progress.cancel.store(1, Ordering::Relaxed);
        }
    }

    /// A torrent made of files already at `source`, as a job checked there and
    /// then seeded by hand. The same torrent already in VoltGet is returned.
    async fn share_made(&self, bytes: &[u8], info: &voltget_torrent::TorrentInfo, source: &Path) -> ApiResult<DownloadId> {
        let link = match info.info_hash {
            voltget_torrent::InfoHash::V1(_) => format!("magnet:?xt=urn:btih:{}", info.info_hash),
            voltget_torrent::InfoHash::V2(_) => format!("magnet:?xt=urn:btmh:1220{}", info.info_hash),
        };
        let mut req = CreateDownloadRequest::new(link, "");
        req.torrent = Some(TorrentRequest { torrent_file: Some(bytes.to_vec()), files: None });
        req.start_immediately = true;
        let exact = source.to_string_lossy().into_owned();
        let creating = self.create_lock.lock().await;
        let id = match self.register_at(&req, Some(exact)).await? {
            crate::Registered::Existing(id) => return Ok(id),
            crate::Registered::New(id, _) => id,
        };
        {
            let mut inner = self.inner.lock().await;
            if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                t.share_when_checked = true;
                t.made_here = true;
            }
        }
        if let Err(e) = self.persist().await {
            self.unregister(&[id]).await;
            return Err(e);
        }
        drop(creating);
        if let Some(d) = self.get_download(id).await {
            self.emit(crate::CoreEvent::DownloadCreated(d.summary));
        }
        self.dispatch().await;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_line_starts_the_next_tier_and_repeats_go() {
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(tiers(&l(&["a", "b", "", "c", "", "", "a", "d"])), vec![l(&["a", "b"]), l(&["c"]), l(&["d"])]);
        assert!(tiers(&l(&["", "  "])).is_empty());
    }

    #[test]
    fn the_torrent_is_saved_only_where_nothing_is() {
        let dir = std::env::temp_dir().join(format!("voltget-save-new-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.torrent");
        let _ = std::fs::remove_file(&p);
        save_new(&p, b"one").unwrap();
        let e = save_new(&p, b"two").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file left");
        assert!(output_path(&p.to_string_lossy()).is_err(), "named file there: refused when asked");
        assert!(output_path("relative.torrent").is_err());
        assert!(output_path(&dir.join("x.txt").to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
