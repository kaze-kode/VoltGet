// SPDX-License-Identifier: AGPL-3.0-only
//! Extraction, as a second operation on a download that has finished.
//!
//! **It is not a download state.** A job that has completed stays
//! `Completed`; what it grows is an [`ArchiveJob`] beside its `torrent` and
//! `debrid` facets, with its own state and its own progress. No number from
//! one side is ever added to the other, which is why a download can never
//! read as 142% done.
//!
//! **It does not take a network slot.** Downloads queue against the queue
//! book and the dispatcher; extractions queue against their own small limit,
//! because they contend for the disk and not the line. One at a time by
//! default: two 7-Zip processes reading and writing the same disk finish
//! later than the same two run in order.
//!
//! **Where files go.** Everything is written into a folder beside the
//! archive whose name starts with a dot — `.Name.vgextract`, the same shape
//! the media engine's parts folder uses — and only moved into place when it
//! has all arrived. So a cancelled or failed extraction leaves the user's
//! folder exactly as it was, a half-written tree is never mistaken for a
//! finished one, and the move is a rename on the same volume rather than a
//! copy. What lands is:
//!
//! | the archive holds | what appears beside it |
//! |---|---|
//! | one file, no folders | that file |
//! | everything under one folder | that folder |
//! | anything else | a folder named after the archive |
//!
//! When that name is already taken, the "If a file already exists" setting
//! decides ([`ConflictPolicy`]). It is applied here, on the way out of
//! staging: 7-Zip extracts into an empty folder, where it never meets a
//! conflict, so its own switch alone could not honour the setting.
//!
//! * **Keep both** (`Rename`): the new file or folder is numbered past what is
//!   there. Nothing of the user's is touched.
//! * **Skip**: what is there stays; what is new is added beside it.
//! * **Overwrite**: files are replaced, and an existing folder is merged into.
//!
//! Whatever the setting, a file never replaces a folder, and nothing is
//! written through a link or junction found in the user's folder: those are
//! left as they are (Skip) or refused (Overwrite).
//!
//! The second row is what stops `Release/Release/Release`: an archive that
//! already carries its own folder keeps it rather than being put inside
//! another one.
//!
//! **The original is never deleted** unless the user turned that on, and
//! then only after a task succeeded, and then every volume of it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use voltget_archive::{
    detect, limits::Limits, safety, ArchiveEngine, ArchiveError, ArchiveFormat, ArchiveTask, ConflictPolicy, ExtractionProgress,
    ExtractionRequest, ExtractionState,
};
use voltget_core::naming::first_free;

use crate::dto::{
    ArchiveConflict, ArchiveDetails, ArchiveFault, ArchiveFaultCode, ArchiveState, ArchiveSummary, ArchiveTaskInfo,
};

/// What the Core keeps about a download's archives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveJob {
    pub state: ExtractionState,
    /// Every logical archive the download produced, in a stable order. They
    /// run one after another; there is never more than one at a time for
    /// one download.
    pub tasks: Vec<TaskRecord>,
    /// Which of them is being worked on.
    #[serde(default)]
    pub current: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<ArchiveFault>,
    /// The engine's own last words. Kept for the diagnostic line, never
    /// shown as the sentence the user reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_detail: Option<String>,
    /// Live, never persisted: how far the current task has got. A percentage
    /// restored from disk would be a claim about a process that is gone.
    #[serde(skip)]
    pub permille: u16,
    /// The user, or the policy, has asked for this to run: the scheduler
    /// starts it when a slot is free and every volume has finished
    /// downloading. The mirror of a download's own `wanted`.
    ///
    /// Not persisted, deliberately. An extraction that was only queued when
    /// VoltGet closed goes back to waiting rather than starting itself on
    /// the next launch, which is the same rule an interrupted one follows.
    #[serde(skip)]
    pub wanted: bool,
    /// Whether `wanted` is the user's own request rather than the automatic
    /// policy's. The scan gate differs: only a clean scan (or no scanner)
    /// lets an archive extract by itself, while a user who asks after a scan
    /// without a verdict has made that decision. Never persisted, for the
    /// same reason as `wanted`.
    #[serde(skip)]
    pub by_user: bool,
    /// The settings ask for the archive to be deleted once extracted, and it
    /// has been: the deletion waits until nothing else needs it any more
    /// (`CoreState::settle_local_copies`, MP3 Phase L, IR-2). Persisted, so
    /// a restart in between neither loses it nor makes it happen early.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_pending: bool,
}

/// One logical archive, as the job store keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub format: ArchiveFormat,
    /// Every file on disk this archive is made of, in volume order.
    pub volumes: Vec<PathBuf>,
    pub stem: String,
    /// What it will write, once it has been read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub encrypted: bool,
    /// Where its contents went. Set only on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
    #[serde(default)]
    pub done: bool,
    /// Where the extraction was about to move what it wrote: a name that was
    /// free, saved just before the rename into the user's folder and cleared
    /// once the task is recorded done. A restart that finds it set and the
    /// name taken knows the rename happened (it is one step: all of it or
    /// none), so the task is done and is not extracted a second time beside
    /// the first (MP3 Phase L, IR-5). Not set for a merge into a folder that
    /// was already there, where a name says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placing: Option<PathBuf>,
}

impl TaskRecord {
    fn name(&self) -> String {
        self.volumes
            .first()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.stem.clone())
    }

    pub fn as_task(&self) -> ArchiveTask {
        ArchiveTask { format: self.format, volumes: self.volumes.clone(), stem: self.stem.clone() }
    }

    fn info(&self) -> ArchiveTaskInfo {
        ArchiveTaskInfo {
            name: self.name(),
            format: self.format.label().to_string(),
            volumes: self.volumes.len(),
            total_bytes: self.total_bytes,
            encrypted: self.encrypted,
            output: self.output.as_ref().map(|p| p.to_string_lossy().into_owned()),
            done: self.done,
        }
    }
}

impl ArchiveJob {
    /// What a finished download's files hold, or `None` for no archive.
    pub fn detect(files: &[PathBuf]) -> Option<Self> {
        let tasks: Vec<TaskRecord> = detect::group(files)
            .into_iter()
            .map(|t| TaskRecord {
                format: t.format,
                volumes: t.volumes,
                stem: t.stem,
                total_bytes: None,
                encrypted: false,
                output: None,
                done: false,
                placing: None,
            })
            .collect();
        (!tasks.is_empty()).then_some(Self {
            state: ExtractionState::Pending,
            tasks,
            current: 0,
            fault: None,
            engine_detail: None,
            permille: 0,
            wanted: false,
            by_user: false,
            delete_pending: false,
        })
    }

