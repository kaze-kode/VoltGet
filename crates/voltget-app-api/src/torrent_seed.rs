// SPDX-License-Identifier: AGPL-3.0-only
//! Seeding a finished torrent, and keeping what the engine has verified.
//!
//! **A facet, not a state.** A torrent that has finished is Completed: its
//! files are whole and verified, the completion window and notices fire, and
//! queues move on. Seeding is something done *with* a completed torrent, the
//! way extraction is: a task beside the job, not in `running`, so it never
//! takes a queue slot, never counts against the global download cap, and
//! never holds up "when all downloads finish".
//!
//! **Conservative by default.** VoltGet is a download manager: unless the
//! user chose otherwise, a torrent stops sharing the moment it completes.
//! The user may seed until a ratio, for a time, or indefinitely, and may seed
//! any finished torrent by hand and stop it at any time.
//!
//! **Seeding slots.** The rule may limit how many torrents it seeds at once
//! (`SeedPolicy::max_active`). The rest wait in the order they finished and
//! take a slot as one frees (the seeding line, rung by every seeding run that
//! ends); a restart keeps the line. A torrent seeded by hand takes no slot.
//!
//! **Fast resume.** The engine keeps the pieces it has verified in its own
//! store, and a stopped torrent is held (paused) there rather than dropped,
//! so starting it again — to download or to seed, after a pause or a restart
//! — does not hash every file again. "Check again" drops what the engine
//! holds, and the next start verifies everything from nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentHandleId};

use crate::dto::{DownloadProgress, SeedMode, SeedPolicy, TorrentPhase};
use crate::torrent_job::{self, SeedEnd, SeedUntil};
use crate::{unix_now, ApiResult, CoreApiError, CoreEvent, CoreState, DownloadId, DownloadState};

/// The most torrents the rule may seed at once.
pub(crate) const MAX_ACTIVE_SEEDS: u32 = 64;

/// What a torrent waiting for a seeding slot says.
const SEED_WAIT_REASON: &str = "seeding waits: as many torrents as allowed are seeding";

/// Every seeding slot the rule allows is taken (by torrents seeding by the
/// rule: one seeded by hand takes none).
fn seeding_slots_full(inner: &crate::Inner) -> bool {
    let Some(limit) = inner.settings.seeding.max_active else { return false };
    let by_rule = inner
        .seeding
        .keys()
        .filter(|id| inner.jobs.get(id).and_then(|j| j.torrent.as_ref()).is_some_and(|t| t.seeding == Some(SeedUntil::Policy)))
        .count();
    by_rule >= limit as usize
}

/// Put a finished torrent at the end of the line for a seeding slot.
fn join_seeding_line(inner: &mut crate::Inner, id: DownloadId) {
    if !inner.seeding_waiting.contains(&id) {
        inner.seeding_waiting.push(id);
    }
    if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
        t.seeding = Some(SeedUntil::Policy);
        t.seed_waiting = true;
        t.phase = TorrentPhase::Complete;
    }
}

/// Take a torrent out of the line (it seeds now, or no longer will).
fn leave_seeding_line(inner: &mut crate::Inner, id: DownloadId) {
    inner.seeding_waiting.retain(|w| *w != id);
    if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
        t.seed_waiting = false;
    }
}

/// A seeding task, beside its completed job.
pub(crate) struct SeedTask {
    pub cancel: Arc<AtomicBool>,
    /// Stopped by a shutdown: seed again on the next start.
    pub keep: Arc<AtomicBool>,
    /// Stopped because Windows routes it over an adapter the user ruled out:
    /// it seeds again when that changes (`torrent_route_tick`).
    pub route_held: Arc<AtomicBool>,
}

impl CoreState {
    /// Seeding rules for torrents that finish from now on.
    pub async fn set_seeding_policy(&self, policy: SeedPolicy) -> ApiResult<()> {
        if !(0.1..=100.0).contains(&policy.ratio) || !policy.ratio.is_finite() {
            return Err(CoreApiError::InvalidRequest("a share ratio between 0.1 and 100".into()));
        }
        if !(1..=10_080).contains(&policy.minutes) {
            return Err(CoreApiError::InvalidRequest("between 1 minute and a week".into()));
        }
        if policy.max_active.is_some_and(|n| !(1..=MAX_ACTIVE_SEEDS).contains(&n)) {
            return Err(CoreApiError::InvalidRequest(format!("from 1 to {MAX_ACTIVE_SEEDS} torrents seeding at once")));
        }
        self.inner.lock().await.settings.seeding = policy;
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        // A higher limit (or none) lets waiting torrents seed now. A lower one
        // stops nobody: it applies as seeding runs end.
        self.seed_waiting_next().await;
        Ok(())
    }

