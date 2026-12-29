// SPDX-License-Identifier: AGPL-3.0-only
//! A torrent, as one of the Core's jobs.
//!
//! Everything a torrent has in common with a file download — an id, a queue,
//! a category, a priority, a destination, a state, persistence — is the
//! Core's, and is not repeated here. This module holds only what is true of
//! torrents alone: the metadata a magnet has to go and find, which files the
//! user wants, and the loop that turns the engine's readings into the
//! progress events every other transfer already emits.
//!
//! **Why a loop and not events.** The engine knows about every piece and
//! every peer, thousands of times a second. None of that is worth a wake-up
//! in a window, so nothing is pushed: the Core reads a snapshot on its own
//! progress interval — the same interval a file download reports on — and
//! that is the only torrent traffic the rest of VoltGet ever sees.
//!
//! **Seeding.** A torrent uploads to its peers while it downloads, because
//! that is how the protocol works at all. When every selected file is
//! complete and verified it is done: the Core marks it Completed. Whether it
//! then goes on sharing is the user's seeding rule (stop, by default) or
//! their choice for that torrent; see `torrent_seed`, and [`seed`] below.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentPhase as EnginePhase, TorrentSnapshot, Writes};
use voltget_torrent::{InfoHash, MagnetLink, TorrentError, TorrentInfo};

use crate::dto::{FilePriority, PieceMode, TorrentDetails, TorrentFileEntry, TorrentPhase, TorrentSummary};
use crate::{DownloadError, DownloadErrorKind};

/// What the Core keeps about a torrent, in the job store.
///
/// Enough to start again from nothing: the link, the metadata once it is
/// known, which files were chosen, and what has been uploaded. The data on
/// disk is the other half; between them a restart resumes rather than
/// restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentJob {
    /// The torrent's identity, and the name of its metadata file.
    pub info_hash: InfoHash,
    /// The file list and sizes. `None` for a magnet whose metadata has not
    /// arrived yet — and the reason a torrent's size can be unknown.
    #[serde(default)]
    pub info: Option<TorrentInfo>,
    /// File indices the user wants. `None` means all of them.
    #[serde(default)]
    pub files: Option<Vec<usize>>,
    /// Each file's priority, by index, when the user set any; `None` is
    /// Normal for every chosen file. Kept in step with `files`: Skip exactly
    /// when not chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priorities: Option<Vec<FilePriority>>,
    /// The order its pieces are asked for in (rarest first unless the user
    /// chose otherwise).
    #[serde(default, skip_serializing_if = "is_rarest")]
    pub piece_mode: PieceMode,
    /// The trackers the user set for it; `None`: the torrent's own and the
    /// magnet link's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trackers: Option<Vec<String>>,
    /// Sent to peers, summed over every run of this torrent.
    #[serde(default)]
    pub uploaded_bytes: u64,
    /// The last phase seen. Persisted, so a torrent that finished before the
    /// last restart still reads as complete rather than as one about to ask
    /// the swarm who it is.
    #[serde(default)]
    pub phase: TorrentPhase,
    /// What could not be confirmed when it last completed
    /// ([`TorrentSnapshot::unconfirmed`]); means something only while the job
    /// is Completed. Kept apart from the job's history, whose last word moves
    /// on once it seeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed: Option<String>,
    /// Seconds spent seeding since it finished, over every session.
    #[serde(default)]
    pub seeded_secs: u64,
    /// Seeding, and why: kept so a restart seeds it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeding: Option<SeedUntil>,
    /// Made by the Torrent Creator from the files already at its
    /// destination: once its files are checked, it seeds by hand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub share_when_checked: bool,
    /// Made here, by the Torrent Creator, of the user's own files: nothing
    /// in it came from the Internet. Its files are never marked as if it had,
    /// and nothing that follows a download (scan, archives, exports) runs on
    /// them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub made_here: bool,
    /// Super seeding while it seeds (BEP 16), as the user chose: kept, and
    /// applied by the engine whenever it seeds, a restart included.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub super_seeding: bool,
    /// A move of its data in progress (`torrent_move`): kept until it has
    /// finished, so one that stopped part-way is finished, or moved back,
    /// before the torrent runs again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving: Option<crate::torrent_move::MoveJournal>,
    /// Files the user renamed: index, and its path below the torrent's own
    /// folder (checked). Given to the engine on every add (`torrent_rename`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed: Vec<(usize, Vec<String>)>,
    /// A rename asked for and not yet recorded as done: settled from the disk
    /// before the torrent runs again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renaming: Option<crate::torrent_rename::RenameJournal>,
    /// Its category's rules for torrents as it took them (the category, and
    /// its policy then): kept until its category changes, or the category's
    /// new rules are applied to existing torrents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_policy: Option<(String, Option<crate::categories::TorrentCategoryPolicy>)>,
    /// Its own peer connections and upload slots at most, as the user chose
    /// (`None`: only the limits shared by every torrent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uploads: Option<u32>,
    /// Files, by index, that were already at their places when a run of this
    /// torrent began and that no run of it had written: the user's, even once
    /// the torrent has checked or completed them. Never its own (`owned`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_its_own: Vec<usize>,
    /// Those of them that may be its own all the same: the torrent had run,
    /// and nothing says which file it left there (files keep no id there and
    /// a run was cut off, or the list is from before files were recorded).
    /// What such a file holds decides whether a run goes on in it
    /// ([`judge`]); it is not claimed when the torrent is removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsure: Vec<usize>,
    /// Its last run, or a move of its files, was cut off (a crash, the power),
    /// or ended with its drive gone: it may have left files that are not
    /// written down as its own, as they are now. Until a run ends that could.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_off: bool,
    /// Its files, by index, that were not at their places when the run there
    /// is now began, and that it has not written down since: what appears
    /// there is what it makes (`owned`). Not kept.
    #[serde(skip)]
    pub absent: Vec<usize>,
    /// The peers the user's magnet link named (`x.pe`), by address only,
    /// given to every metadata search. Kept here and not in the job's link
    /// (which is rebuilt without them), so its history, exports and copied
    /// links carry no peer address (S14.5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<std::net::SocketAddr>,
    /// Waiting for a slot to seed by the rule (`torrent_seed`). Not kept:
    /// `seeding` is, and a restart puts it back in line.
    #[serde(skip)]
    pub seed_waiting: bool,
    /// Live, never persisted: the numbers from the last reading, which mean
    /// nothing once the torrent has stopped.
    #[serde(skip)]
    pub live: Option<TorrentLive>,
}

/// The engine's last reading, kept only while the torrent runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TorrentLive {
    pub upload_bps: u64,
    pub uploaded_bytes: u64,
    pub peers_connected: u32,
    pub peers_known: u32,
    pub file_progress: Vec<u64>,
    /// The swarm's traffic, for diagnostics (Phase G): seeds connected now,
    /// payload received over the torrent's life, of which thrown away as
    /// redundant or failed.
    pub seeds_connected: u32,
    pub wire_downloaded_bytes: u64,
    pub redundant_bytes: u64,
    pub failed_bytes: u64,
}