    /// Whether an extraction still needs the archive's volumes: one running,
    /// asked for and waiting its turn, waiting for its password, or ended
    /// mid-way (it can be run again).
    pub fn needs_volumes(&self) -> bool {
        self.state.is_active()
            || matches!(self.state, ExtractionState::WaitingForPassword | ExtractionState::Interrupted)
            || (self.wanted && self.state == ExtractionState::Pending)
    }

    /// Every file on disk the archive is made of.
    pub fn volumes(&self) -> impl Iterator<Item = &Path> {
        self.tasks.iter().flat_map(|t| t.volumes.iter().map(PathBuf::as_path))
    }

    /// How far the whole thing has got, weighted by what each task writes.
    ///
    /// Equal weight until a task has been read and knows its own size,
    /// because guessing would make the bar jump backwards the moment the
    /// real number arrived.
    pub fn permille(&self) -> u16 {
        if self.state == ExtractionState::Complete {
            return 1000;
        }
        let weights: Vec<u64> = self.tasks.iter().map(|t| t.total_bytes.unwrap_or(0).max(1)).collect();
        let total: u64 = weights.iter().sum();
        if total == 0 {
            return 0;
        }
        let done: u64 = self
            .tasks
            .iter()
            .zip(&weights)
            .enumerate()
            .map(|(i, (t, w))| {
                if t.done {
                    *w
                } else if i == self.current {
                    w * u64::from(self.permille) / 1000
                } else {
                    0
                }
            })
            .sum();
        ((done * 1000) / total).min(1000) as u16
    }

    pub fn summary(&self) -> ArchiveSummary {
        ArchiveSummary {
            state: state_dto(self.state),
            permille: self.permille(),
            tasks: self.tasks.len() as u32,
            current: (self.current + 1).min(self.tasks.len()) as u32,
        }
    }

    pub fn details(&self) -> ArchiveDetails {
        ArchiveDetails {
            state: state_dto(self.state),
            permille: self.permille(),
            tasks: self.tasks.iter().map(TaskRecord::info).collect(),
            current: self.current,
            output_dir: self
                .tasks
                .iter()
                .rev()
                .find_map(|t| t.output.as_ref())
                .map(|p| p.to_string_lossy().into_owned()),
            fault: self.fault.clone(),
            engine_detail: self.engine_detail.clone(),
        }
    }

    /// Whether the user asking for it to run is something VoltGet can do.
    pub fn can_start(&self) -> bool {
        state_dto(self.state).can_start() && self.tasks.iter().any(|t| !t.done)
    }

    /// The first task still to do.
    pub fn next_task(&self) -> Option<usize> {
        self.tasks.iter().position(|t| !t.done)
    }

    /// What a restart makes of a job that was mid-extraction.
    ///
    /// Not complete and not failed: nothing was moved into the user's folder,
    /// so the work is simply not done, and saying so is the only honest
    /// answer. It can be started again, and that is the user's call rather
    /// than something VoltGet does on its own — restarting an extraction
    /// unasked is how a crash loop becomes a disk full of half-written
    /// folders.
    /// A set that failed for a volume which has since arrived is not
    /// failed any more.
    ///
    /// Six parts of a RAR are six downloads and the one holding the archive
    /// need not be the last to finish — nor even the last to be *added*,
    /// which is the case `volumes_settled` cannot see, because a part that
    /// has no job yet is not a job it can wait for. So the set is allowed to
    /// try, and if the engine says a volume is missing, that verdict is
    /// revisited every time anything else finishes downloading. When the
    /// named file is there, this goes back to waiting its turn.
    ///
    /// `true` when something changed, so the caller knows to announce it.
    pub fn volume_arrived(&mut self) -> bool {
        if self.state != ExtractionState::Failed {
            return false;
        }
        let missing = match self.fault.as_ref() {
            Some(f) if f.code == ArchiveFaultCode::MissingVolume => match f.detail.as_deref() {
                Some(name) => name.to_string(),
                None => return false,
            },
            _ => return false,
        };
        let here = self
            .tasks
            .get(self.current)
            .and_then(|t| t.volumes.first())
            .and_then(|v| v.parent())
            .is_some_and(|dir| dir.join(&missing).is_file());
        if !here {
            return false;
        }
        self.state = ExtractionState::Pending;
        self.fault = None;
        self.engine_detail = None;
        self.wanted = true;
        true
    }

    ///
    /// A task that was moving what it wrote into the user's folder when the
    /// process ended (`TaskRecord::placing`) is done if that name now
    /// exists, and is recorded with it as its output; if it does not, the
    /// move did not happen and the task is simply not done. When that
    /// leaves nothing to do, the extraction is complete: `true`, and the
    /// caller makes the scan of what came out due. Nothing is deleted
    /// here, and the archive is not marked for deletion: a restart keeps
    /// what it is unsure about.
    pub fn recover(&mut self) -> bool {
        let was_active = self.state.is_active();
        // Ended by a crash (still active) or stopped by a shutdown, which
        // records it as interrupted: either may have moved its files.
        let cut_off = was_active || self.state == ExtractionState::Interrupted;
        let mut placed = false;
        for t in self.tasks.iter_mut() {
            if let Some(to) = t.placing.take() {
                if !t.done && std::fs::symlink_metadata(&to).is_ok() {
                    t.output = Some(to);
                    t.done = true;
                    placed = true;
                }
            }
        }
        let complete = placed && cut_off && self.next_task().is_none();
        if complete {
            self.state = ExtractionState::Complete;
            self.fault = None;
        } else if was_active {
            self.state = ExtractionState::Interrupted;
            self.fault = Some(ArchiveFault::new(ArchiveFaultCode::Interrupted));
        }
        self.permille = 0;
        self.wanted = false;
        complete
    }
}

pub fn state_dto(state: ExtractionState) -> ArchiveState {
    match state {
        ExtractionState::Pending => ArchiveState::Pending,
        ExtractionState::Inspecting => ArchiveState::Inspecting,
        ExtractionState::WaitingForPassword => ArchiveState::WaitingForPassword,
        ExtractionState::Extracting => ArchiveState::Extracting,
        ExtractionState::Cancelling => ArchiveState::Cancelling,
        ExtractionState::Complete => ArchiveState::Complete,
        ExtractionState::Failed => ArchiveState::Failed,
        ExtractionState::Cancelled => ArchiveState::Cancelled,
        ExtractionState::Interrupted => ArchiveState::Interrupted,
    }
}

