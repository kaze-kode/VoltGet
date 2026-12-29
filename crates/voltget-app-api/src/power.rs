// SPDX-License-Identifier: AGPL-3.0-only
//! Queues, the scheduler, categories, batch add, proxy and network settings
//! on the Core: the application operations over the pure models in
//! [`crate::queues`], [`crate::schedule`], [`crate::categories`] and
//! [`crate::batch`].

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use chrono::TimeZone;
use voltget_core::limiter::{Direction, Flow, JobTraffic, Level, Priority, RateLimiter, RateLimits, SharedBudget};
use voltget_core::net::proxy::{Proxy as EngineProxy, ProxyKind as EngineProxyKind, ProxyRoute, RouteRef};
use voltget_core::net::system_proxy::SystemProxy;

use crate::batch::{self, BatchItem, BatchOutcome, BatchRequest, BatchResult};
use crate::categories::CategoryInput;
use crate::queues::{QueueId, WaitReason};
use crate::schedule::{ScheduleAction, ScheduleRuleInput};
use crate::{
    checked_limit, secret, unix_now, Acceleration, ApiResult, CoreApiError, CoreEvent, CoreState, CreateDownloadRequest, DownloadId,
    DownloadState, GlobalSettings, MediaKind, MediaQuality, MediaRequest, MeteredPolicy, ProxyInput, ProxySettings, StopIntent,
};

fn invalid(e: impl std::fmt::Display) -> CoreApiError {
    CoreApiError::InvalidRequest(e.to_string())
}

/// Start the Core's background work: the scheduler tick. It holds a weak
/// reference and ends when the Core is dropped. It wakes at the next boundary
/// (a rule's time, a limit window's start or end), at least every
/// [`TICK_SECS`](crate::schedule::TICK_SECS), and at once when a schedule is
/// saved or switched: a window saved 10 s before it starts was otherwise
/// applied when the sleep ran out, up to 15 s late.
pub(crate) fn start_background(state: &Arc<CoreState>) {
    if !state.config.schedule_ticks {
        return;
    }
    let weak = Arc::downgrade(state);
    let changed = state.schedule_changed.clone();
    tokio::spawn(async move {
        loop {
            let delay = {
                let Some(core) = weak.upgrade() else { return };
                if core.shutting_down.load(Ordering::Relaxed) {
                    return;
                }
                core.apply_schedule_at(unix_now() as i64, &chrono::Local).await;
                let boundaries = core.schedule_boundaries_at(unix_now() as i64, &chrono::Local).await;
                crate::schedule::tick_delay(crate::unix_now_ms(), boundaries)
            };
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = changed.notified() => {}
            }
        }
    });
}

impl CoreState {
    // ── dispatch ────────────────────────────────────────────────────────

