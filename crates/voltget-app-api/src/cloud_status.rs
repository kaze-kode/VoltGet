// SPDX-License-Identifier: AGPL-3.0-only
//! Whether each Cloud destination is connected, as the provider last showed
//! it: one state machine in the Core for every provider, which the shells
//! only show (`CoreEvent::CloudConnection`).
//!
//! The rules it keeps:
//!
//! * **A saved account is not a connected one.** A destination is
//!   `Connected` only after a check made since VoltGet started (a connection
//!   test, or an export the provider accepted). After a restart every
//!   destination is `Unverified`, with when it last was verified, until it
//!   is checked again.
//! * **Checked against the account it is for.** A result counts only for the
//!   credentials and the place it was made with: editing a destination,
//!   connecting it again, or removing it makes any check of it in flight
//!   count for nothing (each change turns its generation).
//! * **Refused is not unreachable.** Credentials the provider refused make it
//!   `AuthRequired` (and the destination asks for a new sign-in); a provider
//!   that cannot be reached now makes it `Offline`, and the saved account is
//!   left exactly as it was.
//! * **Connected is about the account.** A provider can accept the account
//!   while the place files go to cannot be used (`Limited`), and a check that
//!   cannot show write access without writing says so (`access`).
//! * **Bounded.** One check per destination at a time (a second caller
//!   shares the first's result); two at once in all; no timer polls: a check
//!   runs when asked, and `refresh_cloud_connections` (the Cloud page or the
//!   export menu opening) checks only what is unverified or stale, with
//!   back-off after a failure and the provider's `Retry-After` kept to.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use voltget_cloud::connect::{Access, Quota, Report};
use voltget_cloud::{CloudError, Credentials, ProviderKind, Target};

use crate::cloud::{CloudAttention, CloudDestinationInput, CloudSecretInput, ExportError};
use crate::{unix_now, ApiResult, CoreApiError, CoreState};

/// A destination's connection, as the user reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// Saved, not checked since VoltGet started (or since it changed).
    Unverified,
    /// A check is under way; the last result stays shown with it.
    Testing,
    /// The provider accepted the account, and the place can be used as far
    /// as could be shown (`access`).
    Connected,
    /// The provider accepted the account; the place files go to cannot be
    /// used as it is (not there and cannot be made, read only, a chat the bot
    /// cannot post in, storage full).
    Limited,
    /// The provider refused the credentials: connect again.
    AuthRequired,
    /// The provider could not be reached now; the account is kept as it was.
    Offline,
    /// Something else stops it (a server that is not what it was said to
    /// be, a certificate not trusted, a build without the registration).
    Failed,
    /// Being removed.
    Disconnecting,
}

/// One destination's connection status. Never holds a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudConnection {
    pub destination: u32,
    pub state: ConnectionState,
    /// When the state was last established by a check, this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_unix: Option<u64>,
    /// When the provider last accepted the account (any run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_unix: Option<u64>,
    /// What the account may do with the place, as far as was shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The server or region, where that is the user's to know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<Quota>,
    /// Why it is not connected (`CloudError::code`, and a redacted message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExportError>,
    /// Not checked again on its own before this (a provider's `Retry-After`,
    /// or back-off after failing to reach it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_unix: Option<u64>,
}

impl CloudConnection {
    fn unverified(destination: u32, verified_unix: Option<u64>) -> Self {
        Self { destination, state: ConnectionState::Unverified, checked_unix: None, verified_unix, access: None, account: None, server: None, quota: None, error: None, retry_unix: None }
    }
}

/// A connection test of a form not yet saved, and the handle that saves it
/// with the credentials it verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudTestResult {
    /// Save with `CloudSecretInput::Tested { handle }` (for ten minutes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<u32>,
    /// `destination` is 0: nothing is saved yet.
    pub connection: CloudConnection,
    /// The address the test used in place of the one typed, when they
    /// differ: a Nextcloud address copied from the browser, cut to the
    /// server's own; a same-origin `https` redirect's; the WebDAV folder of
    /// this account on the Nextcloud the typed address belongs to. Tested
    /// in full; the form is saved with it (its handle is for it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

