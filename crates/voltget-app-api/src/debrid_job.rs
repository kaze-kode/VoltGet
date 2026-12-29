// SPDX-License-Identifier: AGPL-3.0-only
//! A debrid-assisted download, as one of the Core's jobs.
//!
//! Two shapes share this module, because they share everything that matters:
//!
//! * **A link.** The provider turns it into a direct URL and the Core's own
//!   engine downloads it. There is no loop and no state machine — the job is
//!   an ordinary HTTP download whose URL was worked out first — so that case
//!   lives in `spawn_session` and only its record is here.
//! * **A torrent.** The provider fetches the torrent on its own machines and
//!   then hands over ordinary HTTP links, one per chosen file. That does need
//!   a loop, and [`run`] is it.
//!
//! ```text
//!   magnet / .torrent ─► submit ─► (metadata) ─► choose files
//!                                                    │
//!         ┌──── the provider fetches it ◄────────────┘
//!         ▼
//!    links ─► VoltGet's engine, one file at a time ─► done
//! ```
//!
//! ## One torrent is one job
//!
//! A debrid torrent with forty files is one row, as a native torrent with
//! forty files is one row. Its files are fetched by the Core's own segmented
//! engine, in turn, into the folder the torrent names; its progress is the
//! bytes of the chosen files; it is complete when all of them are. VoltGet
//! has no parent-and-children model for downloads and this phase was not the
//! place to invent one — the queue, the scheduler, the speed limits and the
//! table all work in rows.
//!
//! ## What the provider is told, and when
//!
//! The remote task's id is reported the moment it exists, before anything is
//! polled, so a VoltGet that stops in the next second comes back to the task
//! it created rather than submitting a second one. Polling is bounded, slows
//! down as a task drags on, and stops the instant the job is paused.
//!
//! ## What is never done
//!
//! Nothing here deletes anything from the user's account. Cancelling a debrid
//! torrent stops VoltGet asking about it; the remote task stays, because it
//! is the user's and they may want it. See `docs/DEBRID.md`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use voltget_core::interfaces::NetInterface;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::Error as EngineError;
use voltget_debrid::{DebridError, DebridProvider as Provider, RemoteFailure, RemoteFile, RemotePhase, RemoteTorrent};

use crate::debrid::poll_interval;
use crate::dto::{
    FilePriority,
    DebridDetails, DebridNote, DebridPhase, DebridProvider, DebridSummary, TorrentFileEntry,
};

/// What the Core keeps about a debrid-assisted download.
///
/// Never the token, and never a generated link: both are secrets, and a
/// generated link is also perishable. Everything here can be written to the
/// job store and read back a week later without being wrong or dangerous.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebridJob {
    pub provider: DebridProvider,
    pub kind: DebridKind,
    #[serde(default)]
    pub phase: DebridPhase,
    /// The hoster a link belongs to, as the provider named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The provider's id for the remote task. Written before the first poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
    /// The provider already held it, so nothing had to be fetched remotely.
    #[serde(default)]
    pub cached: bool,
    /// The account really did the work. False on a record that exists only
    /// to say why it did not — which is still an ordinary download, and must
    /// go on behaving like one.
    #[serde(default)]
    pub used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<DebridNote>,
    /// The torrent's files, as last known — from the `.torrent` the user
    /// gave us, or from the provider once it has looked.
    #[serde(default)]
    pub files: Vec<TorrentFileEntry>,
    /// Live only: how far the provider has got with its own work.
    #[serde(skip)]
    pub remote_progress_permille: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebridKind {
    /// One hoster link, unrestricted and then downloaded.
    Link,
    /// A magnet or `.torrent`, fetched by the provider and then downloaded.
    Torrent,
}

impl DebridJob {
    pub fn link(provider: DebridProvider) -> Self {
        Self {
            provider,
            kind: DebridKind::Link,
            phase: DebridPhase::Resolving,
            host: None,
            remote_id: None,
            cached: false,
            used: false,
            note: None,
            files: Vec::new(),
            remote_progress_permille: None,
        }
    }

    pub fn torrent(provider: DebridProvider, files: Vec<TorrentFileEntry>) -> Self {
        Self { kind: DebridKind::Torrent, phase: DebridPhase::Submitting, files, used: true, ..Self::link(provider) }
    }

    /// Bytes of the files the user chose, when they are known.
    pub fn selected_bytes(&self) -> Option<u64> {
        let chosen: Vec<&TorrentFileEntry> = self.files.iter().filter(|f| f.selected).collect();
        (!chosen.is_empty()).then(|| chosen.iter().map(|f| f.length).sum())
    }

    /// Spread a cumulative byte count over the chosen files.
    ///
    /// Exact rather than estimated: the files are fetched one at a time, in
    /// this order, so the first `done` bytes are exactly the ones that
    /// arrived. Without it a finished torrent reports every file at zero,
    /// which is what Properties then shows.
    pub fn spread(&mut self, done: u64) {
        let mut left = done;
        for f in self.files.iter_mut() {
            if !f.selected {
                f.downloaded_bytes = 0;
                continue;
            }
            let got = left.min(f.length);
            f.downloaded_bytes = got;
            left -= got;
        }
    }

    pub fn summary(&self) -> DebridSummary {
        DebridSummary {
            provider: self.provider,
            phase: self.phase,
            remote_progress_permille: self.remote_progress_permille,
            cached: self.cached,
        }
    }