    /// Start whatever the queues allow, and record why the rest wait.
    ///
    /// Called whenever that can change: a download added or started, one
    /// ending, a queue started, stopped or resized.
    ///
    /// Returns once the slots are given out, never waiting for a server: each
    /// start runs on its own from there and looks for the next one when it
    /// ends. A server that does not answer used to hold up whoever asked (a
    /// window's button, a browser's handoff, the start of VoltGet itself) for
    /// the connect timeout, and with it the slots that came free meanwhile
    /// (RC4).
    ///
    /// Boxed: a finishing download calls this from its own task, which this
    /// starts, so the future type would otherwise contain itself.
    pub(crate) fn dispatch(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.dispatch_now())
    }

    /// [`Self::dispatch`] beside the caller, for the retry ticker, which
    /// waits for nothing it does not have to (102).
    pub(crate) fn dispatch_aside(&self) {
        let Some(me) = self.me.upgrade() else { return };
        tokio::spawn(async move { me.dispatch().await });
    }

    async fn dispatch_now(&self) {
        if self.shutting_down.load(Ordering::Relaxed) {
            return;
        }
        let (starts, changed) = {
            let _serial = self.dispatch_lock.lock().await;
            let mut inner = self.inner.lock().await;
            // Probing counts as active: it is a start already reserved.
            //
            // A debrid job waiting on the provider does not: it is not
            // downloading anything here, and three uncached torrents must
            // not stop everything else in a queue of three. It goes back to
            // counting the moment VoltGet starts fetching its files.
            let active: BTreeSet<DownloadId> = inner
                .jobs
                .values()
                // An Add dialog's pre-download holds no queue's slot (`predownload`).
                .filter(|j| j.predownload.is_none())
                // round 97 (E2): one still being launched counts too, whatever a pause set its state to
                .filter(|j| inner.running.contains_key(&j.id) || j.state == DownloadState::Probing || inner.launching.contains_key(&j.id))
                .filter(|j| !j.debrid.as_ref().is_some_and(crate::debrid_job::DebridJob::waiting_on_provider))
                .map(|j| j.id)
                .collect();
            let wanted: BTreeSet<DownloadId> = inner
                .jobs
                .values()
                .filter(|j| {
                    j.wanted
                        && j.predownload.is_none()
                        && j.hold.is_none()
                        && !inner.launching.contains_key(&j.id)
                        && matches!(j.state, DownloadState::Queued | DownloadState::Paused | DownloadState::Failed)
                })
                .map(|j| j.id)
                .collect();
            // An Add dialog's pre-download that a retry, a requeue or a
            // restart left wanting to run: started here, outside the queues'
            // slots, after the same quota holds as any download (RC2 issue 12).
            let hidden_wanted: BTreeSet<DownloadId> = inner
                .jobs
                .values()
                .filter(|j| {
                    j.wanted
                        && j.predownload.as_ref().is_some_and(|p| !p.discarding)
                        && j.hold.is_none()
                        && !inner.running.contains_key(&j.id)
                        && !inner.launching.contains_key(&j.id)
                        && matches!(j.state, DownloadState::Queued | DownloadState::Paused | DownloadState::Failed)
                })
                .map(|j| j.id)
                .collect();
            // A used-up quota holds back what it covers before any slot is
            // given out: the global one or its queue's, or every adapter it
            // could use.
            let now = unix_now() as i64;
            let listed = self.adapters.list();
            let routes = self.default_routes();
            let spent = crate::quota::spent_adapters(&inner.quotas, &crate::quota::metered_names(&listed));
            let available = if spent.is_empty() { Vec::new() } else { listed };
            let mut quota_held: std::collections::BTreeMap<DownloadId, Option<u64>> = std::collections::BTreeMap::new();
            let mut route_spent_held = Vec::new();
            for id in wanted.iter().chain(hidden_wanted.iter()) {
                let Some(job) = inner.jobs.get(id) else { continue };
                if let Some(reset) = inner.quotas.blocks_queue(job.queue, now, &chrono::Local) {
                    quota_held.insert(*id, Some(reset.max(0) as u64 * 1000));
                } else if !spent.is_empty() && job.torrent.is_none() {
                    let pick = |spent: &std::collections::BTreeSet<String>| {
                        crate::choose_adapters(available.clone(), &inner.settings.default_interfaces, inner.settings.metered_networks, spent, &job.request.policy, false)
                            .adapters
                            .is_empty()
                    };
                    if pick(&spent) && !pick(&Default::default()) {
                        let reset = inner.quotas.adapter_reset(now, &chrono::Local);
                        quota_held.insert(*id, reset.map(|r| r.max(0) as u64 * 1000));
                    }
                } else if !spent.is_empty()
                    && job.debrid.is_none()
                    && crate::torrent_route_spent(&available, &inner.settings, &spent, routes).is_some()
                    && crate::multi_wan_adapters(&inner.settings, available.clone(), &spent, &job.request.policy, routes).is_none()
                {
                    // A torrent goes where Windows routes it: over an adapter
                    // whose quota is used up it waits for the quota, as any
                    // download that adapter would carry (O-TOR-D2).
                    let reset = inner.quotas.adapter_reset(now, &chrono::Local);
                    quota_held.insert(*id, reset.map(|r| r.max(0) as u64 * 1000));
                    route_spent_held.push(*id);
                }
            }
            // The route tick lets them go when Windows routes elsewhere.
            inner.torrent_quota_route_held.extend(route_spent_held);
            // A torrent Windows would route over an adapter the user ruled
            // out waits: its outgoing connections follow Windows' route.
            let adapters = self.adapters.list();
            let spent = crate::quota::spent_adapters(&inner.quotas, &crate::quota::metered_names(&adapters));
            let route_held: BTreeSet<DownloadId> = wanted
                .iter()
                .filter(|id| !quota_held.contains_key(id))
                .filter(|id| {
                    inner.jobs.get(id).is_some_and(|job| {
                        job.torrent.is_some()
                            && job.debrid.is_none()
                            && crate::torrent_route_ruled_out(&adapters, &inner.settings, &job.request.policy, routes).is_some()
                            // The adapter-bound session pins it to the adapters it may use.
                            && crate::multi_wan_adapters(&inner.settings, adapters.clone(), &spent, &job.request.policy, routes).is_none()
                    })
                })
                .copied()
                .collect();
            let startable: BTreeSet<DownloadId> =
                wanted.iter().filter(|id| !quota_held.contains_key(id) && !route_held.contains(id)).copied().collect();
            let priority = |d: &DownloadId| inner.jobs.get(d).map(|j| j.request.priority).unwrap_or_default();
            let global = inner.settings.max_active_downloads.0.map(|n| n as usize);
            let (starts, held) = inner.queues.to_start_capped(&startable, &active, priority, global);
            let mut changed = Vec::new();
            for id in &wanted {
                let (mut reason, mut until) = if starts.contains(id) {
                    (None, None)
                } else if let Some(until) = quota_held.get(id) {
                    (Some(WaitReason::Quota), *until)
                } else if route_held.contains(id) {
                    (Some(WaitReason::ExcludedRoute), None)
                } else if held.contains(id) {
                    (Some(WaitReason::GlobalLimit), None)
                } else {
                    (inner.queues.wait_reason(*id), None)
                };
                // A stopped queue the schedule will start says when.
                if reason == Some(WaitReason::QueueStopped) {
                    let queue = inner.jobs.get(id).map(|j| j.queue).unwrap_or_default();
                    if let Some(at) = inner.schedule.next_start(queue, now, &chrono::Local) {
                        reason = Some(WaitReason::Scheduled);
                        until = Some((at.max(0) as u64) * 1000);
                    }
                }
                let job = inner.jobs.get_mut(id).expect("wanted ids come from jobs");
                if starts.contains(id) {
                    // Reserve the slot before the lock is released.
                    job.state = DownloadState::Probing;
                    job.waiting = None;
                    job.waiting_until = None;
                    // Quotas count a torrent's run from here.
                    let seen = crate::quota::Seen::of(job.torrent_network, &job.per_interface);
                    inner.quota_seen.entry(*id).or_insert(seen);
                } else if job.state != DownloadState::Queued || job.waiting != reason || job.waiting_until != until {
                    job.state = DownloadState::Queued;
                    job.waiting = reason;
                    job.waiting_until = until;
                    changed.push((*id, reason));
                }
            }
            let hidden_starts: Vec<DownloadId> = hidden_wanted.iter().filter(|id| !quota_held.contains_key(id)).copied().collect();
            for id in &hidden_starts {
                if let Some(job) = inner.jobs.get_mut(id) {
                    job.state = DownloadState::Probing;
                    job.waiting = None;
                    job.waiting_until = None;
                }
            }
            (starts.into_iter().chain(hidden_starts).collect::<Vec<DownloadId>>(), changed)
        };
        for (id, reason) in changed {
            self.emit(CoreEvent::DownloadStateChanged {
                id,
                state: DownloadState::Queued,
                reason: reason.map(|r| r.describe().to_string()),
            });
        }
        if starts.is_empty() {
            return;
        }
        let Some(me) = self.me.upgrade() else { return };
        for id in starts {
            let core = me.clone();
            tokio::spawn(async move {
                if let Err(e) = core.launch(id).await {
                    tracing::warn!(%id, error = %e, "a queued download could not start");
                    core.fail(id, crate::DownloadError::new(crate::DownloadErrorKind::Internal, e.to_string())).await;
                }
                core.start_next().await;
            });
        }
    }

    /// A start can end at once (no adapter, a refused probe, a Pause); its
    /// slot is free again, and the next download has it.
    async fn start_next(&self) {
        let freed = {
            let inner = self.inner.lock().await;
            inner.jobs.values().filter(|j| j.predownload.is_none()).any(|j| j.wanted && j.state != DownloadState::Probing && !inner.running.contains_key(&j.id) && j.hold.is_none())
        };
        if freed {
            self.dispatch().await;
        }
    }

    /// Called once a transfer is registered as running: a pause or cancel
    /// that arrived while it was still starting is carried out now.
    pub(crate) async fn honour_late_stop(&self, id: DownloadId) {
        let mut inner = self.inner.lock().await;
        let job = inner.jobs.get(&id).map(|j| (j.wanted, j.state == DownloadState::Cancelled));
        // A pre-download is outside the queues, whatever its queue does.
        let queue_stopped = inner.jobs.get(&id).is_some_and(|j| j.predownload.is_none() && inner.queues.get(j.queue).is_some_and(|q| !q.running));
        let stop = late_stop(job, queue_stopped, self.shutting_down.load(Ordering::Relaxed));
        if let (Some(r), Some(stop)) = (inner.running.get_mut(&id), stop) {
            match stop {
                LateStop::Discard => {
                    r.intent = StopIntent::Cancel;
                    r.handle.cancel_discarding();
                }
                LateStop::KeepFiles => {
                    r.intent = StopIntent::Cancel;
                    r.handle.cancel();
                }
                LateStop::Pause => {
                    r.intent = StopIntent::Pause;
                    r.handle.cancel();
                }
                LateStop::Requeue => {
                    r.intent = StopIntent::Requeue;
                    r.handle.cancel();
                }
            }
        }
    }

    // ── paths and rates ─────────────────────────────────────────────────

    pub(crate) fn default_dir(&self, settings: &GlobalSettings) -> PathBuf {
        settings
            .download_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config.default_download_dir.clone())
    }

    /// What a download's bytes are charged to, in both directions: its own
    /// hard limit, its queue's budget and the global budget, the shared ones
    /// as this job with its priority. The download half is what an HTTP
    /// session paces with; a torrent engine would charge both halves.
    pub(crate) async fn traffic_for(&self, id: DownloadId, own: &Arc<RateLimiter>) -> JobTraffic {
        let (queue, queue_limit, priority) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id);
            let q = job.map(|j| j.queue).unwrap_or_default();
            (q, inner.queues.get(q).and_then(|q| q.limit_bps), job.map(|j| j.request.priority).unwrap_or_default())
        };
        let queue_rate = {
            let mut map = self.queue_rates.lock().unwrap();
            map.entry(queue).or_insert_with(|| SharedBudget::new(queue_limit)).clone()
        };
        queue_rate.set_rate(queue_limit);
        let flow = self.flow(id, priority);
        JobTraffic {
            download: RateLimits::from_levels(vec![
                Level::Cap(own.clone()),
                Level::Shared(queue_rate, flow.clone()),
                Level::Shared(self.traffic.budget(Direction::Download).clone(), flow.clone()),
            ]),
            // Queue and per-download limits are download limits; only the
            // product-level upload budget applies to uploads.
            upload: RateLimits::from_levels(vec![Level::Shared(self.traffic.budget(Direction::Upload).clone(), flow)]),
        }
    }

    /// The limiters an HTTP or media transfer paces its received bytes with.
    pub(crate) async fn rates_for(&self, id: DownloadId, own: &Arc<RateLimiter>) -> RateLimits {
        self.traffic_for(id, own).await.download
    }

    /// This download's identity in the budgets, created with `priority` the
    /// first time and kept up to date by [`Self::set_download_priority`].
    fn flow(&self, id: DownloadId, priority: Priority) -> Flow {
        let mut flows = self.flows.lock().unwrap();
        let f = flows.entry(id).or_insert_with(|| Flow::new(id.0, priority));
        f.set_priority(priority);
        f.clone()
    }

    /// Change a download's priority. A waiting one moves in its queue's
    /// start order; a running one's bandwidth share changes at the next
    /// grant, without restarting it. Its connections are not touched:
    /// priority is scheduling, never a connection count.
    pub async fn set_download_priority(&self, id: DownloadId, priority: Priority) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let j = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            j.request.priority = priority;
        }
        if let Some(f) = self.flows.lock().unwrap().get(&id) {
            f.set_priority(priority);
        }
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    // ── proxy ───────────────────────────────────────────────────────────

    /// The proxy every request of a download about to start must go through,
    /// built from the saved settings, or `None` for direct connections.
    ///
    /// A configured proxy whose password cannot be unsealed is an **error**,
    /// never a direct connection. Falling back would send the user's traffic
    /// to the origin in the clear after they asked for a proxy, and they
    /// would have no way to notice.
    ///
    /// `url` is what is about to be fetched: with the Windows setting, the
    /// proxy (or a PAC script's answer) can differ per address.
    pub(crate) async fn engine_proxy(&self, url: &str) -> ApiResult<Option<Arc<EngineProxy>>> {
        let (settings, sealed) = {
            let inner = self.inner.lock().await;
            (inner.settings.proxy.clone(), inner.proxy_secret.clone())
        };
        let Some(p) = settings else { return Ok(None) };
        let has_password = p.has_password;
        self.proxy_from(p, url, move || match (has_password, sealed) {
            (true, Some(hex_blob)) => unseal_proxy_password(&hex_blob),
            // A proxy account with no password: the user name is still sent.
            (false, _) => Ok(String::new()),
            // The settings say there is a password and the store has none.
            // Connecting without it would ask the proxy to let unauthenticated
            // traffic through, so say what is wrong instead.
            (true, None) => Err(missing_proxy_password()),
        })
        .await
    }

    /// The proxy `p` describes, as the engine takes it; `password` is asked
    /// for only when there is an account to sign in with.
    async fn proxy_from(&self, p: ProxySettings, url: &str, password: impl FnOnce() -> ApiResult<String>) -> ApiResult<Option<Arc<EngineProxy>>> {
        let kind = match p.kind {
            crate::ProxyKind::Http => EngineProxyKind::Http,
            crate::ProxyKind::Https => EngineProxyKind::Https,
            crate::ProxyKind::Socks5 => EngineProxyKind::Socks5,
            crate::ProxyKind::Socks4 => EngineProxyKind::Socks4,
            crate::ProxyKind::System => {
                // WinHTTP resolves http and https only; an FTP address is
                // asked about as the same host over http. A PAC script may be
                // fetched and run: off the async threads.
                let target = match url.split_once("://") {
                    Some((s, rest)) if !s.eq_ignore_ascii_case("http") && !s.eq_ignore_ascii_case("https") => format!("http://{rest}"),
                    _ => url.to_string(),
                };
                let lookup = self.system_proxy_lookup();
                let (answer, mut bypass) = tokio::task::spawn_blocking(move || lookup(&target))
                    .await
                    .map_err(|e| CoreApiError::Engine(e.to_string()))?
                    .map_err(CoreApiError::Store)?;
                bypass.extend(p.bypass.iter().cloned());
                return Ok(proxy_chain(answer, &bypass));
            }
        };
        let mut proxy = EngineProxy::new(kind, &p.host, p.port).with_bypass(p.bypass.clone());
        // The user's own choice for the proxy they entered; never for one
        // Windows or a PAC script names (the System branch above).
        if p.windows_sign_in && matches!(kind, EngineProxyKind::Http | EngineProxyKind::Https) {
            proxy = proxy.with_windows_sign_in();
        }
        if p.plain_http_via_get && matches!(kind, EngineProxyKind::Http | EngineProxyKind::Https) {
            proxy = proxy.with_plain_http_forward();
        }
        let Some(user) = p.username.as_deref() else {
            return Ok(Arc::new(proxy).into());
        };
        let password = password()?;
        Ok(Some(Arc::new(proxy.with_credentials(user, password))))
    }

    /// What "follow Windows" asks for an address: the configured lookup
    /// (a test's), else Windows itself.
    fn system_proxy_lookup(&self) -> SystemProxyLookup {
        self.config.system_proxy_lookup.clone().unwrap_or_else(|| Arc::new(voltget_core::net::system_proxy::windows_proxy_for))
    }

    /// With "follow Windows", the route that decides the proxy for every
    /// host a download's connections reach — the first address, every
    /// redirect and every mirror alike — each answer kept for the rest of
    /// that download (NET-D4). Before, Windows was asked about the first
    /// address only and its answer applied to all of them: a host Windows
    /// sends through a proxy could be reached directly, and an intranet host
    /// it reaches directly could be sent to an outside proxy. `None` for
    /// every other setting: one proxy, or none, for every host.
    pub(crate) async fn proxy_route(&self) -> Option<RouteRef> {
        let p = self.inner.lock().await.settings.proxy.clone()?;
        // Routes from the same settings answer alike, and say so (GUI-015):
        // Windows itself, or the lookup a test configured, and the bypass list.
        let source = match &self.config.system_proxy_lookup {
            Some(l) => format!("lookup {:p}", Arc::as_ptr(l)),
            None => "windows".to_string(),
        };
        let identity = format!("system|{source}|{}", p.bypass.join(";"));
        (p.kind == crate::ProxyKind::System)
            .then(|| RouteRef(Arc::new(SystemRoute { lookup: self.system_proxy_lookup(), bypass: p.bypass, answers: Default::default(), identity })))
    }

    /// The SOCKS5 proxy torrents go through, as the engine takes it, or
    /// `None` when there is no proxy or it is not one that can carry a
    /// torrent (HTTP, SOCKS4, "follow Windows": torrents then go direct, and
    /// the settings say so). A SOCKS5 proxy whose password cannot be read is
    /// an error, never a direct connection.
    pub(crate) async fn torrent_socks5(&self) -> ApiResult<Option<String>> {
        let kind = self.inner.lock().await.settings.proxy.as_ref().map(|p| p.kind);
        if kind != Some(crate::ProxyKind::Socks5) {
            return Ok(None);
        }
        match self.engine_proxy("https://torrent.invalid/").await? {
            Some(p) => p.socks5_url().map_err(CoreApiError::InvalidRequest),
            None => Ok(None),
        }
    }

    /// After the proxy or port forwarding changed: a running torrent engine
    /// that goes a different way is restarted. Its torrents wait in their
    /// queues and start again through the new engine; seeding comes back
    /// too.
    pub(crate) async fn reload_torrent_engine(&self) {
        if self.torrent.lock().await.is_none() {
            return;
        }
        // A proxy torrents cannot use as set is a reason to stop them, never
        // to send them around it: the restart then fails to start the engine
        // and the torrents say why.
        let wanted = self.torrent_socks5().await.map_err(|e| e.to_string());
        let forwarding = self.inner.lock().await.settings.torrent_port_forwarding;
        let encryption = self.inner.lock().await.settings.torrent_encryption;
        let running = { self.torrent.lock().await.as_ref().map(|e| e.encryption()) };
        // A fixed port the running engine does not listen on is applied by a
        // restart too (none fixed: whatever port it has is fine).
        let port = self.inner.lock().await.settings.torrent_listen_port;
        let listening = { self.torrent.lock().await.as_ref().and_then(|e| e.listen_addr()).map(|a| a.port()) };
        if wanted.as_ref().ok() == Some(&*self.torrent_proxy.lock().unwrap())
            && forwarding == self.torrent_port_forwarding.load(std::sync::atomic::Ordering::Relaxed)
            && running == Some(encryption.into())
            && port.is_none_or(|p| listening == Some(p))
        {
            return;
        }
        self.stop_all_seeding(true).await;
        // The engine's slot is held across the restart: a torrent that stops
        // and is started again waits here for the new engine, and can never
        // be handed the one that is shutting down.
        let mut slot = self.torrent.lock().await;
        let runs: Vec<(DownloadId, Arc<std::sync::atomic::AtomicBool>)> = {
            let mut inner = self.inner.lock().await;
            let torrents: Vec<DownloadId> =
                inner.running.keys().copied().filter(|id| inner.jobs.get(id).is_some_and(|j| j.torrent.is_some())).collect();
            let mut runs = Vec::new();
            for id in torrents {
                if let Some(r) = inner.running.get_mut(&id) {
                    if r.intent == crate::StopIntent::RunToCompletion {
                        r.intent = crate::StopIntent::Requeue;
                    }
                    r.handle.cancel();
                    if let crate::StopHandle::Torrent(flag) = &r.handle {
                        runs.push((id, flag.clone()));
                    }
                }
            }
            runs
        };
        // The engine stops first: that ends every transfer at once, and the
        // jobs, already told to wait in their queues, report as they wind up.
        if let Some(engine) = slot.take() {
            engine.shutdown().await;
        }
        drop(slot);
        // Each old run has reported once its entry is gone or belongs to a
        // new run (a requeued torrent starts again straight away).
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let still = {
                let inner = self.inner.lock().await;
                runs.iter().any(|(id, flag)| {
                    matches!(inner.running.get(id).map(|r| &r.handle), Some(crate::StopHandle::Torrent(f)) if Arc::ptr_eq(f, flag))
                })
            };
            if !still || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tracing::info!("the torrent network settings changed: the torrent engine was restarted");
        self.restore_seeding().await;
        self.dispatch().await;
    }

    pub(crate) async fn changed(&self) -> ApiResult<()> {
        let limits = self.inner.lock().await.settings.server_limits.clone();
        self.refresh_server_caps(&limits);
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    // ── queues ──────────────────────────────────────────────────────────

    pub async fn create_queue(&self, name: &str, max_active: u32) -> ApiResult<QueueId> {
        let id = self.inner.lock().await.queues.create(name, max_active).map_err(invalid)?;
        self.changed().await?;
        Ok(id)
    }

    pub async fn rename_queue(&self, id: QueueId, name: &str) -> ApiResult<()> {
        self.inner.lock().await.queues.rename(id, name).map_err(invalid)?;
        self.changed().await
    }

    pub async fn set_queue_max_active(&self, id: QueueId, max_active: u32) -> ApiResult<()> {
        self.inner.lock().await.queues.set_max_active(id, max_active).map_err(invalid)?;
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    /// A queue's shared limit. Applies to its running downloads at once.
    pub async fn set_queue_limit(&self, id: QueueId, bytes_per_sec: Option<u64>) -> ApiResult<()> {
        let bytes_per_sec = checked_limit(bytes_per_sec)?;
        self.inner.lock().await.queues.set_limit(id, bytes_per_sec).map_err(invalid)?;
        if let Some(r) = self.queue_rates.lock().unwrap().get(&id) {
            r.set_rate(bytes_per_sec);
        }
        self.changed().await
    }

    /// Delete a queue: its downloads join the main queue, running ones keep
    /// running, and its scheduled actions are removed.
    pub async fn delete_queue(&self, id: QueueId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let moved = inner.queues.delete(id).map_err(invalid)?;
            for d in moved {
                if let Some(j) = inner.jobs.get_mut(&d) {
                    j.queue = QueueId::MAIN;
                }
            }
            inner.schedule.forget_queue(id);
            inner.quotas.forget_queue(id);
            inner.watches.forget_queue(id);
        }
        self.queue_rates.lock().unwrap().remove(&id);
        // An action armed for the queue goes with it (ENG-069).
        self.completion.lock().unwrap().queues.remove(&id);
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    /// Start a queue: every paused or waiting download in it is wanted again.
    pub async fn start_queue(&self, id: QueueId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            inner.queues.set_running(id, true).map_err(invalid)?;
            let order = inner.queues.get(id).map(|q| q.order.clone()).unwrap_or_default();
            for d in order {
                if let Some(j) = inner.jobs.get_mut(&d) {
                    if j.hold.is_none() && matches!(j.state, DownloadState::Queued | DownloadState::Paused) {
                        j.wanted = true;
                    }
                }
            }
        }
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    /// Pause every download that is transferring or waiting to. Progress is
    /// kept and each can be resumed; queues and their order are unchanged.
    /// Returns how many were paused.
    pub async fn pause_all(&self) -> ApiResult<u32> {
        let ids: Vec<DownloadId> = {
            let inner = self.inner.lock().await;
            // Round 97 (E3): one waiting to try again, for a network or for a login is
            // not `wanted` while it waits, yet starts again by itself: it is paused too
            // (as pausing it alone or Pause Queue does). Added for later stays.
            inner
                .jobs
                .values()
                .filter(|j| j.predownload.is_none())
                .filter(|j| {
                    j.state.is_active()
                        || j.state == DownloadState::Queued
                            && (j.wanted || matches!(j.waiting, Some(crate::queues::WaitReason::Retrying | crate::queues::WaitReason::Offline | crate::queues::WaitReason::Credentials)))
                })
                .map(|j| j.id)
                .collect()
        };
        let mut n = 0;
        for id in ids {
            if self.pause(id).await.is_ok() {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Resume every paused download. Each starts as its queue allows — a
    /// stopped queue keeps it waiting, a full one queues it — exactly as
    /// resuming it alone would. Downloads added for later and failed ones are
    /// left as they are. Returns how many were resumed.
    pub async fn resume_all(&self) -> ApiResult<u32> {
        let ids: Vec<DownloadId> = {
            let inner = self.inner.lock().await;
            inner.jobs.values().filter(|j| j.predownload.is_none()).filter(|j| j.state == DownloadState::Paused && j.hold.is_none()).map(|j| j.id).collect()
        };
        let mut n = 0;
        for id in ids {
            if self.resume(id).await.is_ok() {
                n += 1;
            }
        }
        Ok(n)
    }

    /// The downloads Cancel All would cancel now: those the engine is
    /// working on (probing, downloading, verifying). A paused download, one
    /// waiting in its queue, one added for later and a finished one are not
    /// active and are left alone.
    /// Remove Completed: forget every completed download in one command. The
    /// files stay where they are (see `remove`). Returns how many were removed.
    pub async fn remove_completed(&self) -> ApiResult<u32> {
        let ids: Vec<DownloadId> = {
            let inner = self.inner.lock().await;
            inner.jobs.values().filter(|j| j.state == DownloadState::Completed).map(|j| j.id).collect()
        };
        let mut n = 0;
        for id in ids {
            if self.remove(id, false).await.is_ok() {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Download Again: the same request as before (source, name, folder,
    /// category, queue, priority, limit, route, media choice, request context)
    /// as a new download. The name is made unique if the old file is still
    /// there; nothing is overwritten.
    pub async fn download_again(&self, id: DownloadId) -> ApiResult<DownloadId> {
        let req = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let mut req = job.request.clone();
            if let Some(dir) = job.destination.parent() {
                req.destination_dir = dir.to_string_lossy().into_owned();
            }
            if req.torrent.is_none() {
                req.file_name = job.destination.file_name().map(|n| n.to_string_lossy().into_owned());
            }
            // A queue or category deleted since goes back to the default.
            req.queue = inner.queues.get(job.queue).is_some().then_some(job.queue);
            if req.category.as_deref().is_some_and(|c| inner.categories.get(c).is_none()) {
                req.category = None;
            }
            req.idempotency_key = None;
            // The first one was already agreed to; asking again for the same
            // source would be noise.
            req.hold = None;
            req.start_immediately = true;
            req
        };
        self.create_download(req).await
    }

    /// The download a URL is already, by the same rule a batch uses: scheme
    /// and host case-insensitive, default port, fragment and login ignored.
    /// Cancelled downloads do not count. For Add's "already in VoltGet" prompt.
    pub async fn find_existing(&self, url: &str) -> Option<DownloadId> {
        let key = batch::dedupe_key(url.trim());
        let inner = self.inner.lock().await;
        inner
            .jobs
            .values()
            .filter(|j| j.state != DownloadState::Cancelled)
            .filter(|j| batch::dedupe_key(&j.request.url) == key || j.final_url.as_deref().is_some_and(|f| batch::dedupe_key(f) == key))
            .map(|j| j.id)
            .min()
    }

    pub async fn cancel_all_candidates(&self) -> Vec<DownloadId> {
        let inner = self.inner.lock().await;
        inner.jobs.values().filter(|j| j.predownload.is_none()).filter(|j| j.state.is_active()).map(|j| j.id).collect()
    }

    /// Cancel All: discard the partial data of every active download the user
    /// confirmed. `confirmed` is the list the confirmation counted (from
    /// [`Self::cancel_all_candidates`]); the Core cancels only those that are
    /// still active now, so a download that started after the user said yes
    /// is never cancelled, and one that finished or was paused meanwhile is
    /// skipped. Returns how many were cancelled.
    pub async fn cancel_all(&self, confirmed: &[DownloadId]) -> ApiResult<u32> {
        let ids: std::collections::BTreeSet<DownloadId> = {
            let inner = self.inner.lock().await;
            confirmed
                .iter()
                .copied()
                .filter(|id| inner.jobs.get(id).is_some_and(|j| j.state.is_active()))
                .collect()
        };
        let mut n = 0;
        for id in ids {
            if self.cancel(id).await.is_ok() {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Stop a queue: its transferring downloads stop and wait, still wanted,
    /// so starting the queue again continues them.
    /// Pause every download in a queue that is running or waiting to. The
    /// queue itself stays open: one added later still starts.
    pub async fn pause_queue(&self, id: QueueId) -> ApiResult<()> {
        let targets: Vec<DownloadId> = {
            let inner = self.inner.lock().await;
            let q = inner.queues.get(id).ok_or_else(|| invalid(crate::queues::QueueError::Unknown))?;
            q.order
                .iter()
                .copied()
                .filter(|d| inner.jobs.get(d).is_some_and(|j| j.state.is_active() || j.state == DownloadState::Queued))
                .collect()
        };
        for d in targets {
            if let Err(e) = self.pause(d).await {
                tracing::debug!(%d, error = %e, "a download in a paused queue was not paused");
            }
        }
        Ok(())
    }

    /// Resume the paused downloads of a queue. Whether the queue runs is left
    /// as it is: a stopped queue keeps them waiting.
    pub async fn resume_queue(&self, id: QueueId) -> ApiResult<()> {
        let targets: Vec<DownloadId> = {
            let inner = self.inner.lock().await;
            let q = inner.queues.get(id).ok_or_else(|| invalid(crate::queues::QueueError::Unknown))?;
            q.order
                .iter()
                .copied()
                .filter(|d| inner.jobs.get(d).is_some_and(|j| j.state == DownloadState::Paused && j.hold.is_none()))
                .collect()
        };
        for d in targets {
            if let Err(e) = self.resume(d).await {
                tracing::debug!(%d, error = %e, "a download in a resumed queue was not resumed");
            }
        }
        Ok(())
    }

    /// A torrent's own upload cap; `None`: none of its own (the global upload
    /// limit still holds). Applies at once to a torrent that is running or
    /// seeding, and to every later run.
    pub async fn set_torrent_upload_limit(&self, id: DownloadId, bytes_per_sec: Option<u64>) -> ApiResult<()> {
        let bytes_per_sec = voltget_core::limiter::validate_limit(bytes_per_sec).map_err(|e| invalid(e.to_string()))?;
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.torrent.is_none() {
                return Err(invalid("only a torrent uploads"));
            }
            job.request.policy.upload_limit_bps = bytes_per_sec;
        }
        self.apply_torrent_limits(id).await?;
        self.changed().await
    }

    /// The peers a torrent is connected to now: empty when it is not running
    /// or seeding. Read on demand, for Properties; never stored or logged.
    pub async fn torrent_peers(&self, id: DownloadId) -> ApiResult<Vec<crate::TorrentPeer>> {
        let hash = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(t) = job.torrent.as_ref() else {
                return Err(invalid("that download is not a torrent"));
            };
            t.info_hash
        };
        let Some(engine) = self.torrent.lock().await.clone() else {
            return Ok(Vec::new());
        };
        let Some(handle) = engine.find(hash) else {
            return Ok(Vec::new());
        };
        // The adapter by its name, from the local address the connection uses.
        let listed = self.adapters.list();
        let adapter_of = |local: &str| {
            let ip: std::net::IpAddr = local.parse().ok()?;
            listed
                .iter()
                .find(|i| i.ipv4.iter().any(|a| std::net::IpAddr::V4(*a) == ip) || i.ipv6.iter().any(|a| std::net::IpAddr::V6(*a) == ip))
                .map(|i| i.name.clone())
        };
        Ok(engine
            .peers(handle)
            .await
            .into_iter()
            .map(|p| {
                let adapter = p.local.as_deref().and_then(adapter_of);
                torrent_peer(p, adapter)
            })
            .collect())
    }

    /// The trackers a torrent announces to and how each answered: empty when
    /// it is not running or seeding. Read on demand, for Properties; never
    /// stored or logged.
    pub async fn torrent_trackers(&self, id: DownloadId) -> ApiResult<Vec<crate::TorrentTracker>> {
        use crate::dto::TorrentTrackerState as S;
        use voltget_torrent::engine::TrackerState as E;
        let hash = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(t) = job.torrent.as_ref() else {
                return Err(invalid("that download is not a torrent"));
            };
            t.info_hash
        };
        let Some(engine) = self.torrent.lock().await.clone() else {
            return Ok(Vec::new());
        };
        let Some(handle) = engine.find(hash) else {
            return Ok(Vec::new());
        };
        Ok(engine
            .tracker_status(handle)
            .await
            .into_iter()
            .map(|t| crate::TorrentTracker {
                secret: voltget_torrent::share::carries_secret(&t.url),
                url: voltget_torrent::share::masked(&t.url),
                tier: t.tier,
                state: match t.state {
                    E::NotContacted => S::NotContacted,
                    E::Contacting => S::Contacting,
                    E::Working => S::Working,
                    E::Failing => S::Failing,
                },
                message: t.message,
                next_announce_secs: t.next_announce_secs,
                seeds: t.seeds,
                peers: t.peers,
            })
            .collect())
    }

    /// What a running torrent can count on to finish (`None` when it is not
    /// running, or before its details arrive). Read from what libtorrent
    /// knows: VoltGet sends no scrape request for it.
    pub async fn torrent_health(&self, id: DownloadId) -> ApiResult<Option<crate::TorrentHealth>> {
        let hash = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(t) = job.torrent.as_ref() else {
                return Err(invalid("that download is not a torrent"));
            };
            t.info_hash
        };
        let Some(engine) = self.torrent.lock().await.clone() else { return Ok(None) };
        let Some(handle) = engine.find(hash) else { return Ok(None) };
        Ok(engine.health(handle).await.map(|h| crate::TorrentHealth {
            verdict: crate::HealthVerdict::of(h.missing_pieces, h.unavailable_pieces, h.reported_seeds),
            seeds_connected: h.seeds_connected,
            peers_connected: h.peers_connected,
            distributed_copies_milli: h.distributed_copies_milli,
            missing_pieces: h.missing_pieces,
            unavailable_pieces: h.unavailable_pieces,
            reported_seeds: h.reported_seeds,
            reported_peers: h.reported_peers,
        }))
    }

    /// A running torrent's piece map in at most `cells` cells (1 to 1024).
    /// `None` when it is not running, or before its details arrive.
    pub async fn torrent_piece_map(&self, id: DownloadId, cells: u32) -> ApiResult<Option<crate::TorrentPieceMap>> {
        let hash = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let Some(t) = job.torrent.as_ref() else {
                return Err(invalid("that download is not a torrent"));
            };
            t.info_hash
        };
        let Some(engine) = self.torrent.lock().await.clone() else { return Ok(None) };
        let Some(handle) = engine.find(hash) else { return Ok(None) };
        let cell = |c: voltget_torrent::engine::PieceCell| crate::TorrentPieceCell {
            verified: c.verified,
            downloading: c.downloading,
            missing: c.missing,
            unavailable: c.unavailable,
            skipped: c.skipped,
        };
        Ok(engine.piece_map(handle, usize::try_from(cells).unwrap_or(1024)).await.map(|m| {
            let stuck = (m.totals.unavailable > 0).then(|| {
                let n = m.totals.unavailable;
                format!("{n} {} on no connected peer: it cannot finish until a peer that has {} connects", if n == 1 { "piece is" } else { "pieces are" }, if n == 1 { "it" } else { "them" })
            });
            crate::TorrentPieceMap {
                pieces: m.pieces,
                cells: m.cells.into_iter().map(cell).collect(),
                totals: cell(m.totals),
                availability_min: m.availability_min,
                availability_mean_x100: m.availability_mean_x100,
                stuck,
            }
        }))
    }

    /// The application-wide limit on downloads transferring at once, above
    /// each queue's own. `None`: only the queues' limits.
    pub async fn set_max_active_downloads(&self, max: Option<u32>) -> ApiResult<()> {
        if max.is_some_and(|n| !(1..=crate::dto::MAX_ACTIVE_DOWNLOADS).contains(&n)) {
            return Err(invalid(format!("between 1 and {} downloads at once", crate::dto::MAX_ACTIVE_DOWNLOADS)));
        }
        self.inner.lock().await.settings.max_active_downloads = crate::dto::ActiveLimit(max);
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    /// When the schedule next needs the PC awake (a Start or Resume), in
    /// Unix seconds, for a wake timer.
    pub async fn next_scheduled_wake(&self) -> Option<i64> {
        self.inner.lock().await.schedule.next_wake(unix_now() as i64, &chrono::Local)
    }

    // ── when everything has finished ─────────────────────────────────────

    /// Arm what happens once every download has finished. Validated here:
    /// a program must be an existing `.exe` by its full path, and its
    /// arguments are kept as a list, never joined into a command line.
    pub async fn set_completion_action(&self, action: crate::dto::CompletionAction) -> ApiResult<()> {
        checked_completion(&action)?;
        {
            let mut c = self.completion.lock().unwrap();
            c.action = action;
            c.armed_at = unix_now();
        }
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    pub fn completion_action(&self) -> crate::dto::CompletionAction {
        self.completion.lock().unwrap().action.clone()
    }

    /// Arm `action` for when queue `queue` has finished (ENG-069): nothing
    /// of it transferring, waiting to, being checked, extracted or exported,
    /// and something of it finished since. `None` disarms it. Checked as the
    /// global action is; never kept across a restart.
    pub async fn set_queue_completion_action(&self, queue: QueueId, action: crate::dto::CompletionAction) -> ApiResult<()> {
        checked_completion(&action)?;
        if self.inner.lock().await.queues.get(queue).is_none() {
            return Err(invalid(crate::queues::QueueError::Unknown));
        }
        {
            let mut c = self.completion.lock().unwrap();
            match action {
                crate::dto::CompletionAction::None => c.queues.remove(&queue),
                action => c.queues.insert(queue, (action, unix_now())),
            };
        }
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// Arm `action` for when download `id` has finished, its scan,
    /// extraction and exports included (ENG-069). `None` disarms it.
    pub async fn set_download_completion_action(&self, id: DownloadId, action: crate::dto::CompletionAction) -> ApiResult<()> {
        checked_completion(&action)?;
        {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.state == DownloadState::Completed && action != crate::dto::CompletionAction::None {
                return Err(invalid("that download has already finished"));
            }
        }
        {
            let mut c = self.completion.lock().unwrap();
            match action {
                crate::dto::CompletionAction::None => c.downloads.remove(&id),
                action => c.downloads.insert(id, action),
            };
        }
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// What is armed per queue and per download now.
    pub fn scoped_completion_actions(&self) -> Vec<(crate::CompletionScope, crate::dto::CompletionAction)> {
        let c = self.completion.lock().unwrap();
        c.queues
            .iter()
            .map(|(q, (a, _))| (crate::CompletionScope::Queue { queue: *q }, a.clone()))
            .chain(c.downloads.iter().map(|(id, a)| (crate::CompletionScope::Download { id: *id }, a.clone())))
            .collect()
    }

    /// The queue and download actions that are due, handed to the shell once
    /// each and disarmed. On the same tick as `check_all_finished`.
    pub async fn check_scoped_finished(&self) {
        let (queues, downloads) = {
            let c = self.completion.lock().unwrap();
            if c.queues.is_empty() && c.downloads.is_empty() {
                return;
            }
            (c.queues.clone(), c.downloads.clone())
        };
        let mut due: Vec<(crate::CompletionScope, crate::dto::CompletionAction)> = Vec::new();
        let mut gone: Vec<crate::CompletionScope> = Vec::new();
        {
            let inner = self.inner.lock().await;
            // Busy as `check_all_finished` counts it, for one download.
            let busy = |j: &crate::JobRecord| {
                inner.running.contains_key(&j.id)
                    || inner.extracting.contains_key(&j.id)
                    || inner.scanning.contains_key(&j.id)
                    || j.state == DownloadState::Probing
                    || (j.wanted && j.state == DownloadState::Queued)
                    || (j.state == DownloadState::Completed
                        && crate::queues::post_download_pending(
                            j.scan.as_ref().map(|s| (s.state, s.extracted)),
                            j.archive.as_ref().map(|a| (a.state, a.wanted)),
                            j.exports.iter().map(|e| e.state),
                        )
                        .is_some())
            };
            for (q, (action, armed_at)) in &queues {
                if inner.queues.get(*q).is_none() {
                    gone.push(crate::CompletionScope::Queue { queue: *q });
                    continue;
                }
                let mut members = inner.jobs.values().filter(|j| j.queue == *q);
                let finished = members.clone().any(|j| j.state == DownloadState::Completed && j.completed_at_unix.is_some_and(|t| t >= *armed_at));
                if finished && !members.any(&busy) {
                    due.push((crate::CompletionScope::Queue { queue: *q }, action.clone()));
                }
            }
            for (id, action) in &downloads {
                match inner.jobs.get(id) {
                    None => gone.push(crate::CompletionScope::Download { id: *id }),
                    Some(j) if j.state == DownloadState::Cancelled => gone.push(crate::CompletionScope::Download { id: *id }),
                    Some(j) if j.state == DownloadState::Completed && !busy(j) => due.push((crate::CompletionScope::Download { id: *id }, action.clone())),
                    Some(_) => {}
                }
            }
        }
        let mut fired = Vec::new();
        {
            let mut c = self.completion.lock().unwrap();
            for scope in gone {
                match scope {
                    crate::CompletionScope::Queue { queue } => c.queues.remove(&queue),
                    crate::CompletionScope::Download { id } => c.downloads.remove(&id).map(|a| (a, 0)),
                };
            }
            for (scope, action) in due {
                // Disarmed once, and only if it is still what was armed.
                let still = match scope {
                    crate::CompletionScope::Queue { queue } => c.queues.get(&queue).is_some_and(|(a, _)| *a == action) && c.queues.remove(&queue).is_some(),
                    crate::CompletionScope::Download { id } => c.downloads.get(&id) == Some(&action) && c.downloads.remove(&id).is_some(),
                };
                if still {
                    fired.push((scope, action));
                }
            }
        }
        if fired.is_empty() {
            return;
        }
        for (scope, action) in fired {
            tracing::info!(?scope, ?action, "a queue or download has finished; its completion action is due");
            self.emit(CoreEvent::CompletionDue { scope, action });
        }
        self.emit(CoreEvent::ConfigurationChanged);
    }

    /// If an action is armed and everything is done — nothing transferring,
    /// waiting to, being checked or being extracted, and something finished
    /// since it was armed — hand it to the shell once and disarm it.
    pub async fn check_all_finished(&self) {
        let (action, armed_at) = {
            let c = self.completion.lock().unwrap();
            if c.action == crate::dto::CompletionAction::None {
                return;
            }
            (c.action.clone(), c.armed_at)
        };
        let done = {
            let inner = self.inner.lock().await;
            // A finished download is not finished with while its own scan,
            // a wanted extraction or an export still waits its turn: a
            // shutdown armed for "everything has finished" would cut it off.
            let busy = !inner.running.is_empty()
                || !inner.extracting.is_empty()
                || !inner.scanning.is_empty()
                || inner.jobs.values().any(|j| {
                    j.state == DownloadState::Probing
                        || (j.wanted && j.state == DownloadState::Queued)
                        || (j.state == DownloadState::Completed
                            && crate::queues::post_download_pending(
                                j.scan.as_ref().map(|s| (s.state, s.extracted)),
                                j.archive.as_ref().map(|a| (a.state, a.wanted)),
                                j.exports.iter().map(|e| e.state),
                            )
                            .is_some())
                });
            let finished = inner.jobs.values().any(|j| j.state == DownloadState::Completed && j.completed_at_unix.is_some_and(|t| t >= armed_at));
            !busy && finished
        };
        if !done {
            return;
        }
        {
            let mut c = self.completion.lock().unwrap();
            if c.action != action {
                return;
            }
            c.action = crate::dto::CompletionAction::None;
        }
        tracing::info!(?action, "every download has finished");
        self.emit(CoreEvent::AllFinished { action });
        self.emit(CoreEvent::ConfigurationChanged);
    }

    pub async fn stop_queue(&self, id: QueueId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            inner.queues.set_running(id, false).map_err(invalid)?;
            let order = inner.queues.get(id).map(|q| q.order.clone()).unwrap_or_default();
            for d in order {
                if let Some(r) = inner.running.get_mut(&d) {
                    if r.intent == StopIntent::RunToCompletion {
                        r.intent = StopIntent::Requeue;
                        r.handle.cancel();
                    }
                } else if inner.launching.contains_key(&d) {
                    // Still starting: given up, and back in its place. One
                    // that cannot be given up is stopped once it runs
                    // (`honour_late_stop`). RC4: nothing stopped either, and
                    // the download ran on in a stopped queue.
                    if let Some(j) = inner.jobs.get_mut(&d).filter(|j| j.wanted && j.state == DownloadState::Probing) {
                        j.state = DownloadState::Queued;
                    }
                    Self::give_up_start(&inner, d);
                }
            }
        }
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    /// Move a download to another queue, at its end. A running download
    /// keeps running; the new queue's limit applies from its next start.
    pub async fn set_download_queue(&self, id: DownloadId, queue: QueueId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            if !inner.jobs.contains_key(&id) {
                return Err(CoreApiError::UnknownDownload(id));
            }
            inner.queues.assign(id, queue).map_err(invalid)?;
            if let Some(j) = inner.jobs.get_mut(&id) {
                j.queue = queue;
            }
        }
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    /// Move a download to `index` in its queue's order.
    pub async fn move_download(&self, id: DownloadId, index: usize) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            if !inner.jobs.contains_key(&id) {
                return Err(CoreApiError::UnknownDownload(id));
            }
            inner.queues.reorder(id, index).map_err(invalid)?;
        }
        self.changed().await?;
        self.dispatch().await;
        Ok(())
    }

    // ── schedule ────────────────────────────────────────────────────────

    pub async fn add_schedule_rule(&self, input: ScheduleRuleInput) -> ApiResult<u32> {
        let id = {
            let mut inner = self.inner.lock().await;
            if inner.queues.get(input.queue).is_none() {
                return Err(invalid(crate::schedule::ScheduleError::UnknownQueue));
            }
            inner.schedule.add(input).map_err(invalid)?
        };
        self.changed().await?;
        self.schedule_changed.notify_one();
        Ok(id)
    }

    pub async fn update_schedule_rule(&self, id: u32, input: ScheduleRuleInput) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            if inner.queues.get(input.queue).is_none() {
                return Err(invalid(crate::schedule::ScheduleError::UnknownQueue));
            }
            inner.schedule.update(id, input).map_err(invalid)?;
        }
        self.changed().await?;
        self.schedule_changed.notify_one();
        Ok(())
    }

    pub async fn remove_schedule_rule(&self, id: u32) -> ApiResult<()> {
        self.inner.lock().await.schedule.remove(id).map_err(invalid)?;
        self.changed().await?;
        self.schedule_changed.notify_one();
        Ok(())
    }

    /// Evaluate the schedule at `now` (unix seconds) in `tz` and apply what is
    /// due. The Core does this itself every few seconds in the PC's time zone;
    /// tests call it with a fixed time and zone.
    pub async fn apply_schedule_at<Tz: TimeZone>(&self, now: i64, tz: &Tz) {
        self.refresh_alt_speed(now, tz, false).await;
        self.refresh_limit_schedule(now, tz, false).await;
        // Feeds that are due, read beside the tick (a slow server never holds
        // the queue schedule).
        if let Some(me) = self.me.upgrade() {
            tokio::spawn(async move { me.rss_tick_at(now).await });
        }
        let actions = self.inner.lock().await.schedule.evaluate(now, tz);
        if actions.is_empty() {
            return;
        }
        for (queue, action) in actions {
            let result = match action {
                ScheduleAction::StartQueue => self.start_queue(queue).await,
                ScheduleAction::StopQueue => self.stop_queue(queue).await,
                ScheduleAction::PauseQueue => self.pause_queue(queue).await,
                ScheduleAction::ResumeQueue => self.resume_queue(queue).await,
            };
            if let Err(e) = result {
                tracing::warn!(%queue, ?action, error = %e, "a scheduled action could not be applied");
            } else {
                tracing::info!(%queue, ?action, "applied a scheduled action");
            }
        }
        let _ = self.persist().await;
    }

    /// The moments after `now` at which what the tick decides can next
    /// change: the scheduled download limit's and the alternative torrent
    /// speed's next boundary (or a switch by hand running out), and each queue
    /// rule's next time.
    #[doc(hidden)]
    pub async fn schedule_boundaries_at<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> Vec<i64> {
        let inner = self.inner.lock().await;
        let mut out: Vec<i64> = inner.schedule.next_runs(now, tz).into_values().collect();
        out.extend(inner.settings.limit_schedule.clone().active(now, tz).1);
        out.extend(inner.settings.torrent_alt_speed.clone().active(now, tz).1);
        out
    }

    // ── alternative torrent speed ───────────────────────────────────────

    /// Decide at `now` (local time `tz`) whether the alternative torrent
    /// speed applies, and give the engine its limits when that changed (or
    /// when `force`d: the limits themselves changed).
    async fn refresh_alt_speed<Tz: TimeZone>(&self, now: i64, tz: &Tz, force: bool) {
        let (changed, expired, active) = {
            let mut inner = self.inner.lock().await;
            let held = inner.settings.torrent_alt_speed.override_until;
            let (active, _) = inner.settings.torrent_alt_speed.active(now, tz);
            let expired = held != inner.settings.torrent_alt_speed.override_until;
            let changed = active != inner.alt_active;
            inner.alt_active = active;
            (changed, expired, active)
        };
        if expired {
            let _ = self.persist().await;
        }
        if changed || force {
            tracing::info!(active, "alternative torrent speed");
            self.balance_download_cap().await;
            self.emit(CoreEvent::ConfigurationChanged);
        }
    }

    /// The alternative torrent speed: its limits, its mode (normal,
    /// alternative, scheduled) and its windows. Checked, kept, and decided
    /// again at once (a switch by hand made under the old schedule is
    /// dropped).
    pub async fn set_torrent_alt_speed(&self, alt: crate::speed_schedule::AltSpeed) -> ApiResult<()> {
        self.set_torrent_alt_speed_at(alt, unix_now() as i64, &chrono::Local).await
    }

    #[doc(hidden)]
    pub async fn set_torrent_alt_speed_at<Tz: TimeZone>(&self, alt: crate::speed_schedule::AltSpeed, now: i64, tz: &Tz) -> ApiResult<()> {
        let mut alt = alt.validated().map_err(invalid)?;
        alt.override_until = None;
        for bps in [alt.download_bps, alt.upload_bps].into_iter().flatten() {
            checked_limit(Some(bps))?;
        }
        self.inner.lock().await.settings.torrent_alt_speed = alt;
        self.persist().await?;
        self.refresh_alt_speed(now, tz, true).await;
        self.schedule_changed.notify_one();
        Ok(())
    }

    /// Switch the alternative torrent speed on or off by hand. On a schedule
    /// the switch holds until the schedule's next boundary.
    pub async fn switch_torrent_alt_speed(&self, on: bool) -> ApiResult<()> {
        self.switch_torrent_alt_speed_at(on, unix_now() as i64, &chrono::Local).await
    }

    #[doc(hidden)]
    pub async fn switch_torrent_alt_speed_at<Tz: TimeZone>(&self, on: bool, now: i64, tz: &Tz) -> ApiResult<()> {
        self.inner.lock().await.settings.torrent_alt_speed.switch(on, now, tz);
        self.persist().await?;
        self.refresh_alt_speed(now, tz, false).await;
        self.schedule_changed.notify_one();
        Ok(())
    }

    // ── scheduled download limit (ENG-027) ──────────────────────────────

    /// Decide at `now` (local time `tz`) whether the scheduled download limit
    /// applies, and hand the limiter the new limit when that changed (or when
    /// `force`d: the limit itself changed). Running downloads keep to it from
    /// their next read (`limiter`: a waiting worker sees a new rate within
    /// 100 ms). The scheduler tick wakes at the boundary itself
    /// ([`schedule_boundaries_at`](Self::schedule_boundaries_at)), so it is
    /// applied as it passes (ENG-027.2).
    async fn refresh_limit_schedule<Tz: TimeZone>(&self, now: i64, tz: &Tz, force: bool) {
        let (changed, expired, active) = {
            let mut inner = self.inner.lock().await;
            let held = inner.settings.limit_schedule.override_until;
            let (active, _) = inner.settings.limit_schedule.active(now, tz);
            let expired = held != inner.settings.limit_schedule.override_until;
            let changed = active != inner.limit_alt_active;
            inner.limit_alt_active = active;
            (changed, expired, active)
        };
        if expired {
            let _ = self.persist().await;
        }
        if changed || force {
            tracing::info!(active, "scheduled download limit");
            self.balance_download_cap().await;
            self.emit(CoreEvent::ConfigurationChanged);
        }
    }

    /// The scheduled download limit: its limit, its mode (normal, on,
    /// scheduled) and its windows. Checked, kept, and decided again at once.
    pub async fn set_limit_schedule(&self, schedule: crate::speed_schedule::AltSpeed) -> ApiResult<()> {
        self.set_limit_schedule_at(schedule, unix_now() as i64, &chrono::Local).await
    }

    #[doc(hidden)]
    pub async fn set_limit_schedule_at<Tz: TimeZone>(&self, schedule: crate::speed_schedule::AltSpeed, now: i64, tz: &Tz) -> ApiResult<()> {
        let mut schedule = schedule.validated().map_err(invalid)?;
        schedule.override_until = None;
        // HTTP downloads have no upload to limit.
        schedule.upload_bps = None;
        checked_limit(schedule.download_bps)?;
        self.inner.lock().await.settings.limit_schedule = schedule;
        self.persist().await?;
        self.refresh_limit_schedule(now, tz, true).await;
        self.schedule_changed.notify_one();
        Ok(())
    }

    /// Switch the scheduled limit on or off by hand. On a schedule the
    /// switch holds until the schedule's next boundary.
    pub async fn switch_limit_schedule(&self, on: bool) -> ApiResult<()> {
        self.switch_limit_schedule_at(on, unix_now() as i64, &chrono::Local).await
    }

    #[doc(hidden)]
    pub async fn switch_limit_schedule_at<Tz: TimeZone>(&self, on: bool, now: i64, tz: &Tz) -> ApiResult<()> {
        self.inner.lock().await.settings.limit_schedule.switch(on, now, tz);
        self.persist().await?;
        self.refresh_limit_schedule(now, tz, false).await;
        self.schedule_changed.notify_one();
        Ok(())
    }

    /// The scheduled download limit as it stands now.
    pub async fn limit_schedule(&self) -> crate::TorrentAltSpeedState {
        self.limit_schedule_at(unix_now() as i64, &chrono::Local).await
    }

    #[doc(hidden)]
    pub async fn limit_schedule_at<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> crate::TorrentAltSpeedState {
        let settings = self.inner.lock().await.settings.limit_schedule.clone();
        let (active, next) = settings.clone().active(now, tz);
        crate::TorrentAltSpeedState { settings, active, next_change_unix: next }
    }

    /// The download limit HTTP downloads keep to now, all together (`None`:
    /// none): the global limit, or the scheduled one while it applies, less
    /// the share running torrents take.
    pub fn http_download_limit(&self) -> Option<u64> {
        self.traffic.limit(voltget_core::limiter::Direction::Download)
    }

    /// The alternative torrent speed as it stands now.
    pub async fn torrent_alt_speed(&self) -> crate::TorrentAltSpeedState {
        self.torrent_alt_speed_at(unix_now() as i64, &chrono::Local).await
    }

    #[doc(hidden)]
    pub async fn torrent_alt_speed_at<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> crate::TorrentAltSpeedState {
        let settings = self.inner.lock().await.settings.torrent_alt_speed.clone();
        let (active, next) = settings.clone().active(now, tz);
        crate::TorrentAltSpeedState { settings, active, next_change_unix: next }
    }

    /// What libtorrent holds now for each running torrent session (standard
    /// first): its download and upload rate limits (`None`: none). Empty
    /// before the engine starts.
    pub async fn torrent_session_rates(&self) -> Vec<(Option<i64>, Option<i64>)> {
        // The lock is let go before the engine is asked.
        let engine = self.torrent.lock().await.clone();
        match engine {
            Some(engine) => engine.session_rates(),
            None => Vec::new(),
        }
    }

    // ── categories ──────────────────────────────────────────────────────

    /// Every change to the categories: saved first, then made in memory, so
    /// a save that fails changes nothing and says why (see
    /// `StateStore::save_categories`).
    async fn change_categories<R>(
        &self,
        jobs: crate::CategoryJobs,
        edit: impl FnOnce(&mut crate::categories::CategoryBook, &mut bool) -> ApiResult<R>,
    ) -> ApiResult<R> {
        let out = self.store.save_categories(&self.inner, jobs, edit).await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(out)
    }

    pub async fn add_category(&self, input: CategoryInput) -> ApiResult<String> {
        self.change_categories(crate::CategoryJobs::Untouched, |book, _| book.add(input).map_err(invalid)).await
    }

    pub async fn update_category(&self, id: &str, input: CategoryInput) -> ApiResult<()> {
        self.change_categories(crate::CategoryJobs::Untouched, |book, _| book.update(id, input).map_err(invalid)).await
    }

    /// A category's own rules for its torrents (`None`: none). With
    /// `apply_to_existing`, its torrents already added take them now (a
    /// running one's limits live; one seeding now keeps its rule until it
    /// next seeds); otherwise only torrents that first use the category from
    /// now on. Never moves data.
    pub async fn set_category_torrent_policy(&self, id: &str, policy: Option<crate::categories::TorrentCategoryPolicy>, apply_to_existing: bool) -> ApiResult<()> {
        if let Some(p) = &policy {
            checked_limit(p.download_limit_bps)?;
            checked_limit(p.upload_limit_bps)?;
            if p.seed_ratio_x100.is_some_and(|r| r == 0 || r > 100_000) {
                return Err(invalid("a seeding ratio is from 0.01 to 1000"));
            }
            if p.seed_minutes.is_some_and(|m| m == 0 || m > 527_040) {
                return Err(invalid("seeding time is from 1 minute to a year"));
            }
        }
        let jobs = if apply_to_existing { crate::CategoryJobs::TorrentPolicy(id.to_string()) } else { crate::CategoryJobs::Untouched };
        self.change_categories(jobs, |book, _| book.set_torrent_policy(id, policy).map_err(invalid)).await?;
        let live: Vec<(voltget_torrent::InfoHash, Option<u64>, Option<u64>)> = {
            let mut inner = self.inner.lock().await;
            let mut live = Vec::new();
            if apply_to_existing {
                let ids: Vec<DownloadId> = inner.jobs.values().filter(|j| j.category == id && j.torrent.is_some()).map(|j| j.id).collect();
                for jid in ids {
                    let now = crate::category_policy_of(&mut inner, jid);
                    if let Some(job) = inner.jobs.get(&jid) {
                        let hash = job.torrent.as_ref().map(|t| t.info_hash);
                        let down = job.request.policy.limit_bps.or(now.and_then(|c| c.download_limit_bps));
                        let up = job.request.policy.upload_limit_bps.or(now.and_then(|c| c.upload_limit_bps));
                        live.extend(hash.map(|h| (h, down, up)));
                    }
                }
            }
            live
        };
        if let Some(engine) = { self.torrent.lock().await.clone() } {
            for (hash, down, up) in live {
                if let Some(handle) = engine.find(hash) {
                    let _ = engine.set_limits(handle, down, up);
                }
            }
        }
        Ok(())
    }

    /// Remove a user category; its downloads are categorised again. Files
    /// already on disk are not moved.
    pub async fn remove_category(&self, id: &str) -> ApiResult<()> {
        self.change_categories(crate::CategoryJobs::Removed(id.to_string()), |book, _| book.remove(id).map_err(invalid)).await
    }

    /// Relabel a download. Its file is not moved.
    pub async fn set_download_category(&self, id: DownloadId, category: &str) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            if inner.categories.get(category).is_none() {
                return Err(invalid(crate::categories::CategoryError::Unknown));
            }
            let j = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            j.category = category.to_string();
            // Chosen by the user: from now on nothing decides it again, not
            // even the origin's file name when the download starts.
            j.request.category = Some(category.to_string());
        }
        self.changed().await
    }

    pub async fn set_category_folders(&self, on: bool) -> ApiResult<()> {
        self.change_categories(crate::CategoryJobs::Untouched, |_, folders| {
            *folders = on;
            Ok(())
        })
        .await
    }

    /// "All in subfolders" (GUI-079): every category in its own subfolder of
    /// the download folder, and category folders on, as one change saved
    /// once: all of it or none of it.
    ///
    /// The store is written whole, to a temporary file that is synced and
    /// then renamed over the old one, so a crash leaves it as it was or as it
    /// is now, never between. Memory takes the change only once it is on
    /// disk: a save that fails (the store locked, the disk full) changes
    /// nothing and says why. Moves no files: downloads already made stay
    /// where they are, and only downloads that start from now on use the
    /// new folders.
    pub async fn put_categories_in_subfolders(&self) -> ApiResult<crate::categories::SubfoldersApplied> {
        let applied = self
            .change_categories(crate::CategoryJobs::Untouched, |book, folders| {
                let was_on = *folders;
                *folders = true;
                Ok(crate::categories::SubfoldersApplied { changed: book.all_in_subfolders(), category_folders_were_on: was_on })
            })
            .await;
        if applied.is_err() {
            tracing::warn!("All in subfolders could not be saved; nothing was changed");
        }
        applied
    }

    /// Use HTTP/3 where a server offers it ([`GlobalSettings::http3`]).
    /// Applies to connections made from now on.
    pub async fn set_http3(&self, on: bool) -> ApiResult<()> {
        self.inner.lock().await.settings.http3 = on;
        self.changed().await
    }

    // ── settings ────────────────────────────────────────────────────────

    /// The folder for downloads that do not name one. Must be an absolute
    /// path to a folder VoltGet can create or already exists.
    pub async fn set_download_dir(&self, dir: Option<String>) -> ApiResult<()> {
        let dir = match dir.map(|d| d.trim().to_string()).filter(|d| !d.is_empty()) {
            None => None,
            Some(d) => {
                let p = Path::new(&d);
                if !p.is_absolute() || d.chars().any(char::is_control) || d.len() > 1024 {
                    return Err(invalid("the download folder must be a full path, such as D:\\Downloads"));
                }
                tokio::fs::create_dir_all(p)
                    .await
                    .map_err(|e| invalid(format!("VoltGet cannot use that folder: {e}")))?;
                if !tokio::fs::metadata(p).await.map(|m| m.is_dir()).unwrap_or(false) {
                    return Err(invalid("that path is not a folder"));
                }
                Some(d)
            }
        };
        self.inner.lock().await.settings.download_dir = dir;
        self.changed().await
    }

    /// How downloads that do not choose are accelerated: `Automatic` (the
    /// normal VoltGet engine) or a deliberate single connection.
    ///
    /// Applies to downloads started after the call; a running download keeps
    /// the strategy it started with rather than changing it mid-transfer.
    pub async fn set_acceleration(&self, mode: Acceleration) -> ApiResult<()> {
        self.inner.lock().await.settings.acceleration = mode;
        self.changed().await
    }

    /// Choose acceleration for one download.
    ///
    /// Takes effect the next time the download starts or resumes. A running
    /// transfer keeps the strategy it started with: switching mid-flight
    /// would mean tearing down connections and re-planning segments, and doing
    /// that silently under a running download is not a trade the user asked
    /// for. Telemetry keeps reporting the mode actually in use.
    pub async fn set_download_acceleration(&self, id: DownloadId, mode: Acceleration) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            job.request.policy.acceleration = Some(mode);
        }
        self.changed().await
    }

    /// Whether metered adapters may join downloads for speed. Applies to
    /// downloads started afterwards.
    pub async fn set_metered_networks(&self, policy: MeteredPolicy) -> ApiResult<()> {
        self.inner.lock().await.settings.metered_networks = policy;
        self.changed().await
    }

    /// Answer [`MeteredPolicy::Ask`] for one download.
    ///
    /// Allowing it while the download is running and a metered adapter was
    /// left out restarts the transfer, so the adapter joins now rather than
    /// at some later resume. The restart is a stop and a resume: what is on
    /// disk stays, and nothing is fetched twice.
    pub async fn set_download_metered(&self, id: DownloadId, allow: bool) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            job.request.policy.use_metered = Some(allow);
            let rejoin = allow && job.metered_held;
            job.metered_held = false;
            if rejoin {
                if let Some(r) = inner.running.get_mut(&id) {
                    if r.intent == StopIntent::RunToCompletion {
                        r.intent = StopIntent::Restart;
                        r.handle.cancel();
                    }
                }
            }
        }
        self.changed().await
    }

    /// The most connections one download may open — a ceiling for automatic
    /// acceleration, which still measures how many are worth using and may
    /// use far fewer. `None`: the engine's own ceiling. Applies to downloads
    /// started afterwards.
    pub async fn set_connection_ceiling(&self, ceiling: Option<u32>) -> ApiResult<()> {
        if ceiling.is_some_and(|c| !(1..=64).contains(&c)) {
            return Err(invalid("a download can use 1 to 64 connections"));
        }
        self.inner.lock().await.settings.max_connections_per_download = ceiling;
        self.changed().await
    }

    /// Sites with a connection cap of their own (IDM-REA feature 5): each site
    /// a host name (it and every host under it) or an address, each cap 1 to
    /// 64, at most 64 sites, none twice; an empty list removes them. A cap
    /// only lowers what a download opens to that site's servers. Applies to
    /// downloads started afterwards.
    pub async fn set_server_limits(&self, limits: Vec<crate::dto::ServerLimit>) -> ApiResult<()> {
        let limits = crate::hosts::cleaned_server_limits(limits).map_err(invalid)?;
        self.inner.lock().await.settings.server_limits = limits;
        self.changed().await
    }

    /// Configure the proxy, or `None` for direct connections. Applies to
    /// downloads started afterwards. The password is sealed with the OS
    /// secret store before it is saved and is never returned.
    ///
    /// `None` keeps the proxy's "Connect directly to" list, unused, for the
    /// next proxy set (GUI-078): it is about the sites, not the proxy. The
    /// proxy's address and sealed password are not kept.
    pub async fn set_proxy(&self, input: Option<ProxyInput>) -> ApiResult<()> {
        let Some(input) = input else {
            let mut inner = self.inner.lock().await;
            if let Some(p) = inner.settings.proxy.take() {
                inner.settings.proxy_bypass_kept = p.bypass;
            }
            inner.proxy_secret = None;
            drop(inner);
            self.changed().await?;
            self.reload_torrent_engine().await;
            // What the proxy refused may go directly now.
            self.wake_credential_waits(None, true).await;
            return Ok(());
        };
        // The bypass list outlives a change of proxy, and a time without one
        // (GUI-078): it is about the sites.
        let bypass = self.saved_bypass().await;
        let settings = proxy_settings_from(&input, bypass)?;
        let mut inner = self.inner.lock().await;
        let same_account = inner
            .settings
            .proxy
            .as_ref()
            .is_some_and(|p| p.host == settings.host && p.port == settings.port && p.username == settings.username);
        let secret = match input.password {
            Some(p) if p.is_empty() => None,
            Some(p) => Some(hex::encode(secret::seal(secret::Purpose::ProxyPassword, p.as_bytes()).map_err(|e| CoreApiError::Store(e.to_string()))?)),
            // Unchanged account: keep the stored password.
            None if same_account => inner.proxy_secret.clone(),
            None => None,
        };
        inner.settings.proxy = Some(ProxySettings {
            has_password: secret.is_some(),
            ..settings
        });
        // The proxy's own list is the one now.
        inner.settings.proxy_bypass_kept.clear();
        inner.proxy_secret = secret;
        drop(inner);
        self.changed().await?;
        // Torrents follow a change of proxy at once, not at the next start.
        self.reload_torrent_engine().await;
        // Downloads the proxy refused a sign-in go again with the new one.
        self.wake_credential_waits(None, true).await;
        Ok(())
    }

    /// Set the hosts reached directly rather than through the proxy. Needs a
    /// proxy to be configured: without one everything is direct already.
    pub async fn set_proxy_bypass(&self, entries: Vec<String>) -> ApiResult<()> {
        let mut entries: Vec<String> = entries.iter().map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
        entries.dedup();
        let mut inner = self.inner.lock().await;
        let Some(current) = inner.settings.proxy.clone() else {
            return Err(invalid("set up a proxy first"));
        };
        let updated = ProxySettings { bypass: entries, ..current };
        validate_proxy_settings(Some(&updated)).map_err(invalid)?;
        inner.settings.proxy = Some(updated);
        drop(inner);
        self.changed().await
    }

    /// Read Windows' own proxy settings, for the user to import. Changes
    /// nothing.
    pub async fn windows_proxy(&self) -> ApiResult<crate::dto::WindowsProxyImport> {
        use voltget_core::net::system_proxy::{bypass_rules, pick, windows_settings, SystemProxy};
        let s = tokio::task::spawn_blocking(windows_settings).await.map_err(|e| CoreApiError::Engine(e.to_string()))?;
        let fixed = s.proxy.as_deref().and_then(|p| pick(p, "https"));
        let (kind, host, port) = match fixed {
            Some(SystemProxy::Proxy { host, port, socks }) => {
                (Some(if socks { crate::ProxyKind::Socks4 } else { crate::ProxyKind::Http }), Some(host), Some(port))
            }
            _ => (None, None, None),
        };
        Ok(crate::dto::WindowsProxyImport {
            auto_detect: s.auto_detect,
            auto_config_url: s.auto_config_url,
            kind,
            host,
            port,
            bypass: s.bypass.as_deref().map(bypass_rules).unwrap_or_default(),
            unsupported: s.unsupported,
        })
    }

    /// Connect to `target` (default `https://www.microsoft.com/`) the way a
    /// download would: through the configured proxy, never around it. Only
    /// a connection is made; nothing is requested or sent.
    pub async fn test_proxy(&self, target: Option<String>) -> ApiResult<crate::dto::ProxyTest> {
        let (url, host, port) = proxy_test_target(target)?;
        let started = std::time::Instant::now();
        let proxy = self.engine_proxy(&url).await;
        self.connect_for_test(started, &host, port, proxy).await
    }

    /// Test the proxy the Options window holds now, before it is saved
    /// (GUI-091): `draft` as [`Self::set_proxy`] takes it (`None`: no proxy,
    /// so a direct connection) and checked the same way, with `bypass` the
    /// window's "Connect directly to" list (`None`: the saved one). The
    /// connection is made as [`Self::test_proxy`] makes it.
    ///
    /// Nothing is saved or changed: not the settings, not a password. A
    /// password the draft leaves out for the saved account is the saved one,
    /// as Save would keep it; one it gives is used for this test only, held
    /// in memory, and never returned, logged or written.
    pub async fn test_proxy_draft(&self, draft: Option<ProxyInput>, bypass: Option<Vec<String>>, target: Option<String>) -> ApiResult<crate::dto::ProxyTest> {
        let (url, host, port) = proxy_test_target(target)?;
        let Some(input) = draft else {
            return self.connect_for_test(std::time::Instant::now(), &host, port, Ok(None)).await;
        };
        let bypass = match bypass {
            Some(entries) => cleaned_bypass(entries),
            None => self.saved_bypass().await,
        };
        let settings = proxy_settings_from(&input, bypass)?;
        let (same_account_password, sealed) = {
            let inner = self.inner.lock().await;
            let same = inner
                .settings
                .proxy
                .as_ref()
                .is_some_and(|p| p.has_password && p.host == settings.host && p.port == settings.port && p.username == settings.username);
            (same, inner.proxy_secret.clone())
        };
        let started = std::time::Instant::now();
        let typed = input.password;
        let proxy = self
            .proxy_from(settings, &url, move || match typed {
                Some(p) => Ok(p),
                None if same_account_password => sealed.as_deref().map(unseal_proxy_password).unwrap_or_else(|| Err(missing_proxy_password())),
                None => Ok(String::new()),
            })
            .await;
        self.connect_for_test(started, &host, port, proxy).await
    }

    /// The "Connect directly to" list a proxy saved now would have.
    async fn saved_bypass(&self) -> Vec<String> {
        let inner = self.inner.lock().await;
        inner.settings.proxy.as_ref().map(|p| p.bypass.clone()).unwrap_or_else(|| inner.settings.proxy_bypass_kept.clone())
    }

    /// Connect to `host:port` through `proxy` (or directly) the way a
    /// download would. Only a connection is made; nothing is requested.
    async fn connect_for_test(
        &self,
        started: std::time::Instant,
        host: &str,
        port: u16,
        proxy: ApiResult<Option<Arc<EngineProxy>>>,
    ) -> ApiResult<crate::dto::ProxyTest> {
        let proxy = match proxy {
            Ok(p) => p,
            Err(e) => {
                return Ok(crate::dto::ProxyTest { ok: false, via: None, millis: 0, message: Some(e.to_string()) });
            }
        };
        let host = host.to_string();
        let via = proxy.as_ref().filter(|p| !p.bypasses(&host)).map(|p| format!("{}:{}", p.host, p.port));
        let Some(iface) = self.select_interfaces(&crate::dto::DownloadPolicy::default(), false).await.adapters.first().cloned() else {
            return Ok(crate::dto::ProxyTest { ok: false, via, millis: 0, message: Some("no usable network adapter is available".into()) });
        };
        let tls = voltget_core::net::tls::client_config().map_err(|e| CoreApiError::Engine(e.to_string()))?;
        let opts = voltget_core::net::client::ClientConfigOpts { proxy, ..Default::default() };
        let client = voltget_core::net::client::InterfaceClient::new(iface, tls, opts, Arc::new(std::sync::atomic::AtomicU64::new(0)));
        // The address is the user's own choice: a local one may be tested.
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            client.connect_raw(&host, port, voltget_core::net::context::LocalDestinations::Allow),
        )
        .await;
        let millis = started.elapsed().as_millis() as u64;
        Ok(match result {
            Ok(Ok(_stream)) => crate::dto::ProxyTest { ok: true, via, millis, message: None },
            Ok(Err(e)) => crate::dto::ProxyTest { ok: false, via, millis, message: Some(e.to_string()) },
            Err(_) => crate::dto::ProxyTest { ok: false, via, millis, message: Some("no answer within 20 seconds".into()) },
        })
    }

    /// How much Volt Boost remembers: one entry per origin and kind of link.
    pub fn volt_boost_memory(&self) -> crate::dto::VoltBoostMemory {
        crate::dto::VoltBoostMemory { remembered: self.perf.lock().unwrap().remembered() }
    }

    /// Forget every learned starting level. Downloads start by file size
    /// again until they learn afresh.
    pub async fn forget_volt_boost_memory(&self) -> ApiResult<()> {
        let perf = self.perf.clone();
        tokio::task::spawn_blocking(move || {
            let mut p = perf.lock().unwrap();
            p.clear();
            p.save()
        })
        .await
        .map_err(|e| CoreApiError::Engine(e.to_string()))?
        .map_err(|e| CoreApiError::Store(e.to_string()))
    }

    // ── batch ───────────────────────────────────────────────────────────

    /// What [`Self::create_batch`] would add from `text`, judged the same
    /// way against the downloads here now, with nothing created (ENG-072):
    /// the Batch window shows this count, so it is the count that is added.
    pub async fn preview_batch(&self, text: &str, patterns: bool) -> batch::BatchPreview {
        let existing: HashMap<String, DownloadId> = {
            let inner = self.inner.lock().await;
            inner.jobs.values().filter(|j| j.predownload.is_none()).filter(|j| j.state != DownloadState::Cancelled).map(|j| (batch::dedupe_key(&j.request.url), j.id)).collect()
        };
        batch::preview(text, &existing, patterns)
    }

    /// Add many URLs. Each line is judged on its own; one bad line never
    /// fails the others.
    pub async fn create_batch(&self, req: BatchRequest) -> ApiResult<BatchResult> {
        if !req.destination_dir.trim().is_empty() && !Path::new(req.destination_dir.trim()).is_absolute() {
            return Err(invalid("the folder must be a full path"));
        }
        let existing: HashMap<String, DownloadId> = {
            let inner = self.inner.lock().await;
            if let Some(q) = req.queue {
                if inner.queues.get(q).is_none() {
                    return Err(invalid(crate::queues::QueueError::Unknown));
                }
            }
            if let Some(c) = &req.category {
                if inner.categories.get(c).is_none() {
                    return Err(invalid(crate::categories::CategoryError::Unknown));
                }
            }
            inner
                .jobs
                .values()
                .filter(|j| j.state != DownloadState::Cancelled)
                .map(|j| (batch::dedupe_key(&j.request.url), j.id))
                .collect()
        };
        if req.browser.len() > batch::MAX_BROWSER_LINKS {
            return Err(invalid("too many links from the browser in one batch"));
        }
        // What the browser sent with each of its links (ENG-085), by address.
        let given = |v: &Option<String>| v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        let browser: HashMap<&str, &batch::BatchBrowserLink> = req.browser.iter().map(|l| (l.url.trim(), l)).collect();
        let (candidates, mut items) = batch::parse_with(&req.text, &existing, req.patterns);
        // The caller recognises the manifests, as it does for a single add;
        // the Core never guesses what a URL is.
        let streams: BTreeSet<u32> = req.stream_lines.iter().copied().collect();
        let requests = candidates
            .iter()
            .map(|c| {
                let mut create = CreateDownloadRequest::new(c.url.clone(), req.destination_dir.trim());
                create.start_immediately = req.start;
                create.queue = req.queue;
                create.category = req.category.clone();
                if let Some(p) = &req.policy {
                    create.policy = p.clone();
                }
                if let Some(l) = browser.get(c.url.as_str()) {
                    create.cookie = given(&l.cookie);
                    create.referer = given(&l.referrer);
                    create.user_agent = given(&l.user_agent);
                    // A page chose this address, not the user: it gets a
                    // page-chosen address's rules (run-2 lead 1). Starting the
                    // batch is still the user's own choice.
                    create.source = Some(crate::DownloadSource { kind: crate::DownloadSourceKind::BrowserAdd, browser: l.browser.clone(), private: l.private });
                    create.started_by_user = req.start;
                }
                if streams.contains(&c.line) {
                    create.media = Some(MediaRequest::as_delivered(MediaKind::Stream, MediaQuality::Best));
                }
                create
            })
            .collect();
        // One write of the job store for the whole batch.
        let created = self.create_downloads(requests).await;
        for (c, result) in candidates.into_iter().zip(created) {
            let outcome = match result {
                Ok(id) => BatchOutcome::Added { id },
                Err(e) => BatchOutcome::Failed { message: e.to_string() },
            };
            items.push(BatchItem {
                line: c.line,
                index: c.index,
                // What is reported back never carries a login: the Core has
                // moved it into the sealed store (`lift_userinfo`).
                url: batch::redacted(&c.url),
                outcome,
            });
        }
        items.sort_by_key(|i| (i.line, i.index.unwrap_or(0)));
        Ok(BatchResult { items })
    }
}

