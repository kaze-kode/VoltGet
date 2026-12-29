// SPDX-License-Identifier: AGPL-3.0-only
//! Archives, for VoltGet.
//!
//! This crate is the whole of VoltGet's archive knowledge: what a file on
//! disk is ([`detect`]), what may be written out of it ([`safety`],
//! [`limits`]), and how an engine is asked to do the work ([`ArchiveEngine`]).
//! The one engine today is 7-Zip ([`sevenzip`]).
//!
//! **Extraction is a post-download operation, not a kind of download.** The
//! Core starts it after a job has completed, against files that are already
//! on disk, and nothing in here knows or cares whether those files arrived
//! over HTTP, out of a swarm, or from a debrid account. That is the whole
//! reason the crate takes paths and nothing else.
//!
//! **Where 7-Zip stops.** Everything below is normalised: formats, entries,
//! progress, errors. Command-line switches, the shape of `-slt` output, exit
//! codes and executable locations exist only inside [`sevenzip`], and nothing
//! above this crate has ever seen them. A second engine would be a second
//! module here and no change anywhere else.
//!
//! **What this crate will not do.** It never recurses: extracting an archive
//! that contains archives produces those archives, not their contents. That
//! is a deliberate limit and it is also the answer to nested archive bombs,
//! which need depth to be dangerous. It never writes outside the destination
//! it was given, and it refuses an archive whole rather than dropping the
//! entry that made it unsafe — see [`safety`].

pub mod detect;
pub mod limits;
pub mod safety;
pub mod sevenzip;
#[cfg(feature = "test-support")]
pub mod testing;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// A boxed future, so [`ArchiveEngine`] stays object-safe without pulling in
/// an attribute macro for one trait. The same shape the debrid provider uses.
pub type Fut<'a, T> = Pin<Box<dyn Future<Output = Result<T, ArchiveError>> + Send + 'a>>;

/// The archive formats VoltGet handles.
///
/// Deliberately short. These are what a download manager actually meets;
/// 7-Zip reads many more, and adding one is a row here plus its signature and
/// extensions in [`detect`]. A format VoltGet does not name is not extracted,
/// even if the engine could, because nothing else has been tested against it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    Zip,
    SevenZip,
    Rar,
    Tar,
    Gzip,
    Bzip2,
    Xz,
}

impl ArchiveFormat {
    /// The name shown to the user. Not translated: these are the formats'
    /// own names, and `.7z` is `.7z` in every language.
    pub fn label(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "ZIP",
            ArchiveFormat::SevenZip => "7z",
            ArchiveFormat::Rar => "RAR",
            ArchiveFormat::Tar => "TAR",
            ArchiveFormat::Gzip => "GZIP",
            ArchiveFormat::Bzip2 => "BZIP2",
            ArchiveFormat::Xz => "XZ",
        }
    }

    /// Whether this format compresses one stream rather than holding a file
    /// list. `.tar.gz` is a tar inside one of these, and needs two passes:
    /// the first produces the `.tar`, the second its files. An engine hides
    /// that; the Core never sees the intermediate.
    pub fn is_single_stream(self) -> bool {
        matches!(self, ArchiveFormat::Gzip | ArchiveFormat::Bzip2 | ArchiveFormat::Xz)
    }
}

/// One logical archive: the files on disk that together hold it.
///
/// A multi-volume set is one task, not one per part. `volumes` is every file
/// that belongs to it, in order, with `volumes[0]` the one an engine is
/// pointed at — the engine finds the rest itself, and the list exists so
/// VoltGet can say what it found, notice a gap, and clean up afterwards if
/// the user asked for that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveTask {
    pub format: ArchiveFormat,
    pub volumes: Vec<PathBuf>,
    /// The name the extracted content should be filed under: the archive's
    /// name with its extension and any volume suffix removed.
    pub stem: String,
}

impl ArchiveTask {
    /// The volume an engine opens.
    pub fn first(&self) -> &Path {
        // Constructed only by `detect`, which never produces an empty set.
        self.volumes.first().map(PathBuf::as_path).unwrap_or(Path::new(""))
    }

    pub fn multipart(&self) -> bool {
        self.volumes.len() > 1
    }

