// SPDX-License-Identifier: AGPL-3.0-only
//! Download queues.
//!
//! # Model
//!
//! Every download belongs to exactly one queue. A queue has:
//!
//! * a **name** the user chose;
//! * **max_active**: how many of its downloads may transfer at once;
//! * an optional **speed limit** shared by its downloads;
//! * a **running** flag, and an **order**.
//!
//! A download the user starts is marked *wanted*. The dispatcher starts
//! wanted downloads in queue order while their queue is running and has a
//! free slot; the rest wait, in state `Queued`, with the reason reported.
//!
//! * **Start queue**: running, and every paused or waiting download in it is
//!   wanted again.
//! * **Stop queue**: not running; its transferring downloads stop and go back
//!   to waiting, so starting the queue continues them.
//! * **Pausing a download** is the user's choice for that download: it is no
//!   longer wanted until the user starts it again.
//!
//! # Persistence and restart
//!
//! Queues, their order, their running flags and which downloads are wanted
//! are saved with the job store. After a restart a running queue starts its
//! waiting downloads again. A download that was *transferring* when VoltGet
//! closed comes back `Paused`, as it always has: starting its queue, or the
//! download, continues it.
//!
//! # Untrusted input
//!
//! Names come from the user and from the store on disk; both are validated
//! the same way, and a store that fails validation is repaired on load rather
//! than trusted (see [`QueueBook::repaired`]).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::dto::DownloadId;

/// Identifies a queue. `1` is the main queue, which always exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct QueueId(pub u32);

impl QueueId {
    pub const MAIN: QueueId = QueueId(1);
}

impl Default for QueueId {
    fn default() -> Self {
        QueueId::MAIN
    }
}

impl std::fmt::Display for QueueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "queue {}", self.0)
    }
}

pub const MAX_QUEUES: usize = 32;
pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_ACTIVE_LIMIT: u32 = 16;
pub const DEFAULT_MAX_ACTIVE: u32 = 4;

/// One queue, as persisted and as shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queue {
    pub id: QueueId,
    pub name: String,
    pub max_active: u32,
    /// Bytes per second shared by this queue's downloads. `None`: unlimited.
    #[serde(default)]
    pub limit_bps: Option<u64>,
    pub running: bool,
    /// Download ids in the order they start. Every download in the queue is
    /// listed exactly once.
    #[serde(default)]
    pub order: Vec<DownloadId>,
}

/// Why a queue change was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueueError {
    #[error("there is no such queue")]
    Unknown,
    #[error("a queue name must be 1 to {MAX_NAME_CHARS} characters, without control characters")]
    InvalidName,
    #[error("another queue already has that name")]
    DuplicateName,
    #[error("a queue can run 1 to {MAX_ACTIVE_LIMIT} downloads at once")]
    InvalidMaxActive,
    #[error("VoltGet keeps at most {MAX_QUEUES} queues")]
    TooMany,
    #[error("the main queue cannot be deleted")]
    MainQueue,
    #[error("that download is not in this queue")]
    NotInQueue,
}

/// Clean up a name: trimmed, inner whitespace collapsed. Refused if empty,
/// too long, or containing control or bidirectional-override characters
/// (which can make a name display as something else).
pub fn clean_name(raw: &str) -> Result<String, QueueError> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars = collapsed.chars().count();
    let hostile = collapsed
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}'));
    if chars == 0 || chars > MAX_NAME_CHARS || hostile {
        return Err(QueueError::InvalidName);
    }
    Ok(collapsed)
}

/// All queues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueBook {
    queues: Vec<Queue>,
}

impl Default for QueueBook {
    fn default() -> Self {
        Self {
            queues: vec![Queue {
                id: QueueId::MAIN,
                name: "Main".into(),
                max_active: DEFAULT_MAX_ACTIVE,
                limit_bps: None,
                running: true,
                order: Vec::new(),
            }],
        }
    }
}

impl QueueBook {
    pub fn list(&self) -> &[Queue] {
        &self.queues
    }

    pub fn get(&self, id: QueueId) -> Option<&Queue> {
        self.queues.iter().find(|q| q.id == id)
    }