/// A file this system runs as a program: an `.exe` on Windows; elsewhere a
/// file its owner, group or anyone may execute.
fn is_program(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) && p.is_file()
    }
}

/// A completion action that can be carried out: a program is an `.exe` (off
/// Windows: an executable file) at a full path, with at most 32 arguments of
/// at most 1024 characters.
fn checked_completion(action: &crate::dto::CompletionAction) -> ApiResult<()> {
    if let crate::dto::CompletionAction::LaunchProgram { path, args } = action {
        let p = Path::new(path.trim());
        if !p.is_absolute() || !is_program(p) {
            return Err(invalid(if cfg!(windows) { "choose a program (.exe) by its full path" } else { "choose a program by its full path" }));
        }
        if args.len() > 32 || args.iter().any(|a| a.len() > 1024 || a.contains('\0')) {
            return Err(invalid("too many arguments, or one too long"));
        }
    }
    Ok(())
}

/// Check a "Connect directly to" list.
/// A proxy as `input` describes it, normalised and checked as Save checks
/// it, with `bypass` as its "Connect directly to" list. Holds no password.
fn proxy_settings_from(input: &ProxyInput, bypass: Vec<String>) -> ApiResult<ProxySettings> {
    let system = input.kind == crate::ProxyKind::System;
    let host = if system { String::new() } else { input.host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase() };
    let username = input.username.as_ref().map(|u| u.trim().to_string()).filter(|u| !u.is_empty() && !system);
    let settings = ProxySettings {
        kind: input.kind,
        host,
        port: if system { 0 } else { input.port },
        username,
        has_password: false,
        bypass,
        // Only an HTTP proxy the user entered may be answered with their
        // Windows sign-in, and only when they say so (ENG-052).
        // There is no Windows logon to answer with on another system.
        windows_sign_in: cfg!(windows) && input.windows_sign_in && matches!(input.kind, crate::ProxyKind::Http | crate::ProxyKind::Https),
        // The user's choice for this proxy alone; never for "follow
        // Windows" (ENG-053).
        plain_http_via_get: input.plain_http_via_get && matches!(input.kind, crate::ProxyKind::Http | crate::ProxyKind::Https),
    };
    validate_proxy_settings(Some(&settings)).map_err(invalid)?;
    if input.password.as_ref().is_some_and(|p| p.len() > 1024 || p.chars().any(char::is_control)) {
        return Err(invalid("that proxy password cannot be used"));
    }
    Ok(settings)
}

