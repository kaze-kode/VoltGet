// SPDX-License-Identifier: AGPL-3.0-only
//! Trying again after a failure that may pass.
//!
//! A download that fails for a reason the network or the origin may get over
//! — a dropped connection, a timeout, a 5xx, a rate limit — goes back to its
//! queue, waiting, instead of sitting in Failed until someone notices. It is
//! tried again after a backoff that doubles each time, with jitter so a queue
//! that failed together does not come back together; a `Retry-After` the
//! origin gave is obeyed, never shortened. While Windows reports no network
//! at all it waits for one instead, and those waits spend no attempts.
//!
//! A failure the user has to fix — a missing file, a refused login, a full
//! disk, a security refusal — is never retried: the error says why, and it
//! stays Failed. Neither is a download the user paused, cancelled or
//! retried by hand: their action replaces the schedule.
//!
//! Attempts are counted per run of failures, and an attempt that got further
//! than the last one starts the count again: a long download over a flaky
//! link is not given up on because it failed ten times over ten hours.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::dto::{DownloadErrorKind, ErrorCode, RetryPolicy, RetrySummary};
use crate::queues::WaitReason;
use crate::{ApiResult, CoreApiError, CoreEvent, CoreState, DownloadId, DownloadState};

/// The longest `Retry-After` VoltGet will wait for by itself. Longer than
/// this, the download stays Failed and says how long the origin asked for.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// How retries are timed. Not a user setting: the policy the user sets is
/// whether and how often (`RetryPolicy`); tests shorten these.
#[derive(Debug, Clone, Copy)]
pub struct RetryTiming {
    /// The wait before the first retry; each one after doubles it.
    pub base: Duration,
    /// The longest wait between two retries.
    pub cap: Duration,
    /// How often due retries, and the network, are looked at.
    pub tick: Duration,
}

/// How recently an origin must have delivered to one of our downloads for its
/// "busy, again in N s" to be a turn to wait rather than a failed attempt:
/// the same evidence the download's only path is held on in the Core.
const BUSY_SERVED_WITHIN: Duration = voltget_core::scheduler::policy::LinkState::REFUSED_PATH_HOLD;

/// The longest a download waits through busy answers without spending an
/// attempt; after it, attempts count as for any failure.
pub const MAX_BUSY_WAIT: Duration = voltget_core::scheduler::policy::LinkState::MAX_REFUSED_PATH_WAIT;

/// Every origin, for [`CoreState::wake_credential_waits`].
pub(crate) const ANY_ORIGIN: &str = "*";

/// How many times a download whose server served two versions of the file
/// under one identity is tried again by itself (Hybrid Integrity Guard): the
/// Core's ladder restarts it segmented, then as one stream, then stops; this
/// is the same bound, kept where a lost resume manifest cannot reset it.
pub const MAX_TWO_VERSION_RETRIES: u8 = 2;

impl Default for RetryTiming {
    fn default() -> Self {
        RetryTiming { base: Duration::from_secs(5), cap: Duration::from_secs(5 * 60), tick: Duration::from_secs(1) }
    }
}

/// What the Core keeps about a download waiting to try again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RetryState {
    /// Retries made in this run of failures.
    pub attempts: u32,
    /// When the next one is due, in milliseconds since 1970. `None`: waiting
    /// for the network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at_unix_ms: Option<u64>,
    /// Bytes on disk when it last failed. A retry that got further starts the
    /// count again.
    #[serde(default)]
    pub bytes_at_failure: u64,
    /// Waiting for a login rather than for a time or the network: the site
    /// or the proxy refused the one it had. See [`WaitReason::Credentials`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub credentials: bool,
    /// When the run of "busy" answers this download is waiting through began
    /// (milliseconds since 1970): an origin that named a wait while it was
    /// serving another of our downloads. Such waits spend no attempts for up
    /// to [`MAX_BUSY_WAIT`] (the retry planner).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_since_unix_ms: Option<u64>,
    /// Failures in this run in which the server served two versions of the
    /// file under one identity and every byte was let go. Progress never
    /// resets it: a file that changes under us reaches 100 % every time.
    /// See [`MAX_TWO_VERSION_RETRIES`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub two_versions: u8,
}