    fn get_mut(&mut self, id: QueueId) -> Result<&mut Queue, QueueError> {
        self.queues.iter_mut().find(|q| q.id == id).ok_or(QueueError::Unknown)
    }

    fn name_taken(&self, name: &str, except: Option<QueueId>) -> bool {
        self.queues
            .iter()
            .any(|q| Some(q.id) != except && q.name.to_lowercase() == name.to_lowercase())
    }

    pub fn create(&mut self, name: &str, max_active: u32) -> Result<QueueId, QueueError> {
        let name = clean_name(name)?;
        if !(1..=MAX_ACTIVE_LIMIT).contains(&max_active) {
            return Err(QueueError::InvalidMaxActive);
        }
        if self.queues.len() >= MAX_QUEUES {
            return Err(QueueError::TooMany);
        }
        if self.name_taken(&name, None) {
            return Err(QueueError::DuplicateName);
        }
        let id = QueueId(self.queues.iter().map(|q| q.id.0).max().unwrap_or(0) + 1);
        self.queues.push(Queue {
            id,
            name,
            max_active,
            limit_bps: None,
            running: true,
            order: Vec::new(),
        });
        Ok(id)
    }

    pub fn rename(&mut self, id: QueueId, name: &str) -> Result<(), QueueError> {
        let name = clean_name(name)?;
        if self.name_taken(&name, Some(id)) {
            return Err(QueueError::DuplicateName);
        }
        self.get_mut(id)?.name = name;
        Ok(())
    }

    pub fn set_max_active(&mut self, id: QueueId, max_active: u32) -> Result<(), QueueError> {
        if !(1..=MAX_ACTIVE_LIMIT).contains(&max_active) {
            return Err(QueueError::InvalidMaxActive);
        }
        self.get_mut(id)?.max_active = max_active;
        Ok(())
    }

    pub fn set_limit(&mut self, id: QueueId, limit_bps: Option<u64>) -> Result<(), QueueError> {
        self.get_mut(id)?.limit_bps = limit_bps;
        Ok(())
    }

    pub fn set_running(&mut self, id: QueueId, running: bool) -> Result<(), QueueError> {
        self.get_mut(id)?.running = running;
        Ok(())
    }

    /// Delete a queue. Its downloads move to the end of the main queue, in
    /// their order; the ids moved are returned.
    pub fn delete(&mut self, id: QueueId) -> Result<Vec<DownloadId>, QueueError> {
        if id == QueueId::MAIN {
            return Err(QueueError::MainQueue);
        }
        let at = self.queues.iter().position(|q| q.id == id).ok_or(QueueError::Unknown)?;
        let removed = self.queues.remove(at);
        self.get_mut(QueueId::MAIN)?.order.extend(removed.order.iter().copied());
        Ok(removed.order)
    }

    /// The queue a download is in.
    pub fn queue_of(&self, download: DownloadId) -> Option<QueueId> {
        self.queues.iter().find(|q| q.order.contains(&download)).map(|q| q.id)
    }

    /// Add a new download at the end of `queue` (the main queue if unknown).
    pub fn add(&mut self, download: DownloadId, queue: QueueId) -> QueueId {
        self.forget(download);
        let target = if self.get(queue).is_some() { queue } else { QueueId::MAIN };
        if let Ok(q) = self.get_mut(target) {
            q.order.push(download);
        }
        target
    }

    pub fn forget(&mut self, download: DownloadId) {
        for q in &mut self.queues {
            q.order.retain(|d| *d != download);
        }
    }

    /// Move a download to another queue, at its end.
    pub fn assign(&mut self, download: DownloadId, queue: QueueId) -> Result<(), QueueError> {
        if self.get(queue).is_none() {
            return Err(QueueError::Unknown);
        }
        self.add(download, queue);
        Ok(())
    }

    /// Move a download to `index` within its queue (clamped to the end).
    pub fn reorder(&mut self, download: DownloadId, index: usize) -> Result<(), QueueError> {
        let id = self.queue_of(download).ok_or(QueueError::NotInQueue)?;
        let q = self.get_mut(id)?;
        q.order.retain(|d| *d != download);
        let at = index.min(q.order.len());
        q.order.insert(at, download);
        Ok(())
    }