    pub fn details(&self) -> DebridDetails {
        DebridDetails {
            provider: self.provider,
            phase: self.phase,
            host: self.host.clone(),
            remote_id: self.remote_id.clone(),
            cached: self.cached,
            used: self.used,
            files: self.files.clone(),
            note: self.note,
        }
    }

    /// Whether the provider is doing the work at this moment.
    ///
    /// A job in one of these phases is running but is not downloading
    /// anything locally, so it does not hold a slot in its queue: three
    /// uncached torrents must not stop everything else in a queue of three.
    pub fn waiting_on_provider(&self) -> bool {
        self.used
            && matches!(
                self.phase,
                DebridPhase::Submitting | DebridPhase::FetchingMetadata | DebridPhase::PreparingRemotely
            )
    }
}

/// A file of the torrent that a run saved.
#[derive(Debug, Clone)]
pub(crate) struct Made {
    /// Where it was to go.
    pub planned: PathBuf,
    /// Where it is: a name beside `planned` when another file was there.
    pub at: PathBuf,
    /// Which file it is. `None`: nothing could say it.
    pub file: Option<voltget_core::resume::PublishedFile>,
}

/// What a debrid torrent job needs to run.
pub(crate) struct TorrentRun {
    pub provider: Arc<dyn Provider>,
    /// The magnet link, always: a `.torrent` is submitted as bytes but the
    /// job's source is still its link.
    pub magnet: String,
    /// The bytes of the `.torrent`, when the user gave us one.
    pub torrent_bytes: Option<Vec<u8>>,
    /// The remote task from an earlier run. Set means: do not submit again.
    pub remote_id: Option<String>,
    /// The torrent's info hash, lowercase hex: how a task whose submission
    /// went unanswered is found again rather than submitted twice.
    pub info_hash: Option<String>,
    /// How long the remote task may go without progress. See `CoreConfig`.
    pub stall: Duration,
    /// File indices the user chose, or `None` for all of them.
    pub chosen: Option<Vec<usize>>,
    /// The torrent's files as its own `.torrent` lists them, which is what
    /// `chosen` indexes. Empty for a magnet, whose files were never seen
    /// before the provider listed them.
    pub known: Vec<TorrentFileEntry>,
    /// The folder the chosen files go in.
    pub dir: PathBuf,
    pub session_cfg: SessionConfig,
    pub interfaces: Vec<Arc<NetInterface>>,
    /// Whether the provider's links may reach this computer: only when its
    /// API is itself here (a development or test provider), as for a single
    /// debrid link (audit run 3).
    pub links_here: voltget_core::net::context::LocalDestinations,
    /// Set by the run while stopping it loses nothing: its remote task is
    /// known, and no file that would start over is arriving.
    pub movable: Arc<AtomicBool>,
    /// The files earlier runs saved. Only one of these that is still there is
    /// not fetched again: a name and a length do not say whose a file is.
    pub had: Vec<Made>,
}

impl TorrentRun {
    /// Whether an earlier run saved the file that goes to `planned`, `length`
    /// bytes long, and it is still there.
    async fn has(&self, planned: &Path, length: u64) -> bool {
        let Some(Made { at, file: Some(file), .. }) = self.had.iter().find(|m| m.planned == planned).cloned() else { return false };
        tokio::task::spawn_blocking(move || std::fs::metadata(&at).is_ok_and(|m| m.len() == length) && file.is(&at)).await.unwrap_or(false)
    }
}

/// The file a run just saved at `at`, which was to go to `planned`.
async fn made(planned: &Path, at: PathBuf) -> Made {
    let path = at.clone();
    let file = tokio::task::spawn_blocking(move || voltget_core::resume::PublishedFile::of(&path)).await.ok().flatten();
    Made { planned: planned.to_path_buf(), at, file }
}

/// One reading of a running debrid torrent.
#[derive(Debug, Clone, Default)]
pub(crate) struct Progress {
    pub phase: DebridPhase,
    pub remote_progress_permille: Option<u16>,
    pub cached: bool,
    /// Bytes on disk for the chosen files, so far.
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
}

pub(crate) enum Outcome {
    Complete,
    /// Paused or cancelled. The remote task is left where it is.
    Stopped,
}

/// The whole of a debrid torrent, from submission to the last local byte.
/// Poll failures in a row that are waited out before the job fails.
const MAX_POLL_FAILURES: u32 = 5;