/// A "Connect directly to" list as `set_proxy_bypass` takes it.
fn cleaned_bypass(entries: Vec<String>) -> Vec<String> {
    let mut entries: Vec<String> = entries.iter().map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
    entries.dedup();
    entries
}

/// Where a proxy test connects: `target`, or `https://www.microsoft.com/`.
fn proxy_test_target(target: Option<String>) -> ApiResult<(String, String, u16)> {
    let url = target.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "https://www.microsoft.com/".into());
    let uri: http::Uri = url.parse().map_err(|_| invalid("not a valid address"))?;
    let host = uri.host().ok_or_else(|| invalid("that address has no host"))?.trim_matches(['[', ']']).to_string();
    let port = match (uri.port_u16(), uri.scheme_str()) {
        (Some(p), _) => p,
        (None, Some("http")) => 80,
        (None, Some("https")) => 443,
        (None, Some("ftp") | Some("ftpes")) => 21,
        (None, Some("ftps")) => 990,
        _ => return Err(invalid("test with an http, https or ftp address")),
    };
    Ok((url, host, port))
}

fn unseal_proxy_password(hex_blob: &str) -> ApiResult<String> {
    hex::decode(hex_blob)
        .ok()
        .and_then(|b| secret::open(secret::Purpose::ProxyPassword, &b).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| {
            CoreApiError::Store(
                "VoltGet could not read the saved proxy password on this Windows account. \
                 Open Settings and enter the proxy password again."
                    .into(),
            )
        })
}

