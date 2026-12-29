// SPDX-License-Identifier: AGPL-3.0-only
//! The Vault's moving parts in the Core: the observer that turns the event
//! stream into state history, the journal and the analytics roll-up; rules
//! applied at creation; and the calls behind tags, search, duplicates,
//! advice, analytics, export, import, backup and restore.
//!
//! The observer is a subscriber to the same `CoreEvent` broadcast the shell
//! listens to. It never sits in a download's path: a download emits its event
//! and carries on, and the observer records it in its own time.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::analytics::{self, Outcome, OutcomeFacts, Rollup};
use crate::journal::{EventKind, JournalEvent, JournalQuery, JournalStats, Retention};
use crate::organize::{self, DuplicateMatch, GroupBy, ItemFacts, Organization, SavedFilter, SearchQuery, TagInfo, TransferKind};
use crate::rules::{self, Rule, RuleFacts, RuleInput, RuleOutcome};
use crate::{
    advice, portable, sources, AppliedRule, ApiResult, CoreApiError, CoreEvent, CoreState, CreateDownloadRequest, DownloadId, DownloadState, ErrorCode,
    JobRecord, RetryRecord, StateChange,
};

/// State changes kept on a record.
pub(crate) const HISTORY: usize = 32;
/// Retried failures kept on a record.
pub(crate) const RETRIES: usize = 16;
pub(crate) const ANALYTICS_FILE: &str = "voltget-analytics.json";
/// The reason on the event that tells shells a download's tags changed.
pub(crate) const TAGS_CHANGED: &str = "tags";

fn invalid(m: impl Into<String>) -> CoreApiError {
    CoreApiError::InvalidRequest(m.into())
}

/// Any serde enum's wire name (`http_not_found`, `threat`).
pub(crate) fn snake<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// An error code as the journal and the roll-up write it.
pub(crate) fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "unspecified".into())
}

/// The analytics roll-up. One that cannot be read is copied aside before
/// VoltGet starts a new one over it, like the job store: years of totals are
/// not thrown away because a file was damaged.
pub(crate) fn load_rollup(state_dir: &Path) -> Rollup {
    let path = state_dir.join(ANALYTICS_FILE);
    let Ok(bytes) = std::fs::read(&path) else { return Rollup::default() };
    match serde_json::from_slice::<Rollup>(&bytes) {
        Ok(r) => r.repaired(),
        Err(e) => {
            let copy = state_dir.join(format!("{ANALYTICS_FILE}.unreadable-{}.bak", crate::unix_now()));
            tracing::error!(error = %e, copy = %copy.display(), "the analytics could not be read; starting them again");
            if let Err(e) = std::fs::write(&copy, &bytes) {
                tracing::error!(error = %e, "could not keep a copy of the analytics");
            }
            Rollup::default()
        }
    }
}

/// What kind of transfer a record is.
/// A debrid route first, as the list shows it: a torrent fetched by the
/// debrid service is a debrid download.
pub(crate) fn kind_of(job: &JobRecord) -> TransferKind {
    if job.debrid.is_some() {
        TransferKind::Debrid
    } else if job.torrent.is_some() {
        TransferKind::Torrent
    } else if job.request.media.is_some() {
        TransferKind::Media
    } else if job.request.url.to_ascii_lowercase().starts_with("ftp") {
        TransferKind::Ftp
    } else {
        TransferKind::Http
    }
}

fn kind_name(k: TransferKind) -> String {
    format!("{k:?}").to_lowercase()
}

/// A record as search, grouping and duplicate checks see it.
pub(crate) fn item_facts(job: &JobRecord) -> ItemFacts {
    ItemFacts {
        id: job.id.0,
        name: job.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        url: job.request.url.clone(),
        host: if job.torrent.is_some() { None } else { rules::host_of(&job.request.url) },
        state: Some(job.state),
        kind: Some(kind_of(job)),
        category: job.category.clone(),
        tags: job.tags.clone(),
        created_unix: job.created_at_unix,
        size: job.total_bytes,
        folder: job.destination.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        sha256: job.sha256.clone(),
        validator: job.validator.clone(),
    }
}

/// Search results: the ids that match, and groups when asked for.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchResult {
    pub ids: Vec<DownloadId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, Vec<u64>>,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportReport {
    pub created: Vec<DownloadId>,
    pub already_here: usize,
    pub invalid: usize,
    pub failed: usize,
    /// Rules imported, each disabled until the user turns it on.
    pub rules: usize,
    /// Saved filters added (one with a name already here is left out).
    #[serde(default)]
    pub filters: usize,
}

impl CoreState {
    // ── the observer ───────────────────────────────────────────────────────

