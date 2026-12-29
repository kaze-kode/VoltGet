// SPDX-License-Identifier: AGPL-3.0-only
//! Watched downloads: an address VoltGet looks at on a schedule and fetches
//! again when what it serves has changed. One address, one file — never a
//! crawl, never links followed.
//!
//! **Looking** is a probe (the same request a download starts with, with the
//! site's saved login and through the proxy), compared with what the file
//! VoltGet has was fetched from:
//!
//! 1. both have a strong ETag: changed exactly when it differs;
//! 2. else both have `Last-Modified`: changed when it (or the size, when
//!    both have one) differs;
//! 3. else both have a size: changed when it differs — and an equal size is
//!    reported as *unreliable*, because a file can change without changing
//!    length;
//! 4. else nothing can tell: reported, and nothing is fetched.
//!
//! A weak ETag is ignored: it may stay the same while the bytes change.
//!
//! **Fetching** is an ordinary download in the watch's queue — its retries,
//! schedule, quotas and scan all apply — linked to the watch. What happens to
//! the file it replaces is the watch's version policy, applied when it
//! finishes and — with scanning on — its scan has found it clean. Until
//! then nothing the watch has is replaced or deleted; a new version found
//! to be a threat, or whose scan gave no verdict, is not taken in and the
//! versions the watch has stay as they are (MED-D7):
//!
//! * **Replace**: the new version is downloaded beside the current one under
//!   a working name and then takes the current one's place in one step
//!   (`MoveFileExW` with `REPLACE_EXISTING`), so the file is never missing
//!   or half-written; only the file this watch fetched is replaced.
//! * **Keep both**: every version stays, the later ones named with the time
//!   they were fetched.
//! * **Keep the last N**: as keep both, then the oldest versions this watch
//!   fetched beyond N are deleted. Nothing else is ever deleted: only a
//!   path recorded as one of this watch's versions, inside its folder.
//!
//! Removing a fetched download from the list forgets the record only; the
//! watch keeps its versions. Removing the watch keeps every file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::queues::QueueId;
use crate::DownloadId;

/// Shortest time between two looks.
pub const MIN_EVERY_MINUTES: u32 = 5;
/// Longest: thirty days.
pub const MAX_EVERY_MINUTES: u32 = 30 * 24 * 60;
/// Watches kept at most.
pub const MAX_WATCHES: usize = 500;
/// Versions "keep the last N" may keep.
pub const MAX_KEEP: u8 = 50;

/// What happens to the file a new version replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "count")]
pub enum VersionPolicy {
    Replace,
    KeepBoth,
    /// Keep this many versions, 2 to [`MAX_KEEP`].
    KeepLast(u8),
}

/// A watch as the user submits it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchInput {
    pub url: String,
    /// Where versions go. `None`: the download folder.
    #[serde(default)]
    pub folder: Option<String>,
    /// The file's name. `None`: from the address.
    #[serde(default)]
    pub file_name: Option<String>,
    pub every_minutes: u32,
    pub policy: VersionPolicy,
    #[serde(default)]
    pub queue: Option<QueueId>,
    pub enabled: bool,
}

/// What the origin said about the file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    /// A strong ETag only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// The outcome of the last look.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "message")]
pub enum WatchResult {
    Unchanged,
    /// A new version was found and is being, or was, fetched.
    Changed,
    /// Only the size could be compared, and it was the same.
    Unreliable,
    /// The origin offers nothing to compare: no ETag, date or size.
    CannotTell,
    /// The look failed; it is tried again at the next interval.
    Failed(String),
}

/// One version this watch fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchVersion {
    pub path: String,
    pub fetched_at_unix: i64,
    pub size: u64,
    /// Which file it is, by its download's record: only that one is ever
    /// replaced or deleted. `None`: an earlier build fetched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<voltget_core::resume::PublishedFile>,
}

/// One watched address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    pub id: u32,
    pub url: String,
    pub folder: String,
    pub file_name: String,
    pub every_minutes: u32,
    pub policy: VersionPolicy,
    pub queue: QueueId,
    pub enabled: bool,
    pub created_at_unix: i64,
    #[serde(default)]
    pub last_check_unix: Option<i64>,
    pub next_check_unix: i64,
    #[serde(default)]
    pub last_result: Option<WatchResult>,
    /// When a change was last found.
    #[serde(default)]
    pub last_change_unix: Option<i64>,
    /// What the current version was fetched from.
    #[serde(default)]
    pub current: Option<Remote>,
    /// Oldest first; the last is the current version.
    #[serde(default)]
    pub versions: Vec<WatchVersion>,
    /// The download fetching a change, and what the origin said then.
    #[serde(default)]
    pub pending: Option<(DownloadId, Remote)>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WatchError {
    #[error("only web addresses (http or https) can be watched")]
    NotHttp,
    #[error("look at most every {MIN_EVERY_MINUTES} minutes, and at least every 30 days")]
    BadInterval,
    #[error("keep between 2 and {MAX_KEEP} versions")]
    BadKeep,
    #[error("VoltGet watches at most {MAX_WATCHES} addresses")]
    TooMany,
    #[error("that address is already watched into that folder")]
    Duplicate,
    #[error("there is no such watch")]
    Unknown,
    #[error("there is no such queue")]
    UnknownQueue,
}