/// What Finish saved (`connect_cloud_destination`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSaved {
    pub id: u32,
    /// The address the destination was saved at in place of the one typed,
    /// as [`CloudTestResult::endpoint`] names it for a test. `None` when it
    /// is the address typed (always, for a reconnect).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

struct InFlight {
    done: Arc<Notify>,
    cancel: Arc<Notify>,
    /// The generation it checks: one for an older one is not shared.
    generation: u64,
}

/// The Core's connection table.
#[derive(Default)]
pub(crate) struct Table {
    entries: BTreeMap<u32, CloudConnection>,
    inflight: BTreeMap<u32, InFlight>,
    /// Turned by every change to a destination's account or place.
    generations: BTreeMap<u32, u64>,
    /// Failures to reach it in a row, for back-off.
    misses: BTreeMap<u32, u32>,
}

impl Table {
    fn generation(&self, id: u32) -> u64 {
        self.generations.get(&id).copied().unwrap_or(0)
    }

    fn turn(&mut self, id: u32) {
        *self.generations.entry(id).or_insert(0) += 1;
    }
}

/// Credentials a test of an unsaved form verified, kept in memory a short
/// while for its Save.
pub(crate) struct Tested {
    input: CloudDestinationInput,
    creds: Credentials,
    report: Option<Report>,
    at: Instant,
}

const TESTED_FOR: Duration = Duration::from_secs(600);
/// A check, end to end.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// A connected destination is checked again after this, when asked.
const FRESH_FOR: u64 = 15 * 60;
/// Back-off after failing to reach a provider: 1, 2, 5, 10, 30 minutes.
const BACKOFF: [u64; 5] = [60, 120, 300, 600, 1800];

/// What a failed check means for the status.
fn state_for(e: &CloudError) -> (ConnectionState, Option<u64>) {
    match e {
        CloudError::AuthRequired => (ConnectionState::AuthRequired, None),
        CloudError::RateLimited { retry_after_secs } => (ConnectionState::Offline, retry_after_secs.map(|s| unix_now().saturating_add(s))),
        e if e.is_transient() => (ConnectionState::Offline, None),
        CloudError::QuotaExceeded | CloudError::InvalidDestination(_) => (ConnectionState::Limited, None),
        _ => (ConnectionState::Failed, None),
    }
}

fn error_of(e: &CloudError) -> ExportError {
    ExportError { code: e.code().into(), message: voltget_cloud::redact(&e.to_string()) }
}

/// The status a report makes.
fn from_report(id: u32, r: &Report, now: u64) -> CloudConnection {
    let state = if matches!(r.access, Access::Unavailable { .. }) { ConnectionState::Limited } else { ConnectionState::Connected };
    CloudConnection { destination: id, state, checked_unix: Some(now), verified_unix: Some(now), access: Some(r.access.clone()), account: r.account.clone(), server: r.server.clone(), quota: r.quota, error: None, retry_unix: None }
}

impl CoreState {
    fn conn(&self) -> std::sync::MutexGuard<'_, Table> {
        self.cloud_conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn announce_connection(&self, c: CloudConnection) {
        self.emit(crate::CoreEvent::CloudConnection(c));
    }

    /// Every destination's status. One never checked this run is
    /// `Unverified`, with when it was last verified.
    pub async fn cloud_connections(&self) -> Vec<CloudConnection> {
        let destinations: Vec<(u32, Option<u64>)> = self.inner.lock().await.settings.cloud.destinations.iter().map(|d| (d.id, d.verified_unix)).collect();
        let t = self.conn();
        destinations.into_iter().map(|(id, verified)| t.entries.get(&id).cloned().unwrap_or_else(|| CloudConnection::unverified(id, verified))).collect()
    }