/// An engine failure, as a code the UI can put in the user's language.
pub fn fault_of(e: &ArchiveError) -> ArchiveFault {
    use ArchiveFaultCode as C;
    let plain = |code: C| ArchiveFault::new(code);
    match e {
        ArchiveError::Unavailable => plain(C::Unavailable),
        ArchiveError::NotAnArchive => plain(C::NotAnArchive),
        ArchiveError::Corrupt => plain(C::Corrupt),
        ArchiveError::PasswordRequired => plain(C::PasswordRequired),
        ArchiveError::WrongPassword => plain(C::WrongPassword),
        ArchiveError::MissingVolume(name) => ArchiveFault { detail: Some(name.clone()), ..plain(C::MissingVolume) },
        ArchiveError::UnsafeEntry(why) => ArchiveFault { detail: Some(why.clone()), ..plain(C::UnsafeEntry) },
        ArchiveError::TooLarge { expands_to, limit } => {
            ArchiveFault { value: Some(*expands_to), limit: Some(*limit), ..plain(C::TooLarge) }
        }
        ArchiveError::TooManyEntries { found, limit } => {
            ArchiveFault { value: Some(*found as u64), limit: Some(*limit as u64), ..plain(C::TooManyEntries) }
        }
        ArchiveError::Suspicious { ratio } => ArchiveFault { value: Some(*ratio), ..plain(C::Suspicious) },
        ArchiveError::NotEnoughSpace { needed, free } => {
            ArchiveFault { value: Some(*needed), limit: Some(*free), ..plain(C::NotEnoughSpace) }
        }
        ArchiveError::AccessDenied => plain(C::AccessDenied),
        ArchiveError::OutputConflict => plain(C::OutputConflict),
        // A cancellation is not a fault and never reaches here as one; the
        // caller sets `Cancelled` and clears the fault.
        ArchiveError::Cancelled => plain(C::Unknown),
        ArchiveError::Engine(_) => plain(C::Unknown),
    }
}

pub fn conflict_of(c: ArchiveConflict) -> ConflictPolicy {
    match c {
        ArchiveConflict::Rename => ConflictPolicy::Rename,
        ArchiveConflict::Skip => ConflictPolicy::Skip,
        ArchiveConflict::Overwrite => ConflictPolicy::Overwrite,
    }
}

/// Everything one extraction needs.
pub struct Run {
    pub engine: Arc<dyn ArchiveEngine>,
    pub task: ArchiveTask,
    pub password: Option<String>,
    pub conflict: ConflictPolicy,
    pub limits: Limits,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("engine", &self.engine.id())
            .field("task", &self.task)
            // Never the password. See `voltget_archive::ExtractionRequest`.
            .field("password", &self.password.as_ref().map(|_| "<supplied>"))
            .field("conflict", &self.conflict)
            .finish()
    }
}

/// What one extraction produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub output: PathBuf,
    pub files: u64,
    pub bytes: u64,
    /// What the archive said it would write, which is also the task's weight
    /// in the overall progress.
    pub total_bytes: u64,
    pub encrypted: bool,
}

/// Read one archive, decide whether it may be extracted, extract it, check
/// what landed, and put it where it goes.
///
/// Nothing reaches the user's folder until every one of those has passed.
pub async fn run<F>(
    run: Run,
    cancel: Arc<AtomicBool>,
    on_inspected: impl Fn(u64, bool) + Send + Sync,
    on_progress: impl Fn(u16) + Send + Sync,
    on_placing: impl FnOnce(PathBuf) -> F + Send,
) -> Result<Done, ArchiveError>
where
    F: std::future::Future<Output = ()> + Send,
{
    let first = run.task.first().to_path_buf();
    let dir = first.parent().map(Path::to_path_buf).unwrap_or_default();

    let info = run.engine.inspect(&run.task, run.password.as_deref()).await?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ArchiveError::Cancelled);
    }
    // The entry list decides everything before a byte is written: what is
    // allowed to land, how much of it there is, and where it goes.
    safety::vet(&info)?;
    let total_bytes = info.total_bytes();
    let free = voltget_core::disk::free_space(&dir);
    run.limits.check(&run.task, &info, free)?;
    on_inspected(total_bytes, info.encrypted());

    // Everything is written here and moved afterwards. Beside the archive,
    // so the move is a rename on the same volume; dot-prefixed and named
    // after the archive, so it is recognisable if VoltGet is ever killed
    // between creating it and clearing it up — and it is: a staging folder
    // of this archive that no extraction in this process is writing is what
    // a killed one left, and it goes before this one makes its own. Chosen,
    // created and registered under one lock, so a second extraction of an
    // archive with the same name in the same folder never mistakes this
    // one's folder for an orphan.
    let (staging, _live) = {
        let mut live = live_staging();
        let reclaimed = reclaim_orphans(&dir, &run.task.stem, &live);
        if !reclaimed.is_empty() {
            tracing::info!(count = reclaimed.len(), "removed what an extraction that was ended mid-way had left beside its archive");
        }
        let staging = first_free(&dir.join(format!(".{}.vgextract", run.task.stem)), |p| p.exists());
        std::fs::create_dir_all(&staging).map_err(|e| ArchiveError::Engine(e.to_string()))?;
        live.insert(staging_key(&staging));
        (staging.clone(), Live(staging))
    };

    let outcome = run
        .engine
        .extract(
            ExtractionRequest {
                task: &run.task,
                destination: &staging,
                password: run.password.as_deref(),
                conflict: run.conflict,
                cancel: cancel.clone(),
                limits: run.limits,
            },
            &move |p: ExtractionProgress| on_progress(p.permille),
        )
        .await;

    let outcome = match outcome.and_then(|r| safety::verify_contained(&staging).map(|()| r)) {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
    };

    // What came out of a marked archive is marked the same way, as Windows
    // does: an executable inside a downloaded ZIP is as much from the
    // Internet as the ZIP. Before it leaves staging, so nothing unmarked is
    // ever in the user's folder. Best effort, like the mark itself. The walk
    // is the one finished downloads are marked with, not archive
    // detection's 12 levels and 50,000 entries: the archive's author chose
    // how deep and how many (audit run 3, F17). A tree past even that is
    // not placed at all.
    let (to_mark, stopped_short) = files_to_mark(&staging);
    if stopped_short && voltget_core::motw::read(run.task.first()).ok().flatten().is_some() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ArchiveError::UnsafeEntry("this archive holds more folders or files than VoltGet can mark as from the Internet".into()));
    }
    for file in to_mark {
        if let Err(e) = voltget_core::motw::copy(run.task.first(), &file) {
            tracing::debug!(error = %e, "an extracted file could not be given the archive's mark");
        }
    }

    // Where it goes is decided first and, for a move to a free name,
    // recorded before the move (`TaskRecord::placing`), so a process ended
    // in between is not taken for one that never moved anything.
    let placement = match plan_place(&staging, &dir, &run.task.stem, run.conflict) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    if let Placement::Rename { to, .. } = &placement {
        on_placing(to.clone()).await;
    }
    let output = match carry_out(placement, run.conflict) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    let _ = std::fs::remove_dir_all(&staging);

    // Deleting the archive afterwards, when the settings ask, is not done
    // here: it waits for the rest of the download's pipeline
    // (`CoreState::settle_local_copies`).
    Ok(Done { output, files: outcome.files, bytes: outcome.bytes, total_bytes, encrypted: info.encrypted() })
}