    /// Repair a book loaded from disk against the downloads that exist:
    /// invalid names and limits are replaced, the main queue is guaranteed,
    /// duplicate or unknown ids are dropped, and every download is placed in
    /// exactly one queue (the main queue when the store did not say).
    pub fn repaired(mut self, downloads: &BTreeSet<DownloadId>) -> Self {
        let mut seen_ids = BTreeSet::new();
        let mut seen_names = BTreeSet::new();
        self.queues.retain(|q| seen_ids.insert(q.id) && q.id.0 > 0);
        self.queues.truncate(MAX_QUEUES);
        if !self.queues.iter().any(|q| q.id == QueueId::MAIN) {
            self.queues.insert(0, QueueBook::default().queues.remove(0));
        }
        let mut placed = BTreeSet::new();
        for q in &mut self.queues {
            let fallback = if q.id == QueueId::MAIN { "Main".to_string() } else { format!("Queue {}", q.id.0) };
            q.name = clean_name(&q.name).unwrap_or(fallback);
            while !seen_names.insert(q.name.to_lowercase()) {
                q.name = clean_name(&format!("{} {}", q.name.chars().take(MAX_NAME_CHARS - 4).collect::<String>(), q.id.0))
                    .unwrap_or_else(|_| format!("Queue {}", q.id.0));
            }
            if !(1..=MAX_ACTIVE_LIMIT).contains(&q.max_active) {
                q.max_active = DEFAULT_MAX_ACTIVE;
            }
            q.limit_bps = voltget_core::limiter::validate_limit(q.limit_bps).ok().flatten();
            q.order.retain(|d| downloads.contains(d) && placed.insert(*d));
        }
        for d in downloads {
            if !placed.contains(d) {
                if let Ok(main) = self.get_mut(QueueId::MAIN) {
                    main.order.push(*d);
                }
            }
        }
        self
    }

    /// Which downloads to start now.
    ///
    /// `wanted` are downloads waiting to start; `active` are those already
    /// transferring. For each running queue, fill its free slots with wanted
    /// downloads, higher priority first and in queue order within one
    /// priority. A stopped queue starts nothing, and a queue never runs more
    /// than its limit, whatever the priorities.
    pub fn to_start(
        &self,
        wanted: &BTreeSet<DownloadId>,
        active: &BTreeSet<DownloadId>,
        priority: impl Fn(&DownloadId) -> crate::Priority,
    ) -> Vec<DownloadId> {
        self.to_start_capped(wanted, active, priority, None).0
    }

    /// What may start now under each queue's limit and, when `global` is
    /// set, under an application-wide one: N queues of four must not become
    /// 4 × N transfers. Returns what starts, and what each queue would have
    /// started but the global limit holds back.
    ///
    /// Across queues, higher priority goes first; at equal priority the
    /// queues take turns (each queue's first candidate, then each one's
    /// second, …), so a long queue cannot take every slot from a short one.
    pub fn to_start_capped(
        &self,
        wanted: &BTreeSet<DownloadId>,
        active: &BTreeSet<DownloadId>,
        priority: impl Fn(&DownloadId) -> crate::Priority,
        global: Option<usize>,
    ) -> (Vec<DownloadId>, BTreeSet<DownloadId>) {
        // (priority, turn, queue position, id) for every candidate a queue
        // would start on its own.
        let mut candidates: Vec<(crate::Priority, usize, usize, DownloadId)> = Vec::new();
        for (qi, q) in self.queues.iter().enumerate().filter(|(_, q)| q.running) {
            let busy = q.order.iter().filter(|d| active.contains(d)).count() as u32;
            let free = q.max_active.saturating_sub(busy) as usize;
            let mut waiting: Vec<DownloadId> = q.order.iter().copied().filter(|d| wanted.contains(d) && !active.contains(d)).collect();
            // Stable: queue order stays the tie-break.
            waiting.sort_by_key(|d| std::cmp::Reverse(priority(d)));
            for (turn, d) in waiting.into_iter().take(free).enumerate() {
                candidates.push((priority(&d), turn, qi, d));
            }
        }
        let room = match global {
            None => candidates.len(),
            Some(cap) => cap.saturating_sub(active.len()),
        };
        if room >= candidates.len() {
            // Nothing is held back: queue order, as without a global limit.
            candidates.sort_by_key(|c| (c.2, c.1));
            return (candidates.into_iter().map(|c| c.3).collect(), BTreeSet::new());
        }
        candidates.sort_by_key(|c| (std::cmp::Reverse(c.0), c.1, c.2));
        let held = candidates[room..].iter().map(|c| c.3).collect();
        (candidates.into_iter().take(room).map(|c| c.3).collect(), held)
    }