/// Whether what the origin says now differs from what the current version
/// was fetched from. See the module docs for the order.
pub fn compare(before: Option<&Remote>, now: &Remote) -> WatchResult {
    let Some(before) = before else { return WatchResult::Changed };
    if let (Some(a), Some(b)) = (&before.etag, &now.etag) {
        return if a == b { WatchResult::Unchanged } else { WatchResult::Changed };
    }
    if let (Some(a), Some(b)) = (&before.last_modified, &now.last_modified) {
        let size_differs = matches!((before.size, now.size), (Some(x), Some(y)) if x != y);
        return if a != b || size_differs { WatchResult::Changed } else { WatchResult::Unchanged };
    }
    match (before.size, now.size) {
        (Some(a), Some(b)) if a != b => WatchResult::Changed,
        (Some(_), Some(_)) => WatchResult::Unreliable,
        _ => WatchResult::CannotTell,
    }
}

/// The name a new version is fetched under. Replace fetches beside the
/// current file under a working name; keep-both and keep-last give every
/// version after the first the time it was fetched.
pub fn version_name(file_name: &str, policy: VersionPolicy, first: bool, stamp: &str) -> String {
    let (stem, ext) = match file_name.rfind('.') {
        Some(i) if i > 0 => (&file_name[..i], &file_name[i..]),
        _ => (file_name, ""),
    };
    match policy {
        _ if first => file_name.to_string(),
        VersionPolicy::Replace => format!("{stem} (new version){ext}"),
        VersionPolicy::KeepBoth | VersionPolicy::KeepLast(_) => format!("{stem} ({stamp}){ext}"),
    }
}

/// Versions to delete so that `keep` remain: the oldest, and only paths
/// inside `folder`.
pub fn to_prune(versions: &[WatchVersion], keep: usize, folder: &Path) -> Vec<PathBuf> {
    let extra = versions.len().saturating_sub(keep);
    versions[..extra]
        .iter()
        .map(|v| PathBuf::from(&v.path))
        .filter(|p| p.parent().is_some_and(|parent| same_dir(parent, folder)))
        .collect()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    norm(a) == norm(b)
}

/// Every watch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchBook {
    watches: Vec<Watch>,
}

impl WatchBook {
    pub fn list(&self) -> &[Watch] {
        &self.watches
    }

    pub fn get(&self, id: u32) -> Option<&Watch> {
        self.watches.iter().find(|w| w.id == id)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Watch> {
        self.watches.iter_mut().find(|w| w.id == id)
    }

    fn check(input: &WatchInput, queue_exists: &impl Fn(QueueId) -> bool) -> Result<(), WatchError> {
        let lower = input.url.trim().to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err(WatchError::NotHttp);
        }
        if !(MIN_EVERY_MINUTES..=MAX_EVERY_MINUTES).contains(&input.every_minutes) {
            return Err(WatchError::BadInterval);
        }
        if let VersionPolicy::KeepLast(n) = input.policy {
            if !(2..=MAX_KEEP).contains(&n) {
                return Err(WatchError::BadKeep);
            }
        }
        if let Some(q) = input.queue {
            if !queue_exists(q) {
                return Err(WatchError::UnknownQueue);
            }
        }
        Ok(())
    }

    /// Add a watch whose folder and file name are already resolved and
    /// checked by the caller. It is looked at straight away.
    pub fn add(
        &mut self,
        input: &WatchInput,
        folder: String,
        file_name: String,
        now: i64,
        queue_exists: impl Fn(QueueId) -> bool,
    ) -> Result<u32, WatchError> {
        Self::check(input, &queue_exists)?;
        if self.watches.len() >= MAX_WATCHES {
            return Err(WatchError::TooMany);
        }
        if self.watches.iter().any(|w| w.url == input.url.trim() && same_dir(Path::new(&w.folder), Path::new(&folder)) && w.file_name.eq_ignore_ascii_case(&file_name)) {
            return Err(WatchError::Duplicate);
        }
        let id = self.watches.iter().map(|w| w.id).max().unwrap_or(0) + 1;
        self.watches.push(Watch {
            id,
            url: input.url.trim().to_string(),
            folder,
            file_name,
            every_minutes: input.every_minutes,
            policy: input.policy,
            queue: input.queue.unwrap_or_default(),
            enabled: input.enabled,
            created_at_unix: now,
            last_check_unix: None,
            next_check_unix: now,
            last_result: None,
            last_change_unix: None,
            current: None,
            versions: Vec::new(),
            pending: None,
        });
        Ok(id)
    }

    /// Change how often, how versions are kept, the queue, on or off. The
    /// address, folder and name stay: a different file is a different watch.
    pub fn update(&mut self, id: u32, input: &WatchInput, now: i64, queue_exists: impl Fn(QueueId) -> bool) -> Result<(), WatchError> {
        Self::check(input, &queue_exists)?;
        let w = self.get_mut(id).ok_or(WatchError::Unknown)?;
        w.every_minutes = input.every_minutes;
        w.policy = input.policy;
        w.queue = input.queue.unwrap_or(w.queue);
        if input.enabled && !w.enabled {
            w.next_check_unix = now;
        }
        w.enabled = input.enabled;
        Ok(())
    }

