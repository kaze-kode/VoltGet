// SPDX-License-Identifier: AGPL-3.0-only
//! Verified simultaneous multi-source: **mirror lanes**.
//!
//! A download may name mirrors: other servers that publish the same file
//! (a Metalink document lists them). With a SHA-2 digest the finished file is
//! checked against, they feed the file *at once*, and they do it as links of
//! the one engine, not as a second one: a lane is an adapter downloading from
//! one mirror ([`InterfaceId::with_lane`]), a link like any other, with its
//! own Volt Boost controller, health, benching, straggler release, rate and
//! origin coordination. The ledger, the part file and the resume state stay
//! one; a byte is committed once, by whichever link wrote it, and counted
//! once.
//!
//! Nothing a mirror serves reaches the file before the mirror is proven to
//! serve *this* file, through this adapter: followed to where it serves it
//! (as the probe follows an address, under the mirror's own destination
//! policy), the same length, ranges served, and byte windows at random
//! offsets inside what is already on disk equal to the same ranges from the
//! mirror ([`crate::source::verify_mirror`]). A name, a size or an address
//! that looks alike is never enough. A mirror that serves other bytes is out
//! of the download on every adapter; one that cannot be checked yet, or does
//! not answer, is benched and checked again later, as a failed link is
//! retried.
//!
//! Its responses are then held to the mirror's own validator, as the
//! download's are to its own: a mirror that republishes the file mid-way is
//! caught the same way. The digest checked before the file takes its name is
//! what finally proves every byte, whoever wrote it.
//!
//! A mirror's address is a secret like any download address (it may be a
//! signed link): it is never logged, never shown, never written down. A lane
//! is named by its number.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::interfaces::{InterfaceId, NetInterface};
use crate::net::context::{LocalDestinations, RequestContext};
use crate::net::InterfaceClient;
use crate::probe::Validator;
use crate::scheduler::boost::{initial_connections_learned, BoostMode, ConnectionController};
use crate::scheduler::policy::{LinkHealth, LinkState, SourceState};
use crate::LinkFailure;

use super::{join_origin, DigestAlgorithm, DownloadRequest, SessionConfig, Shared};

/// Another address that serves the download's file.
#[derive(Clone)]
pub struct Mirror {
    pub url: String,
    /// Whether the mirror may be on this computer. A mirror named by a
    /// document fetched from elsewhere may not ([`Self::from_document`]).
    /// The stricter of this and the download's own policy applies.
    pub local_destinations: LocalDestinations,
}

impl Mirror {
    pub fn new(url: impl Into<String>, local_destinations: LocalDestinations) -> Self {
        Self { url: url.into(), local_destinations }
    }

    /// A mirror a document named: never an address on this computer.
    pub fn from_document(url: impl Into<String>) -> Self {
        Self::new(url, LocalDestinations::Deny)
    }
}

impl std::fmt::Debug for Mirror {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mirror")
            .field("url", &"<omitted>")
            .field("local_destinations", &self.local_destinations)
            .finish()
    }
}

/// Most mirrors a download feeds from at once. More rarely pays: each is a
/// handshake, a probe and a controller per adapter.
pub const MAX_MIRRORS: usize = 4;

/// Whether `req`'s mirrors may feed the file at once: only when the finished
/// file is checked against a SHA-2 digest, the proof that every byte, from
/// whichever source, is the file's. Without one, mirrors are for failing
/// over, one at a time, and that is the caller's business.
pub fn mirrors_usable(req: &DownloadRequest) -> bool {
    let sha2 = req.expected_sha256.is_some()
        || req
            .expected_digest
            .as_ref()
            .is_some_and(|d| matches!(d.algorithm, DigestAlgorithm::Sha256 | DigestAlgorithm::Sha512));
    sha2 && !req.mirrors.is_empty()
}

/// One mirror, for every adapter's lane on it. Lane `k` is `sources[k - 1]`.
pub(super) struct MirrorSource {
    /// The address as given: followed again whenever the mirror is checked.
    pub url: Arc<str>,
    /// The download's context under the mirror's destination policy. Its
    /// credentials travel only to their own origin, as on any redirect.
    pub ctx: RequestContext,
    /// It served other bytes: out of this download, on every adapter.
    pub refused: AtomicBool,
}

impl MirrorSource {
    pub fn new(mirror: &Mirror, download: &RequestContext) -> Self {
        let mut ctx = download.clone();
        if mirror.local_destinations == LocalDestinations::Deny {
            ctx.local_destinations = LocalDestinations::Deny;
        }
        Self { url: Arc::from(mirror.url.as_str()), ctx, refused: AtomicBool::new(false) }
    }
}