fn is_zero(n: &u8) -> bool {
    *n == 0
}

impl RetryState {
    /// What it waits for, as a restored record says it.
    pub fn reason(&self) -> WaitReason {
        if self.credentials {
            WaitReason::Credentials
        } else if self.next_at_unix_ms.is_some() {
            WaitReason::Retrying
        } else {
            WaitReason::Offline
        }
    }

    pub fn summary(&self) -> RetrySummary {
        RetrySummary { attempt: self.attempts.max(1), next_at_unix_ms: self.next_at_unix_ms }
    }
}

/// The wait before retry `attempt` (1 for the first): `base` doubled each
/// time up to `cap`, then moved by up to a fifth either way. `jitter` is
/// `0.0..1.0`.
pub fn backoff(attempt: u32, timing: RetryTiming, jitter: f64) -> Duration {
    let doubled = timing.base.saturating_mul(1u32 << attempt.saturating_sub(1).min(20));
    let wait = doubled.min(timing.cap);
    wait.mul_f64(0.8 + 0.4 * jitter.clamp(0.0, 1.0))
}

/// The wait before retry `attempt`: the backoff, and never less than what
/// the origin asked for when it asked (a little more, so a queue it
/// throttled together does not come back at one instant). `None` when the
/// origin asked for longer than VoltGet waits by itself.
///
/// The origin's wait is a floor, not the wait: an origin that keeps saying
/// "busy, again in 0 s" otherwise had every attempt spent in seconds, and a
/// download failed in a busy spell it would have outlasted (N-NET-06).
pub fn next_delay(retry_after_secs: Option<u64>, attempt: u32, timing: RetryTiming, jitter: f64) -> Option<Duration> {
    let backoff = backoff(attempt, timing, jitter);
    match retry_after_secs.map(Duration::from_secs) {
        Some(asked) if asked > MAX_RETRY_AFTER => None,
        Some(asked) => Some((asked + asked.mul_f64(0.1 * jitter.clamp(0.0, 1.0)) + Duration::from_millis(250)).max(backoff)),
        None => Some(backoff),
    }
}