    /// Forget a watch. Its files stay.
    pub fn remove(&mut self, id: u32) -> Result<Watch, WatchError> {
        let i = self.watches.iter().position(|w| w.id == id).ok_or(WatchError::Unknown)?;
        Ok(self.watches.remove(i))
    }

    /// Watches to look at now: on, due, and not already fetching.
    pub fn due(&self, now: i64) -> Vec<u32> {
        self.watches.iter().filter(|w| w.enabled && w.pending.is_none() && w.next_check_unix <= now).map(|w| w.id).collect()
    }

    /// A queue was deleted: its watches move to the main queue.
    pub fn forget_queue(&mut self, queue: QueueId) {
        for w in self.watches.iter_mut().filter(|w| w.queue == queue) {
            w.queue = QueueId::MAIN;
        }
    }

    /// For a book read from disk: bounded, and every watch sane.
    pub fn repaired(mut self, queue_exists: impl Fn(QueueId) -> bool) -> Self {
        self.watches.truncate(MAX_WATCHES);
        for w in &mut self.watches {
            w.every_minutes = w.every_minutes.clamp(MIN_EVERY_MINUTES, MAX_EVERY_MINUTES);
            if !queue_exists(w.queue) {
                w.queue = QueueId::MAIN;
            }
            if let VersionPolicy::KeepLast(n) = w.policy {
                w.policy = VersionPolicy::KeepLast(n.clamp(2, MAX_KEEP));
            }
        }
        self.watches.retain(|w| {
            let l = w.url.to_ascii_lowercase();
            l.starts_with("http://") || l.starts_with("https://")
        });
        self
    }
}

/// Watches looked at at once, at most.
const CONCURRENT_CHECKS: usize = 4;

/// Taking a fetched version in, one at a time across the process: see
/// `finish_watch_version`. Process-wide rather than per
/// Core because it guards files, not a Core's state, and is held only for
/// the few renames and deletions one version needs.
static FINISHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn api_err(e: WatchError) -> crate::CoreApiError {
    crate::CoreApiError::InvalidRequest(e.to_string())
}

/// What the origin said, in the terms a watch compares.
fn remote_of(outcome: &voltget_core::probe::ProbeOutcome) -> Remote {
    use voltget_core::probe::{RangeSupport, Validator};
    let id = &outcome.identity;
    let (etag, last_modified) = match &id.validator {
        Validator::Strong(e) => (Some(e.clone()), None),
        Validator::LastModified(l) => (None, Some(l.clone())),
        Validator::Weak(_) | Validator::None => (None, None),
    };
    let size = (outcome.range_support != RangeSupport::UnknownLength && id.size > 0).then_some(id.size);
    Remote { etag, last_modified, size }
}

impl crate::CoreState {
    /// Every watch, with its versions and what its last look found.
    pub async fn watches(&self) -> Vec<Watch> {
        self.inner.lock().await.watches.list().to_vec()
    }