    /// Subscribe to the event stream and record what happens. Holds only a
    /// weak reference: it ends with the Core.
    pub(crate) fn start_observer(state: &Arc<CoreState>) {
        let mut rx = state.events.subscribe();
        let me = Arc::downgrade(state);
        tokio::spawn(async move {
            let mut flush = tokio::time::interval(Duration::from_secs(10));
            flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    ev = rx.recv() => match ev {
                        Ok(ev) => {
                            let Some(core) = me.upgrade() else { break };
                            core.observe(ev).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            if let Some(core) = me.upgrade() {
                                core.journal.record(None, EventKind::Dropped, None, Some(&format!("{n} events came too fast to be recorded")));
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    _ = flush.tick() => {
                        let Some(core) = me.upgrade() else { break };
                        core.flush_rollup().await;
                    }
                }
            }
        });
    }

    async fn observe(&self, ev: CoreEvent) {
        let now = crate::unix_now();
        match ev {
            CoreEvent::DownloadCreated(s) => {
                self.journal.record(Some(s.id.0), EventKind::Created, None, None);
            }
            // New tags are not something that happened to the download.
            CoreEvent::DownloadStateChanged { reason: Some(r), .. } if r == TAGS_CHANGED => {}
            CoreEvent::DownloadStateChanged { id, state, reason } => {
                // A run first seen finishing: an Add window's download, made
                // a download at Download Now with every byte in, whose run no
                // one saw begin (its events reached no one). It started too.
                let started_unseen;
                let kind = {
                    let mut inner = self.inner.lock().await;
                    let Some(job) = inner.jobs.get_mut(&id) else { return };
                    let prev = job.history.last().cloned();
                    if prev.as_ref().is_some_and(|p| p.state == state && p.reason == reason) {
                        return;
                    }
                    started_unseen = state == DownloadState::Verifying && !job.history.iter().any(|h| h.state.is_active());
                    job.history.push(StateChange { at_unix: now, state, reason: reason.clone() });
                    if job.history.len() > HISTORY {
                        let extra = job.history.len() - HISTORY;
                        job.history.drain(..extra);
                    }
                    // A run begins when it probes; a route that does not
                    // probe begins when it downloads.
                    let begins = matches!(state, DownloadState::Probing | DownloadState::Downloading)
                        && !prev.as_ref().is_some_and(|p| matches!(p.state, DownloadState::Probing | DownloadState::Downloading));
                    if (begins || started_unseen) && job.started_at_unix.is_none() {
                        job.started_at_unix = Some(now);
                    }
                    match state {
                        _ if begins && prev.as_ref().is_some_and(|p| p.state == DownloadState::Paused) => Some(EventKind::Resumed),
                        _ if begins => Some(EventKind::Started),
                        DownloadState::Paused => Some(EventKind::Paused),
                        DownloadState::Verifying => Some(EventKind::VerificationStarted),
                        DownloadState::Cancelled => Some(EventKind::Cancelled),
                        DownloadState::Queued if job.retry.is_some() => Some(EventKind::RetryScheduled),
                        _ => None,
                    }
                };
                if started_unseen {
                    self.journal.record(Some(id.0), EventKind::Started, None, None);
                }
                if let Some(kind) = kind {
                    self.journal.record(Some(id.0), kind, None, reason.as_deref());
                }
                if state == DownloadState::Cancelled {
                    self.record_outcome(id, Outcome::Cancelled, None).await;
                }
            }
            CoreEvent::DownloadCompleted { id, .. } => {
                // A file with a checksum is only ever completed after the
                // engine checked it (B16).
                if let Some(job) = self.inner.lock().await.jobs.get_mut(&id) {
                    if let Some(c) = job.checksum.as_mut() {
                        c.verified = Some(true);
                        c.checked_unix = Some(now);
                        c.actual = Some(c.spec.value.clone());
                    }
                    let bytes = job.downloaded_bytes;
                    if let Some(s) = job.sources.as_mut() {
                        s.record_success(bytes, now);
                    }
                }
                self.journal.record(Some(id.0), EventKind::Completed, None, None);
                self.record_outcome(id, Outcome::Completed, None).await;
                self.announce_captured_torrent(id).await;
            }
            CoreEvent::DownloadFailed { id, error } => {
                let code = code_name(error.code);
                // A private window's download leaves no site in the journal.
                let detail = (!self.is_private(id).await).then_some(error.message.as_str());
                if error.code == ErrorCode::IntegrityMismatch {
                    // The file stays a part file; the record keeps what it
                    // hashed to, from the engine's message.
                    if let Some(c) = self.inner.lock().await.jobs.get_mut(&id).and_then(|j| j.checksum.as_mut()) {
                        c.verified = Some(false);
                        c.checked_unix = Some(now);
                        c.actual = error
                            .message
                            .rsplit_once("got ")
                            .map(|(_, g)| g.trim().to_ascii_lowercase())
                            .filter(|g| !g.is_empty() && g.bytes().all(|b| b.is_ascii_hexdigit()));
                    }
                    self.journal.record(Some(id.0), EventKind::VerificationFailed, Some(&code), detail);
                }
                self.journal.record(Some(id.0), EventKind::Failed, Some(&code), detail);
                self.record_outcome(id, Outcome::Failed, Some(code)).await;
                // Another source may get around it (B2.1), off the observer.
                if sources::worth_failing_over(error.code) {
                    if let Some(me) = self.me.upgrade() {
                        tokio::spawn(async move { me.fail_over(id, error.code).await });
                    }
                }
            }
            CoreEvent::DownloadRemoved { id } => {
                self.journal.record(Some(id.0), EventKind::Removed, None, None);
            }
            _ => {}
        }
    }

    /// Sent from a private window: the Vault keeps what it counts, never
    /// which site it was.
    async fn is_private(&self, id: DownloadId) -> bool {
        self.inner.lock().await.jobs.get(&id).is_some_and(|j| j.request.source.as_ref().is_some_and(|s| s.private))
    }

    async fn record_outcome(&self, id: DownloadId, outcome: Outcome, code: Option<String>) {
        let facts = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return };
            OutcomeFacts {
                at_unix: crate::unix_now(),
                outcome: Some(outcome),
                bytes: job.total_bytes.unwrap_or(job.downloaded_bytes).max(job.downloaded_bytes),
                transfer_millis: job.active_millis,
                kind: kind_name(kind_of(job)),
                category: job.category.clone(),
                domain: if job.torrent.is_some() || job.request.source.as_ref().is_some_and(|s| s.private) { None } else { rules::host_of(&job.request.url) },
                per_adapter: job.per_interface.iter().map(|c| (c.interface_name.clone(), c.bytes)).collect(),
                retries: job.retries.len() as u32,
                error_code: code,
                queue_wait_millis: job.started_at_unix.map(|s| s.saturating_sub(job.created_at_unix) * 1000),
            }
        };
        self.rollup.lock().unwrap().record(&facts);
        self.rollup_dirty.store(true, Ordering::Relaxed);
    }

    /// Write the roll-up if it changed. Small, and off every download's path.
    pub(crate) async fn flush_rollup(&self) {
        if !self.rollup_dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let bytes = match serde_json::to_vec(&*self.rollup.lock().unwrap()) {
            Ok(b) => b,
            Err(_) => return,
        };
        let path = self.config.state_dir.join(ANALYTICS_FILE);
        let r = tokio::task::spawn_blocking(move || portable::write_atomic(&path, &bytes)).await;
        if !matches!(r, Ok(Ok(()))) {
            tracing::warn!("the analytics roll-up could not be written; it is tried again");
            self.rollup_dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Remember a failure that will be retried (called by the retry plan).
    pub(crate) fn note_retry(job: &mut JobRecord, code: ErrorCode, attempt: u32) {
        job.retries.push(RetryRecord { at_unix: crate::unix_now(), code, attempt });
        if job.retries.len() > RETRIES {
            let extra = job.retries.len() - RETRIES;
            job.retries.drain(..extra);
        }
    }

    // ── rules ──────────────────────────────────────────────────────────────

    /// What is known about a request as it is created.
    async fn rule_facts(&self, req: &CreateDownloadRequest) -> RuleFacts {
        let (network, metered) = match self.select_interfaces(&req.policy, false).await.adapters.first() {
            Some(a) => (
                Some(match a.kind {
                    voltget_core::interfaces::InterfaceKind::Ethernet => rules::NetworkKind::Ethernet,
                    voltget_core::interfaces::InterfaceKind::WiFi => rules::NetworkKind::Wifi,
                    voltget_core::interfaces::InterfaceKind::Mobile => rules::NetworkKind::Cellular,
                    _ => rules::NetworkKind::Other,
                }),
                match a.metered_hint {
                    voltget_core::interfaces::MeteredHint::Unmetered => Some(false),
                    voltget_core::interfaces::MeteredHint::LikelyMetered => Some(true),
                    // A VPN's: no rule about metered networks holds for it.
                    voltget_core::interfaces::MeteredHint::Unknown => None,
                },
            ),
            None => (None, None),
        };
        let file_name = req.file_name.clone().or_else(|| {
            let n = voltget_core::naming::file_name_from_url(&req.url);
            (!n.is_empty()).then_some(n)
        });
        let scheme = req.url.split(':').next().unwrap_or_default().to_ascii_lowercase();
        let route = if req.torrent.is_some() {
            Some(rules::RouteKind::Torrent)
        } else if req.media.is_some() {
            Some(rules::RouteKind::Media)
        } else {
            match scheme.as_str() {
                "https" => Some(rules::RouteKind::Https),
                "http" => Some(rules::RouteKind::Http),
                "ftp" | "ftps" | "ftpes" => Some(rules::RouteKind::Ftp),
                _ => None,
            }
        };
        let provider = match req.policy.route {
            Some(crate::DownloadRoute::Debrid) => Some("real_debrid".to_string()),
            _ => None,
        };
        let (minute, weekday) = {
            use chrono::{Datelike, Timelike};
            let now = chrono::Local::now();
            ((now.hour() * 60 + now.minute()) as u16, now.weekday().num_days_from_monday() as u8)
        };
        // The category it will get unless something chooses another: what
        // the Category condition tests (found by the B21 docs review; it saw
        // only a category the request carried).
        let detected = match &file_name {
            Some(n) if req.category.is_none() => Some(self.inner.lock().await.categories.detect(n, req.mime_hint.as_deref()).to_string()),
            _ => None,
        };
        let mut user_set = Vec::new();
        if !req.destination_dir.trim().is_empty() {
            user_set.push(rules::Field::Folder);
        }
        if req.category.is_some() {
            user_set.push(rules::Field::Category);
        }
        if req.queue.is_some() {
            user_set.push(rules::Field::Queue);
        }
        if req.priority != voltget_core::limiter::Priority::Normal {
            user_set.push(rules::Field::Priority);
        }
        if req.policy.limit_bps.is_some() {
            user_set.push(rules::Field::SpeedLimit);
        }
        if req.policy.acceleration.is_some() {
            user_set.push(rules::Field::Acceleration);
        }
        if req.policy.use_metered.is_some() {
            user_set.push(rules::Field::Metered);
        }
        // Download Now in VoltGet's own window (or the command line) is a
        // choice; a browser's hand-over starting by default is not.
        if req.start_immediately && (req.source.is_none() || req.started_by_user) {
            user_set.push(rules::Field::Start);
        }
        RuleFacts {
            url: req.url.clone(),
            file_name,
            mime: req.mime_hint.clone(),
            size: req.size_hint,
            route,
            category: req.category.clone().or(detected),
            tags: req.tags.clone(),
            browser: req.source.as_ref().and_then(|s| s.browser.clone()),
            provider,
            network,
            metered,
            queue: req.queue,
            local_minute: minute,
            weekday,
            user_set,
        }
    }

    /// Run the rules over a request being created and apply what they set.
    /// The request then goes through the same checks as one typed by hand.
    pub(crate) async fn apply_rules(&self, req: &mut CreateDownloadRequest) -> (Vec<AppliedRule>, RuleOutcome) {
        let book = self.inner.lock().await.rules.clone();
        if book.rules().iter().all(|r| !r.enabled) {
            return (Vec::new(), RuleOutcome::default());
        }
        let facts = self.rule_facts(req).await;
        let out = book.evaluate(&facts);
        if let Some(c) = &out.category {
            req.category = Some(c.clone());
        }
        if let Some(f) = &out.folder {
            req.destination_dir = f.clone();
        }
        if let Some(q) = out.queue {
            req.queue = Some(q);
        }
        if let Some(p) = out.priority {
            req.priority = p;
        }
        if let Some(l) = out.speed_limit {
            req.policy.limit_bps = l;
        }
        if let Some(single) = out.single_connection {
            req.policy.acceleration = Some(if single { crate::Acceleration::SingleConnection } else { crate::Acceleration::Automatic });
        }
        if out.avoid_metered {
            req.policy.use_metered = Some(false);
        }
        if out.dont_start {
            req.start_immediately = false;
        }
        // One export per destination. A destination the rule names that has
        // been removed is kept too: when the download completes, its export
        // is recorded as failed with `destination_removed`, so the rule's
        // failure shows on the download instead of passing in silence
        // (GUI-104).
        for e in &out.exports {
            if !req.exports.iter().any(|x| x.destination == e.destination) {
                req.exports.push(*e);
            }
        }
        let _ = organize::edit_tags(&mut req.tags, &out.tags, &[]);
        let names: BTreeMap<u32, String> = book.rules().iter().map(|r| (r.id, r.name.clone())).collect();
        let applied = out
            .set_by
            .iter()
            .map(|(field, r)| AppliedRule { field: *field, rule: r.id, version: r.version, name: names.get(&r.id).cloned().unwrap_or_default() })
            .collect();
        (applied, out)
    }

    pub async fn rules(&self) -> Vec<Rule> {
        self.inner.lock().await.rules.rules().to_vec()
    }

    pub async fn add_rule(&self, input: RuleInput) -> ApiResult<u32> {
        let id = self.inner.lock().await.rules.add(input).map_err(|e| invalid(e.to_string()))?;
        self.changed().await?;
        Ok(id)
    }

    pub async fn update_rule(&self, id: u32, input: RuleInput) -> ApiResult<()> {
        self.inner.lock().await.rules.update(id, input).map_err(|e| invalid(e.to_string()))?;
        self.changed().await
    }

    pub async fn remove_rule(&self, id: u32) -> ApiResult<()> {
        self.inner.lock().await.rules.remove(id).map_err(|e| invalid(e.to_string()))?;
        self.changed().await
    }

    /// The rule tester: what the rules would do with this request. Nothing
    /// is created and nothing changes.
    pub async fn test_rules(&self, sample: CreateDownloadRequest) -> RuleOutcome {
        let book = self.inner.lock().await.rules.clone();
        let facts = self.rule_facts(&sample).await;
        book.evaluate(&facts)
    }

    // ── organisation ───────────────────────────────────────────────────────

    pub async fn set_tags(&self, ids: &[DownloadId], add: Vec<String>, remove: Vec<String>) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            for id in ids {
                if !inner.jobs.contains_key(id) {
                    return Err(CoreApiError::UnknownDownload(*id));
                }
            }
            // Every download's new tags are worked out before any changes, so
            // one that would pass the limit leaves them all as they were.
            let mut edited = Vec::with_capacity(ids.len());
            for id in ids {
                let mut tags = inner.jobs[id].tags.clone();
                organize::edit_tags(&mut tags, &add, &remove).map_err(invalid)?;
                edited.push((*id, tags));
            }
            let mut changed = Vec::new();
            for (id, tags) in edited {
                let job = inner.jobs.get_mut(&id).expect("checked above");
                job.tags = tags;
                changed.push(job.summary());
            }
            drop(inner);
            self.persist().await?;
            for s in changed {
                self.emit(CoreEvent::DownloadStateChanged { id: s.id, state: s.state, reason: Some(TAGS_CHANGED.into()) });
            }
        }
        Ok(())
    }

    pub async fn organization(&self) -> Organization {
        self.inner.lock().await.organization.clone()
    }

    pub async fn set_tag_info(&self, info: TagInfo) -> ApiResult<()> {
        self.inner.lock().await.organization.set_tag_info(info).map_err(invalid)?;
        self.changed().await
    }

    pub async fn remove_tag_info(&self, name: &str) -> ApiResult<()> {
        self.inner.lock().await.organization.remove_tag_info(name);
        self.changed().await
    }

    pub async fn save_filter(&self, id: Option<u32>, name: &str, query: SearchQuery, group_by: Option<GroupBy>) -> ApiResult<u32> {
        let id = self.inner.lock().await.organization.save_filter(id, name, query, group_by).map_err(invalid)?;
        self.changed().await?;
        Ok(id)
    }

    pub async fn remove_filter(&self, id: u32) -> ApiResult<()> {
        self.inner.lock().await.organization.remove_filter(id);
        self.changed().await
    }

    pub async fn saved_filters(&self) -> Vec<SavedFilter> {
        self.inner.lock().await.organization.filters.clone()
    }

    /// Downloads matching `query`, newest first, grouped when asked.
    pub async fn search(&self, query: SearchQuery, group_by: Option<GroupBy>) -> ApiResult<SearchResult> {
        let query = query.validated().map_err(invalid)?;
        let inner = self.inner.lock().await;
        let mut hits: Vec<ItemFacts> = inner.jobs.values().filter(|j| j.predownload.is_none()).map(item_facts).filter(|f| organize::matches(&query, f)).collect();
        drop(inner);
        hits.sort_by(|a, b| b.created_unix.cmp(&a.created_unix).then(b.id.cmp(&a.id)));
        let groups = group_by.map(|g| organize::group(g, hits.iter())).unwrap_or_default();
        Ok(SearchResult { ids: hits.iter().map(|f| DownloadId(f.id)).collect(), groups })
    }

    /// How downloads already here relate to one about to be added.
    pub async fn duplicates_of(&self, url: &str, file_name: Option<&str>, size: Option<u64>, sha256: Option<&str>) -> Vec<DuplicateMatch> {
        let candidate = ItemFacts {
            id: 0,
            name: file_name.map(str::to_string).unwrap_or_else(|| voltget_core::naming::file_name_from_url(url)),
            url: url.to_string(),
            host: rules::host_of(url),
            size,
            sha256: sha256.map(str::to_string),
            ..Default::default()
        };
        let inner = self.inner.lock().await;
        let existing: Vec<ItemFacts> = inner.jobs.values().filter(|j| j.predownload.is_none()).map(item_facts).collect();
        organize::duplicates(&candidate, existing.iter())
    }

    /// How other downloads relate to this one.
    pub async fn duplicates_for(&self, id: DownloadId) -> ApiResult<Vec<DuplicateMatch>> {
        let inner = self.inner.lock().await;
        let me = item_facts(inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?);
        let existing: Vec<ItemFacts> = inner.jobs.values().filter(|j| j.predownload.is_none()).map(item_facts).collect();
        Ok(organize::duplicates(&me, existing.iter()))
    }

    // ── journal and analytics ──────────────────────────────────────────────

    pub async fn journal(&self, query: JournalQuery) -> Vec<JournalEvent> {
        let journal = self.journal.clone();
        journal.flush().await;
        tokio::task::spawn_blocking(move || journal.query(&query)).await.unwrap_or_default()
    }

    pub async fn journal_stats(&self) -> JournalStats {
        let journal = self.journal.clone();
        tokio::task::spawn_blocking(move || journal.stats()).await.unwrap_or_default()
    }

    pub async fn set_journal_retention(&self, retention: Retention) -> ApiResult<()> {
        let retention = retention.validated();
        self.inner.lock().await.settings.journal = retention;
        self.journal.set_retention(retention).await;
        self.changed().await
    }

    /// The analytics over the last `days` days (1 to 3,650), and the
    /// downloads still listed that answer "which".
    pub async fn analytics(&self, days: u32) -> analytics::Summary {
        let days = days.clamp(1, analytics::MAX_DAYS as u32);
        let now = crate::unix_now();
        let from = analytics::day_key(now.saturating_sub(u64::from(days - 1) * 86_400));
        let to = analytics::day_key(now);
        let mut summary = self.rollup.lock().unwrap().summarize(&from, &to);
        let inner = self.inner.lock().await;
        let item = |j: &JobRecord, value: u64| analytics::VaultItem {
            id: j.id.0,
            name: j.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            value,
        };
        summary.largest = analytics::top_n(
            inner.jobs.values().filter(|j| j.predownload.is_none()).filter(|j| j.state == DownloadState::Completed).map(|j| item(j, j.total_bytes.unwrap_or(0))).collect(),
            10,
        );
        summary.most_retried = analytics::top_n(inner.jobs.values().filter(|j| j.predownload.is_none()).map(|j| item(j, j.retries.len() as u64)).collect(), 10);
        summary.longest_waiting = analytics::top_n(
            inner
                .jobs
                .values()
                .filter(|j| j.state == DownloadState::Queued && (j.wanted || j.waiting.is_some()))
                .map(|j| item(j, now.saturating_sub(j.created_at_unix)))
                .collect(),
            10,
        );
        summary
    }

    // ── advice ─────────────────────────────────────────────────────────────

    /// The facts about a record that need no lock and no disk.
    pub(crate) fn advice_facts(job: &JobRecord) -> advice::Facts {
        let compatible_mirror = job
            .sources
            .as_ref()
            .is_some_and(|s| s.list.iter().any(|m| m.id != s.active && m.compatibility.can_resume()));
        advice::Facts {
            state: Some(job.state),
            error_code: job.error.as_ref().map(|e| e.code),
            retryable: job.error.as_ref().is_some_and(|e| e.retryable),
            security: job.error.as_ref().and_then(|e| e.security),
            waiting: job.summary().waiting,
            waiting_until_ms: job.summary().waiting_until_unix_ms,
            online: true,
            folder_available: true,
            short_of_space: false,
            compatible_mirror,
            resumable: job.downloaded_bytes > 0 && (job.range_capable || job.torrent.is_some()),
            threat: job.scan.as_ref().is_some_and(|s| {
                let s = s.summary();
                s.state == crate::ScanState::Threat || s.extracted == Some(crate::ScanState::Threat)
            }),
            scan_failed: job.scan.as_ref().is_some_and(|s| s.summary().state == crate::ScanState::Failed),
        }
    }

    /// Fill in what needs the network state and the disk, then advise.
    pub(crate) fn advise_with(&self, mut facts: advice::Facts, destination: &Path, remaining: u64) -> advice::Advice {
        facts.online = self.network_available();
        let root = destination.ancestors().last().map(Path::to_path_buf);
        let folder = destination.parent().map(Path::to_path_buf);
        facts.folder_available = root.as_ref().is_none_or(|r| r.as_os_str().is_empty() || r.exists());
        if facts.folder_available {
            if let Some(free) = folder.as_deref().and_then(|f| voltget_core::disk::free_space(f).or_else(|| root.as_deref().and_then(voltget_core::disk::free_space))) {
                facts.short_of_space = free < remaining.max(1);
            }
        }
        advice::advise(&facts)
    }

    pub async fn advice(&self, id: DownloadId) -> ApiResult<advice::Advice> {
        let (facts, destination, remaining) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            (Self::advice_facts(job), job.destination.clone(), job.total_bytes.unwrap_or(0).saturating_sub(job.downloaded_bytes))
        };
        Ok(self.advise_with(facts, &destination, remaining))
    }

    // ── sources ────────────────────────────────────────────────────────────

    /// Add another address for a download. Its identity is checked when it
    /// is needed (`check_sources`), never assumed.
    ///
    /// A `user:password@` in the address is its own login for that mirror:
    /// taken out of the address (which is stored without it) and sealed with
    /// the download's other secrets.
    pub async fn add_source(&self, id: DownloadId, url: &str) -> ApiResult<u32> {
        let (url, login) = crate::credentials::lift_mirror_userinfo(url)?;
        let sid = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.torrent.is_some() || job.request.media.is_some() {
                return Err(invalid("only a file download can have other addresses"));
            }
            let now = crate::unix_now();
            let s = job.sources.get_or_insert_with(|| sources::Sources::new(&job.request.url, now));
            let sid = s.add(&url, sources::AddedBy::User, now).map_err(invalid)?;
            if let Some(l) = login {
                job.mirror_logins.insert(sid, l);
            }
            sid
        };
        self.changed().await?;
        Ok(sid)
    }

    /// Look at every other source now and say how each compares with the
    /// download. Nothing is downloaded and nothing switches.
    pub async fn check_sources(&self, id: DownloadId) -> ApiResult<sources::Sources> {
        let (candidates, reference, confirmed, private) = self.failover_inputs(id).await?;
        for (sid, url) in candidates {
            let (compat, seen) = self.judge_source(id, sid, &url, &reference, confirmed.contains(&sid), private).await;
            self.note_source(id, sid, compat, seen).await;
        }
        self.changed().await?;
        let inner = self.inner.lock().await;
        Ok(inner.jobs.get(&id).and_then(|j| j.sources.clone()).unwrap_or_default())
    }

    /// Switch a download to another of its sources, by the user's choice. A
    /// source whose identity is established resumes what is on disk; one
    /// that is not is only used from the start, and only with `restart`.
    pub async fn use_source(&self, id: DownloadId, source: u32, restart: bool) -> ApiResult<()> {
        let compat = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.state.is_active() {
                return Err(invalid("pause the download before changing its source"));
            }
            let s = job.sources.as_ref().ok_or_else(|| invalid("that download has no other addresses"))?;
            s.list.iter().find(|m| m.id == source).map(|m| m.compatibility).ok_or_else(|| invalid("there is no such address"))?
        };
        if compat == sources::Compatibility::Different {
            return Err(invalid("that address holds a different file"));
        }
        let resume = compat.can_resume() || source == 0;
        if !resume && !restart {
            return Err(invalid("that address cannot be shown to hold the same file; it can only be used from the start"));
        }
        if !resume {
            self.discard_partial(id).await;
        }
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                let at = job.downloaded_bytes;
                if let Some(s) = job.sources.as_mut() {
                    s.switch_to(source, None, resume, at, crate::unix_now());
                }
                // round 97 (E7): its data was discarded: the row starts from nothing
                if !resume {
                    job.downloaded_bytes = 0;
                    job.range_map = None;
                }
            }
        }
        self.journal.record(Some(id.0), EventKind::SourceChanged, None, Some(if resume { "the user chose another source" } else { "the user chose another source; starting over" }));
        self.persist().await?;
        self.start_download(id).await
    }

    async fn failover_inputs(&self, id: DownloadId) -> ApiResult<(Vec<(u32, String)>, sources::Reference, Vec<u32>, bool)> {
        let inner = self.inner.lock().await;
        let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
        let s = job.sources.as_ref().ok_or_else(|| invalid("that download has no other addresses"))?;
        let candidates = s.list.iter().filter(|m| m.id != s.active && m.id != 0 || (m.id == 0 && s.active != 0)).map(|m| (m.id, m.url.clone())).collect();
        let confirmed = s.list.iter().filter(|m| m.confirmed).map(|m| m.id).collect();
        Ok((candidates, reference_of(job), confirmed, job.request.source.is_some()))
    }

    /// A mirror's own request context: its own login (from its address or
    /// saved for its site), or the Windows logon where the policy offers it
    /// there; never the download's cookie, login, `Authorization` or headers.
    async fn mirror_context(&self, id: DownloadId, sid: u32, url: &str, from_web: bool) -> Option<voltget_core::net::context::RequestContext> {
        let mut ctx = voltget_core::net::context::RequestContext::for_url(url).ok()?;
        let (own, sign_in) = {
            let inner = self.inner.lock().await;
            let own = inner.jobs.get(&id).and_then(|j| j.mirror_logins.get(&sid).cloned());
            (own, inner.settings.windows_sign_in.clone())
        };
        let login = match own {
            Some(l) => Some(voltget_core::net::auth::Login { username: l.username, password: l.password }),
            None => self.site_login_for(url).await,
        };
        ctx.integrated = crate::credentials::windows_identity(url, login.as_ref(), &sign_in);
        ctx.login = login;
        // Judged under the rules the source gets when it starts (O-NET-D1):
        // never a step down to plain HTTP; from the web never this computer,
        // and typed, this computer only when the mirror's own address is.
        ctx.insecure_redirects = voltget_core::net::context::InsecureRedirects::Refuse;
        if from_web {
            ctx.local_destinations = voltget_core::net::context::LocalDestinations::Deny;
        } else {
            self.confine_to_typed_host(&mut ctx, &crate::CreateDownloadRequest::new(url.to_string(), "")).await;
        }
        Some(ctx)
    }

    /// Probe one source with its own context and judge it. When nothing else
    /// proves or disproves it but it is the same size and serves ranges, its
    /// content is compared with what is already on disk (`fingerprint`).
    async fn judge_source(
        &self,
        id: DownloadId,
        sid: u32,
        url: &str,
        reference: &sources::Reference,
        confirmed: bool,
        from_web: bool,
    ) -> (sources::Compatibility, Option<sources::Seen>) {
        let Some(ctx) = self.mirror_context(id, sid, url, from_web).await else { return (sources::Compatibility::Unknown, None) };
        let outcome = match self.probe_with(url, ctx.clone()).await {
            Ok(o) => o,
            Err(_) => return (sources::Compatibility::Unknown, None),
        };
        let seen = seen_of(&outcome.identity);
        let mut compat = sources::judge(reference, &seen, confirmed);
        let same_size = reference.seen.as_ref().and_then(|r| r.size).is_some_and(|s| Some(s) == seen.size);
        if compat == sources::Compatibility::Unproven && same_size && outcome.range_support.allows_segmentation() {
            match self.fingerprint(id, url, ctx, outcome.identity.size).await {
                Some(true) => compat = sources::Compatibility::SameByFingerprint,
                Some(false) => compat = sources::Compatibility::Different,
                None => {}
            }
        }
        (compat, Some(seen))
    }

    /// Compare samples of what is already on disk with the same ranges from
    /// `url`: up to [`FINGERPRINT_SAMPLES`] windows of [`FINGERPRINT_WINDOW`]
    /// bytes, spread over the committed ranges with a random offset (so a
    /// server cannot know in advance which bytes are compared). `Some(true)`
    /// when every window matched byte for byte, `Some(false)` when any did
    /// not (a different file, whatever else it claims), `None` when too
    /// little is on disk or the mirror could not be read.
    async fn fingerprint(&self, id: DownloadId, url: &str, ctx: voltget_core::net::context::RequestContext, size: u64) -> Option<bool> {
        let (destination, staging) = self.staging_of(id).await?;
        let manifest = staging
            .resume_store(&destination)
            .load_with_written(voltget_core::resume::BootStamp::current())
            .await
            .ok()
            .flatten()?;
        if manifest.identity.size != size {
            return None;
        }
        let windows = sample_windows(&manifest.committed, FINGERPRINT_WINDOW, FINGERPRINT_SAMPLES, rand::random());
        if windows.len() < 2 {
            return None;
        }
        let part = staging.part_path(&destination);
        for (start, len) in windows {
            let local = {
                let part = part.clone();
                tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                    use std::io::{Read, Seek};
                    let mut f = std::fs::File::open(&part)?;
                    f.seek(std::io::SeekFrom::Start(start))?;
                    let mut buf = vec![0u8; len as usize];
                    f.read_exact(&mut buf)?;
                    Ok(buf)
                })
                .await
                .ok()?
                .ok()?
            };
            let remote = self.fetch_range_with(url, ctx.clone(), start, start + len - 1).await.ok()?;
            if remote.as_ref() != local.as_slice() {
                tracing::info!(id = %id, offset = start, "a mirror's bytes differ from what is on disk: a different file");
                return Some(false);
            }
        }
        Some(true)
    }

    /// Before resuming a download whose server proved its identity only
    /// weakly — a `Last-Modified`, a weak `ETag`, or nothing at all beside
    /// its length — whether the bytes on disk are still the bytes the server
    /// serves: the same fingerprint a mirror is judged by. `true` only when
    /// every sampled window matched. Not asked when there is no partial
    /// file, when the validator is a strong `ETag` (it proves itself), or,
    /// with no validator, when the server did not serve ranges (then nothing
    /// can be resumed anyway). File hosts such as MediaFire send no
    /// validator; without this every Pause there restarted from zero.
    pub(crate) async fn weak_resume_proof(&self, id: DownloadId, url: &str, ctx: voltget_core::net::context::RequestContext, destination: &std::path::Path) -> bool {
        use voltget_core::probe::Validator;
        let Some((_, staging)) = self.staging_of(id).await else { return false };
        let Ok(Some(manifest)) = staging
            .resume_store(destination)
            .load_with_written(voltget_core::resume::BootStamp::current())
            .await
        else {
            return false;
        };
        let weak = match manifest.identity.validator {
            Validator::LastModified(_) | Validator::Weak(_) => true,
            Validator::None => manifest.identity.range_capable,
            Validator::Strong(_) => false,
        };
        if manifest.committed.total_bytes() == 0 || !weak {
            return false;
        }
        let proven = self.fingerprint(id, url, ctx, manifest.identity.size).await == Some(true);
        tracing::info!(
            id = %id,
            committed = manifest.bytes_committed,
            ranges = manifest.committed.iter().count(),
            validator = manifest.identity.validator.describe(),
            proven,
            "resume: sampled the partial file against the server"
        );
        proven
    }

    async fn note_source(&self, id: DownloadId, sid: u32, compat: sources::Compatibility, seen: Option<sources::Seen>) {
        let mut inner = self.inner.lock().await;
        if let Some(src) = inner.jobs.get_mut(&id).and_then(|j| j.sources.as_mut()).and_then(|s| s.get_mut(sid)) {
            src.compatibility = compat;
            if seen.is_some() {
                src.seen = seen;
            }
        }
    }

    /// After a failure another source could get around: find a source that
    /// is the same file, switch to it and resume. Never picks one whose
    /// identity is not established.
    pub(crate) async fn fail_over(&self, id: DownloadId, code: ErrorCode) {
        let Ok((candidates, reference, confirmed, private)) = self.failover_inputs(id).await else { return };
        for (sid, url) in candidates {
            let (compat, seen) = self.judge_source(id, sid, &url, &reference, confirmed.contains(&sid), private).await;
            self.note_source(id, sid, compat, seen).await;
            let plan = {
                let inner = self.inner.lock().await;
                let Some(job) = inner.jobs.get(&id) else { return };
                if job.state != DownloadState::Failed {
                    return;
                }
                job.sources.as_ref().and_then(|s| s.plan(code, true))
            };
            if let Some(plan) = plan {
                {
                    let mut inner = self.inner.lock().await;
                    if let Some(job) = inner.jobs.get_mut(&id) {
                        let at = job.downloaded_bytes;
                        if let Some(s) = job.sources.as_mut() {
                            s.switch_to(plan.to, Some(code), plan.resume, at, crate::unix_now());
                        }
                    }
                }
                let host = rules::host_of(&url).unwrap_or_default();
                let detail = (!self.is_private(id).await).then(|| format!("moved to {host}"));
                self.journal.record(Some(id.0), EventKind::SourceChanged, Some(&code_name(code)), detail.as_deref());
                let _ = self.persist().await;
                if let Err(e) = self.start_download(id).await {
                    tracing::warn!(id = %id, error = %e, "a download could not be restarted on another source");
                }
                return;
            }
        }
        let _ = self.persist().await;
    }

    pub async fn remove_source(&self, id: DownloadId, source: u32) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            job.sources.as_mut().ok_or_else(|| invalid("that download has no other addresses"))?.remove(source).map_err(invalid)?;
        }
        self.changed().await
    }

    // ── Refresh Download Address (ENG-045, GUI-120) ───────────────────────

    /// Check a new link for a download whose own link no longer works (a
    /// signed link past its time, a page that hands out a new address each
    /// visit). Nothing changes yet: the link is asked about as the download
    /// would ask, judged against what the download already has, and kept for
    /// [`Self::apply_refresh`] for [`REFRESH_CHECK_FOR`].
    ///
    /// `browser` is what the browser sent with the link when the user took it
    /// from there again (re-captured): its cookie, referrer and user agent,
    /// sealed and scoped to the link's origin as a download's are. Without it,
    /// the link is asked with the download's own request on the same site,
    /// and with none of its credentials anywhere else (as a mirror is).
    ///
    /// The verdict is the mirrors' (`sources::judge`): the same file by a
    /// checksum the user gave, by the same strong version tag, or by samples
    /// of what is on disk fetched again and compared byte for byte; a file of
    /// another size is a different file; anything else is unproven, and can
    /// only start over.
    pub async fn check_refresh(&self, id: DownloadId, url: &str, browser: Option<crate::ProbeContext>) -> ApiResult<sources::RefreshCheck> {
        let url = url.trim().to_string();
        let parsed = url::Url::parse(&url).map_err(|_| invalid("enter an http, https or ftp link"))?;
        if !matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps" | "ftpes") {
            return Err(invalid("enter an http, https or ftp link"));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(invalid("a link with a user name in it cannot be used here; save the site's login instead"));
        }
        let (reference, own, from_web) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.torrent.is_some() || job.request.media.is_some() {
                return Err(invalid("only a file download's link can be refreshed"));
            }
            if job.state == DownloadState::Completed {
                return Err(invalid("that download has finished"));
            }
            if job.state.is_active() {
                return Err(invalid("pause the download before refreshing its link"));
            }
            (reference_of(job), job.request.clone(), job.request.source.is_some())
        };
        if url == own.url {
            return Err(invalid("that is the address the download already has"));
        }
        let given = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        let browser = browser.filter(|b| given(&b.referrer) || given(&b.cookie) || given(&b.user_agent));
        let mut ctx = match &browser {
            Some(b) => self.probe_context(&url, b, None).await?,
            None => {
                let mut asked = own.clone();
                asked.url = url.clone();
                if crate::credentials::origin_of(&url).ok() != crate::credentials::origin_of(&own.url).ok() {
                    asked.cookie = None;
                    asked.authorization = None;
                    asked.headers = Vec::new();
                    asked.login = None;
                }
                let sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
                crate::request_context(&asked, self.site_login_for(&url).await, &sign_in)?
            }
        };
        // As a mirror is judged (O-NET-D1): never a step down to plain HTTP;
        // from the web never this computer, typed this computer only when
        // the new link's own address is.
        ctx.insecure_redirects = voltget_core::net::context::InsecureRedirects::Refuse;
        // A link the browser sent for another host is a page's choice, as any
        // link from the web is (run-2 leads 1 and 2).
        if from_web || (browser.is_some() && rules::host_of(&url) != rules::host_of(&own.url)) {
            ctx.local_destinations = voltget_core::net::context::LocalDestinations::Deny;
        } else {
            self.confine_to_typed_host(&mut ctx, &CreateDownloadRequest::new(url.clone(), "")).await;
        }
        let (compat, seen, reason) = match self.probe_with(&url, ctx.clone()).await {
            Ok(outcome) => {
                let seen = seen_of(&outcome.identity);
                let mut compat = sources::judge(&reference, &seen, false);
                let same_size = reference.seen.as_ref().and_then(|r| r.size).is_some_and(|s| Some(s) == seen.size);
                if compat == sources::Compatibility::Unproven && same_size && outcome.range_support.allows_segmentation() {
                    match self.fingerprint(id, &url, ctx, outcome.identity.size).await {
                        Some(true) => compat = sources::Compatibility::SameByFingerprint,
                        Some(false) => compat = sources::Compatibility::Different,
                        None => {}
                    }
                }
                (compat, Some(seen), None)
            }
            Err(e) => (sources::Compatibility::Unknown, None, Some(e.to_string())),
        };
        let size = seen.as_ref().and_then(|s| s.size);
        let mut pending = self.refresh_pending.lock().unwrap();
        pending.retain(|_, p| p.at.elapsed() < REFRESH_CHECK_FOR);
        pending.insert(id, PendingRefresh { url, browser, compat, seen, at: std::time::Instant::now() });
        Ok(sources::RefreshCheck { compatibility: compat, size, reason })
    }

    /// Use the link [`Self::check_refresh`] judged: it becomes the download's
    /// own address, with what the browser sent with it, and the download
    /// starts. Shown to be the same file, it continues from what is on disk
    /// (the identity evidence goes with it, so the engine resumes on it, as
    /// for a mirror); otherwise only with `restart`, from the beginning, what
    /// is on disk discarded first. A different file is refused, and nothing
    /// changes.
    pub async fn apply_refresh(&self, id: DownloadId, restart: bool) -> ApiResult<()> {
        let pending = self.refresh_pending.lock().unwrap().remove(&id).ok_or_else(|| invalid("check the new link first"))?;
        if pending.at.elapsed() >= REFRESH_CHECK_FOR {
            return Err(invalid("that check is too old: check the link again"));
        }
        if pending.compat == sources::Compatibility::Different {
            return Err(invalid("that link holds a different file"));
        }
        let resume = pending.compat.can_resume();
        if !resume && !restart {
            let compat = pending.compat;
            self.refresh_pending.lock().unwrap().insert(id, pending);
            return Err(invalid(if compat == sources::Compatibility::Unknown {
                "that link could not be checked; it can only be used from the start"
            } else {
                "that link cannot be shown to hold the same file; it can only be used from the start"
            }));
        }
        {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.state.is_active() {
                return Err(invalid("pause the download before refreshing its link"));
            }
        }
        if !resume {
            self.discard_partial(id).await;
        }
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let old = job.request.url.clone();
            // The partial file stays known by the address it was started
            // under, whatever the link is now; starting over starts a new one.
            job.resume_as = if resume { Some(job.resume_as.take().unwrap_or_else(|| old.clone())) } else { None };
            refreshed_request(&mut job.request, &pending.url, pending.browser.as_ref());
            job.final_url = None;
            job.error = None;
            let now = crate::unix_now();
            let at = job.downloaded_bytes;
            let s = job.sources.get_or_insert_with(|| sources::Sources::new(&old, now));
            if let Some(src) = s.get_mut(0) {
                src.url = pending.url.clone();
                src.compatibility = pending.compat;
                if pending.seen.is_some() {
                    src.seen = pending.seen.clone();
                }
            }
            s.switch_to(0, None, resume, at, now);
            // round 97 (E7): its data was discarded: the row starts from nothing
            if !resume {
                job.downloaded_bytes = 0;
                job.range_map = None;
            }
        }
        self.journal.record(
            Some(id.0),
            EventKind::SourceChanged,
            None,
            Some(if resume { "the user refreshed the download's link" } else { "the user refreshed the download's link; starting over" }),
        );
        self.persist().await?;
        self.start_download(id).await
    }

    /// The Refresh dialog closed without using its link: what it checked
    /// (and the browser's cookie with it) is forgotten.
    pub fn cancel_refresh(&self, id: DownloadId) {
        self.refresh_pending.lock().unwrap().remove(&id);
    }

    /// The page a download's link came from, to take the link from again:
    /// its referrer when that is a web page other than the link itself.
    pub async fn refresh_page(&self, id: DownloadId) -> Option<String> {
        let inner = self.inner.lock().await;
        let job = inner.jobs.get(&id)?;
        let page = job.request.referer.as_deref()?.trim();
        let u = url::Url::parse(page).ok()?;
        (matches!(u.scheme(), "http" | "https") && page != job.request.url).then(|| page.to_string())
    }

    /// The sites a re-captured link for this download may come from: its
    /// link's, where that led, and its page's (registrable part).
    pub async fn refresh_sites(&self, id: DownloadId) -> Vec<String> {
        let inner = self.inner.lock().await;
        let Some(job) = inner.jobs.get(&id) else { return Vec::new() };
        let mut sites: Vec<String> = [Some(job.request.url.as_str()), job.final_url.as_deref(), job.request.referer.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|u| url::Url::parse(u).ok()?.host_str().map(voltget_core::source::page::site_of))
            .collect();
        sites.sort();
        sites.dedup();
        sites
    }

    // ── export, import, backup, restore ────────────────────────────────────

    pub async fn export(&self) -> portable::ExportDocument {
        let inner = self.inner.lock().await;
        let downloads = inner
            .jobs
            .values()
            .map(|j| portable::ExportedDownload {
                id: j.id.0,
                url: portable::strip_userinfo(&j.shown_url()),
                file_name: j.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                folder: j.destination.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                state: code_state(j.state),
                size: j.total_bytes,
                created_unix: j.created_at_unix,
                completed_unix: j.completed_at_unix,
                category: j.category.clone(),
                tags: j.tags.clone(),
                sha256: j.sha256.clone(),
                mirrors: j
                    .sources
                    .as_ref()
                    .map(|s| s.list.iter().filter(|m| m.id != 0).map(|m| portable::strip_userinfo(&m.url)).collect())
                    .unwrap_or_default(),
                had_credentials: j.request.cookie.is_some()
                    || j.request.login.is_some()
                    || j.request.authorization.is_some()
                    || !j.request.headers.is_empty(),
            })
            .collect();
        portable::ExportDocument {
            format: portable::EXPORT_FORMAT.into(),
            version: portable::FORMAT_VERSION,
            created_unix: crate::unix_now(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            downloads,
            categories: serde_json::to_value(&inner.categories).unwrap_or_default(),
            queues: serde_json::to_value(&inner.queues).unwrap_or_default(),
            schedule: serde_json::to_value(&inner.schedule).unwrap_or_default(),
            rules: serde_json::to_value(&inner.rules).unwrap_or_default(),
            organization: serde_json::to_value(&inner.organization).unwrap_or_default(),
        }
    }

    /// A browser download that finished as a `.torrent` file goes on to the
    /// torrent flow (ENG-087): only one the browser handed over (a click on a
    /// `.torrent` link), named `.torrent` or sent as `application/x-bittorrent`,
    /// no larger than a torrent file can be, and that reads as a torrent (a
    /// site's error page saved under that name does not).
    async fn announce_captured_torrent(&self, id: DownloadId) {
        let path = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return };
            let from_browser = job.request.source.as_ref().is_some_and(|s| s.kind == crate::DownloadSourceKind::BrowserHandoff);
            let named = job.destination.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
            let typed = job.request.mime_hint.as_deref().is_some_and(|m| m.trim().eq_ignore_ascii_case("application/x-bittorrent"));
            if !from_browser || !(named || typed) || job.torrent.is_some() {
                return;
            }
            job.destination.clone()
        };
        let small = tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file() && m.len() <= voltget_torrent::input::MAX_TORRENT_BYTES as u64);
        if !small {
            return;
        }
        let Ok(bytes) = tokio::fs::read(&path).await else { return };
        if crate::TorrentMetadata::from_bytes(&bytes).is_err() {
            tracing::info!(%id, "a browser download named as a torrent is not one; it stays a download");
            return;
        }
        self.emit(CoreEvent::TorrentCaptured { id, path: path.to_string_lossy().into_owned() });
    }

    /// What importing an IDM download list (`.ef2`) would add, without
    /// adding anything (ENG-076).
    pub async fn plan_import_idm(&self, bytes: &[u8]) -> ApiResult<crate::ef2::Ef2Plan> {
        let items = crate::ef2::parse(bytes).map_err(invalid)?;
        let existing: Vec<String> = self.inner.lock().await.jobs.values().filter(|j| j.predownload.is_none()).map(|j| j.request.url.clone()).collect();
        Ok(crate::ef2::plan(&items, &existing).1)
    }

    /// Import an IDM download list: its new addresses as downloads that wait
    /// to be started, each with its referer, file name and User-Agent. Its
    /// saved logins and cookies only when `with_credentials` (the user asked
    /// for them); they are then sealed like every download's. Nothing starts.
    pub async fn import_idm(&self, bytes: &[u8], with_credentials: bool) -> ApiResult<ImportReport> {
        let items = crate::ef2::parse(bytes).map_err(invalid)?;
        let existing: Vec<String> = self.inner.lock().await.jobs.values().filter(|j| j.predownload.is_none()).map(|j| j.request.url.clone()).collect();
        let (adds, plan) = crate::ef2::plan(&items, &existing);
        let mut report = ImportReport { already_here: plan.already_here, invalid: plan.invalid + plan.over_limit, ..Default::default() };
        let reqs: Vec<CreateDownloadRequest> = adds
            .into_iter()
            .map(|item| {
                // The login written into an address is a credential too.
                let url = if with_credentials { item.url } else { crate::batch::redacted(&item.url) };
                let mut req = CreateDownloadRequest::new(url, "");
                req.source = Some(crate::DownloadSource { kind: crate::DownloadSourceKind::Imported, browser: None, private: false });
                req.referer = item.referer;
                req.file_name = item.file_name;
                req.user_agent = item.user_agent;
                req.start_immediately = false;
                if with_credentials {
                    req.cookie = item.cookie;
                    if let (Some(username), Some(password)) = (item.username, item.password) {
                        req.login = Some(crate::dto::LoginRequest { username, password });
                    }
                }
                req
            })
            .collect();
        for r in self.create_downloads(reqs).await {
            match r {
                Ok(id) => report.created.push(id),
                Err(_) => report.failed += 1,
            }
        }
        self.changed().await?;
        Ok(report)
    }

    /// What importing an export would add, without adding anything.
    pub async fn plan_import(&self, bytes: &[u8]) -> ApiResult<portable::ImportPlan> {
        let doc = portable::read_export(bytes).map_err(invalid)?;
        let existing: Vec<String> = self.inner.lock().await.jobs.values().filter(|j| j.predownload.is_none()).map(|j| j.request.url.clone()).collect();
        Ok(portable::plan_import(&doc, &existing))
    }

    /// Import an export: its new addresses as downloads that wait to be
    /// started, their tags, the tag list and saved filters, and its rules
    /// (each disabled until the user turns it on: an imported rule can move
    /// files, and must be read first).
    pub async fn import(&self, bytes: &[u8]) -> ApiResult<ImportReport> {
        let doc = portable::read_export(bytes).map_err(invalid)?;
        let (existing, categories): (Vec<String>, Vec<String>) = {
            let inner = self.inner.lock().await;
            // A download's category is the category's id.
            (inner.jobs.values().filter(|j| j.predownload.is_none()).map(|j| j.request.url.clone()).collect(), inner.categories.list().iter().map(|c| c.id.clone()).collect())
        };
        let plan = portable::plan_import(&doc, &existing);
        let mut report = ImportReport { already_here: plan.already_here.len(), invalid: plan.invalid.len(), ..Default::default() };
        let reqs: Vec<CreateDownloadRequest> = plan
            .new
            .iter()
            .map(|&i| {
                let d = &doc.downloads[i];
                // Someone else's folder is used only if a rule could use it
                // and it is not a network share; otherwise the download
                // folder. Its address is trusted no more than a web page's.
                let folder = if portable::folder_from_elsewhere_ok(&d.folder) { d.folder.clone() } else { String::new() };
                let mut req = CreateDownloadRequest::new(d.url.clone(), folder);
                req.source = Some(crate::DownloadSource { kind: crate::DownloadSourceKind::Imported, browser: None, private: false });
                req.file_name = (!d.file_name.is_empty()).then(|| portable::name_from_elsewhere(&d.file_name));
                req.category = categories.iter().find(|c| c.eq_ignore_ascii_case(&d.category)).cloned();
                req.tags = d.tags.clone();
                req.mirrors = d.mirrors.clone();
                req.start_immediately = false;
                req
            })
            .collect();
        for r in self.create_downloads(reqs).await {
            match r {
                Ok(id) => report.created.push(id),
                Err(_) => report.failed += 1,
            }
        }
        // Rules, disabled; the tag list and saved filters, merged by name.
        {
            let mut inner = self.inner.lock().await;
            if let Ok(book) = serde_json::from_value::<rules::RuleBook>(doc.rules.clone()) {
                for r in book.repaired().rules() {
                    // A rule already here (same name, tests and actions) is
                    // not added again when the same export comes back.
                    if inner.rules.rules().iter().any(|x| x.name == r.name && x.conditions == r.conditions && x.actions == r.actions && x.match_all == r.match_all) {
                        continue;
                    }
                    let input = RuleInput {
                        name: r.name.clone(),
                        enabled: false,
                        priority: r.priority,
                        match_all: r.match_all,
                        conditions: r.conditions.clone(),
                        actions: r.actions.clone(),
                        stop: r.stop,
                    };
                    if inner.rules.add(input).is_ok() {
                        report.rules += 1;
                    }
                }
            }
            if let Ok(org) = serde_json::from_value::<Organization>(doc.organization.clone()) {
                let org = org.repaired();
                for t in org.tags {
                    let _ = inner.organization.set_tag_info(t);
                }
                // Saved filters by name: one already here keeps its own.
                for f in org.filters {
                    if !inner.organization.filters.iter().any(|x| x.name.eq_ignore_ascii_case(&f.name)) && inner.organization.save_filter(None, &f.name, f.query, f.group_by).is_ok() {
                        report.filters += 1;
                    }
                }
            }
        }
        self.changed().await?;
        Ok(report)
    }

    /// A backup: the store as written, the roll-up, and the UI settings the
    /// shell passes in. Credentials only on request, and only sealed.
    pub async fn backup(&self, include_credentials: bool, ui: serde_json::Value) -> ApiResult<Vec<u8>> {
        self.persist().await?;
        let store_path = self.config.state_dir.join(crate::STATE_FILE);
        let store: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&store_path).await.map_err(|e| CoreApiError::Store(e.to_string()))?)
            .map_err(|e| CoreApiError::Store(e.to_string()))?;
        let analytics = serde_json::to_value(&*self.rollup.lock().unwrap()).unwrap_or_default();
        let env = portable::make_backup(store, analytics, ui, include_credentials, env!("CARGO_PKG_VERSION"), crate::unix_now());
        serde_json::to_vec_pretty(&env).map_err(|e| CoreApiError::Store(e.to_string()))
    }

    fn check_backup(&self, bytes: &[u8], current: &serde_json::Value) -> ApiResult<(portable::BackupEnvelope, portable::RestorePlan)> {
        // The download folder the user set in Options, else VoltGet's default.
        let default_dir = current
            .pointer("/settings/download_dir")
            .and_then(serde_json::Value::as_str)
            .filter(|d| !d.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.config.default_download_dir.to_string_lossy().into_owned());
        portable::plan_restore(bytes, Some(current), crate::CONTRACT_VERSION, &default_dir, |j| {
            crate::recovery::record::<JobRecord>(j.clone(), &[("state", || serde_json::json!("paused"))], &mut Vec::new()).is_ok()
        })
        .map_err(invalid)
    }

    /// The store as it is on disk now: what a restore is compared with, and
    /// where a backup from elsewhere takes this VoltGet's own settings from.
    async fn current_store(&self) -> ApiResult<serde_json::Value> {
        self.persist().await?;
        let path = self.config.state_dir.join(crate::STATE_FILE);
        let bytes = tokio::fs::read(&path).await.map_err(|e| CoreApiError::Store(e.to_string()))?;
        serde_json::from_slice(&bytes).map_err(|e| CoreApiError::Store(e.to_string()))
    }

    /// What restoring a backup would change. Nothing is replaced.
    pub async fn plan_restore(&self, bytes: &[u8]) -> ApiResult<portable::RestorePlan> {
        let current = self.current_store().await?;
        Ok(self.check_backup(bytes, &current)?.1)
    }

    /// Check a backup and stage it; it replaces the current state at the
    /// next start, after that state is copied aside.
    pub async fn stage_restore(&self, bytes: &[u8]) -> ApiResult<portable::RestorePlan> {
        let current = self.current_store().await?;
        let (env, plan) = self.check_backup(bytes, &current)?;
        portable::stage_restore(&self.config.state_dir, &env).map_err(|e| CoreApiError::Store(e.to_string()))?;
        Ok(plan)
    }

    /// What this start did with a staged restore, if anything.
    pub fn restore_applied(&self) -> Option<portable::RestoreApplied> {
        self.restore_applied.clone()
    }
}

