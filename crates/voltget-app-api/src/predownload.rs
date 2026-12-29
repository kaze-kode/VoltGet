// SPDX-License-Identifier: AGPL-3.0-only
//! Downloading while the Add dialog is open (RC2 issue 12).
//!
//! With [`GlobalSettings::predownload`] on (off unless the user turns it on),
//! the Add dialog starts the real download at once: a job like any other,
//! run by the same engine at full speed, through the same connection
//! permits, routes, logins, Retry-After handling and integrity checks, into
//! the same private staging folder. Two things differ while the dialog is
//! open:
//!
//! * the job is **hidden**: it is not in the list, the snapshot, search,
//!   analytics or the job store, and its events reach no shell. Only the
//!   dialog asks about it ([`CoreState::predownload_status`]). Never being
//!   saved is also the crash clean-up: after a crash or a kill there is no
//!   record of it, and the start-up sweep removes the staged data no
//!   download owns (`staging::sweep_orphans`);
//! * its file never takes a name: the session waits at its
//!   [`PublishGate`] once the bytes are in and verified.
//!
//! Then exactly one of:
//!
//! * [`CoreState::commit_predownload`] (Download Now): the dialog's final
//!   choices (name, folder, category, queue) are applied, the job becomes a
//!   normal one, and the gate opens at its destination. The transfer goes on
//!   as it was, or a finished one is published at once. Nothing restarts.
//! * [`CoreState::discard_predownload`] (Cancel, Download Later, closing the
//!   dialog, the setting turned off): the session is stopped, its staged
//!   payload and resume state are deleted, and the record goes. Only this
//!   job's own staged data is ever deleted, never a file at its planned
//!   destination. What is left behind, if anything, is reported.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use voltget_core::session::PublishGate;

use crate::{ApiResult, CoreApiError, CoreEvent, CoreState, CreateDownloadRequest, DownloadError, DownloadId, DownloadState};

/// Add dialogs pre-downloading at once. A further dialog shows its file but
/// waits for Download Now, as with the setting off.
pub const MAX_PREDOWNLOADS: usize = 4;

/// Room asked for beyond the file's size before a pre-download starts, so
/// one never fills a volume to its last byte.
const ROOM_MARGIN: u64 = 64 * 1024 * 1024;

/// How long a stopped pre-download's session gets to end before it is aborted.
const STOP_WINDOW: Duration = Duration::from_secs(10);

/// What a hidden job carries while its dialog is open. Live only.
#[derive(Debug, Clone)]
pub(crate) struct PreDownload {
    pub(crate) gate: PublishGate,
    pub(crate) started: Instant,
    /// The dialog's request as it began the download, before rules: what
    /// Download Now's request is compared with, and what tells which
    /// placement the user changed since.
    pub(crate) asked: CreateDownloadRequest,
    /// A discard has claimed it: Download Now is refused from then on, and
    /// nothing starts it again.
    pub(crate) discarding: bool,
}

/// The ids of hidden jobs, for the event filter. A std mutex: it is read on
/// every event, never held across an await.
#[derive(Debug, Clone, Default)]
pub(crate) struct Hidden(Arc<std::sync::Mutex<HashSet<DownloadId>>>);

impl Hidden {
    pub(crate) fn insert(&self, id: DownloadId) {
        self.0.lock().unwrap().insert(id);
    }
    pub(crate) fn remove(&self, id: DownloadId) {
        self.0.lock().unwrap().remove(&id);
    }
    pub(crate) fn contains(&self, id: DownloadId) -> bool {
        self.0.lock().unwrap().contains(&id)
    }
    /// Whether `event` may reach the shells: anything not about a hidden job.
    pub(crate) fn allows(&self, event: &CoreEvent) -> bool {
        match event_id(event) {
            Some(id) => !self.contains(id),
            None => true,
        }
    }
}

fn event_id(event: &CoreEvent) -> Option<DownloadId> {
    match event {
        CoreEvent::DownloadCreated(s) => Some(s.id),
        CoreEvent::DownloadStateChanged { id, .. }
        | CoreEvent::DownloadCompleted { id, .. }
        | CoreEvent::DownloadFailed { id, .. }
        | CoreEvent::DownloadRemoved { id }
        | CoreEvent::MediaPhase { id, .. }
        | CoreEvent::TorrentCaptured { id, .. } => Some(*id),
        CoreEvent::DownloadProgress(p) => Some(p.id),
        _ => None,
    }
}