pub(crate) async fn run(
    run: TorrentRun,
    cancel: Arc<AtomicBool>,
    on_remote_id: impl Fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync + 'static,
    on_files: impl Fn(Vec<TorrentFileEntry>) + Send + Sync + 'static,
    on_made: impl Fn(Made) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync + 'static,
    on_progress: impl Fn(Progress) + Send + Sync + 'static,
) -> Result<Outcome, DebridError> {
    // Shared, because the engine session that downloads each file needs a
    // callback that outlives this stack frame.
    let on_progress: Arc<dyn Fn(Progress) + Send + Sync> = Arc::new(on_progress);
    // Whether the provider was ever seen fetching this. A torrent it already
    // held goes straight to ready, and that difference is the only honest way
    // to tell the user it was cached — the endpoint that used to answer the
    // question directly is gone.
    let fetched_remotely = Arc::new(AtomicBool::new(false));
    let stop = || cancel.load(Ordering::Relaxed);
    let report = |p: Progress| on_progress(p);

    // ── the remote task ───────────────────────────────────────────────────
    let id = match run.remote_id.clone() {
        Some(id) => id,
        None => {
            report(Progress { phase: DebridPhase::Submitting, ..Default::default() });
            // An earlier attempt may have made the task and lost the answer:
            // look before submitting, so trying again never makes two.
            let found = match &run.info_hash {
                Some(hash) => match stoppable(&cancel, run.provider.find_torrent(hash)).await {
                    Ok(Some(found)) => found,
                    Ok(None) => return Ok(Outcome::Stopped),
                    // Not knowing is a reason to wait, not to risk a second
                    // task. A provider that cannot list at all is submitted to.
                    Err(e) if e.retryable() => return Err(e),
                    Err(_) => None,
                },
                None => None,
            };
            let id = match found {
                Some(id) => id,
                None => {
                    let submitted = match &run.torrent_bytes {
                        Some(bytes) => stoppable(&cancel, run.provider.add_torrent_file(bytes)).await?,
                        None => stoppable(&cancel, run.provider.add_magnet(&run.magnet)).await?,
                    };
                    match submitted {
                        Some(id) => id,
                        // Stopped mid-submission: the task may exist, and the
                        // next start finds it by its hash.
                        None => return Ok(Outcome::Stopped),
                    }
                }
            };
            // Before anything else can fail: a task nobody knows about is a
            // task that gets submitted twice.
            on_remote_id(id.clone()).await;
            id
        }
    };
    if stop() {
        return Ok(Outcome::Stopped);
    }
    run.movable.store(true, Ordering::Relaxed);

    // ── metadata, then the choice of files ────────────────────────────────
    let mut remote = wait_for(
        &run,
        &id,
        &cancel,
        |t| !matches!(t.phase, RemotePhase::Submitting | RemotePhase::FetchingMetadata),
        DebridPhase::FetchingMetadata,
        &on_progress,
        &fetched_remotely,
    )
    .await?;
    let Some(mut remote_now) = remote.take() else { return Ok(Outcome::Stopped) };

    if remote_now.phase == RemotePhase::AwaitingFileSelection {
        let wanted = remote_positions(&run.known, run.chosen.as_deref(), &remote_now.files)?;
        let files = describe(&remote_now, &wanted);
        on_files(files.clone());
        let selected_remote_ids: Vec<String> = wanted.iter().map(|&i| remote_now.files[i].id.clone()).collect();
        if stoppable(&cancel, run.provider.select_files(&id, &selected_remote_ids)).await?.is_none() {
            return Ok(Outcome::Stopped);
        }
        remote_now = match ready(&run, &id, &cancel, &on_progress, &fetched_remotely).await? {
            Some(t) => t,
            None => return Ok(Outcome::Stopped),
        };
    } else if remote_now.phase != RemotePhase::Ready {
        remote_now = match ready(&run, &id, &cancel, &on_progress, &fetched_remotely).await? {
            Some(t) => t,
            None => return Ok(Outcome::Stopped),
        };
    }

    // Never seen fetching: the provider already had it.
    let cached = !fetched_remotely.load(Ordering::Relaxed);

    let wanted = remote_positions(&run.known, run.chosen.as_deref(), &remote_now.files)?;
    let files = describe(&remote_now, &wanted);
    on_files(files.clone());
    // In the provider's file order, as `wanted` is: the two line up.
    let chosen: Vec<TorrentFileEntry> = files.iter().filter(|f| f.selected).cloned().collect();
    let total: u64 = chosen.iter().map(|f| f.length).sum();
    let places = layout(&run.dir, &files, &chosen);

    // ── links, then the local download ────────────────────────────────────
    let links = links_for(&remote_now, &wanted)?;
    report(Progress {
        phase: DebridPhase::Resolving,
        cached,
        total_bytes: Some(total),
        ..Default::default()
    });

    let mut done: u64 = 0;
    for (n, file) in chosen.iter().enumerate() {
        if stop() {
            return Ok(Outcome::Stopped);
        }
        let Some(destination) = places.get(n).cloned().flatten() else {
            return Err(DebridError::Remote {
                message: "the provider named a file VoltGet will not write".into(),
            });
        };
        // Already here from an earlier run: nothing to ask the provider for.
        if run.has(&destination, file.length).await {
            // Left by a stop between the record and this.
            drop_receipt(&destination).await;
            done += file.length;
            report(Progress {
                phase: DebridPhase::Downloading,
                cached,
                downloaded_bytes: done,
                total_bytes: Some(total),
                ..Default::default()
            });
            continue;
        }
        let Some(link) = stoppable(&cancel, run.provider.unrestrict(&links[n])).await? else {
            return Ok(Outcome::Stopped);
        };
        // A link for something of another size is a link for something else:
        // writing it under this file's name would be wrong content, quietly.
        if link.size.is_some_and(|size| size != file.length) {
            return Err(DebridError::FileListMismatch);
        }
        let base = done;
        let moved = on_progress_for(&on_progress, cached, base, total);
        let key = resume_key(&run, &file.path);
        match fetch_one(&run, &link.url, &key, &destination, &cancel, moved).await {
            Ok((bytes, at)) => {
                done = base + bytes.max(file.length.min(bytes));
                on_made(made(&destination, at).await).await;
            }
            Err(LocalFailure::Cancelled) => return Ok(Outcome::Stopped),
            // A link the provider signed a while ago may have expired while
            // an earlier file was downloading. One fresh link, one retry;
            // beyond that the failure is real.
            Err(LocalFailure::Engine(e)) if expired(&e) => {
                let Some(again) = stoppable(&cancel, run.provider.unrestrict(&links[n])).await? else {
                    return Ok(Outcome::Stopped);
                };
                if again.size.is_some_and(|size| size != file.length) {
                    return Err(DebridError::FileListMismatch);
                }
                let moved = on_progress_for(&on_progress, cached, base, total);
                match fetch_one(&run, &again.url, &key, &destination, &cancel, moved).await {
                    Ok((bytes, at)) => {
                        done = base + bytes;
                        on_made(made(&destination, at).await).await;
                    }
                    Err(LocalFailure::Cancelled) => return Ok(Outcome::Stopped),
                    Err(LocalFailure::Engine(e)) => return Err(local_failed(&e)),
                }
            }
            Err(LocalFailure::Engine(e)) => return Err(local_failed(&e)),
        }
    }

    report(Progress {
        phase: DebridPhase::Complete,
        cached,
        downloaded_bytes: total,
        total_bytes: Some(total),
        ..Default::default()
    });
    Ok(Outcome::Complete)
}