/// A number in `0.0..1.0` that differs between downloads and attempts, for
/// spreading retries out. Not for anything that needs to be unpredictable.
fn jitter(id: DownloadId, attempt: u32) -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0) as u64;
    let mut x = id.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (attempt as u64).rotate_left(17) ^ nanos;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    (x % 1_000_000) as f64 / 1_000_000.0
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Decide what happens to a job whose attempt just failed, and record it:
/// waiting to retry (at a time, or for the network) — `Some` with the reason
/// to announce — or left failed. The job is in the state it failed in.
pub(crate) fn plan_retry(job: &mut crate::JobRecord, policy: RetryPolicy, network: bool, timing: RetryTiming) -> Option<String> {
    let err = job.error.clone()?;
    // A refused login is not tried again with the same login — that would
    // only lock the account — and it is not a failure either: it waits for
    // a login, and goes again by itself when one is given. Not a retry, so
    // it spends no attempts and does not depend on the retry setting.
    if needs_credentials(&err) {
        // The two-versions count stays: a login asked for on the way must not
        // unbound the ladder (review of the Hybrid).
        let two_versions = job.retry.as_ref().map_or(0, |r| r.two_versions);
        job.retry = Some(RetryState { credentials: true, bytes_at_failure: job.downloaded_bytes, two_versions, ..Default::default() });
        job.state = DownloadState::Queued;
        job.waiting = Some(WaitReason::Credentials);
        job.wanted = false;
        job.speed_bps = 0;
        return Some(WaitReason::Credentials.describe().to_string());
    }
    // No usable adapter, for a download not pinned to one: the moment's
    // failure, not the download's. It waits for an adapter as a download
    // waits for the network, spending no attempts, and goes again once the
    // Core has one for it (`retry_due`). Left failed, the only adapter away
    // for longer than a retry failed the download for good (N-NET-09). A
    // download pinned to an adapter that is gone stays failed: that is a
    // choice the user made.
    let no_adapter = err.code == crate::dto::ErrorCode::NoAdapter && job.request.policy.interfaces.pinned.is_none();
    if !policy.enabled || !(err.retryable || no_adapter) {
        job.retry = None;
        return None;
    }
    let mut st = job.retry.unwrap_or_default();
    // Two versions of the file under one identity: every byte was let go,
    // and the Core's ladder counts its restarts in the download's resume
    // manifest. A manifest that could not be saved loses that count, so the
    // app keeps its own, which progress never resets, and past the ladder's
    // restarts the download stays failed whatever the retry setting: the same
    // server would only serve the same mix again.
    if two_versions(&err) {
        st.two_versions = st.two_versions.saturating_add(1);
        if st.two_versions > MAX_TWO_VERSION_RETRIES {
            tracing::info!(id = %job.id, times = st.two_versions, "the server kept serving different versions of the file; it is not fetched again by itself");
            job.retry = None;
            return None;
        }
    }
    if job.downloaded_bytes > st.bytes_at_failure {
        st.attempts = 0;
    }
    st.bytes_at_failure = job.downloaded_bytes;
    let offline = (err.kind == DownloadErrorKind::Network && !network) || no_adapter;
    // An origin that answered "busy, again in N s" (`HttpThrottled`: a 429 or
    // 503 that named its wait) while it is serving another of our downloads —
    // or this one moments ago — has not gone away: the wait is this
    // download's turn, not a failed attempt (W2 F16: at an origin serving one
    // download at a time, every waiting download's refused probes spent its
    // ten attempts in seconds while the origin served the others). It waits
    // the backoff and the origin's wait as any retry does, but spends no
    // attempt, for up to `MAX_BUSY_WAIT` in a row; after that, or with nothing
    // served, attempts count as before.
    let busy = !offline && err.code == ErrorCode::HttpThrottled && origin_serving(job);
    let now = now_ms();
    if busy {
        st.busy_since_unix_ms.get_or_insert(now);
    } else {
        st.busy_since_unix_ms = None;
    }
    let busy_turn = busy && st.busy_since_unix_ms.is_some_and(|t| now.saturating_sub(t) < MAX_BUSY_WAIT.as_millis() as u64);
    let reason = if offline {
        st.next_at_unix_ms = None;
        if no_adapter { "waiting for a network adapter".to_string() } else { "waiting for a network connection".to_string() }
    } else if !policy.indefinite && !busy_turn && st.attempts >= policy.max_attempts {
        tracing::info!(id = %job.id, "a download that kept failing was not retried again");
        job.retry = None;
        return None;
    } else {
        let attempt = st.attempts + 1;
        let Some(d) = next_delay(err.retry_after_secs, attempt, timing, jitter(job.id, attempt)) else {
            job.retry = None;
            return None;
        };
        if !busy_turn {
            st.attempts = attempt;
        }
        st.next_at_unix_ms = Some(now + d.as_millis() as u64);
        format!("trying again in {}s (retry {attempt})", d.as_secs().max(1))
    };
    job.retry = Some(st);
    // The Vault keeps the failures that were retried.
    crate::CoreState::note_retry(job, err.code, st.attempts);
    job.state = DownloadState::Queued;
    job.waiting = Some(if offline { WaitReason::Offline } else { WaitReason::Retrying });
    job.wanted = false;
    job.speed_bps = 0;
    Some(reason)
}

/// Whether the origin of `job`'s address (as given, or where it landed)
/// delivered bytes to one of this process's downloads within
/// [`BUSY_SERVED_WITHIN`] (`voltget_core::net::deadlines`).
fn origin_serving(job: &crate::JobRecord) -> bool {
    let now = std::time::Instant::now();
    [Some(job.request.url.as_str()), job.final_url.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|u| u.parse::<http::Uri>().ok())
        .any(|u| voltget_core::net::deadlines::served_within(&u, BUSY_SERVED_WITHIN, now))
}