/// The session task's event sender: as a `broadcast::Sender`, minus the
/// events about hidden jobs.
#[derive(Debug, Clone)]
pub(crate) struct EventTap {
    tx: broadcast::Sender<CoreEvent>,
    hidden: Hidden,
}

impl EventTap {
    pub(crate) fn new(tx: broadcast::Sender<CoreEvent>, hidden: Hidden) -> Self {
        Self { tx, hidden }
    }
    pub(crate) fn send(&self, event: CoreEvent) -> Result<usize, broadcast::error::SendError<CoreEvent>> {
        if self.hidden.allows(&event) {
            self.tx.send(event)
        } else {
            Ok(0)
        }
    }
}

/// What the Add dialog shows about its pre-download.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreDownloadStatus {
    pub id: DownloadId,
    pub state: DownloadState,
    /// Bytes of the file written to the staging folder and kept: the file's
    /// own bytes, never counted twice, never including a discarded retry.
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    /// Every byte is in and verified; the file waits for Download Now.
    pub transfer_done: bool,
    /// Bytes read from the network so far, retries and discarded data
    /// included, when the engine has counted them.
    pub network_bytes: Option<u64>,
    pub elapsed_ms: u64,
    pub error: Option<DownloadError>,
}

/// What [`CoreState::discard_predownload`] removed, and anything it could not.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PreDownloadCleanup {
    /// The staged bytes it had written, now deleted.
    pub discarded_bytes: u64,
    /// The session had to be aborted: it did not stop within the window.
    pub aborted: bool,
    /// Staged paths of this job still there after the clean-up. Empty is
    /// success; anything here is also logged, and the next start's sweep
    /// removes it.
    pub left_behind: Vec<String>,
}

impl CoreState {
    /// Whether the user turned on downloading while Add Download is open.
    pub async fn predownload_enabled(&self) -> bool {
        self.inner.lock().await.settings.predownload
    }