/// Bytes in one window of a content fingerprint.
pub const FINGERPRINT_WINDOW: u64 = 64 * 1024;
/// Windows compared, at most.
pub const FINGERPRINT_SAMPLES: usize = 4;

/// Windows of the committed ranges to compare: the engine's sampler, the
/// same one a network's own link is proven with (`voltget_core::source`).
pub(crate) use voltget_core::source::sample_windows;

/// What a probe saw, as the source model keeps it. Weak validators prove
/// nothing about bytes and are not kept.
fn seen_of(identity: &voltget_core::probe::ResourceIdentity) -> sources::Seen {
    use voltget_core::probe::Validator;
    let (strong_etag, last_modified) = match &identity.validator {
        Validator::Strong(v) => (Some(v.clone()), None),
        Validator::LastModified(v) => (None, Some(v.clone())),
        _ => (None, None),
    };
    sources::Seen { size: Some(identity.size), strong_etag, last_modified, at_unix: crate::unix_now() }
}

/// How long a checked link may wait for Refresh Download Address to use it.
pub const REFRESH_CHECK_FOR: Duration = Duration::from_secs(10 * 60);

/// A download's request, once Refresh Download Address gave it `url`
/// (with what the `browser` sent for it, when the link was taken from there).
///
/// - What the browser sent with the new link is the download's request now:
///   its fresh cookie, the page, its user agent.
/// - Another origin gets none of the old one's credentials, whoever gave the
///   link: not the download's login, its `Authorization` value or its own
///   headers (run-2 lead 2: the browser's link used to keep them).
/// - A link the browser sent for another host was chosen by a page, not by
///   the user, and the download is one from the web from then on: no Windows
///   logon for looking like an intranet site, never this computer (run-2
///   lead 1). On the same host the user's own choice of that host stands.
fn refreshed_request(req: &mut CreateDownloadRequest, url: &str, browser: Option<&crate::ProbeContext>) {
    let moved = crate::credentials::origin_of(url).ok() != crate::credentials::origin_of(&req.url).ok();
    let other_host = rules::host_of(url) != rules::host_of(&req.url);
    req.url = url.to_string();
    if let Some(b) = browser {
        let given = |v: &Option<String>| v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        req.cookie = given(&b.cookie);
        req.referer = given(&b.referrer);
        req.user_agent = given(&b.user_agent);
        if other_host && req.source.is_none() {
            req.source = Some(crate::DownloadSource { kind: crate::DownloadSourceKind::BrowserAdd, browser: None, private: false });
        }
    } else if moved {
        req.cookie = None;
    }
    if moved {
        req.authorization = None;
        req.headers = Vec::new();
        req.login = None;
    }
}