/// What the run needs to add a download's mirror lanes.
pub(super) struct Lanes {
    pub sources: Vec<MirrorSource>,
}

impl Lanes {
    pub fn none() -> Self {
        Self { sources: Vec::new() }
    }

    pub fn for_request(req: &DownloadRequest) -> Self {
        if !mirrors_usable(req) {
            return Self::none();
        }
        Self { sources: req.mirrors.iter().take(MAX_MIRRORS).map(|m| MirrorSource::new(m, &req.context)).collect() }
    }

    /// One link per (adapter, mirror): its state, waiting for its mirror to
    /// be proven, and its client, bound to the adapter like the adapter's
    /// own. `adapters` are the download's clients; `remaining` what is left
    /// of the file; `links` how many links there are without these.
    pub fn links(
        &self,
        adapters: &[Arc<InterfaceClient>],
        cfg: &SessionConfig,
        remaining: u64,
        links: usize,
        new_client: &dyn Fn(Arc<NetInterface>) -> Arc<InterfaceClient>,
    ) -> Vec<(Arc<InterfaceClient>, LinkState)> {
        let limits = cfg.limits.sanitised();
        let total = links + adapters.len() * self.sources.len();
        let mut out = Vec::new();
        for lane in 1..=self.sources.len() as u16 {
            for adapter in adapters {
                let mut iface = adapter.interface().clone();
                iface.id = iface.id.with_lane(lane);
                let client = new_client(Arc::new(iface));
                let mut st = LinkState::new(cfg.throughput_half_life);
                st.set_rejoin_after(cfg.link_rejoin_after);
                st.source = SourceState::Verifying;
                st.controller = match cfg.boost {
                    BoostMode::SingleConnection => ConnectionController::fixed(1),
                    BoostMode::Auto if cfg.pin_connections.is_some() => {
                        ConnectionController::fixed(cfg.pin_connections.unwrap_or(1).clamp(1, limits.per_interface))
                    }
                    // A mirror has shown nothing yet: it shares the start
                    // with the others until it delivers, as a second adapter
                    // does.
                    BoostMode::Auto => ConnectionController::new(
                        initial_connections_learned(remaining, total, None, cfg.controller.min_segment),
                        limits.per_interface,
                        cfg.controller,
                    ),
                };
                out.push((client, st));
            }
        }
        out
    }
}

impl Shared {
    /// The mirror lane `id` downloads from; `None` for an adapter's own link.
    pub(super) fn mirror(&self, id: InterfaceId) -> Option<&MirrorSource> {
        id.lane.checked_sub(1).and_then(|k| self.mirrors.sources.get(k as usize))
    }

    /// The context a link's requests are made with.
    pub(super) fn link_ctx(&self, id: InterfaceId) -> &RequestContext {
        self.mirror(id).map_or(&self.ctx, |m| &m.ctx)
    }

    /// What a link's responses must not contradict: the download's
    /// validator, or its mirror's own.
    pub(super) fn link_validator(&self, id: InterfaceId) -> Validator {
        if !id.is_mirror() {
            return self.identity.validator.clone();
        }
        self.link_validators.lock().unwrap().get(&id).cloned().unwrap_or(Validator::None)
    }
}

/// Longest a mirror is given to answer where it serves the file.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest a mirror waits for enough of the file on disk to compare with,
/// before it is benched and checked again later.
const VERIFY_WAIT: Duration = Duration::from_secs(30);