    /// Watch an address. It is looked at straight away, and a first version
    /// is fetched.
    pub async fn add_watch(&self, input: WatchInput) -> crate::ApiResult<u32> {
        let folder = match input.folder.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
            Some(f) => {
                if !Path::new(f).is_absolute() {
                    return Err(crate::CoreApiError::InvalidRequest("choose a folder by its full path".into()));
                }
                f.to_string()
            }
            None => {
                let settings = self.inner.lock().await.settings.clone();
                self.default_dir(&settings).to_string_lossy().into_owned()
            }
        };
        let raw_name = input.file_name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| voltget_core::naming::file_name_from_url(input.url.trim()));
        let file_name = voltget_core::naming::sanitise_file_name(&raw_name);
        let id = {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            let queues = &inner.queues;
            inner
                .watches
                .add(&input, folder, file_name, crate::unix_now() as i64, |q| queues.get(q).is_some())
                .map_err(api_err)?
        };
        self.changed().await?;
        self.watch_tick().await;
        Ok(id)
    }

    pub async fn update_watch(&self, id: u32, input: WatchInput) -> crate::ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            let queues = &inner.queues;
            inner.watches.update(id, &input, crate::unix_now() as i64, |q| queues.get(q).is_some()).map_err(api_err)?;
        }
        self.changed().await?;
        self.watch_tick().await;
        Ok(())
    }

    /// Stop watching. Every version it fetched stays, and so does any
    /// download it started.
    pub async fn remove_watch(&self, id: u32) -> crate::ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let gone = inner.watches.remove(id).map_err(api_err)?;
            for job in inner.jobs.values_mut().filter(|j| j.watch == Some(gone.id)) {
                job.watch = None;
            }
        }
        self.changed().await
    }

    /// Look now rather than at the next interval.
    pub async fn check_watch_now(&self, id: u32) -> crate::ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let w = inner.watches.get_mut(id).ok_or_else(|| api_err(WatchError::Unknown))?;
            if w.pending.is_some() {
                return Err(crate::CoreApiError::InvalidRequest("a new version is already being fetched".into()));
            }
            w.next_check_unix = crate::unix_now() as i64;
            w.enabled = true;
        }
        self.watch_tick().await;
        Ok(())
    }

    /// On the retry ticker: settle watches whose fetch ended without a
    /// version, and look at those that are due. Nothing is looked at while
    /// Windows reports no network; that is not a failure.
    pub(crate) async fn watch_tick(&self) {
        let now = crate::unix_now() as i64;
        let network = self.network_available();
        let (due, unfinished) = {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            // A fetch that ended without a version (removed, cancelled, failed
            // for good): the watch looks again at its next interval.
            let mut unfinished = Vec::new();
            let ended: Vec<(u32, String)> = inner
                .watches
                .list()
                .iter()
                .filter_map(|w| {
                    let (job_id, _) = w.pending.as_ref()?;
                    let why = match inner.jobs.get(job_id) {
                        None => "the download of the new version was removed".to_string(),
                        // No longer this watch's download: nothing would ever
                        // finish it as one.
                        Some(j) if j.watch != Some(w.id) => "the download of the new version is no longer this watch's".to_string(),
                        Some(j) if j.state == crate::DownloadState::Cancelled => "the download of the new version was cancelled".to_string(),
                        Some(j) if j.state == crate::DownloadState::Failed => {
                            j.error.as_ref().map(|e| e.message.clone()).unwrap_or_else(|| "the download of the new version failed".into())
                        }
                        // Downloaded, and its version not taken in yet. The
                        // moment between the two is normally the length of an
                        // `after_completion` call; when VoltGet was ended in
                        // that moment it is for ever, because nothing calls
                        // that again for a download that has completed — and
                        // a watch with a fetch pending is never looked at
                        // again either. Finishing is idempotent and one at a
                        // time (`FINISHING`), so doing it from here too is
                        // safe whichever of the two gets there first.
                        Some(j) if j.state == crate::DownloadState::Completed => {
                            unfinished.push(*job_id);
                            return None;
                        }
                        _ => return None,
                    };
                    Some((w.id, why))
                })
                .collect();
            for (wid, why) in ended {
                if let Some(w) = inner.watches.get_mut(wid) {
                    w.pending = None;
                    w.last_result = Some(WatchResult::Failed(why));
                    w.next_check_unix = now + i64::from(w.every_minutes) * 60;
                }
            }
            let due: Vec<u32> = if network {
                let room = CONCURRENT_CHECKS.saturating_sub(inner.watch_checking.len());
                let due: Vec<u32> = inner.watches.due(now).into_iter().filter(|id| !inner.watch_checking.contains(id)).take(room).collect();
                inner.watch_checking.extend(due.iter().copied());
                due
            } else {
                Vec::new()
            };
            (due, unfinished)
        };
        // Taking a version in needs no network.
        for job in unfinished {
            self.finish_watch_version(job, true).await;
        }
        let Some(me) = self.me.upgrade() else { return };
        for id in due {
            let core = me.clone();
            tokio::spawn(async move {
                core.check_watch(id).await;
                core.inner.lock().await.watch_checking.remove(&id);
            });
        }
    }

    async fn check_watch(&self, id: u32) {
        let Some(w) = self.inner.lock().await.watches.get(id).cloned() else { return };
        let mut req = crate::dto::CreateDownloadRequest::new(w.url.clone(), w.folder.clone());
        req.queue = Some(w.queue);
        let looked = async {
            let sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
            let mut ctx = crate::request_context(&req, self.site_login_for(&w.url).await, &sign_in)?;
            self.confine_to_typed_host(&mut ctx, &req).await;
            self.probe_with(&w.url, ctx).await
        }
        .await;
        let now = crate::unix_now() as i64;
        let remote = match looked {
            Ok(outcome) => remote_of(&outcome),
            Err(e) => {
                let why = voltget_core::redact::urls(&e.to_string());
                tracing::info!(watch = id, error = %why, "a watched address could not be looked at");
                if let Some(w) = self.inner.lock().await.watches.get_mut(id) {
                    w.last_check_unix = Some(now);
                    w.next_check_unix = now + i64::from(w.every_minutes) * 60;
                    w.last_result = Some(WatchResult::Failed(why));
                }
                let _ = self.persist().await;
                return;
            }
        };
        let verdict = compare(w.current.as_ref(), &remote);
        {
            let mut inner = self.inner.lock().await;
            let Some(w) = inner.watches.get_mut(id) else { return };
            w.last_check_unix = Some(now);
            w.next_check_unix = now + i64::from(w.every_minutes) * 60;
            w.last_result = Some(verdict.clone());
            if verdict == WatchResult::Changed {
                w.last_change_unix = Some(now);
            }
        }
        if verdict != WatchResult::Changed {
            let _ = self.persist().await;
            return;
        }
        let stamp = chrono::Local::now().format("%Y-%m-%d %H.%M").to_string();
        req.file_name = Some(version_name(&w.file_name, w.policy, w.versions.is_empty(), &stamp));
        req.start_immediately = true;
        match self.create_download(req).await {
            Ok(job) => {
                let mut inner = self.inner.lock().await;
                if let Some(j) = inner.jobs.get_mut(&job) {
                    j.watch = Some(id);
                }
                if let Some(w) = inner.watches.get_mut(id) {
                    w.pending = Some((job, remote));
                }
            }
            Err(e) => {
                if let Some(w) = self.inner.lock().await.watches.get_mut(id) {
                    w.last_result = Some(WatchResult::Failed(voltget_core::redact::urls(&e.to_string())));
                }
            }
        }
        let _ = self.persist().await;
        self.emit(crate::CoreEvent::ConfigurationChanged);
    }

    /// A watch's download finished: once its scan allows, the new version
    /// takes its place, as the watch's policy says, and versions beyond what
    /// it keeps are deleted.
    ///
    /// Nothing the watch already has is replaced or deleted before the new
    /// version's scan has settled clean (MED-D7). Until then the new version
    /// stays where it was fetched and the old ones stay as they are. A
    /// threat, a failed or stopped scan, or a file that changed after it,
    /// leaves them untouched for good: the watch says the new version did
    /// not pass and looks again at its next interval. With scanning off, or
    /// no scanner on the machine, it is taken in at once.
    ///
    /// Idempotent, and one at a time: the completion pipeline asks, so does
    /// the scan when it settles, and so does the watch tick for a version
    /// VoltGet was ended before taking in. Whoever arrives after it has been
    /// taken in finds nothing pending and returns — after the first has
    /// recorded where the file now is, so whatever it does next with the
    /// download's file finds it. A rename that had already happened when
    /// VoltGet was ended is recognised rather than reported as a failure.
    ///
    /// `may_queue`: whether a scan that should be under way and is not may
    /// be queued from here. Only the watch tick says yes; the pipeline
    /// queues its own scan after marking the file.
    pub(crate) async fn finish_watch_version(&self, id: DownloadId, may_queue: bool) {
        let _one_at_a_time = FINISHING.lock().await;
        let (plan, says) = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return };
            let Some(wid) = job.watch else { return };
            let Some(w) = inner.watches.get(wid) else { return };
            match &w.pending {
                Some((pending, remote)) if *pending == id => (
                    (
                        wid,
                        w.policy,
                        PathBuf::from(&w.folder),
                        w.versions.clone(),
                        job.destination.clone(),
                        remote.clone(),
                        job.archive.clone(),
                        job.scan.as_ref().and_then(|s| s.identity),
                        job.owned.iter().find(|o| o.index.is_none() && o.path.is_none()).map(|o| o.file.clone()),
                    ),
                    scan_says(job.scan.as_ref(), inner.settings.scan.enabled, job.post_pending),
                ),
                _ => return,
            }
        };
        let (wid, policy, folder, mut versions, fetched, remote, archive, scanned, file) = plan;
        let now = crate::unix_now() as i64;
        let clean = match says {
            ScanSays::Wait => return,
            ScanSays::Queue if may_queue => {
                drop(_one_at_a_time);
                self.queue_scan(id).await;
                return;
            }
            ScanSays::Queue => return,
            ScanSays::Refuse => {
                tracing::info!(watch = wid, "a new version did not pass its scan; the versions the watch has are kept");
                self.watch_version_not_taken(wid, now, "the new version did not pass the virus scan; the current version is kept").await;
                return;
            }
            ScanSays::Take { clean } => clean,
        };
        let fetched_there = tokio::fs::metadata(&fetched).await.is_ok();
        // Replace, ended between the rename and writing it down: the working
        // copy is gone and the file in its place is the one this download
        // made (a rename keeps it that).
        let replaced_already = match (policy, versions.last()) {
            (VersionPolicy::Replace, Some(current)) if !fetched_there && Path::new(&current.path) != fetched => {
                let (file, at) = (file.clone(), PathBuf::from(&current.path));
                tokio::task::spawn_blocking(move || file.is_some_and(|f| f.is(&at))).await.unwrap_or(false)
            }
            _ => false,
        };
        if !fetched_there && !replaced_already {
            // Nothing to take in: the file was moved or deleted. Said, and
            // the watch looks again at its next interval.
            self.watch_version_not_taken(wid, now, "the new version's file is no longer there").await;
            return;
        }
        // A clean verdict is about the file as it was scanned. One that no
        // longer describes the file is asked again before anything goes.
        if clean && fetched_there {
            let (p, a) = (fetched.clone(), archive.clone());
            let now_is = tokio::task::spawn_blocking(move || crate::scan_job::download_identity(&p, a.as_ref())).await.ok().flatten();
            if !crate::scan_job::same(scanned.as_ref(), now_is.as_ref()) {
                tracing::info!(watch = wid, "a new version changed after its scan; it is scanned again before it is taken in");
                drop(_one_at_a_time);
                let _ = self.rescan(id).await;
                return;
            }
        }
        let mut final_path = fetched.clone();
        let mut moved = false;
        let mut delete = Vec::new();
        let mut old_versions = Vec::new();
        let fetched_size = tokio::fs::metadata(&fetched).await.map(|m| m.len()).unwrap_or(0);
        match (policy, versions.last().cloned()) {
            (VersionPolicy::Replace, Some(current)) => {
                // One step, on the same volume: the file is never missing or
                // half-written. Only the file this watch fetched is replaced.
                let target = PathBuf::from(&current.path);
                // And only while it is shown to be that file: a person's own
                // copy saved over it is not the watch's to replace.
                let result = if replaced_already {
                    Ok(())
                } else if tokio::fs::symlink_metadata(&target).await.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                    // The old version was moved or deleted: its name is free.
                    let (f, t) = (fetched.clone(), target.clone());
                    tokio::task::spawn_blocking(move || voltget_core::partial::rename_no_replace(&f, &t)).await.unwrap_or_else(|e| Err(std::io::Error::other(e)))
                } else if !self.version_is_there(wid, id, &current).await {
                    Err(std::io::Error::other("the file there is not shown to be the version this watch fetched"))
                } else {
                    replace_when_free(&fetched, &target).await
                };
                match result {
                    Ok(()) => {
                        final_path = target;
                        moved = true;
                        versions.pop();
                    }
                    Err(e) => tracing::warn!(watch = wid, error = %e, "a new version could not replace the old one; both are kept"),
                }
                let size = tokio::fs::metadata(&final_path).await.map(|m| m.len()).unwrap_or(0);
                versions.push(WatchVersion { path: final_path.to_string_lossy().into_owned(), fetched_at_unix: now, size, file });
            }
            (VersionPolicy::KeepLast(n), _) => {
                versions.push(WatchVersion { path: fetched.to_string_lossy().into_owned(), fetched_at_unix: now, size: fetched_size, file });
                delete = to_prune(&versions, usize::from(n), &folder);
                let keep_from = versions.len().saturating_sub(usize::from(n));
                old_versions = versions.drain(..keep_from).collect();
            }
            _ => versions.push(WatchVersion { path: fetched.to_string_lossy().into_owned(), fetched_at_unix: now, size: fetched_size, file }),
        }
        let mut gone = Vec::new();
        for old in delete {
            match old_versions.iter().find(|v: &&WatchVersion| Path::new(&v.path) == old) {
                Some(v) if self.version_is_there(wid, id, v).await => gone.push(old),
                _ => tracing::info!(watch = wid, "an old version's file is not shown to be the one that was fetched; it is kept"),
            }
        }
        if !gone.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for p in gone {
                    match std::fs::remove_file(&p) {
                        Ok(()) => tracing::info!(file = %p.display(), "an old version was deleted, as its watch keeps"),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => tracing::warn!(file = %p.display(), error = %e, "an old version could not be deleted"),
                    }
                }
            })
            .await;
        }
        // Moved into the current version's place: what was recorded of the
        // file under its working name is recorded again under this one.
        // The scan's identity hashes the path, so the clean verdict is carried
        // over only for the same file — the same count, size and time — and
        // anything else is scanned again. An archive found under the working
        // name, not yet extracted, is looked for again where it is now.
        let (after, found) = if moved {
            let (p, a) = (final_path.clone(), archive.clone());
            tokio::task::spawn_blocking(move || {
                let after = crate::scan_job::download_identity(&p, a.as_ref());
                let found = a
                    .is_some()
                    .then(|| crate::archive_job::ArchiveJob::detect(&crate::archive_job::completed_files(&p)))
                    .flatten();
                (after, found)
            })
            .await
            .unwrap_or_default()
        } else {
            (None, None)
        };
        let mut scan_again = false;
        {
            let mut inner = self.inner.lock().await;
            let key = final_path.to_string_lossy().to_lowercase();
            for job in inner.jobs.values_mut() {
                if job.id == id {
                    job.destination = final_path.clone();
                    if moved {
                        if let Some(s) = job.scan.as_mut().filter(|s| s.state == crate::dto::ScanState::Clean) {
                            match (scanned, after) {
                                (Some(was), Some(now)) if (was.files, was.bytes, was.modified_ns) == (now.files, now.bytes, now.modified_ns) => {
                                    s.identity = Some(now);
                                }
                                _ => scan_again = true,
                            }
                        }
                        if let (Some(a), Some(mut fresh)) = (job.archive.as_mut(), found.clone()) {
                            if a.state == voltget_archive::ExtractionState::Pending && !a.tasks.iter().any(|t| t.done) {
                                fresh.wanted = a.wanted;
                                fresh.by_user = a.by_user;
                                *a = fresh;
                            }
                        }
                    }
                } else if job.watch == Some(wid) && job.destination.to_string_lossy().to_lowercase() == key {
                    // This file is now the newer version: not that record's.
                    job.superseded = true;
                }
            }
            if let Some(w) = inner.watches.get_mut(wid) {
                w.versions = versions;
                w.current = Some(remote);
                w.pending = None;
                w.last_result = Some(WatchResult::Changed);
            }
        }
        let _ = self.persist().await;
        if scan_again {
            drop(_one_at_a_time);
            let _ = self.rescan(id).await;
        }
    }

    /// Whether the file at `version`'s path is shown to be the one watch `wid`
    /// fetched: by the watch's own record of it or, for one an earlier build
    /// fetched, its download's. `not`: the download being taken in.
    async fn version_is_there(&self, wid: u32, not: DownloadId, version: &WatchVersion) -> bool {
        let path = PathBuf::from(&version.path);
        let key = crate::path_key(&path);
        let of = {
            let inner = self.inner.lock().await;
            inner.jobs.values().find(|j| j.id != not && j.watch == Some(wid) && !j.superseded && crate::path_key(&j.destination) == key).cloned()
        };
        let file = version.file.clone();
        tokio::task::spawn_blocking(move || match (file, of) {
            (Some(f), _) => f.is(&path),
            (None, Some(job)) => crate::owned::shown(&job, &path),
            (None, None) => false,
        })
        .await
        .unwrap_or(false)
    }

    /// A fetched version is not taken in: said, and the watch looks again at
    /// its next interval. Nothing on disk is touched.
    async fn watch_version_not_taken(&self, wid: u32, now: i64, why: &str) {
        if let Some(w) = self.inner.lock().await.watches.get_mut(wid) {
            w.pending = None;
            w.last_result = Some(WatchResult::Failed(why.into()));
            w.next_check_unix = now + i64::from(w.every_minutes) * 60;
        }
        let _ = self.persist().await;
    }
}