/// A progress callback for one file, offset by what earlier files added up to.
fn on_progress_for(
    on_progress: &Arc<dyn Fn(Progress) + Send + Sync>,
    cached: bool,
    base: u64,
    total: u64,
) -> impl Fn(u64, u64) + Send + Sync + 'static {
    let on_progress = on_progress.clone();
    move |bytes, speed| {
        on_progress(Progress {
            phase: DebridPhase::Downloading,
            cached,
            downloaded_bytes: base + bytes,
            total_bytes: Some(total),
            speed_bps: speed,
            ..Default::default()
        })
    }
}

/// Wait until the provider holds every chosen file.
async fn ready(
    run: &TorrentRun,
    id: &str,
    cancel: &Arc<AtomicBool>,
    on_progress: &Arc<dyn Fn(Progress) + Send + Sync>,
    fetched_remotely: &Arc<AtomicBool>,
) -> Result<Option<RemoteTorrent>, DebridError> {
    wait_for(
        run,
        id,
        cancel,
        |t| t.phase == RemotePhase::Ready,
        DebridPhase::PreparingRemotely,
        on_progress,
        fetched_remotely,
    )
    .await
}

/// Poll the provider until `ready` is true, the job is stopped, or the task
/// fails. `None` means the job was stopped.
#[allow(clippy::too_many_arguments)]
async fn wait_for(
    run: &TorrentRun,
    id: &str,
    cancel: &Arc<AtomicBool>,
    ready: impl Fn(&RemoteTorrent) -> bool,
    phase: DebridPhase,
    on_progress: &Arc<dyn Fn(Progress) + Send + Sync>,
    fetched_remotely: &Arc<AtomicBool>,
) -> Result<Option<RemoteTorrent>, DebridError> {
    let mut polls = 0u32;
    let mut failures = 0u32;
    // The last reading that differed from the one before, and when it came.
    let mut last: Option<(RemotePhase, u16, u64)> = None;
    let mut moved_at = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let task = match stoppable(cancel, run.provider.torrent(id)).await {
            Ok(Some(task)) => {
                failures = 0;
                task
            }
            Ok(None) => return Ok(None),
            // A provider having a bad moment is not the end of a task that
            // can take hours: a few failures in a row are waited out. A task
            // the provider no longer has is not a bad moment.
            Err(e) if e.retryable() && e != DebridError::RemoteGone && failures < MAX_POLL_FAILURES => {
                failures += 1;
                polls += 1;
                if !nap(cancel, poll_interval(polls)).await {
                    return Ok(None);
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        if task.phase == RemotePhase::Failed {
            // The provider's own word goes to the log, never to the user.
            tracing::debug!(status = %task.raw_status, "the debrid provider gave up on a remote task");
            return Err(DebridError::RemoteFailed(task.failure.unwrap_or(RemoteFailure::Other)));
        }
        if matches!(task.phase, RemotePhase::QueuedRemotely | RemotePhase::DownloadingRemotely) {
            fetched_remotely.store(true, Ordering::Relaxed);
        }
        on_progress(Progress {
            phase: match task.phase {
                RemotePhase::Submitting | RemotePhase::FetchingMetadata => DebridPhase::FetchingMetadata,
                _ => phase,
            },
            remote_progress_permille: Some(task.progress_permille),
            total_bytes: (task.bytes > 0).then_some(task.bytes),
            ..Default::default()
        });
        if ready(&task) {
            return Ok(Some(task));
        }
        // A task that moves in any way — phase, progress, size — is alive.
        // One that has not moved for the whole allowance is not coming back.
        let reading = (task.phase, task.progress_permille, task.bytes);
        if last != Some(reading) {
            last = Some(reading);
            moved_at = Instant::now();
        } else if moved_at.elapsed() >= run.stall {
            return Err(DebridError::Stalled);
        }
        polls += 1;
        // Long enough that a provider's rate limit is never the reason a job
        // fails, and interruptible so a pause is not held up by it.
        if !nap(cancel, poll_interval(polls)).await {
            return Ok(None);
        }
    }
}

/// Sleep, waking to check the stop flag. False means the job was stopped.
async fn nap(cancel: &AtomicBool, mut left: Duration) -> bool {
    let slice = Duration::from_millis(200);
    while !left.is_zero() {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let step = left.min(slice);
        tokio::time::sleep(step).await;
        left -= step;
    }
    !cancel.load(Ordering::Relaxed)
}

/// Run a provider call, abandoning it the moment the job is stopped. `None`
/// means stopped.
///
/// A provider call can take a while — a slow answer, a retry after a busy
/// one — and a pause must not wait for it. Dropping a request in flight is
/// safe for every call made here: the only one that changes anything is a
/// submission, and the next start finds that by its hash.
async fn stoppable<T>(
    cancel: &AtomicBool,
    call: impl Future<Output = Result<T, DebridError>>,
) -> Result<Option<T>, DebridError> {
    tokio::pin!(call);
    loop {
        tokio::select! {
            result = &mut call => return result.map(Some),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
            }
        }
    }
}

/// The remote task's files, with the chosen ones (provider positions) marked.
fn describe(task: &RemoteTorrent, wanted: &[usize]) -> Vec<TorrentFileEntry> {
    task.files
        .iter()
        .enumerate()
        .map(|(index, f)| TorrentFileEntry {
            index,
            path: f.path.clone(),
            length: f.bytes,
            selected: wanted.contains(&index),
            priority: if wanted.contains(&index) { FilePriority::Normal } else { FilePriority::Skip },
            downloaded_bytes: 0,
            original_path: None,
        })
        .collect()
}

/// Where each chosen file is in the provider's list, in its order.
///
/// The user chose from the `.torrent`'s own list; the provider lists the
/// same files its own way, and may leave some out (padding files) or put
/// them in another order. So a file is matched by what it is, its path and
/// its size, never by its position. A chosen file the provider does not have
/// is a copy that does not match, and nothing is fetched rather than the
/// wrong thing.
///
/// A magnet has no `.torrent` list: its files were first seen in the
/// provider's own list, so a choice made against that list is taken by
/// position.
fn remote_positions(known: &[TorrentFileEntry], chosen: Option<&[usize]>, remote: &[RemoteFile]) -> Result<Vec<usize>, DebridError> {
    let mut wanted: Vec<usize> = match chosen {
        None => (0..remote.len()).collect(),
        Some(chosen) if known.is_empty() => chosen.iter().copied().filter(|i| *i < remote.len()).collect(),
        Some(chosen) => chosen
            .iter()
            .map(|i| {
                let want = known.iter().find(|f| f.index == *i).ok_or(DebridError::FileListMismatch)?;
                remote
                    .iter()
                    .position(|r| r.bytes == want.length && same_path(&r.path, &want.path))
                    .ok_or(DebridError::FileListMismatch)
            })
            .collect::<Result<_, _>>()?,
    };
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.is_empty() {
        return Err(DebridError::FileListMismatch);
    }
    Ok(wanted)
}

/// Whether two relative paths name the same file in a torrent, allowing for
/// one of them carrying the torrent's top folder and the other not.
fn same_path(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_matches('/'), b.trim_matches('/'));
    a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

/// The link for each chosen file, in the same order.
///
/// The provider hands out one link per file it is fetching, in the order of
/// its own file list, so a chosen file's link is found by its place among
/// the files the provider says it is fetching. A provider whose list does
/// not say which it is fetching is taken in order. Fewer links than files
/// (a provider that packed them into one archive) cannot be matched.
fn links_for(task: &RemoteTorrent, wanted: &[usize]) -> Result<Vec<String>, DebridError> {
    let fetching: Vec<usize> =
        task.files.iter().enumerate().filter(|(_, f)| f.selected).map(|(i, _)| i).collect();
    if fetching.is_empty() {
        return match task.links.get(..wanted.len()) {
            Some(links) => Ok(links.to_vec()),
            None => Err(DebridError::FileListMismatch),
        };
    }
    if task.links.len() < fetching.len() {
        return Err(DebridError::FileListMismatch);
    }
    wanted
        .iter()
        .map(|w| {
            fetching
                .iter()
                .position(|f| f == w)
                .and_then(|k| task.links.get(k).cloned())
                .ok_or(DebridError::FileListMismatch)
        })
        .collect()
}

enum LocalFailure {
    Cancelled,
    Engine(EngineError),
}

/// Download one file with the Core's own engine: ranges, resume,
/// verification and the product's speed limits, exactly as for any download.
/// What a file of a debrid torrent is known by across attempts: the torrent
/// and the file, never the link, which is signed afresh each time.
fn resume_key(run: &TorrentRun, path: &str) -> String {
    format!("debrid-torrent:{}:{path}", run.info_hash.as_deref().unwrap_or(&run.magnet))
}

async fn fetch_one(
    run: &TorrentRun,
    url: &str,
    key: &str,
    destination: &Path,
    cancel: &Arc<AtomicBool>,
    on_bytes: impl Fn(u64, u64) + Send + Sync + 'static,
) -> Result<(u64, PathBuf), LocalFailure> {
    if let Some(parent) = destination.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            return Err(LocalFailure::Engine(EngineError::Io(e)));
        }
    }
    let mut request = DownloadRequest::new(url, destination).map_err(LocalFailure::Engine)?;
    // The provider named the file and the caller checked the name; a signed
    // URL's own path must not be allowed to rename it.
    request.allow_origin_file_name = false;
    request.resume_key = Some(key.to_string());
    // Until the record says which file this is: a run after a stop in between
    // finds it by that and does not fetch it again (`drop_receipt`).
    request.keep_receipt = true;
    provider_link_policy(&mut request, run.links_here);
    let session = DownloadSession::prepare(request, run.session_cfg.clone(), run.interfaces.clone())
        .await
        .map_err(LocalFailure::Engine)?;
    run.movable.store(crate::resumes_with_its_bytes(session.range_support(), session.identity()), Ordering::Relaxed);
    let handle = session.handle();
    let watch = cancel.clone();
    let watcher = tokio::spawn(async move {
        while !watch.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        handle.cancel();
    });
    let result = session.run(move |snap| on_bytes(snap.committed_bytes, snap.aggregate_bps)).await;
    watcher.abort();
    run.movable.store(true, Ordering::Relaxed);
    match result {
        Ok(summary) => Ok((summary.total_bytes, summary.destination)),
        Err(EngineError::Cancelled) => Err(LocalFailure::Cancelled),
        Err(e) => Err(LocalFailure::Engine(e)),
    }
}