/// A new link Refresh Download Address checked, until it is used or the
/// dialog closes. In memory only: it may hold the browser's cookie.
pub(crate) struct PendingRefresh {
    url: String,
    browser: Option<crate::ProbeContext>,
    compat: sources::Compatibility,
    seen: Option<sources::Seen>,
    at: std::time::Instant,
}

/// The download itself, as the reference a mirror is judged against: what
/// its first source was seen to be, and whether a checksum the user gave
/// will check the result.
fn reference_of(job: &JobRecord) -> sources::Reference {
    let v = job.validator.as_deref().unwrap_or_default();
    let (strong_etag, last_modified) = if let Some(e) = v.strip_prefix("strong etag ") {
        (Some(e.to_string()), None)
    } else if let Some(d) = v.strip_prefix("last-modified ") {
        (None, Some(d.to_string()))
    } else {
        (None, None)
    };
    let trusted_checksum = job.checksum.as_ref().is_some_and(|c| c.spec.trust == crate::ChecksumTrust::User);
    // A download whose first address never answered knows no size of its
    // own. With a trusted checksum to hold the result to, the size the
    // request stated (a Metalink's <size>) stands in for it: a mirror of that
    // size may start it, and the checksum proves what it served.
    let size = job.total_bytes.or(if trusted_checksum { job.request.size_hint.filter(|s| *s > 0) } else { None });
    sources::Reference {
        seen: Some(sources::Seen { size, strong_etag, last_modified, at_unix: 0 }),
        trusted_checksum,
    }
}