impl TorrentJob {
    pub fn new(info_hash: InfoHash, info: Option<TorrentInfo>, files: Option<Vec<usize>>) -> Self {
        // A torrent whose details are already in hand starts by checking what
        // is on disk; one from a bare link has to ask the swarm first.
        let phase = if info.is_some() { TorrentPhase::Checking } else { TorrentPhase::FetchingMetadata };
        Self { info_hash, info, files, priorities: None, piece_mode: PieceMode::Rarest, trackers: None, uploaded_bytes: 0, phase, unconfirmed: None, seeded_secs: 0, seeding: None, share_when_checked: false, made_here: false, super_seeding: false, moving: None, renamed: Vec::new(), renaming: None, category_policy: None, max_connections: None, max_uploads: None, not_its_own: Vec::new(), unsure: Vec::new(), cut_off: false, absent: Vec::new(), peers: Vec::new(), seed_waiting: false, live: None }
    }

    /// The indices this torrent downloads, given what is known of it.
    pub fn selected(&self) -> Option<Vec<usize>> {
        self.files.clone()
    }

    /// Whether `index` is one the user wants. A padding file (BEP 47) never
    /// is: it is not the user's data, and is never shown or counted.
    pub(crate) fn wants(&self, index: usize) -> bool {
        !self.is_pad(index) && self.files.as_ref().is_none_or(|f| f.contains(&index))
    }

    /// Whether the user wants a file of it that is not one of `had`.
    pub(crate) fn wants_other_than(&self, had: impl Fn(usize) -> bool) -> bool {
        (0..self.info.as_ref().map_or(0, |i| i.files.len())).any(|i| self.wants(i) && !had(i))
    }

    fn is_pad(&self, index: usize) -> bool {
        self.info.as_ref().and_then(|i| i.files.get(index)).is_some_and(|f| f.pad)
    }

    /// File `index`'s priority: Skip when not chosen, else what the user set
    /// (Normal by default).
    pub fn priority_of(&self, index: usize) -> FilePriority {
        if !self.wants(index) {
            return FilePriority::Skip;
        }
        match self.priorities.as_ref().and_then(|p| p.get(index).copied()) {
            Some(FilePriority::Skip) | None => FilePriority::Normal,
            Some(p) => p,
        }
    }

    /// libtorrent's level for every file, when any differs from Normal (else
    /// the selection alone says everything).
    pub fn levels(&self) -> Option<Vec<u8>> {
        let info = self.info.as_ref()?;
        self.priorities.as_ref()?;
        Some((0..info.files.len()).map(|i| self.priority_of(i).level()).collect())
    }

    /// Its own choices as the engine is given them.
    pub fn options(&self) -> voltget_torrent::engine::TorrentOptions {
        voltget_torrent::engine::TorrentOptions { super_seeding: self.super_seeding, max_connections: self.max_connections, max_uploads: self.max_uploads }
    }

    /// File `index`'s path below the torrent's folder: the user's name for
    /// it if renamed, else the torrent's own. `None` without metadata.
    pub fn path_of(&self, index: usize) -> Option<Vec<String>> {
        let f = self.info.as_ref()?.files.get(index)?;
        Some(self.renamed.iter().find(|(i, _)| *i == index).map_or_else(|| f.path.clone(), |(_, p)| p.clone()))
    }

    /// Set every file's priority, one per file shown (padding files are not),
    /// in their order: the selection follows (Skip = not chosen).
    pub fn set_priorities(&mut self, shown: Vec<FilePriority>) {
        let priorities: Vec<FilePriority> = match &self.info {
            Some(info) => {
                let mut given = shown.into_iter();
                info.files.iter().map(|f| if f.pad { FilePriority::Skip } else { given.next().unwrap_or_default() }).collect()
            }
            None => shown,
        };
        let chosen: Vec<usize> = priorities.iter().enumerate().filter(|(_, p)| **p != FilePriority::Skip).map(|(i, _)| i).collect();
        self.files = Some(chosen);
        self.priorities = Some(priorities);
    }

    /// How many files a user sees, once metadata is known (padding files
    /// are not shown).
    pub fn shown_files(&self) -> Option<usize> {
        Some(self.info.as_ref()?.files.iter().filter(|f| !f.pad).count())
    }

    /// What the torrent's selected files add up to, once metadata is known.
    pub fn selected_bytes(&self) -> Option<u64> {
        let info = self.info.as_ref()?;
        Some(info.files.iter().enumerate().filter(|(i, _)| self.wants(*i)).map(|(_, f)| f.length).sum())
    }

    /// The facts a row shows.
    pub fn summary(&self) -> TorrentSummary {
        let live = self.live.clone().unwrap_or_default();
        TorrentSummary {
            phase: if self.info.is_none() { TorrentPhase::FetchingMetadata } else { self.phase },
            info_hash: self.info_hash.to_hex(),
            uploaded_bytes: self.uploaded_bytes.max(live.uploaded_bytes),
            upload_bps: live.upload_bps,
            peers_connected: live.peers_connected,
            peers_known: live.peers_known,
            seeded_secs: self.seeded_secs,
            seed_waiting: self.seed_waiting,
        }
    }