    /// What the set takes up on disk, for the expansion-ratio guard.
    pub fn compressed_bytes(&self) -> u64 {
        self.volumes.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum()
    }
}

/// What an engine found inside an archive, before anything is written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveInfo {
    pub entries: Vec<ArchiveEntry>,
    /// The listing itself could not be read without a password.
    pub header_encrypted: bool,
    /// How many volumes the archive says it has, when it says.
    pub volumes: Option<u32>,
    /// A volume the archive names and VoltGet does not have.
    pub missing_volume: Option<String>,
}

impl ArchiveInfo {
    /// What the entries add up to: what extraction will write.
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum()
    }

    /// Whether any part of it needs a password.
    pub fn encrypted(&self) -> bool {
        self.header_encrypted || self.entries.iter().any(|e| e.encrypted)
    }

    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.is_dir).count()
    }

    /// The one folder every entry is inside, when there is exactly one.
    ///
    /// An archive built as `Release/…` already carries its own folder, and
    /// putting it inside another one named the same way is the
    /// `Folder/Folder/Folder` the user never wants.
    pub fn common_root(&self) -> Option<String> {
        let mut root: Option<&str> = None;
        for e in &self.entries {
            let first = e.path.split(['/', '\\']).next().filter(|s| !s.is_empty())?;
            // A file at the top level means there is no single root folder.
            if !e.path.contains(['/', '\\']) && !e.is_dir {
                return None;
            }
            match root {
                None => root = Some(first),
                Some(r) if r == first => {}
                Some(_) => return None,
            }
        }
        root.map(str::to_string)
    }
}

/// One entry in an archive, as the archive describes it. Untrusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Exactly as the archive gives it, separators and all. Never joined to
    /// anything before [`safety::vet`] has seen it.
    pub path: String,
    pub is_dir: bool,
    /// A symlink, reparse point or other link. Never written: a link is the
    /// one entry that still points somewhere else after it lands.
    pub is_link: bool,
    pub size: u64,
    pub encrypted: bool,
}

/// Where an extraction has got to.
///
/// `Pending` through `Complete` is the ordinary path. `Interrupted` is what a
/// restart finds when VoltGet was closed mid-extraction: not complete, not
/// failed, and safe to start again, which is a different thing from either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionState {
    /// Detected. Nothing has been read or written.
    Pending,
    /// Reading the archive's listing.
    Inspecting,
    /// The archive needs a password VoltGet does not have.
    WaitingForPassword,
    Extracting,
    /// Stopping: the engine is being ended and the staging folder removed.
    Cancelling,
    Complete,
    Failed,
    Cancelled,
    /// VoltGet closed while this was extracting. Nothing was moved into the
    /// user's folder, and it can be started again.
    Interrupted,
}

impl ExtractionState {
    /// Whether an engine is working on it now.
    pub fn is_active(self) -> bool {
        matches!(self, ExtractionState::Inspecting | ExtractionState::Extracting | ExtractionState::Cancelling)
    }

    /// Whether it will not change again without the user.
    pub fn is_settled(self) -> bool {
        matches!(
            self,
            ExtractionState::Complete | ExtractionState::Failed | ExtractionState::Cancelled | ExtractionState::Interrupted
        )
    }
}

/// How far extraction has got, as thousandths. Never mixed with a download's
/// own bytes: this is a second number about a second operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtractionProgress {
    pub permille: u16,
}

/// What to do when an entry would land on a file that is already there.
///
/// The folder-level answer comes first and is the one that matters: VoltGet
/// extracts into a folder it has just created, whose name it took from
/// `voltget_core::naming::first_free`, so the ordinary case has nothing to
/// conflict with. These decide the rest — a retry into a folder a previous
/// attempt part-filled, or a destination the user chose by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Write the new file under a numbered name, keeping both.
    #[default]
    Rename,
    /// Leave the existing file and do not write the new one.
    Skip,
    /// Replace the existing file.
    Overwrite,
}