fn code_state(s: DownloadState) -> String {
    serde_json::to_value(s).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// Validate a request's Stage B parts and turn them into what the record
/// keeps: tags cleaned, mirrors checked, the checksum validated.
/// A mirror's `user:password@` is taken out of its address and returned as
/// that mirror's own login, by source id, for sealing.
#[allow(clippy::type_complexity)]
pub(crate) fn vault_parts(
    req: &mut CreateDownloadRequest,
) -> ApiResult<(Vec<String>, Option<sources::Sources>, Option<crate::ChecksumRecord>, std::collections::BTreeMap<u32, crate::dto::LoginRequest>)> {
    let mut mirror_logins = std::collections::BTreeMap::new();
    let mut tags = Vec::new();
    organize::edit_tags(&mut tags, &req.tags, &[]).map_err(invalid)?;
    req.tags = tags.clone();
    let now = crate::unix_now();
    let sources = if req.mirrors.is_empty() {
        None
    } else {
        if req.torrent.is_some() || req.media.is_some() {
            return Err(invalid("only a file download can have other addresses"));
        }
        let mut s = sources::Sources::new(&req.url, now);
        let mut kept = Vec::with_capacity(req.mirrors.len());
        for m in &req.mirrors {
            let (url, login) = crate::credentials::lift_mirror_userinfo(m)?;
            let sid = s.add(&url, sources::AddedBy::User, now).map_err(invalid)?;
            if let Some(l) = login {
                mirror_logins.insert(sid, l);
            }
            kept.push(url);
        }
        // The request keeps the addresses without their logins.
        req.mirrors = kept;
        Some(s)
    };
    let spec = match (req.checksum.clone(), req.expected_sha256.clone()) {
        (Some(spec), _) => Some(spec.validated().map_err(invalid)?),
        (None, Some(sha)) => Some(crate::ChecksumSpec { algorithm: crate::ChecksumAlgorithm::Sha256, value: sha, trust: crate::ChecksumTrust::User }.validated().map_err(invalid)?),
        (None, None) => None,
    };
    if let Some(spec) = &spec {
        // Torrents verify every piece themselves; a stream is assembled from
        // segments. A file checksum means nothing for either.
        if req.torrent.is_some() || req.media.is_some() {
            return Err(invalid("a checksum applies to a file download, not a torrent or a stream"));
        }
        req.checksum = Some(spec.clone());
    }
    Ok((tags, sources, spec.map(|spec| crate::ChecksumRecord { spec, verified: None, actual: None, checked_unix: None }), mirror_logins))
}

#[cfg(test)]
mod rule_facts_tests {
    use super::*;
    use std::net::Ipv4Addr;
    use voltget_core::interfaces::{DefaultRoutes, InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

    /// A VPN says nothing about what its traffic costs, so a rule about
    /// metered networks does not hold for it, neither way (A-01: with a VPN
    /// found by its route, "metered: do not start" held every download).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_network_of_unknown_cost_is_not_called_metered() {
        let dir = std::env::temp_dir().join(format!("voltget-a01-metered-{}", std::process::id()));
        for (hint, metered) in [(MeteredHint::Unknown, None), (MeteredHint::LikelyMetered, Some(true)), (MeteredHint::Unmetered, Some(false))] {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("downloads")).unwrap();
            let wg = NetInterface {
                id: InterfaceId::new(40),
                ipv6_if_index: 40,
                name: "WireGuard Tunnel".into(),
                description: "a VPN (test)".into(),
                kind: InterfaceKind::Vpn,
                oper_state: OperState::Up,
                ipv4: vec![Ipv4Addr::new(10, 0, 0, 40)],
                ipv6: vec![],
                has_gateway: true,
                link_speed_bps: None,
                mtu: Some(1420),
                metered_hint: hint,
            };
            let mut cfg = crate::CoreConfig::new(dir.join("state"), dir.join("downloads"));
            cfg.schedule_ticks = false;
            cfg.network_probe = Some(Arc::new(|| true));
            cfg.interfaces = crate::InterfaceSource::Fixed(vec![wg]);
            cfg.route_probe = Some(Arc::new(|| DefaultRoutes { v4: Some(40), v6: None }));
            let core = crate::VoltGetCore::start(cfg).await.unwrap();
            let facts = core.rule_facts(&CreateDownloadRequest::new("https://example.invalid/a.bin", "")).await;
            assert_eq!(facts.metered, metered, "{hint:?}");
            core.shutdown().await.unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;
    use voltget_core::scheduler::{ByteRange, RangeSet};

    #[test]
    fn samples_lie_inside_what_is_on_disk_spread_over_it() {
        let committed = RangeSet::from_unsorted(vec![ByteRange::new(0, 1_000_000), ByteRange::new(3_000_000, 3_500_000)]);
        for seed in [1u64, 7, 99, 12345] {
            let w = sample_windows(&committed, FINGERPRINT_WINDOW, FINGERPRINT_SAMPLES, seed);
            assert_eq!(w.len(), FINGERPRINT_SAMPLES);
            for (start, len) in &w {
                assert!(committed.covers(&ByteRange::new(*start, start + len)), "seed {seed}: {start}+{len} is not on disk");
            }
            assert!(w.iter().any(|(s, _)| *s >= 3_000_000), "seed {seed}: the second range is sampled too: {w:?}");
        }
        // Different seeds sample different bytes.
        assert_ne!(sample_windows(&committed, FINGERPRINT_WINDOW, 4, 1), sample_windows(&committed, FINGERPRINT_WINDOW, 4, 2));
    }

    #[test]
    fn too_little_on_disk_gives_too_few_samples() {
        let small = RangeSet::from_unsorted(vec![ByteRange::new(0, FINGERPRINT_WINDOW - 1)]);
        assert!(sample_windows(&small, FINGERPRINT_WINDOW, 4, 1).is_empty());
        let one = RangeSet::from_unsorted(vec![ByteRange::new(0, FINGERPRINT_WINDOW + 10)]);
        assert_eq!(sample_windows(&one, FINGERPRINT_WINDOW, 4, 1).len(), 1, "one window fits: too few to judge");
    }
}

#[cfg(test)]
mod refreshed_request_tests {
    use super::refreshed_request;
    use crate::{CreateDownloadRequest, DownloadSourceKind, LoginRequest, ProbeContext};

    /// A download with every secret a user can give one for its site.
    fn with_secrets(url: &str) -> CreateDownloadRequest {
        let mut req = CreateDownloadRequest::new(url, "");
        req.cookie = Some("sid=old".into());
        req.authorization = Some("Bearer tok-A".into());
        req.headers = vec![("X-Api-Key".into(), "key-A".into())];
        req.login = Some(LoginRequest { username: "alice".into(), password: "pw-A".into() });
        req
    }

    fn browser() -> ProbeContext {
        ProbeContext { referrer: Some("https://a.example/page".into()), cookie: Some("sid=fresh".into()), user_agent: Some("Browser/1".into()) }
    }

    /// Run-2 lead 2: a link the browser sent for another origin takes none
    /// of the old origin's login, Authorization value or headers with it; it
    /// has only what the browser sent for it.
    #[test]
    fn a_browser_link_on_another_origin_gets_none_of_the_old_credentials() {
        for new in ["https://evil.example/f", "https://a.example:8443/f", "http://a.example/f"] {
            let mut req = with_secrets("https://a.example/f");
            refreshed_request(&mut req, new, Some(&browser()));
            assert_eq!(req.url, new);
            assert!(req.authorization.is_none() && req.headers.is_empty() && req.login.is_none(), "{new}: a secret of the old origin went along");
            assert_eq!(req.cookie.as_deref(), Some("sid=fresh"), "{new}");
            assert_eq!(req.referer.as_deref(), Some("https://a.example/page"));
            assert_eq!(req.user_agent.as_deref(), Some("Browser/1"));
        }
        // and with nothing in what the browser sent, nothing of the old request stays
        let mut req = with_secrets("https://a.example/f");
        refreshed_request(&mut req, "https://evil.example/f", Some(&ProbeContext { referrer: None, cookie: Some("  ".into()), user_agent: None }));
        assert!(req.cookie.is_none() && req.authorization.is_none() && req.headers.is_empty() && req.login.is_none());
    }

    /// The same origin keeps what the user gave it: a new signed link on the
    /// same site still needs the download's login.
    #[test]
    fn a_new_link_on_the_same_origin_keeps_the_downloads_own_credentials() {
        let mut req = with_secrets("https://a.example/f?sig=1");
        refreshed_request(&mut req, "https://a.example/f?sig=2", Some(&browser()));
        assert_eq!(req.authorization.as_deref(), Some("Bearer tok-A"));
        assert_eq!(req.headers.len(), 1);
        assert!(req.login.is_some());
        assert_eq!(req.cookie.as_deref(), Some("sid=fresh"), "the browser's fresh cookie");
        assert!(req.source.is_none(), "the user's own choice of this host stands");

        let mut pasted = with_secrets("https://a.example/f?sig=1");
        refreshed_request(&mut pasted, "https://a.example/f?sig=2", None);
        assert_eq!(pasted.cookie.as_deref(), Some("sid=old"));
        assert!(pasted.authorization.is_some() && pasted.login.is_some() && pasted.source.is_none());
    }

    /// A link the user pasted for another site: as before, none of the old
    /// site's credentials, and still the user's own address.
    #[test]
    fn a_pasted_link_on_another_origin_gets_no_credentials_and_stays_typed() {
        let mut req = with_secrets("https://a.example/f");
        refreshed_request(&mut req, "https://b.example/f", None);
        assert!(req.cookie.is_none() && req.authorization.is_none() && req.headers.is_empty() && req.login.is_none());
        assert!(req.source.is_none(), "typed by the user");
    }

    /// Run-2 lead 1: a link the browser sent for another host was chosen by
    /// a page. The download is one from the web from then on, so the Core
    /// offers it no Windows logon for looking like an intranet site and never
    /// lets it reach this computer.
    #[test]
    fn a_browser_link_on_another_host_makes_the_download_one_from_the_web() {
        use voltget_core::net::context::LocalDestinations;
        let policy = crate::dto::WindowsSignIn { intranet: true, sites: vec![] };
        let mut req = CreateDownloadRequest::new("https://a.example/f", "");
        refreshed_request(&mut req, "http://fileserver/f", Some(&browser()));
        assert_eq!(req.source.as_ref().map(|s| (s.kind, s.private)), Some((DownloadSourceKind::BrowserAdd, false)));
        let ctx = crate::request_context(&req, None, &policy).unwrap();
        assert!(ctx.integrated.is_none(), "the Windows logon was offered to a host a page chose");
        assert_eq!(ctx.local_destinations, LocalDestinations::Deny);

        // the same link pasted by the user is the user's own
        let mut typed = CreateDownloadRequest::new("https://a.example/f", "");
        refreshed_request(&mut typed, "http://fileserver/f", None);
        assert!(typed.source.is_none());
        assert!(crate::request_context(&typed, None, &policy).unwrap().integrated.is_some());

        // a source the download already has is kept as it is
        let mut imported = CreateDownloadRequest::new("https://a.example/f", "");
        imported.source = Some(crate::DownloadSource { kind: DownloadSourceKind::Imported, browser: None, private: false });
        refreshed_request(&mut imported, "http://fileserver/f", Some(&browser()));
        assert_eq!(imported.source.map(|s| s.kind), Some(DownloadSourceKind::Imported));
    }
}