fn missing_proxy_password() -> CoreApiError {
    CoreApiError::Store("the saved proxy password is missing. Open Settings and enter it again.".into())
}

pub(crate) fn validate_proxy_bypass(bypass: &[String]) -> Result<(), &'static str> {
    if bypass.len() > 200
        || bypass.iter().any(|b| b.is_empty() || b.len() > 253 || !b.chars().all(|c| c.is_ascii_alphanumeric() || ".-_*:/<>[]".contains(c)))
    {
        return Err("a bypass entry is a host name, *.domain, .domain, an IP address or range, or <local>");
    }
    Ok(())
}

/// Check a proxy's address and user name.
pub(crate) fn validate_proxy_settings(p: Option<&ProxySettings>) -> Result<(), &'static str> {
    let Some(p) = p else { return Ok(()) };
    validate_proxy_bypass(&p.bypass)?;
    if p.kind == crate::ProxyKind::System {
        return Ok(());
    }
    let host = p.host.as_str();
    let ok_host = !host.is_empty()
        && host.len() <= 253
        && !host.contains("://")
        && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'));
    if !ok_host {
        return Err("enter the proxy's host name or IP address, without http://");
    }
    if p.port == 0 {
        return Err("enter the proxy's port, 1 to 65535");
    }
    if p.username.as_ref().is_some_and(|u| u.len() > 255 || u.chars().any(char::is_control) || u.contains(':')) {
        return Err("that proxy user name cannot be used");
    }
    Ok(())
}