/// The staging folders an extraction in this process is writing, by
/// [`staging_key`]. A staging folder of the same archive that is not in here
/// was left by a process that was ended mid-extraction (a crash, a power
/// cut, Task Manager): nothing will ever finish it or clear it up, and it
/// sits in the user's folder — inside a torrent's own folder, where it also
/// changes what the malware scan's identity of that folder says.
static LIVE_STAGING: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn live_staging() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<String>> {
    // A panic elsewhere while holding it leaves a set that is still right.
    LIVE_STAGING.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Windows names ignore case, and a folder can be spelt with either slash.
fn staging_key(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").to_lowercase()
}

/// Takes a staging folder out of [`LIVE_STAGING`] however its extraction
/// ends: success, failure, cancellation, or the task being dropped.
struct Live(PathBuf);

impl Drop for Live {
    fn drop(&mut self) {
        live_staging().remove(&staging_key(&self.0));
    }
}

/// Whether `name` is a staging folder VoltGet's extraction of an archive
/// named `stem` makes: `.{stem}.vgextract`, or the numbered
/// `.{stem} (N).vgextract` it takes when that is taken. Nothing else — not
/// another archive's, and not a folder of the user's that merely ends the
/// same way.
pub fn is_staging_name(name: &str, stem: &str) -> bool {
    let (name, stem) = (name.to_lowercase(), stem.to_lowercase());
    let Some(rest) = name.strip_prefix('.').and_then(|r| r.strip_prefix(stem.as_str())) else {
        return false;
    };
    let Some(between) = rest.strip_suffix(".vgextract") else { return false };
    between.is_empty()
        || between
            .strip_prefix(" (")
            .and_then(|n| n.strip_suffix(')'))
            .is_some_and(|n| (1..=4).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Remove the staging folders of `stem` in `dir` that no extraction in this
/// process is writing. Only real folders with exactly that shape of name: a
/// link or junction is never followed or removed, whatever it is called.
/// Returns what was removed.
fn reclaim_orphans(dir: &Path, stem: &str, live: &std::collections::BTreeSet<String>) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        if !is_staging_name(&entry.file_name().to_string_lossy(), stem) {
            continue;
        }
        let path = entry.path();
        if live.contains(&staging_key(&path)) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed.push(path),
            Err(e) => tracing::debug!(error = %e, "an abandoned extraction folder could not be removed"),
        }
    }
    removed
}

/// Remove what extractions ended mid-way (VoltGet killed or the PC off)
/// left beside their archives, for every staging home in `homes` (see
/// [`staging_homes`]). Called once at start-up, before anything extracts,
/// so a staging folder nobody will come back to does not wait for that
/// archive's next extraction. Only folders with exact staging names go, and
/// never one an extraction in this process is writing.
pub fn reclaim_orphaned_staging(homes: &[(PathBuf, String)]) -> Vec<PathBuf> {
    let live = live_staging();
    homes.iter().flat_map(|(dir, stem)| reclaim_orphans(dir, stem, &live)).collect()
}