    /// Turn downloading while Add Download is open on or off. Turning it off
    /// stops every pre-download now and deletes what they staged.
    pub async fn set_predownload(&self, on: bool) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            inner.settings.predownload = on;
            inner.settings.predownload_chosen = true;
        }
        let saved = self.changed().await;
        if !on {
            for (id, cleanup) in self.discard_all_predownloads().await {
                if !cleanup.left_behind.is_empty() {
                    tracing::warn!(%id, left = ?cleanup.left_behind, "a stopped pre-download left staged data; the next start removes it");
                }
            }
        }
        saved
    }

    /// A new install's default (round 93): on, unless the user has chosen
    /// either way. The shell calls this on its first launch only, so an
    /// update keeps whatever an earlier version stored, off included. True
    /// when it turned the setting on.
    pub async fn predownload_first_run_default(&self) -> ApiResult<bool> {
        {
            let mut inner = self.inner.lock().await;
            if inner.settings.predownload_chosen || inner.settings.predownload {
                return Ok(false);
            }
            inner.settings.predownload = true;
        }
        self.changed().await?;
        Ok(true)
    }

    /// Hidden jobs: the Add dialogs' pre-downloads.
    pub async fn predownloads(&self) -> Vec<DownloadId> {
        self.inner.lock().await.jobs.values().filter(|j| j.predownload.is_some()).map(|j| j.id).collect()
    }

    /// Start downloading `req` now, hidden, for an Add dialog (see the
    /// module notes). Refused, with the reason, when the setting is off, the
    /// download is not a plain file download, it waits for a confirmation, a
    /// quota holds it, its volume lacks room, or [`MAX_PREDOWNLOADS`] already
    /// run. A refusal changes nothing: the dialog simply waits for Download
    /// Now, as with the setting off.
    pub async fn begin_predownload(&self, mut req: CreateDownloadRequest) -> ApiResult<DownloadId> {
        if !self.predownload_enabled().await {
            return Err(CoreApiError::InvalidRequest("downloading while Add Download is open is turned off".into()));
        }
        if req.torrent.is_some() || req.media.is_some() || crate::metalink::is_metalink_url(&req.url) {
            return Err(CoreApiError::InvalidRequest("only a file download starts while Add Download is open".into()));
        }
        if req.hold.is_some() {
            return Err(CoreApiError::InvalidRequest("this download waits for a confirmation first".into()));
        }
        if req.idempotency_key.is_some() {
            // A key would make a later create with it find this hidden job.
            req.idempotency_key = None;
        }
        if self.predownloads().await.len() >= MAX_PREDOWNLOADS {
            return Err(CoreApiError::InvalidRequest(format!("{MAX_PREDOWNLOADS} downloads are already downloading in their Add windows")));
        }
        self.predownload_quota_allows(&req).await?;
        if let Some(size) = req.size_hint {
            let folder = if req.destination_dir.trim().is_empty() {
                self.default_dir(&self.inner.lock().await.settings)
            } else {
                PathBuf::from(req.destination_dir.trim())
            };
            crate::media_analysis::check_room(&folder, size.saturating_add(ROOM_MARGIN))?;
        }
        req.start_immediately = false;

        let id = {
            let _creating = self.create_lock.lock().await;
            let pre = PreDownload { gate: PublishGate::new(), started: Instant::now(), asked: req.clone(), discarding: false };
            match self.register_with(&req, None, Some(pre)).await? {
                crate::Registered::New(id, _) => id,
                crate::Registered::Existing(id) => return Err(CoreApiError::InvalidRequest(format!("download {id} already exists"))),
            }
        };
        // Only into a private staging folder: never beside the user's file,
        // where a crash would leave a visible partial no sweep removes.
        let destination = self.inner.lock().await.jobs.get(&id).map(|j| j.destination.clone());
        let staged = match destination {
            Some(d) => self.staging_for_start(id, &d).await.is_staged(),
            None => false,
        };
        if !staged {
            let _ = self.discard_predownload(id).await;
            return Err(CoreApiError::InvalidRequest("no private staging folder can be made on this volume".into()));
        }
        // Not saved, not announced. Reserve the start as the dispatcher would.
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.wanted = true;
                job.state = DownloadState::Probing;
            }
        }
        if let Err(e) = self.launch(id).await {
            let _ = self.discard_predownload(id).await;
            return Err(e);
        }
        tracing::info!(%id, "the Add dialog's download started before Download Now");
        Ok(id)
    }

    /// A pre-download as its dialog shows it. `None` for an id that is not a
    /// pre-download (any more).
    pub async fn predownload_status(&self, id: DownloadId) -> Option<PreDownloadStatus> {
        let inner = self.inner.lock().await;
        let job = inner.jobs.get(&id)?;
        let pre = job.predownload.as_ref()?;
        let running = inner.running.contains_key(&id);
        let transfer_done = running && job.total_bytes.is_some_and(|t| t > 0 && job.downloaded_bytes >= t);
        Some(PreDownloadStatus {
            id,
            state: job.state,
            downloaded_bytes: job.downloaded_bytes,
            total_bytes: job.total_bytes,
            speed_bps: if transfer_done { 0 } else { job.speed_bps },
            transfer_done,
            network_bytes: job.network_bytes,
            elapsed_ms: pre.started.elapsed().as_millis() as u64,
            error: job.error.clone(),
        })
    }

    /// Download Now for a dialog that pre-downloaded: `placed`'s name,
    /// folder, category, queue and priority are applied, the job becomes an
    /// ordinary download, and its file is published (now, if every byte is
    /// in) at the destination those give. Refused when `placed` is not the
    /// same download: another address or another login. The caller then
    /// discards the pre-download and creates the download as usual.
    pub async fn commit_predownload(&self, id: DownloadId, placed: CreateDownloadRequest) -> ApiResult<DownloadId> {
        // Its folder is asked about under the lock below: once here first,
        // in case its server is off (`far_disk`).
        self.warm_folder_of(&placed).await;
        let (gate, destination, summary, state, ended) = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(asked) = job.predownload.as_ref().filter(|p| !p.discarding).map(|p| p.asked.clone()) else {
                return Err(CoreApiError::InvalidRequest("that download is not waiting in an Add window".into()));
            };
            if !same_download(&asked, &placed) {
                return Err(CoreApiError::InvalidRequest("the Add window's download changed since it started".into()));
            }
            // The user's final placement, where it changed since the start
            // (what rules set for the rest stays). The category first: the
            // folder may follow it.
            let mut request = job.request.clone();
            let name = |r: &CreateDownloadRequest| r.file_name.clone().filter(|n| !n.trim().is_empty());
            if name(&placed) != name(&asked) {
                request.file_name = name(&placed);
            }
            if placed.destination_dir.trim() != asked.destination_dir.trim() {
                request.destination_dir = placed.destination_dir.trim().to_string();
            }
            if placed.category != asked.category {
                request.category = placed.category.clone().filter(|c| inner.categories.get(c).is_some());
            }
            if placed.queue != asked.queue {
                request.queue = placed.queue.filter(|q| inner.queues.get(*q).is_some());
            }
            if placed.priority != asked.priority {
                request.priority = placed.priority;
            }
            request.start_immediately = true;
            let category = match &request.category {
                Some(c) => c.clone(),
                None => job.category.clone(),
            };
            let current = job.destination.clone();
            let dir = self.folder_for_job(&inner, &request, &category);
            let name = match request.file_name.as_deref() {
                Some(n) => std::ffi::OsString::from(crate::sanitise_file_name(n)),
                None => current.file_name().map(|n| n.to_os_string()).unwrap_or_default(),
            };
            let wanted = dir.join(&name);
            let destination = if crate::path_key(&wanted) == crate::path_key(&current) {
                current
            } else {
                let others: Vec<String> = inner.jobs.values().filter(|j| j.id != id).map(|j| crate::path_key(&j.destination)).collect();
                voltget_core::naming::first_free(&wanted, |p| voltget_core::naming::path_in_use(p) || others.contains(&crate::path_key(p)))
            };
            let queue = request.queue.unwrap_or_default();
            let queue = inner.queues.add(id, queue);
            let ended = !inner.running.contains_key(&id);
            let job = inner.jobs.get_mut(&id).expect("looked up above");
            let pre = job.predownload.take().expect("checked above");
            // Its run began in the Add window, where no one saw it begin (its
            // events reached no one): the record's start is that run's, so
            // Elapsed and the queue wait read from it (review D2).
            // Waiting at the gate with every byte in was the user's time,
            // not the download's finishing (review D3).
            if let Some(run) = job.live_run.as_mut() {
                run.gate_opened(crate::unix_now_ms());
            }
            if job.started_at_unix.is_none() {
                let ran = job.state != DownloadState::Queued || job.downloaded_bytes > 0;
                job.started_at_unix = job
                    .live_run
                    .map(|r| r.started_unix_ms / 1000)
                    .or_else(|| ran.then(|| crate::unix_now().saturating_sub(pre.started.elapsed().as_secs())));
            }
            job.request = request;
            job.category = category;
            job.destination = destination.clone();
            job.queue = queue;
            // A retry waiting for its time (a backoff, a Retry-After, the
            // network) keeps its wait: the retry tick sets it going.
            let retry_waits = ended && job.state == DownloadState::Queued && job.waiting.is_some();
            if !retry_waits {
                job.wanted = true;
            }
            self.hidden.remove(id);
            (pre.gate, destination, job.summary(), job.state, ended && !retry_waits)
        };
        // Saved and announced as a new download, then let go.
        if let Err(e) = self.persist().await {
            tracing::warn!(%id, error = %e, "the downloaded-ahead download could not be saved; it goes on and is saved with the next change");
        }
        self.emit(CoreEvent::DownloadCreated(summary));
        self.emit(CoreEvent::DownloadStateChanged { id, state, reason: Some("downloaded ahead in the Add window".into()) });
        gate.open_to(destination);
        tracing::info!(%id, "Download Now: the Add dialog's download goes on as a normal one");
        // From here the download is the user's, committed: nothing below may
        // turn that into an error the dialog would answer by adding it again.
        if ended && matches!(state, DownloadState::Failed | DownloadState::Paused | DownloadState::Queued) {
            // It stopped (a failure, a lost network) before Download Now: it
            // resumes from what it staged, as any download does.
            if let Err(e) = self.start_download(id).await {
                tracing::warn!(%id, error = %e, "the downloaded-ahead download did not start again at once; it waits in its queue");
                self.dispatch().await;
            }
        } else {
            self.dispatch().await;
        }
        Ok(id)
    }

    /// Cancel, Download Later, or the dialog closed: stop the pre-download
    /// and delete everything it staged. Only for a hidden job: an ordinary
    /// download is never touched through here.
    pub async fn discard_predownload(&self, id: DownloadId) -> ApiResult<PreDownloadCleanup> {
        // Claimed under the lock that Download Now checks under: one of the
        // two wins, never both.
        let (destination, payload, discarded) = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            match job.predownload.as_mut() {
                Some(p) if !p.discarding => p.discarding = true,
                _ => return Err(CoreApiError::InvalidRequest("that download is not waiting in an Add window".into())),
            }
            job.wanted = false;
            (job.destination.clone(), job.staging.clone(), job.downloaded_bytes)
        };
        // The cancel path every download has: the session stops at once and
        // its own clean-up discards the partial data without a final sync.
        let _ = self.cancel(id).await;
        let deadline = Instant::now() + STOP_WINDOW;
        let mut aborted = false;
        while self.inner.lock().await.running.contains_key(&id) {
            if Instant::now() > deadline {
                if let Some(run) = self.inner.lock().await.running.remove(&id) {
                    tracing::warn!(%id, "aborting a pre-download that did not stop");
                    run.task.abort();
                    aborted = true;
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Again, whatever the session's clean-up did: idempotent, and only
        // this job's staged data, never a file at its destination.
        let payload = self.inner.lock().await.jobs.get(&id).and_then(|j| j.staging.clone()).or(payload);
        self.discard_partial(id).await;
        {
            let mut inner = self.inner.lock().await;
            // Still the hidden job this discard claimed.
            if inner.jobs.get(&id).is_some_and(|j| j.predownload.is_some()) {
                inner.queues.forget(id);
                inner.jobs.remove(&id);
            }
        }
        self.hidden.remove(id);
        let staged = crate::staging::of(&self.config.state_dir, id, payload.as_deref());
        let mut left_behind = Vec::new();
        let part = staged.part_path(&destination);
        if part.exists() {
            left_behind.push(part.display().to_string());
        }
        if let voltget_core::storage::Staging::Staged { meta, .. } = &staged {
            if meta.exists() {
                left_behind.push(meta.display().to_string());
            }
        }
        if !left_behind.is_empty() {
            tracing::warn!(%id, left = ?left_behind, "a discarded pre-download left staged data");
        } else {
            tracing::info!(%id, discarded, "the Add dialog's download was stopped and its staged data deleted");
        }
        Ok(PreDownloadCleanup { discarded_bytes: discarded, aborted, left_behind })
    }

    /// Every pre-download, discarded (the setting turned off).
    pub async fn discard_all_predownloads(&self) -> Vec<(DownloadId, PreDownloadCleanup)> {
        let mut out = Vec::new();
        for id in self.predownloads().await {
            if let Ok(c) = self.discard_predownload(id).await {
                out.push((id, c));
            }
        }
        out
    }

    /// A pre-download is held by a used-up quota as the dispatcher would
    /// hold the download: never a way around the user's limits.
    async fn predownload_quota_allows(&self, req: &CreateDownloadRequest) -> ApiResult<()> {
        let inner = self.inner.lock().await;
        let now = crate::unix_now() as i64;
        if inner.quotas.blocks_queue(req.queue.unwrap_or_default(), now, &chrono::Local).is_some() {
            return Err(CoreApiError::InvalidRequest("a data quota holds this download back".into()));
        }
        let listed = self.adapters.list();
        let spent = crate::quota::spent_adapters(&inner.quotas, &crate::quota::metered_names(&listed));
        if !spent.is_empty() {
            let pick = |spent: &std::collections::BTreeSet<String>| {
                crate::choose_adapters(listed.clone(), &inner.settings.default_interfaces, inner.settings.metered_networks, spent, &req.policy, false)
                    .adapters
                    .is_empty()
            };
            if pick(&spent) && !pick(&Default::default()) {
                return Err(CoreApiError::InvalidRequest("a data quota holds this download back".into()));
            }
        }
        Ok(())
    }
}

/// Whether the dialog's final request is the download that started: the
/// same address and the same credentials. Placement may differ.
fn same_download(started: &CreateDownloadRequest, placed: &CreateDownloadRequest) -> bool {
    let mut a = started.clone();
    let mut b = placed.clone();
    for r in [&mut a, &mut b] {
        r.url = r.url.trim().to_string();
        r.file_name = None;
        r.destination_dir = String::new();
        r.category = None;
        r.queue = None;
        r.priority = Default::default();
        r.start_immediately = false;
        r.size_hint = None;
        r.mime_hint = None;
        r.idempotency_key = None;
    }
    serde_json::to_value(&a).ok() == serde_json::to_value(&b).ok() && a.cookie == b.cookie
}