/// Asks Windows (or a test) which proxies an address takes, in the order to
/// try them, and Windows' bypass list. Blocking.
pub type SystemProxyLookup = Arc<dyn Fn(&str) -> Result<(Vec<SystemProxy>, Vec<String>), String> + Send + Sync>;

/// A proxy list as the engine's proxy, each entry falling back to the next
/// (ENG-053). `None` when the list is empty or starts with `DIRECT`.
fn proxy_chain(list: Vec<SystemProxy>, bypass: &[String]) -> Option<Arc<EngineProxy>> {
    use voltget_core::net::proxy::Fallback;
    let mut next: Option<Fallback> = None;
    for entry in list.into_iter().rev() {
        next = Some(match entry {
            SystemProxy::Direct => Fallback::Direct,
            SystemProxy::Proxy { host, port, socks } => {
                let kind = if socks { EngineProxyKind::Socks4 } else { EngineProxyKind::Http };
                let mut proxy = EngineProxy::new(kind, host, port).with_bypass(bypass.to_vec());
                if let Some(after) = next.take() {
                    proxy = proxy.with_fallback(after);
                }
                Fallback::Proxy(Arc::new(proxy))
            }
        });
    }
    match next {
        Some(Fallback::Proxy(first)) => Some(first),
        _ => None,
    }
}