    /// The facts Properties shows.
    pub fn details(&self) -> TorrentDetails {
        let progress = self.live.as_ref().map(|l| l.file_progress.clone()).unwrap_or_default();
        // A finished torrent has every chosen file whole and verified: that
        // is what finished means, and it stays true across a restart, when
        // there is no live reading left to read it from.
        let done = self.phase == TorrentPhase::Complete;
        let files = self
            .info
            .as_ref()
            .map(|info| {
                info.files
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| !f.pad)
                    .map(|(index, f)| {
                        let selected = self.wants(index);
                        TorrentFileEntry {
                            index,
                            path: self.path_of(index).map_or_else(|| f.display_path(), |p| p.join("/")),
                            original_path: self.renamed.iter().any(|(i, _)| *i == index).then(|| f.display_path()),
                            length: f.length,
                            selected,
                            priority: self.priority_of(index),
                            downloaded_bytes: if done && selected {
                                f.length
                            } else {
                                progress.get(index).copied().unwrap_or(0).min(f.length)
                            },
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let trackers = self.trackers.as_deref().unwrap_or_else(|| self.info.as_ref().map_or(&[][..], |i| i.trackers.as_slice()));
        TorrentDetails {
            info_hash: self.info_hash.to_hex(),
            files,
            trackers: trackers.iter().map(|t| voltget_torrent::share::masked(t)).collect(),
            trackers_proxyable: trackers.iter().map(|t| voltget_torrent::strict::proxyable_tracker(t)).collect(),
            total_bytes: self.info.as_ref().map(|i| i.total_bytes).unwrap_or(0),
            piece_length: self.info.as_ref().map(|i| i.piece_length).unwrap_or(0),
            uploaded_bytes: self.uploaded_bytes,
            // The Core fills this in from the settings.
            proxied: false,
            piece_mode: self.piece_mode,
            custom_trackers: self.trackers.is_some(),
            super_seeding: self.super_seeding,
            max_connections: self.max_connections,
            max_uploads: self.max_uploads,
            peers_connected: self.live.as_ref().map_or(0, |l| l.peers_connected),
            seeds_connected: self.live.as_ref().map_or(0, |l| l.seeds_connected),
            wire_downloaded_bytes: self.live.as_ref().map_or(0, |l| l.wire_downloaded_bytes),
            redundant_bytes: self.live.as_ref().map_or(0, |l| l.redundant_bytes),
            failed_bytes: self.live.as_ref().map_or(0, |l| l.failed_bytes),
            unconfirmed: self.unconfirmed.clone(),
        }
    }
}

/// The name a torrent's category is told from: its one file's name, or for
/// a folder the largest file's (the episodes of a season, not its subtitles).
pub fn category_name(info: &TorrentInfo) -> String {
    info.files
        .iter()
        .filter(|f| !f.pad)
        .max_by_key(|f| f.length)
        .and_then(|f| f.path.last().cloned())
        .unwrap_or_else(|| info.name.clone())
}

/// Where a torrent's files go, given the folder the user chose.
///
/// A single-file torrent is a download like any other: the file lands in the
/// folder. A torrent of several files brings its own folder, as every torrent
/// client does, so a hundred loose files never land in Downloads. The name is
/// already safe — [`voltget_torrent::safety`] saw to that — and is made
/// unique here if something is already using it.
pub fn destination_for(dir: &Path, info: &TorrentInfo) -> PathBuf {
    if info.single_file {
        // The one file's own name, which may sit in folders of its own.
        let mut p = dir.to_path_buf();
        for part in &info.files[0].path {
            p.push(part);
        }
        p
    } else {
        dir.join(&info.name)
    }
}

/// Where a torrent's data goes so that it lands at a path nothing else
/// uses. `planned` is the free path the Core chose for the torrent's name in
/// the user's folder; `taken` says whether a path is on disk or another
/// job's.
///
/// The engine writes a torrent's own relative paths under a folder and
/// cannot rename them. A folder torrent is simply given the planned folder.
/// A single-file torrent whose name is already taken — somebody else's
/// `film.mkv` — cannot be written as `film (1).mkv`, so it goes into a folder
/// of that name instead: never into the other file.
pub fn settle_destination(planned: &Path, info: &TorrentInfo, taken: impl Fn(&Path) -> bool) -> PathBuf {
    if !info.single_file {
        return voltget_core::naming::first_free(planned, &taken);
    }
    let parent = planned.parent().map(Path::to_path_buf).unwrap_or_default();
    let natural = destination_for(&parent, info);
    if !taken(&natural) {
        return natural;
    }
    let stem = planned.file_stem().map(|s| s.to_os_string()).unwrap_or_else(|| "torrent".into());
    let folder = voltget_core::naming::first_free(&parent.join(stem), &taken);
    destination_for(&folder, info)
}

/// The files of a torrent of several that have just been verified whole,
/// by index, each once: `marked` remembers (SEC-10). Each is marked as
/// downloaded from the Internet then, not when the whole torrent completes:
/// a finished program inside a torrent that never completes would otherwise
/// sit there, runnable, without the mark. Padding and empty files are not
/// files a user opens; a single file is marked with the torrent.
pub fn newly_finished(info: &TorrentInfo, file_progress: &[u64], marked: &mut Vec<bool>) -> Vec<usize> {
    if info.single_file {
        return Vec::new();
    }
    marked.resize(info.files.len(), false);
    let mut out = Vec::new();
    for (i, f) in info.files.iter().enumerate() {
        if f.pad || f.length == 0 || marked[i] {
            continue;
        }
        if file_progress.get(i).is_some_and(|done| *done >= f.length) {
            marked[i] = true;
            out.push(i);
        }
    }
    out
}

/// What the engine's folder has to be for the files to land as planned.
pub fn output_dir_for(destination: &Path, info: &TorrentInfo) -> PathBuf {
    if info.single_file {
        // The engine writes the torrent's own relative paths under this, and
        // for a single-file torrent that path is the file name itself.
        let mut root = destination.to_path_buf();
        for _ in &info.files[0].path {
            root.pop();
        }
        root
    } else {
        destination.to_path_buf()
    }
}

/// Map the engine's phase onto VoltGet's, given what the job knows.
pub fn phase_of(snapshot: &TorrentSnapshot) -> TorrentPhase {
    match snapshot.phase {
        EnginePhase::Checking => TorrentPhase::Checking,
        EnginePhase::Complete => TorrentPhase::Complete,
        // Running with nobody to talk to reads as waiting, not as stalled:
        // a swarm with no seeder is the commonest torrent problem there is,
        // and it deserves to be said rather than shown as 0 bytes a second.
        EnginePhase::Downloading if snapshot.peers_connected == 0 => TorrentPhase::WaitingForPeers,
        EnginePhase::Downloading => TorrentPhase::Downloading,
        // Paused or errored inside the engine while VoltGet believes it is
        // running: the state the Core keeps is the one the user acted on.
        EnginePhase::Paused | EnginePhase::Error => TorrentPhase::Downloading,
    }
}

/// Turn a torrent failure into the Core's own error, keeping the kind the UI
/// reacts to: a bad link is the user's to fix, no peers is worth retrying.
pub fn map_failure(e: &TorrentError) -> DownloadError {
    use crate::dto::ErrorCode as C;
    let (kind, code) = match e {
        TorrentError::InvalidMagnet(_) | TorrentError::InvalidTorrentFile(_) => (DownloadErrorKind::InvalidRequest, C::TorrentInvalid),
        TorrentError::UnsafePath(_) => (DownloadErrorKind::Storage, C::TorrentUnsafePath),
        TorrentError::MetadataTimeout => (DownloadErrorKind::Network, C::TorrentNoPeers),
        TorrentError::EngineStart(_) => (DownloadErrorKind::Internal, C::TorrentEngineFailed),
        TorrentError::AlreadyAdded => (DownloadErrorKind::InvalidRequest, C::TorrentAlreadyAdded),
        // A setting, not the network: trying again finds the same.
        TorrentError::NoSafeDiscovery(_) => (DownloadErrorKind::InvalidRequest, C::TorrentProxyNoDiscovery),
        TorrentError::NoMultiWanDiscovery(_) => (DownloadErrorKind::InvalidRequest, C::TorrentMultiWanNoDiscovery),
        TorrentError::Cancelled => (DownloadErrorKind::Cancelled, C::Cancelled),
        TorrentError::Engine(_) => (DownloadErrorKind::Network, C::TorrentEngineFailed),
    };
    let error = DownloadError::new(kind, voltget_core::redact::urls(&e.to_string())).code(code);
    // A torrent naming a file outside its folder is one VoltGet refused.
    if code == C::TorrentUnsafePath {
        return error.security(crate::dto::SecurityLevel::Warning);
    }
    error
}

/// What `on_metadata` answers: where the torrent's data is to go, or `None`
/// to derive it from the run's folder.
pub type MetadataSettled = std::pin::Pin<Box<dyn std::future::Future<Output = Option<PathBuf>> + Send>>;

/// A file that is where a torrent's own is to go and is not shown to be its
/// own (`owned`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Which of the torrent's files goes there.
    pub index: usize,
    pub at: PathBuf,
    /// It may be the torrent's all the same ([`TorrentJob::unsure`]).
    pub unsure: bool,
}

/// Where the torrent's files are now that some are saved beside others: the
/// renames, and its destination.
pub type Beside = std::pin::Pin<Box<dyn std::future::Future<Output = Option<(Vec<(usize, Vec<String>)>, PathBuf)>> + Send>>;

/// Test support: what is told when a point is reached, and what is waited for
/// there.
pub type Gate = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

/// The files, by index, that a run of a torrent may write: those it was
/// started with, once each has its place (what was found there was looked
/// into), and those it was told of since. `None` until then.
pub type MayWrite = Arc<std::sync::Mutex<Option<std::collections::HashSet<usize>>>>;

/// Files found where a torrent's own are to go, looked at before it writes
/// anything.
pub struct Look {
    /// Test support ([`Gate`]).
    pub gate: Option<Gate>,
    pub found: Vec<Found>,
    /// Told which of the torrent's files (by index) cannot go where another
    /// file is: gives them a name beside it, and says where all are now.
    pub beside: Box<dyn FnOnce(Vec<usize>) -> Beside + Send>,
}

/// Which of the files `found` are someone else's and in the torrent's way, by
/// what the check verified of each (`verified`: pieces good, and pieces in
/// all; `lengths`: as the torrent has them). By index.
///
/// One that is the torrent's file already, whole, is used as it is: nothing
/// is ever written into it. Any other is written into only when it may be the
/// torrent's own and holds its work: pieces of it, or nothing at all (a file
/// made at its full length and not written yet). Blocks: it may read the disk.
pub fn judge(found: &[Found], verified: &[(usize, usize)], lengths: &[u64]) -> Vec<usize> {
    found
        .iter()
        .filter(|f| {
            let (good, all) = verified.get(f.index).copied().unwrap_or((0, 1));
            let len = match std::fs::metadata(&f.at) {
                Ok(m) => Some(m.len()),
                // Gone since: its place is free.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::fs::symlink_metadata(&f.at).is_err() => return false,
                Err(_) => None,
            };
            let wanted = lengths.get(f.index).copied();
            let whole = good == all && (all == 0 || (len.is_some() && len == wanted));
            // Its own is never longer than the torrent has it.
            let may_be = f.unsure && len.is_some_and(|l| wanted.is_some_and(|w| l <= w));
            !whole && !(may_be && (good > 0 || blank(&f.at)))
        })
        .map(|f| f.index)
        .collect()
}

/// Nothing is written in this file: every byte of it is zero.
fn blank(at: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(at) else { return false };
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match f.read(&mut buf) {
            Ok(0) => return true,
            Ok(n) if buf[..n].iter().all(|b| *b == 0) => {}
            _ => return false,
        }
    }
}

/// Everything one run of a torrent needs.
pub struct TorrentRun {
    pub engine: Arc<TorrentEngine>,
    pub magnet: MagnetLink,
    /// The metadata, when it is already known.
    pub info: Option<TorrentInfo>,
    /// The `.torrent` bytes, when they are already known.
    pub torrent_bytes: Option<bytes::Bytes>,
    pub files: Option<Vec<usize>>,
    /// The folder the user chose; the destination is derived from it.
    pub dir: PathBuf,
    /// Where the data goes, when the metadata was known when the job was
    /// planned: exactly the job's recorded destination. For a magnet it is
    /// settled by `on_metadata` once the details arrive.
    pub destination: Option<PathBuf>,
    pub download_limit_bps: Option<u64>,
    pub upload_limit_bps: Option<u64>,
    pub poll_interval: Duration,
    /// Torrent Multi-WAN over these adapters (`crate::multi_wan_adapters`).
    pub multi_wan: Option<Vec<std::net::IpAddr>>,
    /// What it uploaded before, over every run: the engine's total carries on
    /// from it when it has no resume data of its own.
    pub uploaded_before: u64,
    /// Each file's libtorrent level, when the user set priorities.
    pub file_levels: Option<Vec<u8>>,
    /// The order its pieces are asked for in.
    pub piece_mode: PieceMode,
    /// The user's trackers for it, replacing its own; `None`: its own and the
    /// magnet link's.
    pub trackers: Option<Vec<String>>,
    /// Its own choices (super seeding), applied whatever its resume data says.
    pub options: voltget_torrent::engine::TorrentOptions,
    /// Told the engine's handle the moment the torrent is added, so choices
    /// changed while it was starting (trackers, piece order, priorities,
    /// super seeding) still reach this run.
    pub added: Option<tokio::sync::oneshot::Sender<voltget_torrent::engine::TorrentHandleId>>,
    /// Files the user renamed (index, path below its folder).
    pub renamed: Vec<(usize, Vec<String>)>,
    /// Files that are not shown to be its own, where its own are to go.
    pub look: Option<Look>,
    /// Told once each of its files has its place.
    pub may_write: MayWrite,
}

/// What a run produced, for the Core to record.
pub enum TorrentOutcome {
    /// Every selected file is complete and verified. It is still in the
    /// engine, live, for the Core to seed or hold.
    Complete {
        engine_id: voltget_torrent::engine::TorrentHandleId,
        /// What could not be confirmed about it, though nothing is missing
        /// ([`TorrentSnapshot::unconfirmed`]).
        unconfirmed: Option<String>,
        /// The files it had been told to fetch by then and has, whole.
        files: std::collections::HashSet<usize>,
    },
    /// The run was stopped: paused, cancelled, or its queue stopped.
    Stopped,
}

/// One run of a torrent: find the metadata if it is missing, add it to the
/// engine, and report until it finishes or is stopped.
///
/// `on_metadata` is called once, the moment a magnet's details arrive, so the
/// Core can record the name, the size, the file list and the `.torrent` bytes
/// before a single byte of content is fetched — and say where the data is to
/// go, which it settles against everything else on disk. `on_progress` is
/// called on every reading and says whether it recorded it; a run that ends
/// without completing gives it one last reading, until it is recorded.
pub async fn run(
    mut run: TorrentRun,
    cancel: Arc<AtomicBool>,
    mut on_metadata: impl FnMut(&TorrentInfo, &bytes::Bytes) -> MetadataSettled + Send,
    mut on_progress: impl FnMut(&TorrentSnapshot, TorrentPhase) -> bool + Send,
) -> Result<TorrentOutcome, TorrentError> {
    let cancelled = || cancel.load(Ordering::Relaxed);

    // 1. The metadata. A magnet may have to ask the swarm for it, which is a
    //    phase of its own: the row says so, and cancelling works throughout.
    let (info, torrent_bytes, settled) = match (run.info, run.torrent_bytes) {
        (Some(info), Some(bytes)) => (info, bytes, run.destination.clone()),
        _ => {
            // Stopping while the swarm is being asked is not a failure: the
            // user paused it, cancelled it, or closed VoltGet, and the job
            // ends the way any stopped job does.
            // The user's trackers, when set, are the only ones asked here too.
            let magnet = match &run.trackers {
                Some(list) => voltget_torrent::MagnetLink { trackers: list.clone(), ..run.magnet.clone() },
                None => run.magnet.clone(),
            };
            // While it asks, the row says how many peers it has found: a
            // search that has found none is told apart from one waiting on
            // peers that have not sent the details yet.
            let searching = |s: voltget_torrent::engine::MetadataSearch| {
                let reading = TorrentSnapshot {
                    phase: EnginePhase::Downloading,
                    downloaded_bytes: 0,
                    selected_bytes: 0,
                    uploaded_bytes: 0,
                    download_bps: 0,
                    upload_bps: 0,
                    peers_connected: s.peers_connected,
                    peers_known: s.peers_known,
                    seeds_connected: 0,
                    file_progress: Vec::new(),
                    network_verified_bytes: 0,
                    failed_bytes: 0,
                    redundant_bytes: 0,
                    wire_downloaded_bytes: 0,
                    adapters: Vec::new(),
                    error: None,
                    unconfirmed: None,
                };
                on_progress(&reading, TorrentPhase::FetchingMetadata)
            };
            match run.engine.resolve_watching(&magnet, run.multi_wan.as_deref(), cancelled, searching).await {
                Ok(resolved) => {
                    let settled = on_metadata(&resolved.info, &resolved.torrent_bytes).await;
                    (resolved.info, resolved.torrent_bytes, settled)
                }
                Err(TorrentError::Cancelled) => return Ok(TorrentOutcome::Stopped),
                Err(e) => return Err(e),
            }
        }
    };
    if cancelled() {
        return Ok(TorrentOutcome::Stopped);
    }

    // 2. Hand it to the engine. The folder is worked out from the
    //    destination, so the files land exactly where the Core said.
    let destination = settled.unwrap_or_else(|| destination_for(&run.dir, &info));
    let output_dir = output_dir_for(&destination, &info);
    tokio::fs::create_dir_all(&output_dir)
        .await
        .map_err(|e| TorrentError::Engine(format!("the download folder could not be created: {e}")))?;
    let mut spec = AddSpec {
        torrent_bytes,
        output_dir,
        only_files: run.files,
        paused: false,
        download_limit_bps: run.download_limit_bps,
        upload_limit_bps: run.upload_limit_bps,
        trackers: run.trackers.clone().unwrap_or_else(|| run.magnet.trackers.clone()),
        multi_wan: run.multi_wan.clone(),
        uploaded_before: run.uploaded_before,
        replace_trackers: run.trackers.is_some(),
        options: run.options,
        renamed: run.renamed.clone(),
        writes: Writes::Allowed,
    };
    // Files are there that may be someone else's (A-02): it is added without
    // leave to write, checked, and only then goes on, in its own files.
    let mut looked = None;
    if let Some(look) = run.look.take().filter(|l| !l.found.is_empty()) {
        // What the engine still holds of it was verified in the files that
        // were there then.
        run.engine.forget(info.info_hash).await?;
        let id = run.engine.add(AddSpec { writes: Writes::NotYet, ..spec.clone() }).await?;
        if let Some((reached, go)) = look.gate {
            let _ = reached.send(());
            let _ = go.await;
        }
        loop {
            if cancelled() {
                let _ = run.engine.hold(id).await;
                return Ok(TorrentOutcome::Stopped);
            }
            let Some(s) = run.engine.snapshot(id) else {
                return Err(TorrentError::Engine("the torrent is no longer in the engine".into()));
            };
            if let Some(error) = s.error {
                let _ = run.engine.hold(id).await;
                return Err(TorrentError::Engine(error));
            }
            if s.phase != EnginePhase::Checking {
                break;
            }
            on_progress(&s, TorrentPhase::Checking);
            tokio::time::sleep(run.poll_interval).await;
        }
        let verified = run.engine.verified_by_file(id).await.ok_or_else(|| TorrentError::Engine("the check of its files did not finish".into()))?;
        let lengths: Vec<u64> = info.files.iter().map(|f| f.length).collect();
        let found = look.found;
        let beside = tokio::task::spawn_blocking(move || judge(&found, &verified, &lengths)).await.map_err(|e| TorrentError::Engine(e.to_string()))?;
        if !beside.is_empty() {
            let Some((renamed, destination)) = (look.beside)(beside).await else {
                let _ = run.engine.hold(id).await;
                return Err(TorrentError::Engine("other files are where this torrent's are to go, and no free name was found beside them".into()));
            };
            run.engine.forget(info.info_hash).await?;
            spec.renamed = renamed;
            spec.output_dir = output_dir_for(&destination, &info);
        } else {
            run.engine.let_write(id).await?;
            looked = Some(id);
        }
    }
    let told = spec.only_files.clone().unwrap_or_else(|| (0..info.files.len()).collect());
    let id = match looked {
        Some(id) => id,
        None => run.engine.add(spec).await?,
    };
    *run.may_write.lock().unwrap_or_else(|e| e.into_inner()) = Some(told.into_iter().collect());
    let mut set_up = Ok(());
    if run.piece_mode != PieceMode::Rarest {
        set_up = run.engine.set_piece_mode(id, engine_piece_mode(run.piece_mode));
    }
    if let (Ok(()), Some(levels)) = (&set_up, &run.file_levels) {
        set_up = run.engine.set_file_levels(id, levels).await;
    }
    if let Err(e) = set_up {
        // Added, and not as the user asked: it is stopped in the engine, not
        // left to run there with nobody watching it (F06).
        let _ = run.engine.hold(id).await;
        return Err(e);
    }
    if let Some(tx) = run.added.take() {
        let _ = tx.send(id);
    }

    // 3. Report until it is done. A complete torrent is handed back live,
    //    for the Core to seed or hold; anything else is held in the engine
    //    (paused, with what it verified) so the next start carries on.
    let mut unrecorded = 0u32;
    let outcome = loop {
        if cancelled() {
            break Ok(TorrentOutcome::Stopped);
        }
        // What it was told is read with the reading: a file chosen since is
        // not among those a complete torrent has. Nor is one unticked before
        // all of it was here.
        let (reading, files) = {
            let told = run.may_write.lock().unwrap_or_else(|e| e.into_inner());
            let reading = run.engine.snapshot(id);
            let files = match reading.as_ref().filter(|s| phase_of(s) == TorrentPhase::Complete) {
                Some(s) => {
                    let whole = |i: &usize| info.files.get(*i).is_some_and(|f| f.pad || s.file_progress.get(*i).is_some_and(|done| *done >= f.length));
                    told.iter().flatten().copied().filter(whole).collect()
                }
                None => Default::default(),
            };
            (reading, files)
        };
        let recorded = match reading {
            None => break Err(TorrentError::Engine("the torrent is no longer in the engine".into())),
            Some(s) => {
                if let Some(error) = &s.error {
                    break Err(TorrentError::Engine(error.clone()));
                }
                let phase = phase_of(&s);
                let recorded = on_progress(&s, phase);
                if phase == TorrentPhase::Complete {
                    return Ok(TorrentOutcome::Complete { engine_id: id, unconfirmed: s.unconfirmed, files });
                }
                recorded
            }
        };
        unrecorded = if recorded { 0 } else { unrecorded + 1 };
        tokio::time::sleep(next_reading_in(run.poll_interval, unrecorded)).await;
    };
    let _ = run.engine.hold(id).await;
    // What was verified since the last reading went over the network too: the
    // last reading, taken once the torrent is held (nothing more arrives), is
    // recorded before the run ends, or no adapter would ever be credited with
    // it (after a restart those pieces are found on disk).
    if let Some(s) = run.engine.snapshot(id) {
        let phase = phase_of(&s);
        for _ in 0..100 {
            if on_progress(&s, phase) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    outcome
}

/// Why a torrent is seeding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedUntil {
    /// By the seeding rule in the settings, when it finished.
    Policy,
    /// The user chose to seed it, until they stop it.
    Manual,
}

/// What a seeding run is held to.
#[derive(Debug, Clone, Copy)]
pub struct SeedRule {
    pub until: SeedUntil,
    pub policy: crate::dto::SeedPolicy,
    /// What the chosen files add up to: the ratio's denominator.
    pub selected_bytes: u64,
    /// Uploaded and seeded before this run.
    pub base_uploaded: u64,
    pub base_secs: u64,
}

impl SeedRule {
    /// Whether the rule is met with this much uploaded and seeded in total.
    pub fn reached(&self, uploaded: u64, secs: u64) -> bool {
        use crate::dto::SeedMode;
        if self.until == SeedUntil::Manual {
            return false;
        }
        match self.policy.mode {
            SeedMode::Stop => true,
            SeedMode::Forever => false,
            SeedMode::Time => secs >= u64::from(self.policy.minutes) * 60,
            SeedMode::Ratio => self.selected_bytes > 0 && uploaded as f64 >= self.policy.ratio * self.selected_bytes as f64,
        }
    }
}

/// How a seeding run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedEnd {
    /// The rule was met.
    Reached,
    /// Stopped: by the user, a removal, or a shutdown.
    Stopped,
    /// The torrent cannot seed (its files changed, or the engine failed).
    Lost(String),
}

/// Seed a complete torrent already live in the engine, reporting each
/// reading with the totals so far, until the rule is met or it is stopped.
pub async fn seed(
    engine: &TorrentEngine,
    id: voltget_torrent::engine::TorrentHandleId,
    rule: SeedRule,
    cancel: &AtomicBool,
    poll: Duration,
    mut on_reading: impl FnMut(&TorrentSnapshot, u64, u64) + Send,
) -> (SeedEnd, u64, u64) {
    let started = std::time::Instant::now();
    // The totals so far, returned with the ending so the last word on them
    // is never a reading that happened to be skipped.
    let (mut uploaded, mut secs) = (rule.base_uploaded, rule.base_secs);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return (SeedEnd::Stopped, uploaded, secs);
        }
        let Some(s) = engine.snapshot(id) else {
            return (SeedEnd::Lost("the torrent is no longer in the engine".into()), uploaded, secs);
        };
        if let Some(e) = &s.error {
            return (SeedEnd::Lost(e.clone()), uploaded, secs);
        }
        match s.phase {
            // Verifying what is on disk before it can share it.
            EnginePhase::Checking | EnginePhase::Paused => {}
            // Whole, by libtorrent's own word; only the per-file counts are
            // still on their way. Taken for changed files, this ended the
            // seeding of a torrent nobody had touched, and told the user so.
            EnginePhase::Downloading if engine.says_finished(id) => {}
            // Something is missing: that would be downloading, not seeding.
            EnginePhase::Downloading => {
                return (SeedEnd::Lost("its files changed after it finished; download it again to seed it".into()), uploaded, secs);
            }
            EnginePhase::Error => return (SeedEnd::Lost("the engine stopped it".into()), uploaded, secs),
            EnginePhase::Complete => {
                // The engine's count is the torrent's whole life (it carried
                // on from what was uploaded before): never added to it again.
                uploaded = s.uploaded_bytes.max(rule.base_uploaded);
                secs = rule.base_secs + started.elapsed().as_secs();
                on_reading(&s, uploaded, secs);
                if rule.reached(uploaded, secs) {
                    return (SeedEnd::Reached, uploaded, secs);
                }
            }
        }
        tokio::time::sleep(poll).await;
    }
}