/// Whether a failure is the Core's "two versions under one identity"
/// (`InconsistentSource`): the one `ResourceChanged` that is worth trying
/// again (`map_engine_error`), every byte having been let go. A file that
/// changed between attempts (a validator that no longer matches) is not
/// retryable.
pub(crate) fn two_versions(err: &crate::DownloadError) -> bool {
    err.code == ErrorCode::ResourceChanged && err.retryable
}

/// Whether a failure is a refused login that a new login could fix: the
/// origin's 401, FTP's "not logged in", or the proxy's sign-in. A 403 is
/// not: it usually means "not for you", whatever the login.
pub(crate) fn needs_credentials(err: &crate::DownloadError) -> bool {
    use crate::dto::ErrorCode as C;
    matches!(err.code, C::HttpUnauthorized | C::FtpNotLoggedIn | C::ProxyAuthRejected)
}

impl CoreState {
    /// Let downloads waiting for a login go again: those whose site is
    /// `origin` (a login was saved for it), or every one refused by the
    /// proxy (`proxy`). Each is tried once with what is now on file.
    /// Downloads waiting for a login go again: those of `origin`
    /// ([`ANY_ORIGIN`] for all) and, with `proxy`, those the proxy refused.
    pub(crate) async fn wake_credential_waits(&self, origin: Option<&str>, proxy: bool) {
        self.wake_waits(origin, proxy, false).await
    }

    /// A login was saved for the site `origin`: its downloads that waited for
    /// one go again, except those with a login of their own. Their own login
    /// comes before the site's (`request_context`), so it would be the one
    /// sent again, and it is the one the site refused: a refused login is
    /// never sent again by itself (batch 2 review: the login box's "for the
    /// whole site" used to send a wrong one twice).
    pub(crate) async fn wake_for_site_login(&self, origin: &str) {
        self.wake_waits(Some(origin), false, true).await
    }

    async fn wake_waits(&self, origin: Option<&str>, proxy: bool, own_login_stays: bool) {
        let woken = {
            let mut inner = self.inner.lock().await;
            let mut woken = false;
            for job in inner.jobs.values_mut() {
                if job.state != DownloadState::Queued || job.waiting != Some(WaitReason::Credentials) {
                    continue;
                }
                if own_login_stays && job.request.login.is_some() {
                    continue;
                }
                let by_proxy = job.error.as_ref().is_some_and(|e| e.code == crate::dto::ErrorCode::ProxyAuthRejected);
                let matches = if by_proxy {
                    proxy
                } else {
                    origin.is_some_and(|o| o == ANY_ORIGIN || crate::credentials::origin_of(&job.request.url).is_ok_and(|mine| mine == o))
                };
                if matches {
                    job.waiting = None;
                    job.wanted = true;
                    woken = true;
                }
            }
            woken
        };
        if woken {
            let _ = self.persist().await;
            self.dispatch().await;
        }
    }