/// The answers a [`SystemRoute`] has had, by scheme, host and port.
type RouteAnswers = HashMap<(String, String, u16), Option<Arc<EngineProxy>>>;

/// "Follow Windows", host by host. One per download: an answer is kept for
/// the download's later connections to the same scheme, host and port.
struct SystemRoute {
    lookup: SystemProxyLookup,
    /// The user's own bypass list, added to Windows'.
    bypass: Vec<String>,
    answers: std::sync::Mutex<RouteAnswers>,
    /// The settings this route answers from (`ProxyRoute::identity`).
    identity: String,
}

impl ProxyRoute for SystemRoute {
    fn identity(&self) -> Option<String> {
        Some(self.identity.clone())
    }

    fn route(&self, scheme: &str, host: &str, port: u16) -> Result<Option<Arc<EngineProxy>>, String> {
        let key = (scheme.to_string(), host.to_ascii_lowercase(), port);
        if let Some(known) = self.answers.lock().unwrap().get(&key) {
            return Ok(known.clone());
        }
        let shown = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
        let (answer, mut bypass) = (self.lookup)(&format!("{scheme}://{shown}:{port}/"))?;
        bypass.extend(self.bypass.iter().cloned());
        let proxy = proxy_chain(answer, &bypass).filter(|p| !p.bypasses(host));
        self.answers.lock().unwrap().insert(key, proxy.clone());
        Ok(proxy)
    }
}