/// Charge `delta` newly verified bytes to the adapters that carried them,
/// for adapter and metered-network quotas (TD-17). A Multi-WAN torrent's
/// `shares` are what each of its adapters carried since the last look
/// (`(if_index, name, bytes)`), and the bytes are split in that proportion,
/// to the byte; any other torrent follows Windows' route, so its bytes go to
/// the adapter that route uses now (`route`). With neither, nothing is
/// charged to any adapter (the global and queue quotas still count it).
/// `per_interface` holds the running totals, as the Core keeps them.
pub(crate) fn charge_adapters(
    per_interface: &mut Vec<crate::dto::InterfaceContribution>,
    delta: u64,
    shares: &[(u32, String, u64)],
    route: Option<(u32, String)>,
) {
    let mut add = |id: u32, name: &str, bytes: u64| {
        if bytes == 0 {
            return;
        }
        match per_interface.iter_mut().find(|c| c.interface_id == id) {
            Some(c) => {
                c.bytes += bytes;
                c.received_bytes = c.bytes;
                c.interface_name = name.to_string();
            }
            None => per_interface.push(crate::dto::InterfaceContribution {
                interface_id: id,
                interface_name: name.to_string(),
                bytes,
                speed_bps: 0,
                received_bytes: bytes,
            }),
        }
    };
    let weight: u128 = shares.iter().map(|(_, _, w)| u128::from(*w)).sum();
    if weight > 0 {
        let mut left = delta;
        for (i, (id, name, w)) in shares.iter().enumerate() {
            let part = if i + 1 == shares.len() {
                left
            } else {
                (u128::from(delta) * u128::from(*w)).checked_div(weight).map_or(0, |p| p as u64)
            };
            let part = part.min(left);
            add(*id, name, part);
            left -= part;
        }
    } else if let Some((id, name)) = route {
        add(id, &name, delta);
    }
}