    /// The account of `id` changed (new credentials) or its place did:
    /// nothing known of it holds now, and a check in flight counts for
    /// nothing.
    pub(crate) fn connection_reset(&self, id: u32) {
        let c = {
            let mut t = self.conn();
            t.turn(id);
            t.misses.remove(&id);
            if let Some(f) = t.inflight.get(&id) {
                f.cancel.notify_one();
            }
            let c = CloudConnection::unverified(id, None);
            t.entries.insert(id, c.clone());
            c
        };
        self.announce_connection(c);
    }

    /// Being removed: said at once; a check in flight ends.
    pub(crate) async fn connection_disconnecting(&self, id: u32) {
        let c = {
            let mut t = self.conn();
            t.turn(id);
            if let Some(f) = t.inflight.get(&id) {
                f.cancel.notify_one();
            }
            let mut c = t.entries.get(&id).cloned().unwrap_or_else(|| CloudConnection::unverified(id, None));
            c.state = ConnectionState::Disconnecting;
            t.entries.insert(id, c.clone());
            c
        };
        self.announce_connection(c);
    }

    /// Removed: forgotten.
    pub(crate) async fn connection_forget(&self, id: u32) {
        let mut t = self.conn();
        t.turn(id);
        t.entries.remove(&id);
        t.misses.remove(&id);
        drop(t);
        self.cloud_serial.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    }

    /// A report for the credentials just saved for `id`.
    pub(crate) async fn connection_verified(&self, id: u32, r: &Report) {
        let now = unix_now();
        let c = from_report(id, r, now);
        self.conn().entries.insert(id, c.clone());
        self.note_verified(id, Some(r), now).await;
        self.announce_connection(c);
    }

    /// What an export's outcome shows of its destination's connection.
    pub(crate) async fn connection_from_export(&self, id: u32, outcome: &Result<voltget_cloud::Verified, CloudError>) {
        let now = unix_now();
        let c = {
            let mut t = self.conn();
            let mut c = t.entries.get(&id).cloned().unwrap_or_else(|| CloudConnection::unverified(id, None));
            match outcome {
                // The provider took a file: the account works and the place
                // takes files.
                Ok(_) => {
                    c.state = ConnectionState::Connected;
                    c.access = Some(Access::Writable);
                    c.checked_unix = Some(now);
                    c.verified_unix = Some(now);
                    c.error = None;
                    c.retry_unix = None;
                    t.misses.remove(&id);
                }
                Err(CloudError::Cancelled) | Err(CloudError::LocalFile(_)) | Err(CloudError::LocalFileChanged) | Err(CloudError::Mismatch(_)) | Err(CloudError::AlreadyExists) | Err(CloudError::TooLarge { .. }) => return,
                Err(e) => {
                    let (state, retry) = state_for(e);
                    c.state = state;
                    c.checked_unix = Some(now);
                    c.error = Some(error_of(e));
                    c.retry_unix = retry;
                }
            }
            t.entries.insert(id, c.clone());
            c
        };
        if c.state == ConnectionState::Connected {
            self.note_verified(id, None, now).await;
        }
        self.announce_connection(c);
    }

    /// What a File Explorer call showed of `id`'s connection: an answer
    /// from the server shows the account works (what it may do with the
    /// export folder is left as the last check found it); a refused password,
    /// an unreachable server or a refused certificate is told as an export's
    /// would be.
    pub(crate) async fn connection_from_browse(&self, id: u32, outcome: Result<(), CloudError>) {
        let now = unix_now();
        let c = {
            let mut t = self.conn();
            let mut c = t.entries.get(&id).cloned().unwrap_or_else(|| CloudConnection::unverified(id, None));
            match &outcome {
                Ok(()) => {
                    if matches!(c.state, ConnectionState::Connected | ConnectionState::Limited | ConnectionState::Testing | ConnectionState::Disconnecting) {
                        return;
                    }
                    c.state = ConnectionState::Connected;
                    c.checked_unix = Some(now);
                    c.verified_unix = Some(now);
                    c.error = None;
                    c.retry_unix = None;
                    t.misses.remove(&id);
                }
                Err(e) => {
                    if c.state == ConnectionState::Disconnecting {
                        return;
                    }
                    let (state, retry) = state_for(e);
                    c.state = state;
                    c.checked_unix = Some(now);
                    c.error = Some(error_of(e));
                    c.retry_unix = retry;
                }
            }
            t.entries.insert(id, c.clone());
            c
        };
        if c.state == ConnectionState::Connected {
            self.note_verified(id, None, now).await;
        }
        if c.state == ConnectionState::AuthRequired {
            self.note_attention(id).await;
        }
        self.announce_connection(c);
    }