/// What an engine is asked to do.
///
/// `password` is borrowed for the call and never stored: an engine copies it
/// into an argument array and lets it go. [`ExtractionRequest`] has no
/// `Debug` that could print it and no accessor that could return it.
pub struct ExtractionRequest<'a> {
    pub task: &'a ArchiveTask,
    /// Must already exist, must be empty, and must be on the same volume as
    /// the archive. Everything is written here and nowhere else.
    pub destination: &'a Path,
    pub password: Option<&'a str>,
    pub conflict: ConflictPolicy,
    /// Set to stop. Checked between reads and by ending the engine's process.
    pub cancel: Arc<AtomicBool>,
    /// What the Core checked the listing against. An engine that writes more
    /// than the listing said (a compressed tar's second pass, a single-stream
    /// member whose header lies about its size) holds what it writes to the
    /// same bounds.
    pub limits: crate::limits::Limits,
}

impl std::fmt::Debug for ExtractionRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtractionRequest")
            .field("task", &self.task)
            .field("destination", &self.destination)
            // Not `self.password`: a password must not reach a log, a panic
            // message or a diagnostic dump, and the easiest way to be sure is
            // for there to be no code that can print it.
            .field("password", &self.password.map(|_| "<supplied>"))
            .field("conflict", &self.conflict)
            .field("limits", &self.limits)
            .finish()
    }
}

/// What an extraction produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtractionResult {
    pub files: u64,
    pub bytes: u64,
}

/// Whether an engine can run, and which one it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
    /// An absolute path to the executable that would be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// As the engine reports it, e.g. `22.01`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why it cannot be used, when it cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

impl Availability {
    pub fn present(&self) -> bool {
        self.path.is_some() && self.problem.is_none()
    }
}

/// An engine that can read and extract archives.
///
/// Object-safe on purpose: the Core holds one behind a `dyn`, chosen at
/// start-up, and swapping 7-Zip for something else is a different value in
/// one place.
pub trait ArchiveEngine: Send + Sync {
    /// The name of this engine, for diagnostics. Never branched on.
    fn id(&self) -> &'static str;

    /// Whether it can run, without running an extraction. Cheap enough to
    /// call when Options opens.
    fn availability(&self) -> Fut<'_, Availability>;

    /// Read the archive's listing. Writes nothing.
    fn inspect<'a>(&'a self, task: &'a ArchiveTask, password: Option<&'a str>) -> Fut<'a, ArchiveInfo>;

    /// Extract into `req.destination`. Reports progress as it goes.
    fn extract<'a>(
        &'a self,
        req: ExtractionRequest<'a>,
        on_progress: &'a (dyn Fn(ExtractionProgress) + Send + Sync),
    ) -> Fut<'a, ExtractionResult>;
}

/// Everything that can go wrong, in VoltGet's terms rather than an engine's.
///
/// Each variant is something a person can act on. An engine's own diagnostics
/// are kept behind [`ArchiveError::Engine`] and in the job's log, never in
/// the ordinary message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArchiveError {
    #[error("7-Zip is not available")]
    Unavailable,
    #[error("this file is not an archive VoltGet can read")]
    NotAnArchive,
    #[error("this archive is damaged")]
    Corrupt,
    #[error("this archive needs a password")]
    PasswordRequired,
    #[error("that password is not right")]
    WrongPassword,
    #[error("part of this archive is missing: {0}")]
    MissingVolume(String),
    /// An entry that may not be written. Carries the refusal, which already
    /// says what was wrong without repeating the name back.
    #[error("{0}")]
    UnsafeEntry(String),
    #[error("this archive would expand to {expands_to} bytes, past the {limit} VoltGet will extract")]
    TooLarge { expands_to: u64, limit: u64 },
    #[error("too many files in this archive: {found}, past the {limit} VoltGet will extract")]
    TooManyEntries { found: usize, limit: usize },
    #[error("this archive expands {ratio} times over, which VoltGet will not extract unattended")]
    Suspicious { ratio: u64 },
    #[error("not enough space: {needed} bytes are needed and {free} are free")]
    NotEnoughSpace { needed: u64, free: u64 },
    #[error("access was denied while extracting")]
    AccessDenied,
    #[error("something is already at the destination")]
    OutputConflict,
    #[error("stopped")]
    Cancelled,
    #[error("extraction failed: {0}")]
    Engine(String),
}

impl ArchiveError {
    /// Whether trying again with a password is the thing to do.
    pub fn needs_password(&self) -> bool {
        matches!(self, ArchiveError::PasswordRequired | ArchiveError::WrongPassword)
    }
}