/// The record says which file was saved for `planned`: the resume state that
/// said so until now goes.
pub(crate) async fn drop_receipt(planned: &Path) {
    let store = voltget_core::resume::ResumeStore::for_destination(planned);
    if matches!(store.load().await, Ok(Some(m)) if m.published.is_some()) {
        if let Err(e) = store.clear().await {
            tracing::debug!(error = %e, "a saved file's resume state could not be removed yet");
        }
    }
}

/// A link the provider generated is its answer, as untrusted as a link on a
/// page, as on the single-link route: it reaches this computer only when
/// the provider's API is here (`links_here`), is never moved from HTTPS to
/// plain HTTP by a redirect, and is only ever followed again: no page is
/// read for it (audit run 3).
fn provider_link_policy(request: &mut DownloadRequest, links_here: voltget_core::net::context::LocalDestinations) {
    request.context.local_destinations = links_here;
    request.context.insecure_redirects = voltget_core::net::context::InsecureRedirects::Refuse;
    request.page_resolution = false;
}

/// Whether a failure reads like a link that has run out rather than a
/// download that went wrong. A generated link is short-lived by design.
fn expired(e: &EngineError) -> bool {
    matches!(e, EngineError::Status { status, .. } if matches!(status, 401 | 403 | 404 | 410))
}