    /// Keep when it was verified (and whose account), and drop a "sign in
    /// again" the check has answered.
    async fn note_verified(&self, id: u32, r: Option<&Report>, now: u64) {
        let changed = {
            let mut inner = self.inner.lock().await;
            match inner.settings.cloud.destinations.iter_mut().find(|d| d.id == id) {
                Some(d) => {
                    d.verified_unix = Some(now);
                    if let Some(account) = r.and_then(|r| r.account.clone()) {
                        d.account = Some(account);
                    }
                    if d.attention == Some(CloudAttention::SignInAgain) {
                        d.attention = None;
                    }
                    true
                }
                None => false,
            }
        };
        if changed {
            let _ = self.persist().await;
            self.emit(crate::CoreEvent::ConfigurationChanged);
        }
    }

    /// The lock a MediaFire destination's calls take one at a time; `None`
    /// for every other provider.
    pub(crate) async fn cloud_serial_for(&self, id: u32) -> Option<Arc<tokio::sync::Mutex<()>>> {
        let provider = self.inner.lock().await.settings.cloud.destinations.iter().find(|d| d.id == id).map(|d| d.provider());
        (provider == Some(ProviderKind::MediaFire)).then(|| self.cloud_serial.lock().unwrap_or_else(|e| e.into_inner()).entry(id).or_default().clone())
    }

    /// Test `id`'s connection now (or share the test already running) and
    /// return what it found.
    pub async fn test_cloud_destination(&self, id: u32) -> ApiResult<CloudConnection> {
        if !self.inner.lock().await.settings.cloud.destinations.iter().any(|d| d.id == id) {
            return Err(CoreApiError::InvalidRequest("there is no such destination".into()));
        }
        loop {
            // Lead a check, share the one running for the same generation, or
            // wait out one for an older generation (an edit, a reconnect)
            // and then check what is there now.
            let (lead, share) = {
                let mut t = self.conn();
                let generation = t.generation(id);
                match t.inflight.get(&id) {
                    Some(f) => (false, f.generation == generation),
                    None => {
                        t.inflight.insert(id, InFlight { done: Arc::new(Notify::new()), cancel: Arc::new(Notify::new()), generation });
                        (true, false)
                    }
                }
            };
            if lead {
                let me = self.me.upgrade().ok_or_else(|| CoreApiError::Engine("VoltGet is closing".into()))?;
                // Run apart from the caller: a window that goes away does not
                // leave a check half done.
                let _ = tokio::spawn(async move { me.run_test(id).await }).await;
                break;
            }
            loop {
                let done = self.conn().inflight.get(&id).map(|f| f.done.clone());
                let Some(done) = done else { break };
                let notified = done.notified();
                if !self.conn().inflight.contains_key(&id) {
                    break;
                }
                let _ = tokio::time::timeout(Duration::from_secs(1), notified).await;
            }
            if share {
                break;
            }
        }
        Ok(self.cloud_connections().await.into_iter().find(|c| c.destination == id).unwrap_or_else(|| CloudConnection::unverified(id, None)))
    }

    /// Start a test of `id` without waiting for it.
    pub(crate) fn test_cloud_destination_soon(&self, id: u32) {
        let me = self.me.clone();
        tokio::spawn(async move {
            if let Some(core) = me.upgrade() {
                let _ = core.test_cloud_destination(id).await;
            }
        });
    }