    /// Ask the router, over UPnP, to forward the torrent port, or stop
    /// asking. A running engine is restarted to apply it (its torrents wait
    /// in their queues and carry on); one not yet started starts with it.
    pub async fn set_torrent_port_forwarding(&self, on: bool) -> ApiResult<()> {
        self.inner.lock().await.settings.torrent_port_forwarding = on;
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        self.reload_torrent_engine().await;
        Ok(())
    }

    /// Peer connection encryption for every torrent: allow (the default),
    /// prefer, or require. Kept in the settings; a running engine is started
    /// again with it, so no connection made under the old choice carries on
    /// (its torrents wait in their queues and carry on).
    pub async fn set_torrent_encryption(&self, encryption: crate::dto::TorrentEncryption) -> ApiResult<()> {
        self.inner.lock().await.settings.torrent_encryption = encryption;
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        self.reload_torrent_engine().await;
        Ok(())
    }

    /// The encryption the running torrent engine applies (`None` before it starts).
    pub async fn torrent_encryption_applied(&self) -> Option<crate::dto::TorrentEncryption> {
        let engine = { self.torrent.lock().await.clone() }?;
        Some(engine.encryption().into())
    }

    /// Fix the port torrents listen on, or let each engine start pick a free
    /// one (`None`, the default). It must be 1024–65535 and free now; a
    /// running engine is restarted to apply it, as for port forwarding.
    pub async fn set_torrent_listen_port(&self, port: Option<u16>) -> ApiResult<()> {
        if let Some(p) = port {
            if p < 1024 {
                return Err(CoreApiError::InvalidRequest("a port from 1024 to 65535".into()));
            }
            let current = self.torrent_listen_port().await;
            if current != Some(p) && !voltget_torrent::engine::port_free(p) {
                return Err(CoreApiError::InvalidRequest(format!("port {p} is in use by another program or kept by the system")));
            }
        }
        self.inner.lock().await.settings.torrent_listen_port = port;
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        self.reload_torrent_engine().await;
        Ok(())
    }

    /// The listening port and what the router said about forwarding it;
    /// `None` while no torrent engine runs. Read on demand, for Options.
    pub async fn torrent_port_status(&self) -> Option<crate::TorrentPortStatus> {
        use voltget_torrent::engine::MapResult;
        let engine = { self.torrent.lock().await.clone() }?;
        let configured_port = self.inner.lock().await.settings.torrent_listen_port;
        let m = engine.port_mapping();
        let answer = |protocol: &str, r: Option<MapResult>| {
            r.map(|r| match r {
                MapResult::Mapped(port) => crate::PortMapAnswer { protocol: protocol.into(), mapped_port: Some(port), error: None },
                MapResult::Failed(why) => crate::PortMapAnswer { protocol: protocol.into(), mapped_port: None, error: Some(why) },
            })
        };
        Some(crate::TorrentPortStatus {
            listen_port: engine.listen_addr().map(|a| a.port()),
            configured_port,
            forwarding_requested: m.requested,
            answers: [answer("upnp", m.upnp), answer("natpmp", m.natpmp)].into_iter().flatten().collect(),
        })
    }