/// Where each of `archive`'s tasks would stage its extraction: the folder
/// and the archive's stem, for [`in_staging`].
pub fn staging_homes(archive: Option<&ArchiveJob>) -> Vec<(PathBuf, String)> {
    archive
        .map(|a| {
            a.tasks
                .iter()
                .filter_map(|t| t.volumes.first().and_then(|v| v.parent()).map(|d| (d.to_path_buf(), t.stem.clone())))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `file` is inside one of the staging folders `homes` describe —
/// one being written now, or one a killed extraction left.
pub fn in_staging(file: &Path, homes: &[(PathBuf, String)]) -> bool {
    homes.iter().any(|(dir, stem)| {
        file.strip_prefix(dir)
            .ok()
            .and_then(|rest| rest.components().next())
            .is_some_and(|first| rest_is_staging(first, stem))
    })
}

fn rest_is_staging(first: std::path::Component<'_>, stem: &str) -> bool {
    matches!(first, std::path::Component::Normal(n) if is_staging_name(&n.to_string_lossy(), stem))
}

/// Move what was extracted out of staging and into the user's folder.
///
/// See the table in the module docs. Returns where it ended up.
#[cfg(test)]
fn place(staging: &Path, dir: &Path, stem: &str, conflict: ConflictPolicy) -> Result<PathBuf, ArchiveError> {
    carry_out(plan_place(staging, dir, stem, conflict)?, conflict)
}

/// Where what was extracted goes, decided before anything moves.
enum Placement {
    /// One rename to a name that was free: all of it lands, or none.
    Rename { from: PathBuf, to: PathBuf },
    /// File by file onto something already there, as the conflict policy says.
    Merge { from: PathBuf, onto: PathBuf },
}

fn carry_out(placement: Placement, conflict: ConflictPolicy) -> Result<PathBuf, ArchiveError> {
    match placement {
        Placement::Rename { from, to } => {
            rename(&from, &to)?;
            Ok(to)
        }
        Placement::Merge { from, onto } => {
            merge(&from, &onto, conflict)?;
            Ok(onto)
        }
    }
}

fn plan_place(staging: &Path, dir: &Path, stem: &str, conflict: ConflictPolicy) -> Result<Placement, ArchiveError> {
    let entries: Vec<PathBuf> = std::fs::read_dir(staging)
        .map_err(|e| ArchiveError::Engine(e.to_string()))?
        .flatten()
        .map(|e| e.path())
        .collect();

    let (from, name) = match entries.as_slice() {
        // Nothing at all: an archive that listed entries and wrote none.
        [] => return Err(ArchiveError::Engine("the archive produced no files".into())),
        // One thing, a file or a folder: it belongs beside the archive under
        // its own name — a folder the archive carries is not nested inside
        // another named the same way.
        [only] => {
            let name = only.file_name().ok_or_else(|| ArchiveError::Engine("an extracted entry has no name".into()))?;
            (only.clone(), name.to_os_string())
        }
        // Several: they need a folder of their own, named after the archive.
        _ => (staging.to_path_buf(), std::ffi::OsString::from(stem)),
    };
    let wanted = dir.join(&name);
    if conflict == ConflictPolicy::Rename || std::fs::symlink_metadata(&wanted).is_err() {
        let to = first_free(&wanted, |p| p.exists());
        return Ok(Placement::Rename { from, to });
    }
    Ok(Placement::Merge { from, onto: wanted })
}

/// Move `from` onto `to`, which exists, file by file: Skip keeps what is
/// there, Overwrite replaces files. A file never replaces a folder (or the
/// other way round), and a link or junction at `to` is never written
/// through.
fn merge(from: &Path, to: &Path, conflict: ConflictPolicy) -> Result<(), ArchiveError> {
    let target = std::fs::symlink_metadata(to).map_err(|e| ArchiveError::Engine(e.to_string()))?;
    if target.file_type().is_symlink() || is_reparse_point(&target) {
        return match conflict {
            ConflictPolicy::Skip => Ok(()),
            _ => Err(ArchiveError::OutputConflict),
        };
    }
    match (from.is_dir(), target.is_dir()) {
        (false, false) => match conflict {
            ConflictPolicy::Skip => Ok(()),
            // A file over a file: replaced in one step.
            _ => rename(from, to),
        },
        (true, true) => {
            for entry in std::fs::read_dir(from).map_err(|e| ArchiveError::Engine(e.to_string()))?.flatten() {
                let dest = to.join(entry.file_name());
                if std::fs::symlink_metadata(&dest).is_err() {
                    rename(&entry.path(), &dest)?;
                } else {
                    merge(&entry.path(), &dest, conflict)?;
                }
            }
            Ok(())
        }
        // A file and a folder with the same name: neither replaces the other.
        _ => match conflict {
            ConflictPolicy::Skip => Ok(()),
            _ => Err(ArchiveError::OutputConflict),
        },
    }
}

fn rename(from: &Path, to: &Path) -> Result<(), ArchiveError> {
    std::fs::rename(from, to).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => ArchiveError::AccessDenied,
        std::io::ErrorKind::AlreadyExists => ArchiveError::OutputConflict,
        _ => ArchiveError::Engine(e.to_string()),
    })
}

/// A junction or other reparse point: never followed when merging.
#[cfg(windows)]
fn is_reparse_point(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_: &std::fs::Metadata) -> bool {
    false
}

/// The files a finished download left on disk.
///
/// Walks the destination rather than reconstructing each protocol's layout:
/// an HTTP download's destination is a file, a torrent's and a debrid
/// torrent's is the folder its files went into, and a walk is the same
/// answer for all three without any of them having to say so.
/// Where an archive's finished tasks were extracted to.
pub fn extraction_outputs(archive: Option<&ArchiveJob>) -> Vec<PathBuf> {
    archive.map(|a| a.tasks.iter().filter_map(|t| t.output.clone()).collect()).unwrap_or_default()
}

/// Whether `volume` can be one of the archive volumes of the download saved
/// at `destination`: that file itself, a file inside it when it is a folder
/// (a torrent's), or, when it is a file, a file beside it (the other parts
/// of a set, which `detect::siblings` finds next to the first). Both must be full paths with
/// no `.` or `..`. Anything else is not this download's to delete, whatever
/// a stored record says (SEC-01).
pub fn volume_belongs_to(destination: &Path, volume: &Path) -> bool {
    use std::path::Component;
    let plain = |p: &Path| p.is_absolute() && p.components().all(|c| matches!(c, Component::Prefix(_) | Component::RootDir | Component::Normal(_)));
    if !plain(destination) || !plain(volume) || volume.file_name().is_none() {
        return false;
    }
    // Beside it only when the download is a file: a folder's volumes are in it.
    volume.starts_with(destination) || (!destination.is_dir() && volume.parent().is_some() && volume.parent() == destination.parent())
}

pub fn completed_files(destination: &Path) -> Vec<PathBuf> {
    /// Deep enough for any real release, shallow enough that a pathological
    /// tree cannot make this walk forever.
    const MAX_DEPTH: usize = 12;
    const MAX_ENTRIES: usize = 50_000;
    walk_files(destination, MAX_DEPTH, MAX_ENTRIES).0
}

/// Every file a finished download made, for marking each as from the
/// Internet (SEC-09): as deep and as many as a torrent VoltGet accepts may
/// hold (`voltget_torrent` refuses more than 100 levels or 500,000 files),
/// not the shorter walk archive detection makes, so no file is left unmarked
/// for being deep or many. `true` with them when even this stopped short.
pub fn files_to_mark(destination: &Path) -> (Vec<PathBuf>, bool) {
    walk_files(destination, 128, 2_000_000)
}

fn walk_files(destination: &Path, max_depth: usize, max_entries: usize) -> (Vec<PathBuf>, bool) {
    if destination.is_file() {
        return (vec![destination.to_path_buf()], false);
    }
    let mut out = Vec::new();
    let mut seen = 0usize;
    let mut short = false;
    let mut stack = vec![(destination.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > max_entries {
                out.sort();
                return (out, true);
            }
            // `symlink_metadata`, so a reparse point in the download folder
            // is not followed out of it.
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if depth + 1 < max_depth {
                    stack.push((entry.path(), depth + 1));
                } else {
                    short = true;
                }
            } else {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    (out, short)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_archive::testing::TempDir;

    fn record(stem: &str, total: Option<u64>, done: bool) -> TaskRecord {
        TaskRecord {
            format: ArchiveFormat::Zip,
            volumes: vec![PathBuf::from(format!("{stem}.zip"))],
            stem: stem.into(),
            total_bytes: total,
            encrypted: false,
            output: None,
            done,
            placing: None,
        }
    }

    #[test]
    fn progress_is_weighted_by_what_each_archive_writes() {
        let mut job = ArchiveJob {
            state: ExtractionState::Extracting,
            tasks: vec![record("a", Some(100), true), record("b", Some(300), false)],
            current: 1,
            fault: None,
            engine_detail: None,
            permille: 0,
            wanted: false,
            by_user: false,
            delete_pending: false,
        };
        // The small one is done: a quarter of the work.
        assert_eq!(job.permille(), 250);
        job.permille = 500;
        assert_eq!(job.permille(), 625, "half of the big one is another 375");
        job.permille = 1000;
        assert_eq!(job.permille(), 1000);
    }

    #[test]
    fn sizes_that_are_not_known_yet_weigh_the_same() {
        let job = ArchiveJob {
            state: ExtractionState::Extracting,
            tasks: vec![record("a", None, true), record("b", None, false), record("c", None, false)],
            current: 1,
            fault: None,
            engine_detail: None,
            permille: 0,
            wanted: false,
            by_user: false,
            delete_pending: false,
        };
        assert_eq!(job.permille(), 333, "one of three, with nothing to weigh them by");
    }

    #[test]
    fn a_restart_counts_a_move_that_happened_and_only_that() {
        let dir = TempDir::new("placing");
        let landed = dir.join("Release");
        std::fs::create_dir_all(&landed).unwrap();
        let job = |state: ExtractionState, tasks: Vec<TaskRecord>| ArchiveJob {
            state,
            tasks,
            current: 0,
            fault: None,
            engine_detail: None,
            permille: 500,
            wanted: true,
            by_user: false,
            delete_pending: false,
        };
        let placing = |stem: &str, to: &Path| TaskRecord { placing: Some(to.to_path_buf()), ..record(stem, Some(10), false) };

        // Moved, then the process ended: done, with where it went.
        for state in [ExtractionState::Extracting, ExtractionState::Interrupted] {
            let mut j = job(state, vec![placing("a", &landed)]);
            assert!(j.recover(), "{state:?}");
            assert_eq!(j.state, ExtractionState::Complete);
            assert_eq!(j.tasks[0].output.as_deref(), Some(landed.as_path()));
            assert!(j.tasks[0].done && j.tasks[0].placing.is_none());
            assert!(!j.delete_pending, "nothing is marked for deletion by a restart");
        }

        // About to move, and it never did: not done, and can run again.
        let mut j = job(ExtractionState::Extracting, vec![placing("a", &dir.join("Release (1)"))]);
        assert!(!j.recover());
        assert_eq!(j.state, ExtractionState::Interrupted);
        assert!(!j.tasks[0].done && j.tasks[0].output.is_none() && j.tasks[0].placing.is_none());
        assert!(j.can_start());

        // The first of two moved: that one is done, the set is not.
        let mut j = job(ExtractionState::Extracting, vec![placing("a", &landed), record("b", Some(10), false)]);
        assert!(!j.recover());
        assert_eq!(j.state, ExtractionState::Interrupted);
        assert!(j.tasks[0].done && !j.tasks[1].done);
        assert_eq!(j.next_task(), Some(1));

        // A finished extraction is not touched.
        let mut j = job(ExtractionState::Complete, vec![TaskRecord { output: Some(landed.clone()), ..record("a", Some(10), true) }]);
        assert!(!j.recover());
        assert_eq!(j.state, ExtractionState::Complete);
    }

    #[test]
    fn a_restart_finds_an_interrupted_extraction_rather_than_a_finished_one() {
        for state in [ExtractionState::Inspecting, ExtractionState::Extracting, ExtractionState::Cancelling] {
            let mut job = ArchiveJob {
                state,
                tasks: vec![record("a", Some(10), false)],
                current: 0,
                fault: None,
                engine_detail: None,
                permille: 700,
                wanted: false,
                by_user: false,
                delete_pending: false,
            };
            job.recover();
            assert_eq!(job.state, ExtractionState::Interrupted);
            assert_eq!(job.fault.as_ref().map(|f| f.code), Some(ArchiveFaultCode::Interrupted));
            assert_eq!(job.permille, 0, "a percentage from a process that is gone is not a fact");
            assert!(job.can_start(), "and it can be run again");
        }
        // One that had already finished is left alone.
        let mut done = ArchiveJob {
            state: ExtractionState::Complete,
            tasks: vec![record("a", Some(10), true)],
            current: 0,
            fault: None,
            engine_detail: None,
            permille: 1000,
            wanted: false,
            by_user: false,
            delete_pending: false,
        };
        done.recover();
        assert_eq!(done.state, ExtractionState::Complete);
        assert!(!done.can_start());
    }

    #[test]
    fn what_lands_beside_the_archive_depends_on_what_the_archive_held() {
        let dir = TempDir::new("place");

        // One file: it goes beside the archive under its own name.
        let staging = dir.join(".one.vgextract");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("document.pdf"), b"x").unwrap();
        assert_eq!(place(&staging, &dir.0, "one", ConflictPolicy::Rename).unwrap(), dir.join("document.pdf"));

        // One folder: it keeps its own name rather than being nested.
        let staging = dir.join(".two.vgextract");
        std::fs::create_dir_all(staging.join("Release")).unwrap();
        std::fs::write(staging.join("Release").join("a.bin"), b"x").unwrap();
        assert_eq!(place(&staging, &dir.0, "Release", ConflictPolicy::Rename).unwrap(), dir.join("Release"));
        assert!(dir.join("Release").join("a.bin").is_file());

        // Several loose things: a folder named after the archive.
        let staging = dir.join(".three.vgextract");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("a.txt"), b"x").unwrap();
        std::fs::write(staging.join("b.txt"), b"y").unwrap();
        assert_eq!(place(&staging, &dir.0, "Loose", ConflictPolicy::Rename).unwrap(), dir.join("Loose"));
        assert!(dir.join("Loose").join("b.txt").is_file());
    }

    #[test]
    fn a_name_that_is_already_taken_is_numbered_rather_than_overwritten() {
        let dir = TempDir::new("conflict");
        std::fs::create_dir_all(dir.join("Release")).unwrap();
        std::fs::write(dir.join("Release").join("mine.txt"), b"the user's own").unwrap();

        let staging = dir.join(".x.vgextract");
        std::fs::create_dir_all(staging.join("Release")).unwrap();
        std::fs::write(staging.join("Release").join("theirs.txt"), b"from the archive").unwrap();

        assert_eq!(place(&staging, &dir.0, "x", ConflictPolicy::Rename).unwrap(), dir.join("Release (1)"));
        assert_eq!(
            std::fs::read(dir.join("Release").join("mine.txt")).unwrap(),
            b"the user's own",
            "nothing of the user's was touched"
        );
    }

    /// "If a file already exists" decides what happens to a name that is
    /// taken: Skip keeps the user's, Overwrite replaces files and merges
    /// folders. Neither lets a file replace a folder.
    #[test]
    fn skip_and_overwrite_do_what_they_say_where_a_name_is_taken() {
        let setup = |tag: &str| {
            let dir = TempDir::new(tag);
            std::fs::create_dir_all(dir.join("Release")).unwrap();
            std::fs::write(dir.join("Release").join("same.txt"), b"the user's").unwrap();
            std::fs::write(dir.join("Release").join("mine.txt"), b"only the user's").unwrap();
            std::fs::write(dir.join("notes.txt"), b"the user's notes").unwrap();
            let staging = dir.join(".x.vgextract");
            std::fs::create_dir_all(staging.join("Release")).unwrap();
            std::fs::write(staging.join("Release").join("same.txt"), b"the archive's").unwrap();
            std::fs::write(staging.join("Release").join("new.txt"), b"new").unwrap();
            (dir, staging)
        };

        let (dir, staging) = setup("skip");
        assert_eq!(place(&staging, &dir.0, "x", ConflictPolicy::Skip).unwrap(), dir.join("Release"));
        assert_eq!(std::fs::read(dir.join("Release").join("same.txt")).unwrap(), b"the user's", "Skip keeps what is there");
        assert_eq!(std::fs::read(dir.join("Release").join("new.txt")).unwrap(), b"new", "and adds what is new");
        assert!(dir.join("Release").join("mine.txt").is_file());
        assert!(!dir.join("Release (1)").exists());

        let (dir, staging) = setup("overwrite");
        assert_eq!(place(&staging, &dir.0, "x", ConflictPolicy::Overwrite).unwrap(), dir.join("Release"));
        assert_eq!(std::fs::read(dir.join("Release").join("same.txt")).unwrap(), b"the archive's", "Overwrite replaces");
        assert_eq!(std::fs::read(dir.join("Release").join("mine.txt")).unwrap(), b"only the user's", "and leaves the rest");
        assert!(dir.join("Release").join("new.txt").is_file());

        // A single file over a single file.
        let (dir, _) = setup("file");
        let staging = dir.join(".y.vgextract");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("notes.txt"), b"the archive's notes").unwrap();
        assert_eq!(place(&staging, &dir.0, "y", ConflictPolicy::Overwrite).unwrap(), dir.join("notes.txt"));
        assert_eq!(std::fs::read(dir.join("notes.txt")).unwrap(), b"the archive's notes");

        // A file never replaces a folder, whatever the setting says.
        let (dir, _) = setup("kind");
        let staging = dir.join(".z.vgextract");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("Release"), b"a file named like the folder").unwrap();
        assert!(matches!(place(&staging, &dir.0, "z", ConflictPolicy::Overwrite), Err(ArchiveError::OutputConflict)));
        assert!(dir.join("Release").join("mine.txt").is_file(), "the folder is untouched");
        assert!(place(&staging, &dir.0, "z", ConflictPolicy::Skip).is_ok());
        assert!(dir.join("Release").is_dir());
    }

    #[test]
    fn a_walk_finds_a_downloads_files_whatever_shape_it_is() {
        let dir = TempDir::new("walk");

        // An HTTP download: the destination is the file.
        let file = dir.join("Movie.zip");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(completed_files(&file), vec![file.clone()]);

        // A torrent: the destination is a folder, and the files are under it.
        let folder = dir.join("Season 1");
        std::fs::create_dir_all(folder.join("extras")).unwrap();
        std::fs::write(folder.join("Game.part1.rar"), b"x").unwrap();
        std::fs::write(folder.join("Game.part2.rar"), b"x").unwrap();
        std::fs::write(folder.join("extras").join("readme.txt"), b"x").unwrap();
        let found = completed_files(&folder);
        assert_eq!(found.len(), 3);
        assert!(found.contains(&folder.join("extras").join("readme.txt")));
    }

    /// SEC-09: marking reaches a file deeper than archive detection looks.
    #[test]
    fn a_deep_file_is_found_for_marking() {
        let dir = TempDir::new("deep");
        let mut deep = dir.join("Release");
        for n in 0..14 {
            deep = deep.join(format!("d{n}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("setup.exe"), b"MZ").unwrap();
        let root = dir.join("Release");
        assert!(completed_files(&root).is_empty(), "detection stops at 12 levels");
        let (files, short) = files_to_mark(&root);
        assert_eq!(files, vec![deep.join("setup.exe")]);
        assert!(!short);
        let (_, short) = walk_files(&root, 12, 1000);
        assert!(short, "a walk that stops short says so");
    }

    /// SEC-01: only a volume of the download's own is ever deleted.
    #[test]
    fn only_the_downloads_own_volumes_may_be_deleted() {
        let dir = TempDir::new("owned");
        // A file download: itself and the parts beside it.
        let file = dir.join("Game.part1.rar");
        std::fs::write(&file, b"x").unwrap();
        assert!(volume_belongs_to(&file, &file));
        assert!(volume_belongs_to(&file, &dir.join("Game.part2.rar")));
        // A torrent's folder: what is in it, at any depth, and nothing beside it.
        let folder = dir.join("Season 1");
        std::fs::create_dir_all(folder.join("extras")).unwrap();
        assert!(volume_belongs_to(&folder, &folder.join("extras").join("a.zip")));
        assert!(!volume_belongs_to(&folder, &dir.join("victim.txt")));
        // Anywhere else, or a path that climbs out, or not a full path.
        let other = dir.join("elsewhere").join("victim.txt");
        assert!(!volume_belongs_to(&file, &other));
        assert!(!volume_belongs_to(&folder, &folder.join("..").join("victim.txt")));
        assert!(!volume_belongs_to(&file, Path::new("victim.txt")));
        assert!(!volume_belongs_to(Path::new("Game.zip"), Path::new("Game.z01")));
    }

    #[test]
    fn a_torrents_multipart_archive_becomes_exactly_one_task() {
        let dir = TempDir::new("group");
        let folder = dir.join("Game");
        std::fs::create_dir_all(&folder).unwrap();
        // Real RAR signatures, so detection agrees with the names.
        for n in 1..=3 {
            std::fs::write(folder.join(format!("Game.part{n}.rar")), b"Rar!\x1a\x07\x01\x00rest").unwrap();
        }
        std::fs::write(folder.join("readme.txt"), b"nothing to see").unwrap();

        let job = ArchiveJob::detect(&completed_files(&folder)).expect("an archive was found");
        assert_eq!(job.tasks.len(), 1, "three parts, one task");
        assert_eq!(job.tasks[0].volumes.len(), 3);
        assert_eq!(job.tasks[0].stem, "Game");
        assert_eq!(job.state, ExtractionState::Pending);
    }

    #[test]
    fn a_download_with_no_archive_in_it_grows_no_facet() {
        let dir = TempDir::new("none");
        std::fs::write(dir.join("Movie.mkv"), b"not an archive").unwrap();
        std::fs::write(dir.join("poster.jpg"), b"\xff\xd8\xff\xe0 jpeg").unwrap();
        assert!(ArchiveJob::detect(&completed_files(&dir.0)).is_none());

        // A name that claims to be an archive and is not: still nothing.
        std::fs::write(dir.join("fake.zip"), b"just some text").unwrap();
        assert!(ArchiveJob::detect(&completed_files(&dir.0)).is_none());
    }

    #[test]
    fn only_this_archives_staging_folders_are_recognised() {
        assert!(is_staging_name(".Game.vgextract", "Game"));
        assert!(is_staging_name(".game (3).vgextract", "Game"), "Windows names ignore case");
        assert!(is_staging_name(".Game (12).VGEXTRACT", "Game"));
        assert!(is_staging_name(".مجلد.vgextract", "مجلد"));
        assert!(!is_staging_name("Game.vgextract", "Game"), "no leading dot: not one VoltGet made");
        assert!(!is_staging_name(".Gamer.vgextract", "Game"), "another archive's");
        assert!(!is_staging_name(".Game.vgextract.txt", "Game"));
        assert!(!is_staging_name(".Game (x).vgextract", "Game"));
        assert!(!is_staging_name(".Game ().vgextract", "Game"));
        assert!(!is_staging_name(".Game (12345).vgextract", "Game"));
        assert!(!is_staging_name(".Game  (1).vgextract", "Game"));
    }

    #[test]
    fn what_a_killed_extraction_left_is_reclaimed_and_nothing_else() {
        let dir = TempDir::new("orphans");
        for name in [".Game.vgextract", ".Game (1).vgextract", ".Game (2).vgextract", ".Other.vgextract", "Game.vgextract"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("partial.bin"), b"half").unwrap();
        }
        std::fs::write(dir.join(".Game (3).vgextract"), b"a file, not a folder").unwrap();
        // One of them is being written by an extraction in this process.
        let live: std::collections::BTreeSet<String> = [staging_key(&dir.join(".Game (2).vgextract"))].into();

        let mut removed = reclaim_orphans(&dir.0, "Game", &live);
        removed.sort();
        assert_eq!(removed, vec![dir.join(".Game (1).vgextract"), dir.join(".Game.vgextract")]);
        assert!(dir.join(".Game (2).vgextract").join("partial.bin").is_file(), "one being written now stays");
        assert!(dir.join(".Other.vgextract").join("partial.bin").is_file(), "another archive's stays");
        assert!(dir.join("Game.vgextract").join("partial.bin").is_file(), "the user's own folder stays");
        assert!(dir.join(".Game (3).vgextract").is_file(), "a file with that name is not a staging folder");
        assert!(reclaim_orphans(&dir.0, "Game", &live).is_empty(), "and a second pass finds nothing");
    }

    #[test]
    fn a_file_in_a_staging_folder_is_told_apart_from_the_downloads_own() {
        // In the system's own paths: a backslash separates folders on Windows only.
        let home = if cfg!(windows) { PathBuf::from(r"C:\dl\Game") } else { PathBuf::from("/dl/Game") };
        let at = |parts: &[&str]| parts.iter().fold(home.clone(), |p, c| p.join(c));
        let homes = vec![(home.clone(), "Game".to_string())];
        assert!(in_staging(&at(&[".Game.vgextract", "Release", "a.txt"]), &homes));
        assert!(in_staging(&at(&[".Game (1).vgextract", "a.txt"]), &homes));
        assert!(!in_staging(&at(&["Game.part1.rar"]), &homes));
        assert!(!in_staging(&at(&["extras", ".Game.vgextract", "a.txt"]), &homes), "only beside the archive");
        assert!(!in_staging(&at(&[".Other.vgextract", "a.txt"]), &homes));
        assert!(!in_staging(&at(&[".Game.vgextract", "a.txt"]), &[]));
    }

    /// VoltGet ended mid-extraction leaves `.Release.vgextract` beside the
    /// archive. The next extraction of that archive used to take
    /// `.Release (1).vgextract` and leave the old one there for good.
    #[tokio::test]
    async fn an_extraction_clears_what_a_killed_one_left_and_lands_as_usual() {
        let dir = TempDir::new("reclaim-run");
        let archive = dir.join("Release.zip");
        std::fs::write(&archive, voltget_archive::testing::zip(&[voltget_archive::testing::Item::file("a.txt", b"x")])).unwrap();
        let orphan = dir.join(".Release.vgextract");
        std::fs::create_dir_all(orphan.join("Release")).unwrap();
        std::fs::write(orphan.join("Release").join("half.bin"), b"from the killed run").unwrap();

        let run = Run {
            engine: Arc::new(voltget_archive::testing::FakeEngine::default()),
            task: ArchiveTask { format: ArchiveFormat::Zip, volumes: vec![archive.clone()], stem: "Release".into() },
            password: None,
            conflict: ConflictPolicy::Rename,
            limits: Limits::default(),
        };
        let done = super::run(run, Arc::new(AtomicBool::new(false)), |_, _| {}, |_| {}, |_| async {}).await.expect("it extracts");
        assert_eq!(done.output, dir.join("Release"), "the usual place, not a numbered one");
        assert!(!dir.join("Release").join("half.bin").exists(), "nothing of the killed run reached the user's folder");
        let left: Vec<String> = std::fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(left.is_empty(), "no staging folder of either run is left: {left:?}");
        assert!(archive.is_file(), "the archive itself stays");
        assert!(live_staging().iter().all(|k| !k.contains("reclaim-run")), "the finished run is no longer live");
    }

    /// Audit run 3, F17: every file an extraction of a marked archive places
    /// carries the archive's Mark-of-the-Web, however deep the archive's
    /// author put it. The walk that marked them was archive detection's (12
    /// levels), so a `setup.exe` 13 folders down reached the user's folder
    /// unmarked: no SmartScreen, no Protected View.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_deep_file_from_a_marked_archive_is_marked_too() {
        use voltget_archive::testing::{FakeEngine, Script};
        use voltget_archive::ArchiveEntry;
        let dir = TempDir::new("deep-motw");
        let archive = dir.join("Release.zip");
        std::fs::write(&archive, b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").unwrap();
        voltget_core::motw::mark(&archive, Some("https://files.example/Release.zip"), None).expect("NTFS temp folder takes a mark");
        let mut deep = String::from("Release");
        for n in 0..13 {
            deep.push_str(&format!("/d{n}"));
        }
        let names = ["Release/top.exe".to_string(), "Release/d0/d1/d2/d3/d4/d5/d6/d7/d8/d9/ok.exe".to_string(), format!("{deep}/setup.exe")];
        let script = Script {
            info: Ok(voltget_archive::ArchiveInfo {
                entries: names.iter().map(|n| ArchiveEntry { path: n.clone(), is_dir: false, is_link: false, size: 2, encrypted: false }).collect(),
                ..Default::default()
            }),
            writes: names.iter().map(|n| (n.clone(), b"MZ".to_vec())).collect(),
            ..Default::default()
        };
        let run = Run {
            engine: Arc::new(FakeEngine::new(script)),
            task: ArchiveTask { format: ArchiveFormat::Zip, volumes: vec![archive.clone()], stem: "Release".into() },
            password: None,
            conflict: ConflictPolicy::Rename,
            limits: Limits::default(),
        };
        let done = super::run(run, Arc::new(AtomicBool::new(false)), |_, _| {}, |_| {}, |_| async {}).await.expect("it extracts");
        let (placed, short) = files_to_mark(&done.output);
        assert!(!short);
        assert_eq!(placed.len(), 3, "{placed:?}");
        for f in placed {
            let mark = voltget_core::motw::read(&f).unwrap_or(None);
            assert!(mark.is_some(), "placed without the archive's mark: {}", f.display());
        }
    }

    #[test]
    fn nothing_that_can_print_a_run_can_print_its_password() {
        let run = Run {
            engine: Arc::new(voltget_archive::testing::FakeEngine::default()),
            task: ArchiveTask { format: ArchiveFormat::Zip, volumes: vec![PathBuf::from("a.zip")], stem: "a".into() },
            password: Some("hunter2".into()),
            conflict: ConflictPolicy::Rename,
            limits: Limits::default(),
        };
        assert!(!format!("{run:?}").contains("hunter2"));
    }
}