    /// Stop `id`'s test: its status goes back to what it was.
    pub async fn cancel_cloud_test(&self, id: u32) -> bool {
        match self.conn().inflight.get(&id) {
            Some(f) => {
                f.cancel.notify_one();
                true
            }
            None => false,
        }
    }

    /// Check, in the background and at most two at a time, the
    /// destinations whose status is unverified or stale; never one that
    /// needs the user (a sign-in), one being checked, or one backing off.
    /// How many checks were started.
    pub async fn refresh_cloud_connections(&self) -> usize {
        let now = unix_now();
        let list = self.cloud_connections().await;
        let due: Vec<u32> = {
            let t = self.conn();
            list.iter()
                .filter(|c| !t.inflight.contains_key(&c.destination))
                .filter(|c| c.retry_unix.is_none_or(|r| now >= r))
                .filter(|c| match c.state {
                    ConnectionState::Unverified => true,
                    ConnectionState::Connected | ConnectionState::Limited | ConnectionState::Offline => c.checked_unix.is_none_or(|at| now.saturating_sub(at) >= FRESH_FOR) || c.state == ConnectionState::Offline,
                    _ => false,
                })
                .map(|c| c.destination)
                .collect()
        };
        for id in &due {
            self.test_cloud_destination_soon(*id);
        }
        due.len()
    }