/// What a torrent fetched from the network since the last reading: the
/// engine's running total now, against the one last recorded. A total below
/// the record is a new engine session's (after a restart its count starts
/// again from zero): all of it is new.
pub(crate) fn network_delta(was: u64, now: u64) -> u64 {
    if now >= was {
        now - was
    } else {
        now
    }
}

/// When to take the next reading. The Core records a reading only if its
/// state is free that moment, and drops it otherwise. Anything else that
/// wakes on the progress interval (a window or a test asking for the download
/// every 50 ms) wakes on the same Windows timer tick, so the two can meet at
/// every reading: the job's bytes then stood still for seconds while the
/// engine fetched on (O-TOR-D9). A reading the Core could not record is
/// taken again shortly, on another tick, a few times before the usual
/// interval resumes.
pub(crate) fn next_reading_in(interval: Duration, unrecorded: u32) -> Duration {
    const AGAIN_IN: Duration = Duration::from_millis(5);
    const AGAIN_TIMES: u32 = 4;
    if unrecorded == 0 || unrecorded > AGAIN_TIMES {
        interval
    } else {
        AGAIN_IN.min(interval)
    }
}

fn is_rarest(m: &PieceMode) -> bool {
    *m == PieceMode::Rarest
}

/// The engine's name for a piece mode.
pub(crate) fn engine_piece_mode(m: PieceMode) -> voltget_torrent::engine::PieceMode {
    use voltget_torrent::engine::PieceMode as E;
    match m {
        PieceMode::Rarest => E::Rarest,
        PieceMode::Sequential => E::Sequential,
        PieceMode::FirstLast => E::FirstLast,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_torrent::TorrentFile;

    /// A-02: which files that were there first are in a torrent's way.
    #[test]
    fn only_a_whole_file_or_its_own_work_is_not_in_a_torrents_way() {
        let d = std::env::temp_dir().join(format!("voltget-judge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let file = |name: &str, holds: &[u8]| {
            let at = d.join(name);
            std::fs::write(&at, holds).unwrap();
            at
        };
        // Whole; whole but longer than the torrent's; nothing of it; pieces of
        // it; nothing written yet; gone.
        let at = [file("whole", b"0123"), file("longer", b"0123 and more"), file("other", b"mine"), file("part", b"01.."), file("blank", &[0; 4]), d.join("gone")];
        let verified = [(2, 2), (2, 2), (0, 2), (1, 2), (0, 2), (0, 2)];
        let judged = |unsure: bool| {
            let found: Vec<Found> = at.iter().enumerate().map(|(index, at)| Found { index, at: at.clone(), unsure }).collect();
            judge(&found, &verified, &[4; 6])
        };
        assert_eq!(judged(false), [1, 2, 3, 4], "someone else's, whatever it holds");
        assert_eq!(judged(true), [1, 2], "it may be the torrent's: not one that holds nothing of it, nor a longer one");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_reading_the_core_could_not_record_is_taken_again_soon_a_few_times() {
        let every = Duration::from_millis(250);
        assert_eq!(next_reading_in(every, 0), every, "recorded: the usual interval");
        for n in 1..=4 {
            assert_eq!(next_reading_in(every, n), Duration::from_millis(5), "not recorded {n} time(s): again soon");
        }
        assert_eq!(next_reading_in(every, 5), every, "busy on and on: back to the interval, never a busy loop");
        assert_eq!(next_reading_in(Duration::from_millis(2), 1), Duration::from_millis(2), "never later than the interval");
    }

    #[test]
    fn network_delta_counts_a_new_sessions_bytes_after_a_restart() {
        assert_eq!(network_delta(0, 0), 0);
        assert_eq!(network_delta(1_000, 1_500), 500, "the same session: what came since");
        assert_eq!(network_delta(6_946_816, 393_216), 393_216, "a new session after a restart: all of it is new");
        assert_eq!(network_delta(6_946_816, 6_946_816), 0);
    }

    #[test]
    fn file_priorities_map_to_libtorrent_and_keep_the_choice_in_step() {
        assert_eq!(
            [FilePriority::Skip, FilePriority::Low, FilePriority::Normal, FilePriority::High, FilePriority::Max].map(FilePriority::level),
            [0, 1, 4, 6, 7]
        );
        let mut t = TorrentJob::new(InfoHash::V1([1u8; 20]), Some(info("p", false, &[("a", 10), ("b", 10), ("c", 10)])), None);
        assert_eq!(t.levels(), None, "no priorities set: the choice says it all");
        t.set_priorities(vec![FilePriority::High, FilePriority::Skip, FilePriority::Low]);
        assert_eq!(t.selected(), Some(vec![0, 2]), "Skip is exactly not chosen");
        assert_eq!(t.levels(), Some(vec![6, 0, 1]));
        assert_eq!(t.selected_bytes(), Some(20));
        // A file chosen again later reads Normal, not the Skip it had.
        t.files = Some(vec![0, 1, 2]);
        assert_eq!(t.priority_of(1), FilePriority::Normal);
        assert_eq!(t.levels(), Some(vec![6, 4, 1]));
        // Stored and read back; a record from before priorities reads as before.
        let back: TorrentJob = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back.levels(), t.levels());
        let mut old = serde_json::to_value(&t).unwrap();
        old.as_object_mut().unwrap().remove("priorities");
        let old: TorrentJob = serde_json::from_value(old).unwrap();
        assert_eq!((old.priorities.clone(), old.levels()), (None, None));
        assert_eq!(old.priority_of(0), FilePriority::Normal);
    }

    #[test]
    fn verified_bytes_are_charged_to_the_adapters_that_carried_them_to_the_byte() {
        let mut per = Vec::new();
        // Multi-WAN: split by what each adapter carried, exactly.
        charge_adapters(&mut per, 1_000_003, &[(5, "Ethernet".into(), 2), (6, "Phone".into(), 1)], Some((9, "Wi-Fi".into())));
        let total: u64 = per.iter().map(|c| c.bytes).sum();
        assert_eq!(total, 1_000_003, "nothing lost or invented in the split");
        assert_eq!(per.iter().find(|c| c.interface_id == 5).unwrap().bytes, 666_668);
        assert!(per.iter().all(|c| c.interface_id != 9), "a Multi-WAN torrent's bytes never go to Windows' route");
        // Windows' route: all of it to that adapter, added to what it had.
        charge_adapters(&mut per, 500, &[], Some((6, "Phone".into())));
        let phone = per.iter().find(|c| c.interface_id == 6).unwrap();
        assert_eq!((phone.bytes, phone.received_bytes), (333_335 + 500, 333_335 + 500));
        // Neither known: no adapter is charged.
        let before = per.clone();
        charge_adapters(&mut per, 77, &[], None);
        charge_adapters(&mut per, 77, &[(5, "Ethernet".into(), 0)], None);
        assert_eq!(per, before);
    }

    fn info(name: &str, single: bool, files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            info_hash: InfoHash::V1([1u8; 20]),
            name: name.into(),
            files: files
                .iter()
                .map(|(p, l)| TorrentFile { path: p.split('/').map(str::to_string).collect(), length: *l, pad: false })
                .collect(),
            total_bytes: files.iter().map(|(_, l)| *l).sum(),
            piece_length: 16384,
            trackers: vec!["udp://tracker.example:80".into()],
            single_file: single,
            info_hash_v2: None,
            private: false,
            web_seeds: Vec::new(),
        }
    }

    #[test]
    fn one_file_lands_in_the_folder_and_several_bring_their_own() {
        let dir = Path::new("C:/dl");
        let one = info("ubuntu.iso", true, &[("ubuntu.iso", 100)]);
        assert_eq!(destination_for(dir, &one), Path::new("C:/dl/ubuntu.iso"));
        // The engine is given the folder the file's own path is relative to.
        assert_eq!(output_dir_for(&destination_for(dir, &one), &one), dir);

        let many = info("Season 1", false, &[("ep01.mkv", 10), ("extras/clip.mkv", 5)]);
        assert_eq!(destination_for(dir, &many), Path::new("C:/dl/Season 1"));
        assert_eq!(output_dir_for(&destination_for(dir, &many), &many), Path::new("C:/dl/Season 1"));
    }

    #[test]
    fn the_total_follows_the_selection_not_the_torrent() {
        let i = info("pack", false, &[("a", 100), ("b", 200), ("c", 300)]);
        let mut job = TorrentJob::new(i.info_hash, Some(i), None);
        assert_eq!(job.selected_bytes(), Some(600), "all of it, by default");
        job.files = Some(vec![0, 2]);
        assert_eq!(job.selected_bytes(), Some(400));
        // Before the metadata arrives there is no honest total to give.
        let empty = TorrentJob::new(InfoHash::V1([2u8; 20]), None, None);
        assert_eq!(empty.selected_bytes(), None);
    }

    #[test]
    fn a_row_says_fetching_metadata_until_there_is_metadata() {
        let mut job = TorrentJob::new(InfoHash::V1([3u8; 20]), None, None);
        job.phase = TorrentPhase::Downloading;
        assert_eq!(job.summary().phase, TorrentPhase::FetchingMetadata, "nothing is known about it yet");
        job.info = Some(info("x", true, &[("x", 1)]));
        assert_eq!(job.summary().phase, TorrentPhase::Downloading);
        // And a torrent that finished still says so after a restart, when
        // there is no live reading at all.
        let mut done = TorrentJob::new(InfoHash::V1([4u8; 20]), Some(info("y", true, &[("y", 1)])), None);
        assert_eq!(done.summary().phase, TorrentPhase::Checking, "it starts by checking what is on disk");
        done.phase = TorrentPhase::Complete;
        assert_eq!(done.summary().phase, TorrentPhase::Complete);
    }

    #[test]
    fn a_finished_torrent_shows_its_chosen_files_as_whole() {
        // Found by hand: after a torrent completed, Properties said every
        // file had nothing in it, because the live reading was dropped when
        // the transfer ended.
        let i = info("done", false, &[("a", 100), ("b", 200)]);
        let mut job = TorrentJob::new(i.info_hash, Some(i), Some(vec![1]));
        job.phase = TorrentPhase::Complete;
        job.live = None;
        let d = job.details();
        assert_eq!(d.files[1].downloaded_bytes, 200, "the chosen file is whole");
        assert_eq!(d.files[0].downloaded_bytes, 0, "the one that was not chosen is not");
    }

    /// A-12: what could not be confirmed of a finished torrent outlives a
    /// restart, and an older record has nothing to say of it.
    #[test]
    fn what_a_finished_torrent_could_not_confirm_is_kept_and_shown() {
        let mut job = TorrentJob::new(InfoHash::V1([5u8; 20]), Some(info("z", true, &[("z", 1)])), None);
        job.phase = TorrentPhase::Complete;
        let older = serde_json::to_value(&job).unwrap();
        assert!(older.get("unconfirmed").is_none(), "nothing is written where there is nothing to say");
        assert_eq!(serde_json::from_value::<TorrentJob>(older).unwrap().details().unconfirmed, None);
        job.unconfirmed = Some("the disk did not answer".into());
        let kept: TorrentJob = serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        assert_eq!(kept.details().unconfirmed.as_deref(), Some("the disk did not answer"));
    }

    #[test]
    fn padding_files_are_never_shown_counted_or_given_a_priority() {
        // A hybrid torrent: a, a BEP 47 padding file, b (as libtorrent 2
        // makes them). The padding keeps its index, so b stays file 2.
        let mut i = info("hybrid", false, &[("a", 100), (".pad/16284", 16284), ("b", 200)]);
        i.files[1].pad = true;
        i.total_bytes = 300;
        let mut job = TorrentJob::new(i.info_hash, Some(i), None);
        assert_eq!(job.selected_bytes(), Some(300), "the padding is not the user's data");
        let d = job.details();
        assert_eq!(d.files.iter().map(|f| f.index).collect::<Vec<_>>(), vec![0, 2], "nor is it a file to show");
        // Priorities are given for the files shown, in their order.
        job.set_priorities(vec![FilePriority::Skip, FilePriority::High]);
        assert_eq!(job.selected(), Some(vec![2]));
        assert_eq!(job.levels(), Some(vec![0, 0, 6]));
        assert_eq!(job.priority_of(2), FilePriority::High);
        assert_eq!(job.selected_bytes(), Some(200));
    }

    /// SEC-10: a file is marked once it is whole, while the torrent runs.
    #[test]
    fn each_file_is_marked_once_it_is_whole() {
        let mut i = info("pack", false, &[("setup.exe", 100), (".pad/28", 28), ("data.bin", 200), ("empty", 0)]);
        i.files[1].pad = true;
        let mut marked = Vec::new();
        assert!(newly_finished(&i, &[0, 0, 0, 0], &mut marked).is_empty());
        assert_eq!(newly_finished(&i, &[100, 28, 150, 0], &mut marked), vec![0], "setup.exe is whole, data.bin is not");
        assert!(newly_finished(&i, &[100, 28, 150, 0], &mut marked).is_empty(), "each once");
        assert_eq!(newly_finished(&i, &[100, 28, 200, 0], &mut marked), vec![2]);
        // A single file is marked with the torrent.
        let one = info("one", true, &[("one.iso", 100)]);
        assert!(newly_finished(&one, &[100], &mut Vec::new()).is_empty());
    }

    #[test]
    fn properties_lists_every_file_with_what_the_user_chose() {
        let i = info("pack", false, &[("a", 100), ("b", 200)]);
        let mut job = TorrentJob::new(i.info_hash, Some(i), Some(vec![1]));
        job.live = Some(TorrentLive { file_progress: vec![0, 150], ..Default::default() });
        let d = job.details();
        assert_eq!(d.files.len(), 2);
        assert!(!d.files[0].selected);
        assert!(d.files[1].selected);
        assert_eq!(d.files[1].downloaded_bytes, 150);
        assert_eq!(d.total_bytes, 300, "the torrent's whole size, whatever was chosen");
        assert_eq!(d.trackers, vec!["udp://tracker.example:80"]);
    }

    #[test]
    fn a_running_torrent_with_no_peers_says_so() {
        let s = |phase: EnginePhase, peers: u32| TorrentSnapshot {
            phase,
            downloaded_bytes: 0,
            selected_bytes: 0,
            uploaded_bytes: 0,
            download_bps: 0,
            upload_bps: 0,
            peers_connected: peers,
            peers_known: 0,
            seeds_connected: 0,
            file_progress: Vec::new(),
            network_verified_bytes: 0,
            failed_bytes: 0,
            redundant_bytes: 0,
            wire_downloaded_bytes: 0,
            adapters: Vec::new(),
            error: None,
            unconfirmed: None,
        };
        assert_eq!(phase_of(&s(EnginePhase::Downloading, 0)), TorrentPhase::WaitingForPeers);
        assert_eq!(phase_of(&s(EnginePhase::Downloading, 3)), TorrentPhase::Downloading);
        assert_eq!(phase_of(&s(EnginePhase::Checking, 0)), TorrentPhase::Checking);
        assert_eq!(phase_of(&s(EnginePhase::Complete, 0)), TorrentPhase::Complete);
    }

    #[test]
    fn seeding_rules_are_met_by_ratio_time_or_never() {
        use crate::dto::{SeedMode, SeedPolicy};
        let rule = |mode, until| SeedRule {
            until,
            policy: SeedPolicy { mode, ratio: 1.5, minutes: 30, max_active: None },
            selected_bytes: 1000,
            base_uploaded: 0,
            base_secs: 0,
        };
        let r = rule(SeedMode::Ratio, SeedUntil::Policy);
        assert!(!r.reached(1499, 0));
        assert!(r.reached(1500, 0));
        let t = rule(SeedMode::Time, SeedUntil::Policy);
        assert!(!t.reached(u64::MAX, 30 * 60 - 1));
        assert!(t.reached(0, 30 * 60));
        assert!(!rule(SeedMode::Forever, SeedUntil::Policy).reached(u64::MAX, u64::MAX));
        assert!(rule(SeedMode::Stop, SeedUntil::Policy).reached(0, 0));
        // By hand: until the user stops it, whatever the rule says.
        assert!(!rule(SeedMode::Ratio, SeedUntil::Manual).reached(u64::MAX, u64::MAX));
        // A torrent of nothing chosen never meets a ratio by division.
        let empty = SeedRule { selected_bytes: 0, ..rule(SeedMode::Ratio, SeedUntil::Policy) };
        assert!(!empty.reached(10, 0));
    }

    #[test]
    fn a_torrent_failure_keeps_the_kind_the_ui_reacts_to() {
        assert_eq!(map_failure(&TorrentError::MetadataTimeout).kind, DownloadErrorKind::Network);
        assert!(map_failure(&TorrentError::MetadataTimeout).retryable);
        assert_eq!(map_failure(&TorrentError::InvalidMagnet("x".into())).kind, DownloadErrorKind::InvalidRequest);
        assert_eq!(map_failure(&TorrentError::UnsafePath("x".into())).kind, DownloadErrorKind::Storage);
    }
}