/// Prove the mirror lane `client` runs serves this file, through its
/// adapter, and only then let it download.
pub(super) async fn join_mirror(shared: Arc<Shared>, client: Arc<InterfaceClient>) {
    let id = client.interface().id;
    let adapter = client.interface().name.clone();
    let Some(src) = shared.mirror(id) else { return };
    if src.refused.load(Ordering::Relaxed) {
        return refuse(&shared, id.lane, "bytes");
    }
    let failed = |why: LinkFailure, reason: &str, status: Option<u16>| {
        if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
            st.source_failed(why, status);
        }
        tracing::info!(iface = %id, adapter = %adapter, reason, status, "a mirror could not be checked; the download carries on without it for now");
    };
    // Where the mirror serves the file from, through this adapter, as the
    // probe follows the download's own address.
    let probed = tokio::time::timeout(PROBE_TIMEOUT, crate::probe::http::probe(&client, &src.url, &src.ctx)).await;
    if shared.is_stopping() {
        return;
    }
    let outcome = match probed {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return failed(e.link_failure(), "probe", e.http_status()),
        Err(_) => return failed(LinkFailure::SourceUnavailable, "timeout", None),
    };
    if outcome.identity.size != shared.identity.size {
        return refuse(&shared, id.lane, "size");
    }
    if !outcome.range_support.allows_segmentation() {
        return failed(LinkFailure::SourceUnavailable, "not_ranged", None);
    }
    let link = outcome.identity.final_url;
    // Something on disk to compare with.
    let deadline = Instant::now() + VERIFY_WAIT;
    let committed = loop {
        let c = shared.ledger.lock().unwrap().written().clone();
        let enough = crate::source::sample_windows(&c, crate::source::SAMPLE_WINDOW, 2, 1).len() >= 2;
        if enough || Instant::now() >= deadline || shared.is_stopping() {
            break c;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let verifying = Instant::now();
    let (verdict, validator) = crate::source::verify_mirror(
        &client,
        &src.ctx,
        &link,
        shared.identity.size,
        &committed,
        shared.writer.path(),
        rand::random(),
    )
    .await;
    if shared.is_stopping() {
        return;
    }
    match verdict {
        crate::source::Verdict::Same { windows, bytes } => {
            shared.link_urls.lock().unwrap().insert(id, Arc::from(link.as_str()));
            shared.link_validators.lock().unwrap().insert(id, validator);
            // What the check fetched, through this adapter from this mirror,
            // is this lane's first measure of speed: it joins measured, not
            // new, so a slow mirror is seen as slow before it takes work the
            // others would finish sooner (`tail_standdown`). Measured: a
            // 128 KiB/s mirror joining unmeasured near the end took 128 to
            // 488 KiB on up to four connections, and the download waited a
            // second and more for it with its fast source idle.
            let rate = (bytes + 1) as f64 / verifying.elapsed().as_secs_f64().max(1e-3);
            if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
                st.throughput.seed(rate, Instant::now());
                st.source_joined();
            }
            shared.admission.notify_waiters();
            tracing::info!(iface = %id, adapter = %adapter, windows, bytes, "mirror verified: the same length and the same bytes as on disk; it joins the download");
        }
        crate::source::Verdict::Different(why) => refuse(&shared, id.lane, why),
        crate::source::Verdict::Unverifiable(why) => failed(LinkFailure::SourceUnavailable, why, None),
    }
}

/// Mirror `lane` serves another file: out of the download on every adapter,
/// never checked again.
fn refuse(shared: &Shared, lane: u16, why: &str) {
    if let Some(src) = lane.checked_sub(1).and_then(|k| shared.mirrors.sources.get(k as usize)) {
        src.refused.store(true, Ordering::Relaxed);
    }
    let mut links = shared.links.lock().unwrap();
    for (id, st) in links.iter_mut().filter(|(id, _)| id.lane == lane) {
        if st.health != LinkHealth::Excluded {
            st.source_failed(LinkFailure::SourceMismatch, None);
            st.exclude(LinkFailure::SourceMismatch.as_str());
            st.last_failure = Some(LinkFailure::SourceMismatch);
            tracing::warn!(iface = %id, reason = why, "source identity mismatch: this mirror serves another file; it will not be used");
        }
    }
    drop(links);
    shared.admission.notify_waiters();
}