    async fn run_test(self: Arc<Self>, id: u32) {
        // Whatever happens below, the in-flight mark goes and waiters wake.
        struct Done<'a>(&'a CoreState, u32);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                let f = self.0.conn().inflight.remove(&self.1);
                if let Some(f) = f {
                    f.done.notify_waiters();
                }
            }
        }
        let _done = Done(&self, id);
        let (generation, cancel, before) = {
            let mut t = self.conn();
            let generation = t.generation(id);
            let cancel = t.inflight.get(&id).map(|f| f.cancel.clone()).unwrap_or_default();
            let before = t.entries.get(&id).cloned();
            let mut testing = before.clone().unwrap_or_else(|| CloudConnection::unverified(id, None));
            testing.state = ConnectionState::Testing;
            t.entries.insert(id, testing.clone());
            drop(t);
            self.announce_connection(testing);
            (generation, cancel, before)
        };
        let restore = |me: &CoreState| {
            let c = {
                let mut t = me.conn();
                if t.generation(id) != generation {
                    return;
                }
                let c = before.clone().unwrap_or_else(|| CloudConnection::unverified(id, None));
                t.entries.insert(id, c.clone());
                c
            };
            me.announce_connection(c);
        };
        // At most two checks at once, whatever asked for them.
        let permit = tokio::select! {
            p = self.cloud_test_slots.clone().acquire_owned() => p.ok(),
            _ = cancel.notified() => None,
        };
        let Some(_permit) = permit else {
            restore(&self);
            return;
        };
        let (target, sealed) = {
            let inner = self.inner.lock().await;
            let Some(d) = inner.settings.cloud.destinations.iter().find(|d| d.id == id) else { return };
            (d.target.clone(), inner.cloud_secrets.get(&id).cloned())
        };
        let creds: Option<Credentials> = sealed.as_deref().and_then(crate::cloud::unseal_credentials);
        let Some(creds) = creds else {
            self.finish_test(id, generation, Err(CloudError::AuthRequired), sealed).await;
            return;
        };
        // A MediaFire export holds its session: the check waits its turn, or
        // is cancelled.
        let serial = self.cloud_serial_for(id).await;
        let _turn = match &serial {
            Some(s) => {
                tokio::select! {
                    g = s.lock() => Some(g),
                    _ = cancel.notified() => { restore(&self); return; }
                }
            }
            None => None,
        };
        // MediaFire's key may have turned while the export ran.
        let (creds, sealed) = if serial.is_some() {
            let now_sealed = self.inner.lock().await.cloud_secrets.get(&id).cloned();
            (now_sealed.as_deref().and_then(crate::cloud::unseal_credentials).unwrap_or(creds), now_sealed)
        } else {
            (creds, sealed)
        };
        let t = self.cloud_transport(Some(&target));
        let e = self.cloud_endpoints();
        let outcome = tokio::select! {
            r = tokio::time::timeout(CHECK_TIMEOUT, voltget_cloud::connect::check(t.as_ref(), &e, &target, &creds)) => match r {
                Ok(r) => r,
                Err(_) => Err(CloudError::Temporary("the provider did not answer in time".into())),
            },
            _ = cancel.notified() => { restore(&self); return; }
        };
        self.finish_test(id, generation, outcome, sealed).await;
    }

    /// Apply a test's outcome, if it is still about the account and place
    /// it was made with.
    async fn finish_test(&self, id: u32, generation: u64, outcome: Result<Report, CloudError>, sealed_then: Option<String>) {
        let now = unix_now();
        // Credentials the test renewed (a refreshed token, a turned key, a
        // learned user id) are kept while the stored ones are still those it
        // started from, even if the place changed meanwhile: a turned
        // MediaFire key must not be lost.
        if let Ok(Report { renewed: Some(fresh), .. }) = &outcome {
            let mut inner = self.inner.lock().await;
            if inner.cloud_secrets.get(&id) == sealed_then.as_ref() {
                if let Some(sealed) = crate::cloud::seal_credentials(fresh) {
                    inner.cloud_secrets.insert(id, sealed);
                    let _ = crate::cloud::save_secrets(&self.config.state_dir, &inner.cloud_secrets);
                }
            }
        }
        let c = {
            let mut t = self.conn();
            if t.generation(id) != generation {
                // Edited, reconnected or removed meanwhile: this answer is
                // about something that is no longer there.
                return;
            }
            let prior = t.entries.get(&id).cloned();
            let c = match &outcome {
                Ok(r) => {
                    t.misses.remove(&id);
                    from_report(id, r, now)
                }
                Err(e) => {
                    let (state, mut retry) = state_for(e);
                    if state == ConnectionState::Offline && retry.is_none() {
                        let n = t.misses.entry(id).or_insert(0);
                        retry = Some(now + BACKOFF[(*n as usize).min(BACKOFF.len() - 1)]);
                        *n += 1;
                    }
                    let mut c = prior.unwrap_or_else(|| CloudConnection::unverified(id, None));
                    c.state = state;
                    c.checked_unix = Some(now);
                    c.error = Some(error_of(e));
                    c.retry_unix = retry;
                    if state != ConnectionState::Offline {
                        // Unreachable keeps what was known of the account and
                        // place; anything else does not vouch for them.
                        c.access = None;
                        c.quota = None;
                    }
                    c
                }
            };
            t.entries.insert(id, c.clone());
            c
        };
        match &outcome {
            Ok(r) => self.note_verified(id, Some(r), now).await,
            Err(CloudError::AuthRequired) => self.note_attention(id).await,
            Err(_) => {}
        }
        self.announce_connection(c);
    }

    /// Refused credentials: the destination asks for a new sign-in (Rule C).
    async fn note_attention(&self, id: u32) {
        let changed = {
            let mut inner = self.inner.lock().await;
            match inner.settings.cloud.destinations.iter_mut().find(|d| d.id == id) {
                Some(d) if d.attention != Some(CloudAttention::SignInAgain) => {
                    d.attention = Some(CloudAttention::SignInAgain);
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.persist().await;
            self.emit(crate::CoreEvent::ConfigurationChanged);
        }
    }

    /// Test a destination form before saving it: its credentials are checked
    /// with the provider and nothing is saved. A connection the provider
    /// accepted gives a handle that saves it with those credentials
    /// (`CloudSecretInput::Tested`), so a password is not sent twice.
    pub async fn test_cloud_connection(&self, input: CloudDestinationInput, secret: CloudSecretInput) -> ApiResult<CloudTestResult> {
        if matches!(secret, CloudSecretInput::Tested { .. }) {
            return Err(CoreApiError::InvalidRequest("test the form's own credentials".into()));
        }
        let typed = input.target.clone();
        let input = Self::validated_input(Self::new_input(input))?;
        let creds = match self.credentials_from_secret(&input, secret).await {
            Ok(c) => c,
            Err(CoreApiError::InvalidRequest(m)) => {
                let mut c = CloudConnection::unverified(0, None);
                c.state = if m.contains("did not accept") { ConnectionState::AuthRequired } else { ConnectionState::Failed };
                c.checked_unix = Some(unix_now());
                c.error = Some(ExportError { code: if c.state == ConnectionState::AuthRequired { "auth_required".into() } else { "permanent".into() }, message: m });
                return Ok(CloudTestResult { handle: None, connection: c, endpoint: None });
            }
            Err(e) => return Err(e),
        };
        let t = self.cloud_transport(Some(&input.target));
        let e = self.cloud_endpoints();
        // A form not yet saved: a WebDAV address that is not itself the
        // folder may lead to the one meant (same origin only), tested in its
        // place and named in the result. A saved destination's place (a
        // reconnect's form) is tested exactly as it is saved: its record is
        // never changed by what its server answers.
        let saved = self.inner.lock().await.settings.cloud.destinations.iter().any(|d| d.target == input.target);
        let check = async {
            if saved {
                voltget_cloud::connect::check(t.as_ref(), &e, &input.target, &creds).await.map(|report| voltget_cloud::connect::NewCheck { report, adopted: None })
            } else {
                voltget_cloud::connect::check_new(t.as_ref(), &e, &input.target, &creds).await
            }
        };
        let outcome = match tokio::time::timeout(CHECK_TIMEOUT, check).await {
            Ok(r) => r,
            Err(_) => Err(CloudError::Temporary("the provider did not answer in time".into())),
        };
        let now = unix_now();
        let outcome = outcome.and_then(|found| match found.adopted {
            None => Ok((found.report, input.clone())),
            Some(adopted) => adopted.validated().map(|target| (found.report, CloudDestinationInput { target, ..input.clone() })).map_err(CloudError::InvalidDestination),
        });
        match outcome {
            Ok((report, input)) => {
                let endpoint = if input.target != typed { input.target.typed_server().map(str::to_string) } else { None };
                let connection = from_report(0, &report, now);
                let creds = report.renewed.clone().unwrap_or(creds);
                let handle = self.next_sign_in.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut tested = self.cloud_tested.lock().await;
                tested.retain(|_, x| x.at.elapsed() < TESTED_FOR);
                tested.insert(handle, Tested { input, creds, report: Some(report), at: Instant::now() });
                Ok(CloudTestResult { handle: Some(handle), connection, endpoint })
            }
            Err(err) => {
                let (state, retry) = state_for(&err);
                let mut c = CloudConnection::unverified(0, None);
                c.state = state;
                c.checked_unix = Some(now);
                c.error = Some(error_of(&err));
                c.retry_unix = retry;
                Ok(CloudTestResult { handle: None, connection: c, endpoint: None })
            }
        }
    }

    /// The credentials a test verified for this same form.
    pub(crate) async fn take_tested(&self, handle: u32, input: &CloudDestinationInput) -> ApiResult<(Credentials, Option<Report>)> {
        let t = self.cloud_tested.lock().await.remove(&handle).filter(|x| x.at.elapsed() < TESTED_FOR);
        let Some(t) = t else { return Err(CoreApiError::InvalidRequest("that test has expired; test the connection again".into())) };
        if t.input.target != input.target {
            return Err(CoreApiError::InvalidRequest("the form changed after it was tested; test the connection again".into()));
        }
        // The keys' own refusals still apply (S3 without the right to look
        // names up; a bot Telegram does not know).
        if matches!(input.target, Target::S3 { .. } | Target::Telegram { .. }) {
            self.check_account(&input.target, &t.creds).await?;
        }
        Ok((t.creds, t.report))
    }
}