    /// Why a wanted download is not transferring yet.
    pub fn wait_reason(&self, download: DownloadId) -> Option<WaitReason> {
        let q = self.get(self.queue_of(download)?)?;
        Some(if q.running { WaitReason::QueueFull } else { WaitReason::QueueStopped })
    }

    /// Per-queue limits, for the dispatcher.
    pub fn limits(&self) -> BTreeMap<QueueId, Option<u64>> {
        self.queues.iter().map(|q| (q.id, q.limit_bps)).collect()
    }
}

/// Why a download the user started is still waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    /// Its queue is already running as many downloads as it may.
    QueueFull,
    /// Its queue is stopped.
    QueueStopped,
    /// It failed for a reason that may pass, and tries again at a set time.
    Retrying,
    /// It failed while Windows reported no network at all, and tries again
    /// when there is one. Waiting for it spends no attempts.
    Offline,
    /// Its queue has room, but VoltGet is already running as many downloads
    /// as it may across all queues.
    GlobalLimit,
    /// Its queue is stopped, and the schedule starts it at a known time
    /// (`DownloadSummary::waiting_until_unix_ms`).
    Scheduled,
    /// A data quota that covers it is used up until its period resets
    /// (`waiting_until_unix_ms`), or the user allows more.
    Quota,
    /// The site or the proxy refused the login. It waits, without asking
    /// again, until a login is saved for the site, the download's own login
    /// or the proxy's is changed, or the user retries.
    Credentials,
    /// It needs the user's decision before it may start (a download held
    /// for a warning).
    User,
    /// A torrent whose traffic Windows would route over an adapter the user
    /// ruled out (excluded, or not the one it is pinned to). The torrent
    /// engine follows Windows' routing, so it waits until the route changes
    /// or the rule does.
    ExcludedRoute,
}

impl WaitReason {
    /// What the row says, for events and logs.
    pub fn describe(self) -> &'static str {
        match self {
            WaitReason::QueueFull => "waiting for a free slot in its queue",
            WaitReason::QueueStopped => "its queue is stopped",
            WaitReason::Retrying => "waiting to try again",
            WaitReason::Offline => "waiting for a network connection",
            WaitReason::GlobalLimit => "waiting for a free slot across all queues",
            WaitReason::Scheduled => "its queue starts at a scheduled time",
            WaitReason::Quota => "a data quota is used up",
            WaitReason::Credentials => "waiting for a login",
            WaitReason::User => "waiting for your decision",
            WaitReason::ExcludedRoute => "Windows would send it over an adapter it may not use",
        }
    }
}

/// What a completed download still has coming after it completed: work the
/// post-download pipeline has queued or is doing on its own, without the
/// user. Not the transfer itself, which the queues account for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostStep {
    /// Its malware scan, or the scan of what it was extracted to, is queued
    /// or running.
    Scan,
    /// Its archive is being extracted, or is wanted and waiting for a slot,
    /// for its volumes, or for the scan's verdict.
    Extract,
    /// A cloud export of it is waiting, under way, or due to be tried again.
    Export,
}