/// One peer as the API reports it: what the engine measured, the adapter by
/// its name. Never its local address.
fn torrent_peer(p: voltget_torrent::PeerSnapshot, adapter: Option<String>) -> crate::TorrentPeer {
    crate::TorrentPeer {
        adapter,
        address: p.address,
        client: p.client,
        connection: p.connection,
        downloaded_bytes: p.downloaded_bytes,
        uploaded_bytes: p.uploaded_bytes,
        progress_ppm: p.progress_ppm,
        seed: p.seed,
        encrypted: p.encrypted,
        incoming: p.incoming,
        snubbed: p.snubbed,
        found_via: p.found_via.iter().map(|s| (*s).to_string()).collect(),
        // Measured by libtorrent for every connected peer: a 0 is a peer
        // standing still, not one unknown.
        download_bps: Some(p.download_bps),
        upload_bps: Some(p.upload_bps),
    }
}

#[cfg(test)]
mod peer_tests {
    use super::*;

    #[test]
    fn a_peer_reaches_the_api_with_its_measured_rates() {
        // RC2 issue 10B: the per-peer payload rates go through to
        // `torrent_peers`, and the local address does not.
        let snap = voltget_torrent::PeerSnapshot {
            address: "10.0.0.7:6881".into(),
            client: Some("qBittorrent".into()),
            connection: Some("utp".into()),
            downloaded_bytes: 9_000,
            uploaded_bytes: 1_000,
            download_bps: 123_456,
            upload_bps: 0,
            local: Some("192.168.1.20".into()),
            seed: true,
            encrypted: true,
            stream_encrypted: false,
            progress_ppm: 1_000_000,
            incoming: false,
            snubbed: false,
            hashfails: 0,
            on_parole: false,
            found_via: vec!["dht"],
        };
        let p = torrent_peer(snap, Some("Ethernet".into()));
        assert_eq!((p.download_bps, p.upload_bps), (Some(123_456), Some(0)), "a measured 0 stays a 0");
        assert_eq!((p.downloaded_bytes, p.uploaded_bytes, p.adapter.as_deref()), (9_000, 1_000, Some("Ethernet")));
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("192.168.1.20"), "{json}");
        assert!(json.contains(r#""download_bps":123456"#) && json.contains(r#""upload_bps":0"#), "{json}");
    }
}

/// How [`CoreState::honour_late_stop`] stops a transfer that a stop reached
/// while it was starting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LateStop {
    /// Cancelled while it started: its files are discarded once it stops, as
    /// `cancel` does, so nothing of it is synced (`cancel_discarding`, RC2
    /// issue 11 stop latency).
    Discard,
    /// Removed while it started, perhaps to be undone: its files are the
    /// removal's to keep or delete, so it stops as a pause does, with its
    /// final checkpoint.
    KeepFiles,
    /// Paused while it started, or a shutdown began: so it is not left
    /// transferring into a closing app.
    Pause,
    /// Its queue was stopped while it started: back to waiting, still wanted.
    Requeue,
}

/// The stop for a transfer just registered as running, from its record
/// (`job`: whether it is wanted, whether it reads Cancelled; `None` once it
/// is gone), whether its queue is stopped and whether the application is
/// shutting down. `None`: it runs.
fn late_stop(job: Option<(bool, bool)>, queue_stopped: bool, shutting_down: bool) -> Option<LateStop> {
    match job {
        None => Some(LateStop::KeepFiles),
        Some((_, true)) => Some(LateStop::Discard),
        Some((false, false)) => Some(LateStop::Pause),
        // Before a shutdown's pause, which would lose its place in the queue.
        Some(_) if queue_stopped => Some(LateStop::Requeue),
        Some(_) if shutting_down => Some(LateStop::Pause),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RC2 issue 11 review: of the stops that land while a transfer starts,
    /// only a cancel of a record still there discards (no final sync of
    /// files about to be deleted). A record already gone (a removal, which
    /// Undo may bring back) keeps its final checkpoint, as a pause and a
    /// shutdown do; a wanted job runs.
    #[test]
    fn only_a_cancel_that_lands_while_it_starts_discards() {
        for (stopped, shutting_down) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(late_stop(Some((false, true)), stopped, shutting_down), Some(LateStop::Discard));
            assert_eq!(late_stop(Some((true, true)), stopped, shutting_down), Some(LateStop::Discard));
            assert_eq!(late_stop(None, stopped, shutting_down), Some(LateStop::KeepFiles), "a removal keeps its files for Undo");
            assert_eq!(late_stop(Some((false, false)), stopped, shutting_down), Some(LateStop::Pause));
        }
        assert_eq!(late_stop(Some((true, false)), false, true), Some(LateStop::Pause), "a shutdown stops it as a pause");
        for shutting_down in [false, true] {
            assert_eq!(late_stop(Some((true, false)), true, shutting_down), Some(LateStop::Requeue), "a stopped queue keeps its place");
        }
        assert_eq!(late_stop(Some((true, false)), false, false), None, "wanted: it runs");
    }
}