fn local_failed(e: &EngineError) -> DebridError {
    DebridError::Temporary(voltget_debrid::redact(&e.to_string()))
}

/// Where each chosen file goes on disk.
///
/// The Core has already planned one path for this torrent, and numbered it
/// if something was there — `Season 1 (1)`, exactly as a file download gets
/// `report (1).pdf`. That planned path is the whole answer for a torrent of
/// one file, and the folder for a torrent of several. The provider's own
/// paths carry the torrent's top folder as their first component, so it is
/// dropped when every file shares it: the folder is already the one the
/// Core chose, and nesting it twice would be wrong.
///
/// A path the safety check refuses is `None`, and the caller stops. One bad
/// name means a torrent that is not what it claims to be, and taking the
/// rest of it is how a surprise gets written to disk.
pub(crate) fn layout(planned: &Path, all: &[TorrentFileEntry], chosen: &[TorrentFileEntry]) -> Vec<Option<PathBuf>> {
    if all.len() == 1 {
        return vec![Some(planned.to_path_buf())];
    }
    let root = common_root(all);
    chosen
        .iter()
        .map(|f| {
            let relative = match &root {
                Some(r) => f.path.strip_prefix(&format!("{r}/")).unwrap_or(&f.path),
                None => f.path.as_str(),
            };
            safe_destination(planned, relative)
        })
        .collect()
}

/// The first path component, when every file has the same one and it is not
/// the whole of any of them.
fn common_root(files: &[TorrentFileEntry]) -> Option<String> {
    let first = files.first()?.path.split_once('/')?.0.to_string();
    files
        .iter()
        .all(|f| f.path.split_once('/').map(|(head, _)| head) == Some(first.as_str()))
        .then_some(first)
}