/// The first thing still pending for one download, in pipeline order, or
/// `None` when the pipeline has nothing more to do for it on its own.
///
/// For "when all downloads finish": the in-flight maps alone (`scanning`,
/// `extracting`, `exporting`) are empty in the moment between one step
/// ending and the next being picked, and never see a step that is queued
/// behind another download's — a shutdown armed for "everything has
/// finished" must not cut off a scan that is about to start or an upload
/// that is waiting its turn.
///
/// What waits for the user does not count, or the action would never come:
/// an extraction asking for a password, an export whose account must be
/// connected again, anything failed or cancelled.
///
/// Given as states rather than records so it can be asked from anywhere:
/// `scan` is the scan's state and that of the scan of what was extracted,
/// `archive` the extraction's state and whether it is wanted, `exports` the
/// state of each export.
pub fn post_download_pending(
    scan: Option<(crate::dto::ScanState, Option<crate::dto::ScanState>)>,
    archive: Option<(voltget_archive::ExtractionState, bool)>,
    exports: impl IntoIterator<Item = crate::cloud::ExportState>,
) -> Option<PostStep> {
    use crate::cloud::ExportState;
    use voltget_archive::ExtractionState;
    if scan.is_some_and(|(state, extracted)| state.is_active() || extracted.is_some_and(crate::dto::ScanState::is_active)) {
        return Some(PostStep::Scan);
    }
    if archive.is_some_and(|(state, wanted)| state.is_active() || (wanted && state == ExtractionState::Pending)) {
        return Some(PostStep::Extract);
    }
    let exporting = exports.into_iter().any(|s| s == ExportState::Waiting || s == ExportState::Retrying || s.is_active());
    exporting.then_some(PostStep::Export)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_download_is_settled_only_when_its_pipeline_has_nothing_left_on_its_own() {
        use crate::cloud::ExportState as E;
        use crate::dto::ScanState as S;
        use voltget_archive::ExtractionState as X;
        let scan = |state: S, extracted: Option<S>| (state, extracted);
        let archive = |state: X, wanted: bool| (state, wanted);
        let none: [E; 0] = [];

        assert_eq!(post_download_pending(None, None, none), None, "nothing at all: settled");
        assert_eq!(post_download_pending(Some(scan(S::Clean, None)), Some(archive(X::Complete, false)), [E::Completed]), None);

        // A scan queued behind another download's is not in `scanning` yet.
        assert_eq!(post_download_pending(Some(scan(S::Queued, None)), None, none), Some(PostStep::Scan));
        assert_eq!(
            post_download_pending(Some(scan(S::Clean, Some(S::Queued))), None, none),
            Some(PostStep::Scan),
            "what was extracted is still to be scanned"
        );

        // An archive the policy wants, waiting for a slot or a verdict.
        assert_eq!(post_download_pending(None, Some(archive(X::Pending, true)), none), Some(PostStep::Extract));
        assert_eq!(post_download_pending(None, Some(archive(X::Extracting, false)), none), Some(PostStep::Extract));
        // Found, but nobody asked for it (Off or Ask): nothing happens on its own.
        assert_eq!(post_download_pending(None, Some(archive(X::Pending, false)), none), None);
        assert_eq!(post_download_pending(None, Some(archive(X::WaitingForPassword, false)), none), None, "a question for the user");
        assert_eq!(post_download_pending(None, Some(archive(X::Interrupted, false)), none), None);

        // Exports waiting their turn or their retry are still coming.
        for s in [E::Waiting, E::Preparing, E::Authenticating, E::Uploading, E::Verifying, E::Retrying] {
            assert_eq!(post_download_pending(None, None, [s]), Some(PostStep::Export), "{s:?}");
        }
        for s in [E::Completed, E::Failed, E::Cancelled, E::QuotaExceeded, E::AuthRequired] {
            assert_eq!(post_download_pending(None, None, [s]), None, "{s:?} waits for nobody but the user");
        }

        // Pipeline order: the scan is named first.
        assert_eq!(
            post_download_pending(Some(scan(S::Scanning, None)), Some(archive(X::Pending, true)), [E::Waiting]),
            Some(PostStep::Scan)
        );
    }

    fn ids(v: &[u64]) -> BTreeSet<DownloadId> {
        v.iter().map(|i| DownloadId(*i)).collect()
    }

    #[test]
    fn names_are_cleaned_and_hostile_ones_refused() {
        assert_eq!(clean_name("  Night   downloads "), Ok("Night downloads".into()));
        for bad in ["", "   ", "a\u{0}b", "evil\u{202E}fdp.exe", &"x".repeat(41), "tab\there"] {
            // Tabs are whitespace and collapse; control characters do not.
            if bad == "tab\there" {
                assert_eq!(clean_name(bad), Ok("tab here".into()));
                continue;
            }
            assert_eq!(clean_name(bad), Err(QueueError::InvalidName), "{bad:?}");
        }
        assert_eq!(clean_name(&"é".repeat(40)).map(|s| s.chars().count()), Ok(40));
    }

    #[test]
    fn queues_are_created_renamed_and_deleted_safely() {
        let mut b = QueueBook::default();
        let night = b.create("Night", 2).unwrap();
        assert_eq!(b.create("night", 2), Err(QueueError::DuplicateName));
        assert_eq!(b.create("Other", 0), Err(QueueError::InvalidMaxActive));
        assert_eq!(b.create("Other", 17), Err(QueueError::InvalidMaxActive));
        assert_eq!(b.rename(night, "Main"), Err(QueueError::DuplicateName));
        b.rename(night, "Overnight").unwrap();
        b.add(DownloadId(1), QueueId::MAIN);
        b.add(DownloadId(2), night);
        b.add(DownloadId(3), night);
        assert_eq!(b.delete(QueueId::MAIN), Err(QueueError::MainQueue));
        assert_eq!(b.delete(night).unwrap(), vec![DownloadId(2), DownloadId(3)]);
        assert_eq!(b.get(QueueId::MAIN).unwrap().order, vec![DownloadId(1), DownloadId(2), DownloadId(3)]);
        assert_eq!(b.delete(night), Err(QueueError::Unknown));
        for i in 0..MAX_QUEUES - 1 {
            b.create(&format!("q{i}"), 1).unwrap();
        }
        assert_eq!(b.create("one too many", 1), Err(QueueError::TooMany));
    }

    #[test]
    fn higher_priority_starts_first_and_queue_order_breaks_ties() {
        use crate::Priority::{High, Low, Normal};
        let mut b = QueueBook::default();
        b.set_max_active(QueueId::MAIN, 3).unwrap();
        for i in 1..=6 {
            b.add(DownloadId(i), QueueId::MAIN);
        }
        let p = |d: &DownloadId| match d.0 {
            2 | 5 => High,
            3 => Low,
            _ => Normal,
        };
        // Three slots: both High (in queue order), then the first Normal.
        assert_eq!(b.to_start(&ids(&[1, 2, 3, 4, 5, 6]), &ids(&[]), p), vec![DownloadId(2), DownloadId(5), DownloadId(1)]);
        // The limit holds whatever the priorities: two running, one slot.
        assert_eq!(b.to_start(&ids(&[1, 3, 4, 6]), &ids(&[2, 5]), p), vec![DownloadId(1)]);
        // Low waits behind every Normal.
        assert_eq!(b.to_start(&ids(&[3, 4, 6]), &ids(&[1, 2]), p), vec![DownloadId(4)]);
        // A stopped queue starts nothing, High or not.
        b.set_running(QueueId::MAIN, false).unwrap();
        assert!(b.to_start(&ids(&[2, 5]), &ids(&[]), |_| High).is_empty());
    }

    #[test]
    fn dispatch_fills_free_slots_in_order_and_respects_stopped_queues() {
        let mut b = QueueBook::default();
        let night = b.create("Night", 1).unwrap();
        for i in 1..=6 {
            b.add(DownloadId(i), QueueId::MAIN);
        }
        b.add(DownloadId(7), night);
        b.add(DownloadId(8), night);
        b.reorder(DownloadId(5), 0).unwrap();
        // Main allows 4; 2 is already active.
        let start = b.to_start(&ids(&[1, 3, 4, 5, 6, 7, 8]), &ids(&[2]), |_| crate::Priority::Normal);
        assert_eq!(start, vec![DownloadId(5), DownloadId(1), DownloadId(3), DownloadId(7)]);
        b.set_running(night, false).unwrap();
        assert_eq!(b.to_start(&ids(&[7, 8]), &ids(&[]), |_| crate::Priority::High), Vec::<DownloadId>::new());
        assert_eq!(b.wait_reason(DownloadId(7)), Some(WaitReason::QueueStopped));
        assert_eq!(b.wait_reason(DownloadId(6)), Some(WaitReason::QueueFull));
        b.assign(DownloadId(8), QueueId::MAIN).unwrap();
        assert_eq!(b.queue_of(DownloadId(8)), Some(QueueId::MAIN));
        assert_eq!(b.assign(DownloadId(8), QueueId(99)), Err(QueueError::Unknown));
    }

    #[test]
    fn a_global_limit_holds_the_rest_and_queues_take_turns() {
        use crate::Priority::{High, Normal};
        let mut b = QueueBook::default();
        let night = b.create("Night", 4).unwrap();
        for i in 1..=4 {
            b.add(DownloadId(i), QueueId::MAIN);
        }
        for i in 5..=8 {
            b.add(DownloadId(i), night);
        }
        let all = ids(&[1, 2, 3, 4, 5, 6, 7, 8]);
        // Two queues of four each would run eight; the global limit is three.
        let (start, held) = b.to_start_capped(&all, &ids(&[]), |_| Normal, Some(3));
        assert_eq!(start, vec![DownloadId(1), DownloadId(5), DownloadId(2)], "the queues take turns");
        assert_eq!(held, ids(&[3, 4, 6, 7, 8]));
        // What is already running counts against it.
        let (start, _) = b.to_start_capped(&ids(&[3, 4, 7, 8]), &ids(&[1, 2, 5]), |_| Normal, Some(4));
        assert_eq!(start, vec![DownloadId(3)]);
        // Priority first, across queues.
        let p = |d: &DownloadId| if *d == DownloadId(8) { High } else { Normal };
        let (start, _) = b.to_start_capped(&all, &ids(&[]), p, Some(2));
        assert_eq!(start, vec![DownloadId(8), DownloadId(1)]);
        // No global limit: as before.
        let (start, held) = b.to_start_capped(&all, &ids(&[]), |_| Normal, None);
        assert_eq!(start.len(), 8);
        assert!(held.is_empty());
        // Full: nothing starts, everything waits for the global limit.
        let (start, held) = b.to_start_capped(&ids(&[4, 8]), &ids(&[1, 2, 5]), |_| Normal, Some(3));
        assert!(start.is_empty());
        assert_eq!(held, ids(&[4, 8]));
    }

    #[test]
    fn a_tampered_store_is_repaired_not_trusted() {
        let json = r#"{"queues":[
            {"id":2,"name":"BIDIevil","max_active":999,"limit_bps":1,"running":true,"order":[5,5,77]},
            {"id":2,"name":"dup id","max_active":1,"running":true,"order":[6]},
            {"id":3,"name":"main","max_active":0,"running":false,"order":[5,6]}
        ]}"#;
        let json = json.replace("BIDI", "\u{202E}");
        let book: QueueBook = serde_json::from_str(&json).unwrap();
        let book = book.repaired(&ids(&[5, 6, 9]));
        let main = book.get(QueueId::MAIN).expect("the main queue is always present");
        assert_eq!(main.order, vec![DownloadId(9)]);
        let two = book.get(QueueId(2)).unwrap();
        assert_eq!(two.name, "Queue 2");
        assert_eq!(two.max_active, DEFAULT_MAX_ACTIVE);
        assert_eq!(two.limit_bps, None, "a limit below the minimum is dropped");
        assert_eq!(two.order, vec![DownloadId(5)], "duplicates and unknown downloads are dropped");
        let three = book.get(QueueId(3)).unwrap();
        assert_ne!(three.name.to_lowercase(), main.name.to_lowercase(), "names stay unique");
        assert_eq!(three.order, vec![DownloadId(6)]);
        let placed: usize = book.list().iter().map(|q| q.order.len()).sum();
        assert_eq!(placed, 3, "every download is in exactly one queue");
    }
}