    /// Turn Torrent Multi-WAN on or off. It applies to torrents started from
    /// now on; one already running carries on the way it started.
    pub async fn set_torrent_multi_wan(&self, on: bool) -> ApiResult<()> {
        self.inner.lock().await.settings.torrent_multi_wan = on;
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// Whether this build can run a torrent over several adapters at once.
    pub fn torrent_multi_wan_available(&self) -> bool {
        TorrentEngine::multi_wan_available()
    }

    /// How new Multi-WAN peer connections are shared out now: slots per
    /// adapter address. `None` while no Multi-WAN torrent has run.
    pub async fn torrent_multi_wan_plan(&self) -> Option<Vec<(std::net::IpAddr, u32)>> {
        let engine = { self.torrent.lock().await.clone() }?;
        engine.multi_wan_plan()
    }

    /// Whether the running torrent engine asks the router to forward its
    /// port; `None` while no engine runs. Off through a proxy whatever the
    /// setting: nothing listens then.
    pub async fn torrent_port_forwarding(&self) -> Option<bool> {
        let engine = { self.torrent.lock().await.clone() }?;
        Some(engine.port_forwarding())
    }

    /// The port peers reach this machine on, while the torrent engine runs.
    pub async fn torrent_listen_port(&self) -> Option<u16> {
        let engine = { self.torrent.lock().await.clone() }?;
        engine.listen_addr().map(|a| a.port())
    }

    /// Seed a finished torrent by hand, until the user stops it.
    pub async fn seed_torrent(&self, id: DownloadId) -> ApiResult<()> {
        self.begin_seeding(id, SeedUntil::Manual).await
    }

    /// Stop seeding. The torrent stays Completed.
    pub async fn stop_seeding(&self, id: DownloadId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            // One waiting for a seeding slot: it no longer waits.
            if inner.seeding_waiting.contains(&id) {
                leave_seeding_line(&mut inner, id);
                if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                    t.seeding = None;
                }
                drop(inner);
                self.persist().await?;
                self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Completed, reason: Some("seeding stopped".into()) });
                return Ok(());
            }
            // One waiting for its route to seed: it no longer will.
            if inner.seeding_route_held.remove(&id) {
                if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                    t.seeding = None;
                }
            } else {
                let task = inner.seeding.get(&id).ok_or(CoreApiError::InvalidTransition { action: "stop seeding", state: DownloadState::Completed })?;
                task.cancel.store(true, Ordering::Relaxed);
                return Ok(());
            }
        }
        self.persist().await?;
        self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Completed, reason: Some("seeding stopped".into()) });
        Ok(())
    }

    /// Seed again a torrent that waited for its route (`torrent_route_tick`).
    pub(crate) async fn seed_after_route(&self, id: DownloadId) -> ApiResult<()> {
        let until = {
            let inner = self.inner.lock().await;
            inner.jobs.get(&id).and_then(|j| j.torrent.as_ref()).and_then(|t| t.seeding)
        };
        match until {
            Some(until) => self.begin_seeding(id, until).await,
            None => Ok(()),
        }
    }

    /// Verify a torrent's files from nothing next time it starts: drop what
    /// the engine holds for it. A finished torrent is checked now; anything
    /// found missing is downloaded again.
    pub async fn recheck_torrent(&self, id: DownloadId) -> ApiResult<()> {
        let (hash, state) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if crate::torrent_secrets::is_lost(job) {
                return Err(CoreApiError::InvalidRequest(crate::torrent_secrets::LOST.into()));
            }
            let t = job.torrent.as_ref().ok_or_else(|| CoreApiError::InvalidRequest("only a torrent can be checked again".into()))?;
            if t.info.is_none() {
                return Err(CoreApiError::InvalidRequest("this torrent's details have not arrived yet".into()));
            }
            if inner.running.contains_key(&id) || inner.seeding.contains_key(&id) {
                return Err(CoreApiError::InvalidTransition { action: "check again", state: job.state });
            }
            (t.info_hash, job.state)
        };
        // Checked again, it is no longer a finished torrent waiting to seed.
        {
            let mut inner = self.inner.lock().await;
            if inner.seeding_waiting.contains(&id) {
                leave_seeding_line(&mut inner, id);
                if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                    t.seeding = None;
                }
            }
            if inner.seeding_route_held.remove(&id) {
                if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                    t.seeding = None;
                }
            }
        }
        let engine = self.torrent_engine().await?;
        engine.forget(hash).await.map_err(|e| CoreApiError::Engine(e.to_string()))?;
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                if let Some(t) = job.torrent.as_mut() {
                    t.phase = TorrentPhase::Checking;
                    t.live = None;
                }
                if state == DownloadState::Completed {
                    // Checked now: a completed torrent goes back through its
                    // queue, verifies, and completes again or fetches what is
                    // missing.
                    job.state = DownloadState::Queued;
                    job.wanted = true;
                    job.completed_at_unix = None;
                }
            }
        }
        self.persist().await?;
        self.emit(CoreEvent::DownloadStateChanged {
            id,
            state: if state == DownloadState::Completed { DownloadState::Queued } else { state },
            reason: Some("its files will be checked again".into()),
        });
        self.dispatch().await;
        Ok(())
    }

    /// After a torrent run completed: seed by the policy, or hold it.
    pub(crate) async fn after_torrent_complete(self: &Arc<Self>, id: DownloadId, engine: Arc<TorrentEngine>, engine_id: TorrentHandleId) {
        // Made by the Torrent Creator to be shared: checked, it seeds by hand,
        // whatever the rule for finished downloads says.
        let share = {
            let mut inner = self.inner.lock().await;
            inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()).is_some_and(|t| std::mem::take(&mut t.share_when_checked))
        };
        if share {
            self.spawn_seeding(id, engine, engine_id, SeedUntil::Manual).await;
            return;
        }
        // Its category's rule over the global one (S12 row 6).
        let policy = {
            let mut inner = self.inner.lock().await;
            let global = inner.settings.seeding;
            crate::category_policy_of(&mut inner, id).map_or(global, |c| c.seeding(global))
        };
        if policy.mode == SeedMode::Stop {
            let _ = engine.hold(engine_id).await;
            return;
        }
        let _start = self.seed_start.lock().await;
        let waits = {
            let mut inner = self.inner.lock().await;
            let full = seeding_slots_full(&inner);
            if full {
                join_seeding_line(&mut inner, id);
            }
            full
        };
        if waits {
            let _ = engine.hold(engine_id).await;
            drop(_start);
            let _ = self.persist().await;
            self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Completed, reason: Some(SEED_WAIT_REASON.into()) });
            return;
        }
        self.spawn_seeding(id, engine, engine_id, SeedUntil::Policy).await;
    }

    /// Seed, in the order they finished, the torrents waiting for a seeding
    /// slot, while slots are free.
    pub(crate) async fn seed_waiting_next(&self) {
        loop {
            let next = {
                let mut inner = self.inner.lock().await;
                if seeding_slots_full(&inner) {
                    return;
                }
                let Some(&id) = inner.seeding_waiting.first() else { return };
                leave_seeding_line(&mut inner, id);
                id
            };
            if let Err(e) = self.begin_seeding(next, SeedUntil::Policy).await {
                tracing::warn!(id = %next, error = %e, "a torrent waiting to seed could not");
                let mut inner = self.inner.lock().await;
                if let Some(t) = inner.jobs.get_mut(&next).and_then(|j| j.torrent.as_mut()) {
                    t.seeding = None;
                }
            }
            // Back in line: another took the slot meanwhile.
            if self.inner.lock().await.seeding_waiting.contains(&next) {
                return;
            }
        }
    }

    pub(crate) async fn begin_seeding(&self, id: DownloadId, until: SeedUntil) -> ApiResult<()> {
        // A move of its data that did not finish is finished first.
        self.settle_torrent_move(id).await?;
        self.settle_torrent_rename(id).await?;
        // Never seeding without an address it lost (fail closed).
        if self.inner.lock().await.jobs.get(&id).is_some_and(crate::torrent_secrets::is_lost) {
            return Err(CoreApiError::InvalidRequest(crate::torrent_secrets::LOST.into()));
        }
        let _start = self.seed_start.lock().await;
        // Seeding by the rule takes a slot, or waits for one.
        if until == SeedUntil::Policy {
            let waits = {
                let mut inner = self.inner.lock().await;
                let busy = inner.seeding.contains_key(&id) || inner.seeding_route_held.contains(&id);
                let full = !busy && inner.jobs.get(&id).is_some_and(|j| j.state == DownloadState::Completed) && seeding_slots_full(&inner);
                if full {
                    join_seeding_line(&mut inner, id);
                }
                full
            };
            if waits {
                drop(_start);
                let _ = self.persist().await;
                self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Completed, reason: Some(SEED_WAIT_REASON.into()) });
                return Ok(());
            }
        }
        let category = crate::category_policy_of(&mut *self.inner.lock().await, id);
        let (spec, _extra, started_with) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let t = job.torrent.as_ref().ok_or_else(|| CoreApiError::InvalidRequest("only a torrent can be seeded".into()))?;
            if job.state != DownloadState::Completed {
                return Err(CoreApiError::InvalidTransition { action: "seed", state: job.state });
            }
            if inner.seeding.contains_key(&id) || inner.seeding_route_held.contains(&id) {
                return Ok(());
            }
            let info = t.info.clone().ok_or_else(|| CoreApiError::InvalidRequest("this torrent's details are not known".into()))?;
            // Seeding asks the same trackers as downloading did: the user's
            // list, or the magnet link's beside the torrent's own.
            let trackers = match &t.trackers {
                Some(list) => (list.clone(), true),
                None => (voltget_torrent::MagnetLink::parse(&job.request.url).map(|m| m.trackers).unwrap_or_default(), false),
            };
            (
                (
                    info.clone(),
                    job.destination.clone(),
                    t.selected(),
                    t.info_hash,
                    job.request.policy.limit_bps.or(category.and_then(|c| c.download_limit_bps)),
                    job.request.policy.upload_limit_bps.or(category.and_then(|c| c.upload_limit_bps)),
                ),
                (t.uploaded_bytes, job.request.policy.clone(), trackers, t.options()),
                (t.trackers.clone(), t.piece_mode, t.levels(), t.options(), t.selected()),
            )
        };
        let gate = self.seed_start_gate.lock().unwrap().take();
        if let Some((reached, go)) = gate {
            let _ = reached.send(());
            let _ = go.await;
        }
        let (info, destination, files, hash, down, up) = spec;
        let (uploaded_before, policy, (trackers, replace_trackers), options) = _extra;
        let bytes = self.torrent_metadata(id, &hash).await?.ok_or_else(|| CoreApiError::Store("this torrent's metadata is missing".into()))?;
        let engine = self.torrent_engine().await?;
        // Its own cap only; the global upload limit is the engine's session cap.
        let upload = up;
        // Seeding obeys the same adapter policy as downloading: a Multi-WAN
        // torrent seeds over its adapters, never over Windows' own route; any
        // other (a proxied one too: the proxy is reached over that route)
        // never seeds over an adapter the user ruled out (TD-03). It waits,
        // and seeds when the route changes (`torrent_route_tick`).
        let multi_wan = {
            let (routes, listed) = self.routes_and_adapters();
            let mut inner = self.inner.lock().await;
            let spent = crate::quota::spent_adapters(&inner.quotas, &crate::quota::metered_names(&listed));
            let chosen = if engine.proxied() { None } else { crate::multi_wan_adapters(&inner.settings, listed.clone(), &spent, &policy, routes) };
            if chosen.is_some() {
                inner.multi_wan_torrents.insert(id);
            } else {
                inner.multi_wan_torrents.remove(&id);
                if let Some(adapter) = crate::torrent_route_ruled_out(&listed, &inner.settings, &policy, routes) {
                    tracing::info!(%id, %adapter, "this torrent would seed over an adapter it may not use; it waits");
                    inner.seeding_route_held.insert(id);
                    if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                        t.seeding = Some(until);
                    }
                    drop(inner);
                    let _ = self.persist().await;
                    self.emit(CoreEvent::DownloadStateChanged {
                        id,
                        state: DownloadState::Completed,
                        reason: Some("seeding waits: Windows routes it over an adapter it may not use".into()),
                    });
                    return Ok(());
                }
            }
            chosen
        };
        let renamed = self.renamed_of(id).await;
        self.look_before_seeding(id, &engine).await;
        let engine_id = engine
            .add(AddSpec {
                torrent_bytes: bytes.into(),
                output_dir: torrent_job::output_dir_for(&destination, &info),
                only_files: files,
                paused: false,
                download_limit_bps: down,
                upload_limit_bps: upload,
                trackers,
                multi_wan,
                uploaded_before,
                replace_trackers,
                options,
                renamed,
                // It has everything: a file that is no longer as it was is
                // not mended, and nothing is written into what took its place
                // (A-02). Seeding ends then, and says so.
                writes: voltget_torrent::engine::Writes::Never,
            })
            .await
            .map_err(|e| CoreApiError::Engine(e.to_string()))?;
        // A choice made while it started (read above) reaches it now.
        self.reapply_torrent_choices(id, engine_id, started_with).await;
        let me = self.me.upgrade().ok_or_else(|| CoreApiError::Engine("VoltGet is shutting down".into()))?;
        me.spawn_seeding(id, engine, engine_id, until).await;
        Ok(())
    }

    async fn spawn_seeding(self: &Arc<Self>, id: DownloadId, engine: Arc<TorrentEngine>, engine_id: TorrentHandleId, until: SeedUntil) {
        let cancel = Arc::new(AtomicBool::new(false));
        let keep = Arc::new(AtomicBool::new(false));
        let route_held = Arc::new(AtomicBool::new(false));
        let bound = engine.is_multi_wan(engine_id);
        let (policy, selected, base_uploaded, base_secs) = {
            let mut inner = self.inner.lock().await;
            inner.seeding.insert(id, SeedTask { cancel: cancel.clone(), keep: keep.clone(), route_held: route_held.clone() });
            // The route check may have forgotten it between its download, or
            // its start, and now: on its adapters it must be watched (A-01).
            if bound {
                inner.multi_wan_torrents.insert(id);
            }
            leave_seeding_line(&mut inner, id);
            let global = inner.settings.seeding;
            let policy = crate::category_policy_of(&mut inner, id).map_or(global, |c| c.seeding(global));
            let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) else { return };
            t.seeding = Some(until);
            t.phase = TorrentPhase::Seeding;
            (policy, t.selected_bytes().unwrap_or(0), t.uploaded_bytes, t.seeded_secs)
        };
        let _ = self.persist().await;
        self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Completed, reason: Some("seeding".into()) });
        let me = self.clone();
        let poll = self.config.progress_interval;
        tokio::spawn(async move {
            let rule = torrent_job::SeedRule { until, policy, selected_bytes: selected, base_uploaded, base_secs };
            let progress_me = me.clone();
            let (end, uploaded_total, secs_total) = torrent_job::seed(&engine, engine_id, rule, &cancel, poll, move |s, uploaded, secs| {
                let summary = {
                    let Ok(mut inner) = progress_me.inner.try_lock() else { return };
                    let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) else { return };
                    t.uploaded_bytes = uploaded;
                    t.seeded_secs = secs;
                    t.live = Some(torrent_job::TorrentLive {
                        upload_bps: s.upload_bps,
                        uploaded_bytes: uploaded,
                        peers_connected: s.peers_connected,
                        peers_known: s.peers_known,
                        file_progress: s.file_progress.clone(),
                        seeds_connected: s.seeds_connected,
                        wire_downloaded_bytes: s.wire_downloaded_bytes,
                        redundant_bytes: s.redundant_bytes,
                        failed_bytes: s.failed_bytes,
                    });
                    t.summary()
                };
                progress_me.emit(CoreEvent::DownloadProgress(DownloadProgress {
                    id,
                    state: DownloadState::Completed,
                    downloaded_bytes: s.downloaded_bytes,
                    total_bytes: Some(s.selected_bytes).filter(|b| *b > 0),
                    speed_bps: 0,
                    eta_seconds: None,
                    multi_link_active: false,
                    per_interface: Vec::new(),
                    volt_boost: None,
                    segments: None,
                    retrying: false,
                    torrent: Some(summary),
                    debrid: None,
                    archive: None,
                    scan: None,
                    exports: Vec::new(),
                    source: None,
                    range_map: None,
                    capture: None,
                }));
            })
            .await;
            let _ = engine.hold(engine_id).await;
            let kept = keep.load(Ordering::Relaxed);
            let reason = match &end {
                SeedEnd::Stopped if route_held.load(Ordering::Relaxed) => "seeding waits: Windows routes it over an adapter it may not use".to_string(),
                SeedEnd::Reached => "seeding finished".to_string(),
                SeedEnd::Stopped if kept => "VoltGet closed while seeding".to_string(),
                SeedEnd::Stopped => "seeding stopped".to_string(),
                SeedEnd::Lost(why) => format!("seeding stopped: {why}"),
            };
            {
                let mut inner = me.inner.lock().await;
                inner.seeding.remove(&id);
                if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                    t.phase = TorrentPhase::Complete;
                    t.uploaded_bytes = t.uploaded_bytes.max(uploaded_total);
                    t.seeded_secs = t.seeded_secs.max(secs_total);
                    let files = t.live.take().map(|l| l.file_progress).unwrap_or_default();
                    t.live = Some(torrent_job::TorrentLive { file_progress: files, ..Default::default() });
                    // Carried over a restart only when the restart stopped it.
                    if !kept {
                        t.seeding = None;
                    }
                }
            }
            let _ = me.persist().await;
            me.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Completed, reason: Some(reason) });
            // A slot is free: the next torrent waiting to seed takes it (not
            // when VoltGet is closing).
            if !kept {
                me.seed_line.notify_one();
            }
        });
    }

    /// At start-up: seed again what a shutdown interrupted.
    pub(crate) async fn restore_seeding(&self) {
        let ids: Vec<(DownloadId, SeedUntil)> = {
            let inner = self.inner.lock().await;
            let mut ids: Vec<(DownloadId, SeedUntil, Option<u64>)> = inner
                .jobs
                .values()
                .filter(|j| j.state == DownloadState::Completed)
                .filter_map(|j| j.torrent.as_ref().and_then(|t| t.seeding).map(|u| (j.id, u, j.completed_at_unix)))
                .collect();
            // Seeded by hand first (never limited), then by the rule in the
            // order they finished: the line is what it was.
            ids.sort_by_key(|(id, u, done)| (*u == SeedUntil::Policy, done.unwrap_or(u64::MAX), id.0));
            ids.into_iter().map(|(id, u, _)| (id, u)).collect()
        };
        for (id, until) in ids {
            if let Err(e) = self.begin_seeding(id, until).await {
                tracing::warn!(%id, error = %e, "could not seed a torrent again after a restart");
                let mut inner = self.inner.lock().await;
                if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                    t.seeding = None;
                    t.phase = TorrentPhase::Complete;
                }
            }
        }
    }

    /// Stop every seeding task; `keep` seeds them again on the next start.
    pub(crate) async fn stop_all_seeding(&self, keep: bool) {
        let tasks: Vec<(Arc<AtomicBool>, Arc<AtomicBool>)> = {
            let inner = self.inner.lock().await;
            inner.seeding.values().map(|t| (t.cancel.clone(), t.keep.clone())).collect()
        };
        for (cancel, k) in tasks {
            k.store(keep, Ordering::Relaxed);
            cancel.store(true, Ordering::Relaxed);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.inner.lock().await.seeding.is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A torrent leaving VoltGet: stop seeding it and drop what the engine
    /// holds for it.
    pub(crate) async fn release_torrent(&self, id: DownloadId, hash: voltget_torrent::InfoHash) {
        {
            let mut inner = self.inner.lock().await;
            inner.seeding_route_held.remove(&id);
            leave_seeding_line(&mut inner, id);
            if let Some(task) = inner.seeding.get(&id) {
                task.cancel.store(true, Ordering::Relaxed);
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.inner.lock().await.seeding.contains_key(&id) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let engine = { self.torrent.lock().await.clone() };
        if let Some(engine) = engine {
            let _ = engine.forget(hash).await;
        }
    }

    /// When the engine starts: whatever its store brings back is paused
    /// until the Core runs it; what no job owns any more is dropped.
    pub(crate) async fn reconcile_torrent_engine(&self, engine: &TorrentEngine) {
        let owned: Vec<voltget_torrent::InfoHash> = {
            let inner = self.inner.lock().await;
            inner.jobs.values().filter_map(|j| j.torrent.as_ref().map(|t| t.info_hash)).collect()
        };
        // A job may know its torrent by another of its identities (a v2-only
        // magnet of a hybrid torrent): `find` matches any of them (TD-15).
        let mine: std::collections::BTreeSet<_> = owned.iter().filter_map(|h| engine.find(*h)).collect();
        for (eid, _) in engine.held() {
            if mine.contains(&eid) {
                let _ = engine.hold(eid).await;
            } else {
                let _ = engine.remove(eid, false).await;
            }
        }
        let _ = unix_now;
    }
}