/// What a new version's scan says about taking it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanSays {
    /// No verdict yet: what the watch has stays as it is until there is one.
    Wait,
    /// Scanning is on and nothing is queued: queue it, then wait.
    Queue,
    /// A clean verdict (`clean`), or nothing to scan with: scanning off, or
    /// no scanner on the machine.
    Take { clean: bool },
    /// A threat, a scan without a verdict, or a file changed since: not
    /// taken in.
    Refuse,
}

/// `pipeline_pending`: the download's completion pipeline has not finished,
/// so its scan may not be queued yet.
fn scan_says(scan: Option<&crate::scan_job::ScanJob>, scanning: bool, pipeline_pending: bool) -> ScanSays {
    use crate::dto::ScanState as S;
    match scan.map(|s| s.state) {
        None if !scanning => ScanSays::Take { clean: false },
        None if pipeline_pending => ScanSays::Wait,
        None => ScanSays::Queue,
        Some(S::Queued | S::Scanning) => ScanSays::Wait,
        // Queued again on the next start while scanning is on.
        Some(S::Interrupted) if scanning => ScanSays::Wait,
        Some(S::Clean) => ScanSays::Take { clean: true },
        Some(S::Unavailable) => ScanSays::Take { clean: false },
        // Stopped because scanning was turned off: as if it had been off.
        Some(S::Cancelled | S::Interrupted) if !scanning => ScanSays::Take { clean: false },
        Some(S::Threat | S::Failed | S::Cancelled | S::Interrupted | S::Changed) => ScanSays::Refuse,
    }
}