/// A request on link `id` failed in a way that ends a download with one
/// source. With mirrors, some of those end only a source: `true` when that
/// is what happened here and the download carries on.
///
/// * A mirror whose responses no longer describe what it was proven to
///   serve (its own validator changed, it stopped serving ranges, it sends
///   the download somewhere it may not go) is out on every adapter, for
///   good. One that answers "not found" or the like is benched and checked
///   again later, from its address as given.
/// * The download's own address serving another version, while a mirror
///   proven independently carries the file: its links are out, the mirrors
///   carry on, and the digest decides at the end. A mirror's standing never
///   depends on the download's validator, only on its own.
///
/// Anything that is not about a source (the disk, the resume state, a
/// cancellation) stays fatal.
pub(super) fn source_gone(shared: &Shared, id: InterfaceId, e: &crate::Error) -> bool {
    use crate::Error as E;
    let changed = matches!(e, E::ResourceChanged(_) | E::RangeIgnored | E::BlockedDestination(_) | E::InsecureRedirect(_));
    let unavailable = matches!(
        e,
        E::RangeNotSatisfiable | E::InvalidUrl(_) | E::TooManyRedirects(_) | E::ThrottledTooLong { .. } | E::Status { .. }
    );
    if id.is_mirror() {
        if changed {
            refuse(shared, id.lane, "changed");
            return true;
        }
        if unavailable {
            if let Some(st) = shared.links.lock().unwrap().get_mut(&id) {
                st.source_failed(e.link_failure(), e.http_status());
            }
            tracing::info!(iface = %id, failure = e.link_failure().as_str(), status = e.http_status(), "a mirror stopped serving the file; the download carries on without it for now");
            return true;
        }
        return false;
    }
    if !changed || shared.mirrors.sources.is_empty() {
        return false;
    }
    let mut links = shared.links.lock().unwrap();
    let mirror_carries = links.iter().any(|(k, s)| {
        k.is_mirror() && s.source == SourceState::Own && !matches!(s.health, LinkHealth::Offline | LinkHealth::Excluded)
    });
    if !mirror_carries {
        return false;
    }
    for (k, st) in links.iter_mut().filter(|(k, _)| !k.is_mirror()) {
        if st.health != LinkHealth::Excluded {
            st.exclude(LinkFailure::SourceMismatch.as_str());
            st.last_failure = Some(LinkFailure::SourceMismatch);
            tracing::warn!(iface = %k, "the download's own address now serves another version; its proven mirrors carry on");
        }
    }
    drop(links);
    shared.admission.notify_waiters();
    true
}

/// Mirror lanes not yet proven that have waited out their bench: checked
/// again, from the address as given. A proven lane that went offline comes
/// back on probation like any link (see `boost_tick`).
pub(super) fn recheck_due(shared: &Arc<Shared>, now: Instant) {
    let due: Vec<InterfaceId> = {
        let mut links = shared.links.lock().unwrap();
        links
            .iter_mut()
            .filter(|(id, st)| id.is_mirror() && st.source == SourceState::Failed && st.due_for_rejoin(now))
            .map(|(id, st)| {
                st.begin_recovery();
                st.source = SourceState::Verifying;
                *id
            })
            .collect()
    };
    if due.is_empty() {
        return;
    }
    let clients: BTreeMap<InterfaceId, Arc<InterfaceClient>> = {
        let c = shared.clients.lock().unwrap();
        due.iter().filter_map(|id| Some((*id, c.get(id)?.clone()))).collect()
    };
    for (id, client) in clients {
        tracing::info!(iface = %id, "checking a mirror again");
        tokio::spawn(join_mirror(shared.clone(), client));
    }
}

/// Each source's part of the download, over every adapter: empty for a
/// download without mirrors. `leases` is what each link holds uncommitted.
pub(super) fn source_telemetry(shared: &Shared, leases: &BTreeMap<InterfaceId, u64>) -> Vec<crate::telemetry::SourceTelemetry> {
    if shared.mirrors.sources.is_empty() {
        return Vec::new();
    }
    let links = shared.links.lock().unwrap();
    let mut out: Vec<crate::telemetry::SourceTelemetry> = (0..=shared.mirrors.sources.len() as u16)
        .map(|source| crate::telemetry::SourceTelemetry {
            source,
            refused: shared.mirror(InterfaceId::new(0).with_lane(source)).is_some_and(|m| m.refused.load(Ordering::Relaxed)),
            ..Default::default()
        })
        .collect();
    for (id, st) in links.iter() {
        let Some(row) = out.get_mut(id.lane as usize) else { continue };
        row.committed_bytes += st.bytes_committed;
        row.received_bytes += st.bytes_received;
        row.assigned_bytes += leases.get(id).copied().unwrap_or(0);
        row.smoothed_bps += st.throughput.bps().max(0.0) as u64;
        row.active_connections += st.active_connections;
        row.usable |= st.health.accepts_work() && !st.source.is_pending();
    }
    out
}

/// Join each new lane to its mirror's origin coordination.
pub(super) fn join_origins(cfg: &SessionConfig, lanes: &Lanes, links: &mut [(Arc<InterfaceClient>, LinkState)]) -> Vec<(InterfaceId, crate::scheduler::coordinator::Membership)> {
    let mut out = Vec::new();
    for (client, st) in links.iter_mut() {
        let id = client.interface().id;
        let Some(src) = id.lane.checked_sub(1).and_then(|k| lanes.sources.get(k as usize)) else { continue };
        if let Some(m) = join_origin(cfg, &src.url, id, st) {
            out.push((id, m));
        }
    }
    out
}