    /// A download just failed: schedule a retry, wait for the network, or
    /// leave it failed. For a failure recorded outside a route's own ending
    /// (`fail`); the routes decide in the same update that ends the attempt,
    /// so a download that will be retried is never seen as Failed.
    pub(crate) async fn consider_retry(&self, id: DownloadId) {
        let network = self.network_available();
        let timing = self.config.retry_timing;
        let decision = {
            let mut inner = self.inner.lock().await;
            let policy = inner.settings.retry;
            let Some(job) = inner.jobs.get_mut(&id) else { return };
            if job.state != DownloadState::Failed {
                return;
            }
            plan_retry(job, policy, network, timing)
        };
        if let Some(reason) = decision {
            self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Queued, reason: Some(reason) });
            let _ = self.persist().await;
        }
    }

    /// What a route needs to decide a retry where the attempt ends.
    pub(crate) fn retry_context(&self) -> (bool, RetryTiming) {
        (self.network_available(), self.config.retry_timing)
    }

    /// Put every download whose retry is due, or whose network is back, where
    /// the dispatcher starts it.
    pub(crate) async fn retry_due(&self) {
        let now = now_ms();
        let waiting_for_adapter = |j: &crate::JobRecord| j.error.as_ref().is_some_and(|e| e.code == crate::dto::ErrorCode::NoAdapter);
        let (offline_waiting, adapter_waits) = {
            let inner = self.inner.lock().await;
            let offline: Vec<&crate::JobRecord> =
                inner.jobs.values().filter(|j| j.state == DownloadState::Queued && j.waiting == Some(WaitReason::Offline)).collect();
            let adapter_waits: Vec<(DownloadId, crate::dto::DownloadPolicy)> =
                offline.iter().filter(|j| waiting_for_adapter(j)).map(|j| (j.id, j.request.policy.clone())).collect();
            (!offline.is_empty(), adapter_waits)
        };
        let network = offline_waiting && self.network_available();
        // A download waiting for an adapter goes when the Core has one for
        // it: the adapters the download itself may use, not Windows' word.
        let mut adapter_back = std::collections::HashSet::new();
        for (id, policy) in adapter_waits {
            if !self.select_interfaces(&policy, false).await.adapters.is_empty() {
                adapter_back.insert(id);
            }
        }
        let due: Vec<DownloadId> = {
            let mut inner = self.inner.lock().await;
            // Read first: this runs every second, and only a download that is
            // due is changed (`Jobs` drops its index of destinations for any
            // change).
            let ready = |job: &crate::JobRecord| {
                job.state == DownloadState::Queued
                    && match job.waiting {
                        Some(WaitReason::Retrying) => job.retry.and_then(|r| r.next_at_unix_ms).is_none_or(|t| t <= now),
                        Some(WaitReason::Offline) if waiting_for_adapter(job) => adapter_back.contains(&job.id),
                        Some(WaitReason::Offline) => network,
                        _ => false,
                    }
            };
            let due: Vec<DownloadId> = inner.jobs.values().filter(|j| ready(j)).map(|j| j.id).collect();
            for id in &due {
                let Some(job) = inner.jobs.get_mut(id) else { continue };
                job.waiting = None;
                job.wanted = true;
                if let Some(r) = job.retry.as_mut() {
                    r.next_at_unix_ms = None;
                }
            }
            due
        };
        if !due.is_empty() {
            let _ = self.persist().await;
            self.dispatch_aside();
        }
    }

    /// Retry now rather than at the scheduled time: a download waiting to
    /// try again, or a failed one. The retry count is kept.
    pub async fn retry_now(&self, id: DownloadId) -> ApiResult<()> {
        let failed = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            match (job.state, job.waiting) {
                (DownloadState::Queued, Some(WaitReason::Retrying | WaitReason::Offline | WaitReason::Credentials)) => {
                    job.waiting = None;
                    job.wanted = true;
                    if let Some(r) = job.retry.as_mut() {
                        r.next_at_unix_ms = None;
                    }
                    false
                }
                (DownloadState::Failed, _) => true,
                (state, _) => return Err(CoreApiError::InvalidTransition { action: "retry", state }),
            }
        };
        if failed {
            return self.resume(id).await;
        }
        let _ = self.persist().await;
        self.dispatch().await;
        Ok(())
    }

    /// Change how failures are retried. Turning retries off returns every
    /// download waiting to try again to Failed, with the error it had.
    pub async fn set_retry_policy(&self, policy: RetryPolicy) -> ApiResult<()> {
        if !(1..=100).contains(&policy.max_attempts) {
            return Err(CoreApiError::InvalidRequest("retry attempts must be between 1 and 100".into()));
        }
        let failed: Vec<DownloadId> = {
            let mut inner = self.inner.lock().await;
            inner.settings.retry = policy;
            let mut failed = Vec::new();
            if !policy.enabled {
                for job in inner.jobs.values_mut() {
                    if job.state == DownloadState::Queued && matches!(job.waiting, Some(WaitReason::Retrying | WaitReason::Offline)) {
                        job.state = DownloadState::Failed;
                        job.waiting = None;
                        job.retry = None;
                        failed.push(job.id);
                    }
                }
            }
            failed
        };
        for id in failed {
            self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Failed, reason: Some("retrying is off".into()) });
        }
        self.emit(CoreEvent::ConfigurationChanged);
        self.persist().await
    }

    /// Whether there is any network to retry over. See
    /// `voltget_core::interfaces::network_available`.
    pub(crate) fn network_available(&self) -> bool {
        match &self.config.network_probe {
            Some(probe) => probe(),
            None => voltget_core::interfaces::network_available(),
        }
    }

    pub(crate) fn start_retry_ticker(state: &Arc<CoreState>) {
        let me = Arc::downgrade(state);
        let tick = state.config.retry_timing.tick.max(Duration::from_millis(10));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tick).await;
                let Some(core) = me.upgrade() else { return };
                if core.shutting_down.load(Ordering::Relaxed) {
                    return;
                }
                core.retry_due().await;
                // A list that could not be saved is tried again, and what
                // waits for it to be (`receipts`).
                core.save_again().await;
                core.drop_leftovers().await;
                // The torrent engine tries its own again; this says so.
                core.torrent_saves_tick().await;
                // Adapters come and go (a reconnect, a new DHCP lease, a new
                // adapter): running downloads follow on the same timer.
                // An adapter Windows renumbered keeps its rules (O-NET-D3a).
                core.follow_renumbered_adapters().await;
                core.refresh_running_adapters().await;
                // A torrent whose route moved onto an adapter it may not
                // use stops and waits.
                core.torrent_route_tick().await;
                // "When everything has finished": checked on the same beat.
                core.check_all_finished().await;
                // A queue's or a download's own action (ENG-069).
                core.check_scoped_finished().await;
                // HTTP and torrents share one download limit.
                core.balance_download_cap().await;
                // Data quotas: count, reset, enforce.
                if core.quota_tick().await {
                    core.dispatch_aside();
                }
                // Watched addresses due a look.
                core.watch_tick().await;
                // Cloud exports due to try again.
                core.export_tick().await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_up_to_the_cap_and_jitter_stays_within_a_fifth() {
        let t = RetryTiming { base: Duration::from_secs(5), cap: Duration::from_secs(300), tick: Duration::from_secs(1) };
        assert_eq!(backoff(1, t, 0.5), Duration::from_secs(5));
        assert_eq!(backoff(2, t, 0.5), Duration::from_secs(10));
        assert_eq!(backoff(4, t, 0.5), Duration::from_secs(40));
        assert_eq!(backoff(30, t, 0.5), Duration::from_secs(300), "capped, and no overflow");
        assert_eq!(backoff(1, t, 0.0), Duration::from_secs(4));
        assert_eq!(backoff(1, t, 1.0), Duration::from_secs(6));
        for a in 0..50 {
            let j = jitter(DownloadId(7), a);
            assert!((0.0..1.0).contains(&j));
        }
    }

    #[test]
    fn retry_after_is_never_shortened_and_a_very_long_one_is_not_waited_for() {
        let t = RetryTiming::default();
        for j in [0.0, 0.5, 0.99] {
            let d = next_delay(Some(120), 1, t, j).unwrap();
            assert!(d >= Duration::from_secs(120) && d <= Duration::from_secs(133), "{d:?}");
        }
        assert_eq!(next_delay(Some(MAX_RETRY_AFTER.as_secs() + 1), 1, t, 0.5), None);
        assert_eq!(next_delay(None, 2, t, 0.5), Some(Duration::from_secs(10)));
    }

    #[test]
    fn a_short_retry_after_does_not_shorten_the_backoff() {
        let t = RetryTiming::default();
        for attempt in 1..=6 {
            for asked in [0, 1, 3] {
                let d = next_delay(Some(asked), attempt, t, 0.5).unwrap();
                assert!(d >= backoff(attempt, t, 0.5), "attempt {attempt}, Retry-After {asked}: {d:?}");
                assert!(d >= Duration::from_secs(asked), "attempt {attempt}, Retry-After {asked}: {d:?}");
            }
        }
    }
}