/// How long a new version waits for the version it replaces to be let go.
/// A virus scan holds a file open for a moment, VoltGet's own of that very
/// version included, and Windows will not replace an open file. Past this,
/// both versions are kept and the log says so.
///
/// The new version is replaced in only once its own scan has settled, and
/// Microsoft Defender goes on holding a file it has just scanned on demand
/// for a while: well under a second as a rule, 4.6 s and over 15 s once
/// each in some fifty runs on this project's machine (MED-D7). A minute
/// covers that; waiting is held only by the one version being taken in.
const REPLACE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

/// Move `from` over `to` in one step, waiting while either is held open.
async fn replace_when_free(from: &Path, to: &Path) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + REPLACE_PATIENCE;
    let mut pause = std::time::Duration::from_millis(50);
    loop {
        let (f, t) = (from.to_path_buf(), to.to_path_buf());
        let err = match tokio::task::spawn_blocking(move || std::fs::rename(&f, &t)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => e,
            Err(e) => return Err(std::io::Error::other(e)),
        };
        // Access denied, or a sharing or lock violation: open elsewhere.
        let held = err.kind() == std::io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(32 | 33));
        if !held || std::time::Instant::now() + pause > deadline {
            return Err(err);
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(std::time::Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(etag: Option<&str>, lm: Option<&str>, size: Option<u64>) -> Remote {
        Remote { etag: etag.map(str::to_string), last_modified: lm.map(str::to_string), size }
    }

    #[test]
    fn a_strong_etag_decides_then_the_date_then_the_size() {
        assert_eq!(compare(None, &r(None, None, None)), WatchResult::Changed, "nothing fetched yet");
        let before = r(Some("\"a\""), Some("Mon, 01 Jan 2026 00:00:00 GMT"), Some(10));
        assert_eq!(compare(Some(&before), &r(Some("\"a\""), Some("Tue, 02 Jan 2026 00:00:00 GMT"), Some(11))), WatchResult::Unchanged, "the ETag wins");
        assert_eq!(compare(Some(&before), &r(Some("\"b\""), None, Some(10))), WatchResult::Changed);
        let dated = r(None, Some("Mon, 01 Jan 2026 00:00:00 GMT"), Some(10));
        assert_eq!(compare(Some(&dated), &dated.clone()), WatchResult::Unchanged);
        assert_eq!(compare(Some(&dated), &r(None, Some("Tue, 02 Jan 2026 00:00:00 GMT"), Some(10))), WatchResult::Changed);
        assert_eq!(compare(Some(&dated), &r(None, Some("Mon, 01 Jan 2026 00:00:00 GMT"), Some(12))), WatchResult::Changed, "same date, new size");
        let sized = r(None, None, Some(10));
        assert_eq!(compare(Some(&sized), &r(None, None, Some(11))), WatchResult::Changed);
        assert_eq!(compare(Some(&sized), &sized.clone()), WatchResult::Unreliable, "the same size proves nothing");
        assert_eq!(compare(Some(&r(None, None, None)), &r(None, None, None)), WatchResult::CannotTell);
    }

    #[test]
    fn versions_are_named_and_only_this_watchs_oldest_are_pruned() {
        assert_eq!(version_name("report.pdf", VersionPolicy::KeepBoth, true, "2026-09-25 14.30"), "report.pdf");
        assert_eq!(version_name("report.pdf", VersionPolicy::KeepBoth, false, "2026-09-25 14.30"), "report (2026-09-25 14.30).pdf");
        assert_eq!(version_name("report.pdf", VersionPolicy::Replace, false, "x"), "report (new version).pdf");
        assert_eq!(version_name("README", VersionPolicy::KeepLast(3), false, "t"), "README (t)");
        // In the system's own paths: a backslash separates folders on Windows only.
        let (folder, elsewhere) = if cfg!(windows) { (Path::new(r"C:\Downloads\watch"), Path::new(r"C:\Elsewhere")) } else { (Path::new("/Downloads/watch"), Path::new("/Elsewhere")) };
        let v = |p: PathBuf| WatchVersion { path: p.to_string_lossy().into_owned(), fetched_at_unix: 0, size: 1, file: None };
        let versions = vec![v(folder.join("a.bin")), v(elsewhere.join("b.bin")), v(folder.join("c.bin")), v(folder.join("d.bin"))];
        assert_eq!(to_prune(&versions, 2, folder), vec![folder.join("a.bin")], "a path outside the folder is never deleted");
        assert!(to_prune(&versions, 4, folder).is_empty());
    }

    #[test]
    fn only_a_clean_scan_or_none_at_all_lets_a_version_be_taken_in() {
        use crate::dto::ScanState as S;
        use crate::scan_job::ScanJob;
        let with = |state| ScanJob { state, ..ScanJob::queued() };
        // Scanning off, and nothing queued: at once, as before.
        assert_eq!(scan_says(None, false, false), ScanSays::Take { clean: false });
        // Scanning on and no scan yet: the pipeline queues it, or the tick does.
        assert_eq!(scan_says(None, true, true), ScanSays::Wait);
        assert_eq!(scan_says(None, true, false), ScanSays::Queue);
        for (state, on, says) in [
            (S::Queued, true, ScanSays::Wait),
            (S::Scanning, true, ScanSays::Wait),
            (S::Interrupted, true, ScanSays::Wait),
            (S::Clean, true, ScanSays::Take { clean: true }),
            (S::Unavailable, true, ScanSays::Take { clean: false }),
            (S::Threat, true, ScanSays::Refuse),
            (S::Threat, false, ScanSays::Refuse),
            (S::Failed, true, ScanSays::Refuse),
            (S::Changed, true, ScanSays::Refuse),
            (S::Cancelled, true, ScanSays::Refuse),
            (S::Interrupted, false, ScanSays::Take { clean: false }),
            (S::Cancelled, false, ScanSays::Take { clean: false }),
        ] {
            assert_eq!(scan_says(Some(&with(state)), on, false), says, "{state:?} with scanning {on}");
        }
    }

    #[test]
    fn bad_watches_are_refused_and_a_book_from_disk_is_made_sane() {
        let mut book = WatchBook::default();
        let yes = |_| true;
        let input = |url: &str, every: u32, policy| WatchInput { url: url.into(), folder: None, file_name: None, every_minutes: every, policy, queue: None, enabled: true };
        assert_eq!(book.add(&input("ftp://x/y", 60, VersionPolicy::Replace), "C:\\d".into(), "y".into(), 0, yes), Err(WatchError::NotHttp));
        assert_eq!(book.add(&input("https://x/y", 1, VersionPolicy::Replace), "C:\\d".into(), "y".into(), 0, yes), Err(WatchError::BadInterval));
        assert_eq!(book.add(&input("https://x/y", 60, VersionPolicy::KeepLast(1)), "C:\\d".into(), "y".into(), 0, yes), Err(WatchError::BadKeep));
        let id = book.add(&input("https://x/y", 60, VersionPolicy::Replace), "C:\\d".into(), "y".into(), 100, yes).unwrap();
        assert_eq!(book.due(100), vec![id], "looked at straight away");
        assert_eq!(book.add(&input("https://x/y", 60, VersionPolicy::Replace), "c:\\D\\".into(), "Y".into(), 0, yes), Err(WatchError::Duplicate));
        book.get_mut(id).unwrap().every_minutes = 1;
        book.get_mut(id).unwrap().queue = QueueId(7);
        let fixed = book.repaired(|q| q == QueueId::MAIN);
        assert_eq!(fixed.list()[0].every_minutes, MIN_EVERY_MINUTES);
        assert_eq!(fixed.list()[0].queue, QueueId::MAIN);
    }
}