/// Join a provider's path to the download folder, or refuse it.
///
/// A provider is authenticated, not trusted: the names inside a torrent are
/// still whatever whoever made the torrent wrote, and they arrive here having
/// been round-tripped through a third party. The same check a native torrent
/// gets applies, for the same reason.
pub(crate) fn safe_destination(dir: &Path, relative: &str) -> Option<PathBuf> {
    let components: Vec<String> = relative.split('/').map(str::to_string).collect();
    voltget_core::paths::check_relative_path(&components).ok()?;
    let mut out = dir.to_path_buf();
    for c in &components {
        out.push(c);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: usize, path: &str, length: u64, selected: bool) -> TorrentFileEntry {
        TorrentFileEntry { index, path: path.into(), length, selected, priority: if selected { FilePriority::Normal } else { FilePriority::Skip }, downloaded_bytes: 0, original_path: None }
    }

    #[test]
    fn a_path_that_would_escape_the_folder_is_refused() {
        let dir = Path::new("C:\\Downloads\\show");
        assert!(safe_destination(dir, "a/b.bin").is_some());
        assert!(safe_destination(dir, "../evil.exe").is_none());
        assert!(safe_destination(dir, "a/../../evil.exe").is_none());
        assert!(safe_destination(dir, "/etc/passwd").is_none(), "an absolute path is not a relative one");
        assert!(safe_destination(dir, "C:/Windows/system32/x.dll").is_none());
        assert!(safe_destination(dir, "CON").is_none(), "a Windows device name is not a file");
        assert!(safe_destination(dir, "a/NUL.txt").is_none());
        assert!(safe_destination(dir, "trailing ").is_none());
        assert!(safe_destination(dir, "a\u{202e}b.exe").is_none(), "a direction override is not a name");
        assert!(safe_destination(dir, "a\u{200b}b.bin").is_none(), "nor is a zero-width space");
        assert!(safe_destination(dir, "").is_none());

        // Only `/` splits a provider path, so a backslash stays inside a
        // component — where it is refused as a character rather than
        // obeyed as a separator. Both readings end in a refusal, which is
        // the point.
        for windows_style in [r"a\..\evil.exe", r"..\evil.exe", r"\\server\share\x", r"a\b.bin"] {
            assert!(safe_destination(dir, windows_style).is_none(), "{windows_style}");
        }
        assert!(safe_destination(dir, "a.txt:hidden").is_none(), "an alternate data stream is not a file");
    }

    #[test]
    fn one_file_goes_exactly_where_the_core_planned_it() {
        let planned = Path::new("C:\\Downloads\\payload (1).bin");
        let all = vec![entry(0, "payload.bin", 100, true)];
        let places = layout(planned, &all, &all);
        assert_eq!(places, vec![Some(planned.to_path_buf())], "the numbered name the Core chose wins");
    }

    #[test]
    fn several_files_go_inside_the_folder_the_core_planned() {
        let planned = Path::new("C:\\Downloads\\show (1)");
        let all = vec![entry(0, "show/a.bin", 100, true), entry(1, "show/b.bin", 200, true)];
        let places = layout(planned, &all, &all);
        assert_eq!(places[0], Some(planned.join("a.bin")), "the torrent's own folder is not nested twice");
        assert_eq!(places[1], Some(planned.join("b.bin")));
    }

    #[test]
    fn files_that_share_no_folder_keep_their_paths() {
        let planned = Path::new("C:\\Downloads\\mix");
        let all = vec![entry(0, "a/one.bin", 1, true), entry(1, "b/two.bin", 1, true)];
        let places = layout(planned, &all, &all);
        assert_eq!(places[0], Some(planned.join("a").join("one.bin")));
        assert_eq!(places[1], Some(planned.join("b").join("two.bin")));
    }

    #[test]
    fn one_hostile_name_refuses_the_place_rather_than_writing_elsewhere() {
        let planned = Path::new("C:\\Downloads\\show");
        let all = vec![entry(0, "show/a.bin", 1, true), entry(1, "show/../../evil.exe", 1, true)];
        let places = layout(planned, &all, &all);
        assert!(places[0].is_some());
        assert_eq!(places[1], None);
    }

    #[test]
    fn a_safe_path_lands_under_the_folder_it_was_given() {
        let dir = Path::new("C:\\Downloads\\show");
        let out = safe_destination(dir, "season 1/ep 1.mkv").unwrap();
        assert!(out.starts_with(dir), "{out:?}");
        assert!(out.ends_with("ep 1.mkv"), "{out:?}");
    }

    #[test]
    fn the_chosen_files_are_what_progress_is_measured_against() {
        let mut job = DebridJob::torrent(DebridProvider::RealDebrid, Vec::new());
        assert_eq!(job.selected_bytes(), None, "nothing is known yet");
        job.files = vec![entry(0, "a.bin", 100, true), entry(1, "b.bin", 900, false)];
        assert_eq!(job.selected_bytes(), Some(100), "the file nobody asked for does not count");
    }

    #[test]
    fn bytes_land_on_the_files_they_belong_to() {
        let mut job = DebridJob::torrent(DebridProvider::RealDebrid, Vec::new());
        job.files = vec![entry(0, "a.bin", 100, true), entry(1, "b.bin", 200, false), entry(2, "c.bin", 300, true)];

        job.spread(0);
        assert_eq!(job.files.iter().map(|f| f.downloaded_bytes).collect::<Vec<_>>(), [0, 0, 0]);

        // Part way through the first chosen file.
        job.spread(40);
        assert_eq!(job.files.iter().map(|f| f.downloaded_bytes).collect::<Vec<_>>(), [40, 0, 0]);

        // The first is done and the second chosen one is under way. The file
        // nobody asked for stays at zero however far along the job is.
        job.spread(250);
        assert_eq!(job.files.iter().map(|f| f.downloaded_bytes).collect::<Vec<_>>(), [100, 0, 150]);

        // Finished: every chosen file is full, and nothing overflows.
        job.spread(400);
        assert_eq!(job.files.iter().map(|f| f.downloaded_bytes).collect::<Vec<_>>(), [100, 0, 300]);
    }

    #[test]
    fn a_job_waiting_on_the_provider_is_not_downloading_anything_here() {
        let mut job = DebridJob::torrent(DebridProvider::RealDebrid, Vec::new());
        for phase in [DebridPhase::Submitting, DebridPhase::FetchingMetadata, DebridPhase::PreparingRemotely] {
            job.phase = phase;
            assert!(job.waiting_on_provider(), "{phase:?}");
        }
        for phase in [DebridPhase::Resolving, DebridPhase::Downloading, DebridPhase::Complete] {
            job.phase = phase;
            assert!(!job.waiting_on_provider(), "{phase:?}");
        }
    }

    fn remote(files: &[(&str, u64, bool)], links: &[&str]) -> RemoteTorrent {
        RemoteTorrent {
            id: "T1".into(),
            name: "show".into(),
            info_hash: "ab".repeat(20),
            bytes: files.iter().map(|f| f.1).sum(),
            phase: RemotePhase::AwaitingFileSelection,
            progress_permille: 0,
            files: files
                .iter()
                .enumerate()
                .map(|(i, (path, bytes, selected))| RemoteFile {
                    id: (i + 1).to_string(),
                    path: path.to_string(),
                    bytes: *bytes,
                    selected: *selected,
                })
                .collect(),
            links: links.iter().map(|l| l.to_string()).collect(),
            failure: None,
            raw_status: "waiting_files_selection".into(),
        }
    }

    fn known(files: &[(&str, u64)]) -> Vec<TorrentFileEntry> {
        files
            .iter()
            .enumerate()
            .map(|(index, (path, length))| TorrentFileEntry {
                index,
                path: path.to_string(),
                length: *length,
                selected: true,
                priority: FilePriority::Normal,
                downloaded_bytes: 0,
                original_path: None,
            })
            .collect()
    }

    #[test]
    fn a_users_choice_narrows_the_providers_list() {
        let task = remote(&[("show/a.bin", 100, false), ("show/b.bin", 200, false)], &[]);
        let all = remote_positions(&[], None, &task.files).unwrap();
        assert!(describe(&task, &all).iter().all(|f| f.selected), "no choice means every file");

        // A magnet: the choice was made against the provider's own list.
        let one = describe(&task, &remote_positions(&[], Some(&[1]), &task.files).unwrap());
        assert!(!one[0].selected);
        assert!(one[1].selected);
        assert_eq!(one[1].path, "show/b.bin");
    }

    #[test]
    fn a_chosen_file_is_matched_by_what_it_is_not_where_it_is() {
        // The .torrent lists a, pad, b; the provider drops the padding file
        // and lists b first, under the torrent's top folder.
        let torrent = known(&[("a.bin", 100), (".pad/0", 12), ("b.bin", 200)]);
        let task = remote(&[("show/b.bin", 200, false), ("show/a.bin", 100, false)], &[]);
        assert_eq!(remote_positions(&torrent, Some(&[0]), &task.files).unwrap(), vec![1], "a.bin is second at the provider");
        assert_eq!(remote_positions(&torrent, Some(&[2, 0]), &task.files).unwrap(), vec![0, 1]);
        // The padding file is not there: that copy does not match.
        assert_eq!(remote_positions(&torrent, Some(&[1]), &task.files), Err(DebridError::FileListMismatch));
        // Same name, other size: not the same file.
        let other = remote(&[("show/a.bin", 99, false)], &[]);
        assert_eq!(remote_positions(&torrent, Some(&[0]), &other.files), Err(DebridError::FileListMismatch));
    }

    #[test]
    fn each_file_gets_its_own_link() {
        // The provider fetches files 1 and 3 of three; links follow its order.
        let task = remote(&[("s/a", 1, true), ("s/b", 2, false), ("s/c", 3, true)], &["L-a", "L-c"]);
        assert_eq!(links_for(&task, &[2]).unwrap(), vec!["L-c".to_string()]);
        assert_eq!(links_for(&task, &[0, 2]).unwrap(), vec!["L-a".to_string(), "L-c".to_string()]);
        // A file the provider is not fetching has no link.
        assert_eq!(links_for(&task, &[1]), Err(DebridError::FileListMismatch));
        // Packed into one archive: fewer links than files cannot be matched.
        let packed = remote(&[("s/a", 1, true), ("s/c", 3, true)], &["L-archive"]);
        assert_eq!(links_for(&packed, &[0, 1]), Err(DebridError::FileListMismatch));
        // A provider that does not say what it fetches: in order.
        let silent = remote(&[("s/a", 1, false), ("s/c", 3, false)], &["L1", "L2"]);
        assert_eq!(links_for(&silent, &[0, 1]).unwrap(), vec!["L1".to_string(), "L2".to_string()]);
    }

    #[test]
    fn a_link_that_has_run_out_is_told_apart_from_a_download_that_failed() {
        assert!(expired(&EngineError::Status { status: 410, context: "host".into() }));
        assert!(expired(&EngineError::Status { status: 403, context: "host".into() }));
        assert!(!expired(&EngineError::Status { status: 500, context: "host".into() }));
        assert!(!expired(&EngineError::Io(std::io::Error::other("disk full"))));
    }

    #[test]
    fn a_job_record_carries_no_link_and_no_token() {
        let mut job = DebridJob::link(DebridProvider::RealDebrid);
        job.host = Some("hoster.example".into());
        job.remote_id = Some("T1".into());
        let json = serde_json::to_string(&job).unwrap();
        assert!(!json.contains("http"), "{json}");
        assert!(json.contains("hoster.example"));
        // And it reads back.
        let back: DebridJob = serde_json::from_str(&json).unwrap();
        assert_eq!(back.remote_id.as_deref(), Some("T1"));
        assert_eq!(back.kind, DebridKind::Link);
    }
}
