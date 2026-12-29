// SPDX-License-Identifier: AGPL-3.0-only
//! The debrid account: connecting one, keeping it, and deciding when to use it.
//!
//! A debrid account is a paid service, so two rules run through everything
//! here. **Nothing spends it without being asked**: an account has to be
//! connected *and* turned on before Auto will route anything through it, and
//! neither happens by itself. And **it is never a dependency**: every method
//! here answers usefully when no account is configured, when the token has
//! expired and when the provider cannot be reached, because VoltGet's own
//! HTTP, stream and torrent downloads must not care whether a debrid service
//! is having a good day.
//!
//! ```text
//!   a link ─► route_for ─┬─► Native ─► the engine, straight to the source
//!                        └─► Debrid ─► provider.unrestrict ─► the engine
//! ```
//!
//! The token lives in one place — sealed with the OS secret store, next to
//! the proxy password — and is read only to build a provider. It is not in
//! `GlobalSettings`, not in a snapshot, not in an event, not in a job record
//! and not in a log line.

use std::sync::Arc;
use std::time::Duration;

use voltget_core::net::context::RequestContext;
use voltget_core::net::fetch::FetchLimits;
use voltget_core::net::proxy::Proxy as EngineProxy;
use voltget_core::net::{ClientConfigOpts, InterfaceClient};

use voltget_debrid::http::{HttpRequest, HttpResponse, HttpTransport, TransportError};
use voltget_debrid::{
    Account, AccountKind, DebridError, DebridProvider as Provider, HostList, ProviderId, RealDebrid,
};

use crate::dto::{
    DebridAccount, DebridAccountKind, DebridCapabilities, DebridNote, DebridProvider, DebridSettings, DownloadRoute,
};
use crate::{unix_now, ApiResult, CoreApiError, CoreEvent, CoreState, CreateDownloadRequest, DownloadError, DownloadErrorKind, ErrorCode, SecurityLevel};

/// Largest answer accepted from a provider's API.
const MAX_ANSWER: u64 = 4 * 1024 * 1024;

/// A token longer than this is not one.
const MAX_TOKEN: usize = 512;

/// What the Core keeps about the debrid account, beyond the settings the UI
/// sees.
#[derive(Default)]
pub(crate) struct DebridState {
    /// The token, sealed with the OS secret store (hex). Never in settings.
    pub(crate) secret: Option<String>,
    /// Hosters the provider serves. Kept rather than fetched per Add; see
    /// [`voltget_debrid::hosts`].
    pub(crate) hosts: HostList,
}

// ── the transport ──────────────────────────────────────────────────────────

/// How a provider reaches the network: VoltGet's own client.
///
/// The proxy, the TLS configuration and the adapter are the product's. A
/// provider knows none of it; it hands over a request and is given an answer.
pub(crate) struct CoreTransport {
    core: std::sync::Weak<CoreState>,
    /// One client, kept while the adapter and the proxy it was built for are
    /// still the ones in force. Polling a remote torrent every few seconds
    /// should not mean a TLS handshake every few seconds.
    client: tokio::sync::Mutex<Option<Cached>>,
}

struct Cached {
    client: Arc<InterfaceClient>,
    /// What the client was built for. A change to either rebuilds it.
    adapter: u32,
    proxy: Option<String>,
}

impl CoreTransport {
    pub(crate) fn new(core: std::sync::Weak<CoreState>) -> Arc<Self> {
        Arc::new(Self { core, client: tokio::sync::Mutex::new(None) })
    }

    /// The proxy's identity, for noticing that it changed. Never its password.
    fn proxy_key(proxy: &Option<Arc<EngineProxy>>) -> Option<String> {
        proxy.as_ref().map(|p| format!("{:?}:{}:{}", p.kind, p.host, p.port))
    }

    async fn client(&self, core: &Arc<CoreState>) -> Result<Arc<InterfaceClient>, TransportError> {
        let proxy = core
            .engine_proxy(&core.debrid_api_base())
            .await
            .map_err(|e| TransportError::Refused(e.to_string()))?;
        let key = Self::proxy_key(&proxy);
        // The same adapters a download would use, chosen the same way, so
        // an API call cannot go out of an interface a download may not.
        let chosen = core.select_interfaces(&crate::dto::DownloadPolicy::default(), false).await;
        let iface = chosen
            .adapters
            .first()
            .cloned()
            .ok_or_else(|| TransportError::Refused("no usable network adapter is available".into()))?;

        let mut guard = self.client.lock().await;
        if let Some(cached) = guard.as_ref() {
            if cached.adapter == iface.id.if_index && cached.proxy == key {
                return Ok(cached.client.clone());
            }
        }
        let tls = voltget_core::net::tls::client_config().map_err(|e| TransportError::Refused(e.to_string()))?;
        let opts = ClientConfigOpts { proxy, ..Default::default() };
        let client = Arc::new(InterfaceClient::new(iface.clone(), tls, opts, Arc::new(std::sync::atomic::AtomicU64::new(0))));
        *guard = Some(Cached { client: client.clone(), adapter: iface.id.if_index, proxy: key });
        Ok(client)
    }
}

impl HttpTransport for CoreTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(core) = self.core.upgrade() else {
                return Err(TransportError::Cancelled);
            };
            let client = self.client(&core).await?;
            let uri: http::Uri = request.url.parse().map_err(|_| TransportError::Refused("bad API URL".into()))?;
            let method = match request.method {
                voltget_debrid::Method::Get => http::Method::GET,
                voltget_debrid::Method::Post => http::Method::POST,
                voltget_debrid::Method::Put => http::Method::PUT,
                voltget_debrid::Method::Delete => http::Method::DELETE,
            };
            // Credentials scoped to the API's own origin: a redirect anywhere
            // else carries no token, which is the whole point of the context.
            let ctx = RequestContext::for_url(&request.url)
                .map_err(|_| TransportError::Refused("bad API URL".into()))?;
            let limits = FetchLimits { max_bytes: MAX_ANSWER, idle: request.timeout };
            let answer = voltget_core::net::api::call(
                &client,
                &ctx,
                method,
                &uri,
                &request.headers,
                bytes::Bytes::from(request.body),
                limits,
            )
            .await;
            match answer {
                Ok(r) => Ok(HttpResponse { status: r.status, headers: r.headers, body: r.body.to_vec() }),
                Err(voltget_core::Error::Timeout(_)) => Err(TransportError::Timeout),
                Err(e) => Err(TransportError::Network(e.to_string())),
            }
        })
    }
}

// ── translations ───────────────────────────────────────────────────────────

fn to_provider_id(p: DebridProvider) -> ProviderId {
    match p {
        DebridProvider::RealDebrid => ProviderId::RealDebrid,
    }
}

fn to_dto_capabilities(c: voltget_debrid::Capabilities) -> DebridCapabilities {
    DebridCapabilities {
        unrestrict_links: c.unrestrict_links,
        torrents: c.torrents,
        cached_lookup: c.cached_lookup,
        file_selection: c.file_selection,
        host_list: c.host_list,
    }
}

fn to_dto_account(a: Account) -> DebridAccount {
    DebridAccount {
        username: a.username,
        kind: match a.kind {
            AccountKind::Premium => DebridAccountKind::Premium,
            AccountKind::Free => DebridAccountKind::Free,
            AccountKind::Unknown => DebridAccountKind::Unknown,
        },
        expires_unix: a.expires_unix,
        checked_at_unix: unix_now(),
    }
}

/// A provider failure as a download's failure.
///
/// The kind is what decides whether Retry appears, so it is chosen by what
/// the user would have to do: a wrong token is something to fix in Settings,
/// a rate limit is something to wait out.
/// What a refusal of the account itself asks of the user: a revoked token, a
/// subscription that ended. `None` for anything about one download.
pub(crate) fn account_attention(e: &DebridError) -> Option<crate::dto::DebridAttention> {
    match e {
        DebridError::Unauthorized => Some(crate::dto::DebridAttention::TokenRejected),
        DebridError::Forbidden => Some(crate::dto::DebridAttention::NotPermitted),
        _ => None,
    }
}

/// Mark the account as needing `attention`, under the caller's lock: in the
/// same update as whatever made it known (a download failing for it, say), so
/// nobody can see the one without the other. `true` when this changed the
/// account; the caller then says so and keeps it
/// ([`CoreState::attention_noted`]).
pub(crate) fn note_attention(inner: &mut crate::Inner, attention: crate::dto::DebridAttention) -> bool {
    match inner.settings.debrid.as_mut() {
        Some(d) if d.attention != Some(attention) => {
            d.attention = Some(attention);
            true
        }
        _ => false,
    }
}

pub(crate) fn map_error(e: &DebridError) -> DownloadError {
    let kind = match e {
        DebridError::NotConfigured | DebridError::Unauthorized | DebridError::Forbidden => {
            DownloadErrorKind::AuthRequired
        }
        DebridError::UnsupportedHost | DebridError::Unsupported => DownloadErrorKind::Unsupported,
        DebridError::HostUnavailable
        | DebridError::RateLimited { .. }
        | DebridError::Temporary(_)
        | DebridError::ActiveLimit => DownloadErrorKind::Network,
        // Gone: submitting again can work, so it is retried like a network
        // failure (the job forgets the task first).
        DebridError::RemoteGone => DownloadErrorKind::Network,
        DebridError::Malformed(_) => DownloadErrorKind::Rejected,
        DebridError::Remote { .. }
        | DebridError::RemoteFailed(_)
        | DebridError::Stalled
        | DebridError::FileListMismatch => DownloadErrorKind::Rejected,
        DebridError::Cancelled => DownloadErrorKind::Cancelled,
    };
    // The message is already redacted by the provider layer; redacting again
    // costs nothing and means one missed spot is not a leak.
    let mut error = DownloadError::new(kind, voltget_debrid::redact(&e.to_string()))
        .retryable(e.retryable())
        .code(debrid_code(e));
    match e {
        DebridError::RemoteFailed(voltget_debrid::RemoteFailure::Malware) => error = error.security(SecurityLevel::Critical),
        DebridError::FileListMismatch => error = error.security(SecurityLevel::Warning),
        _ => {}
    }
    // A provider that said how long to wait is waited for, not guessed at.
    if let DebridError::RateLimited { retry_after_secs } = e {
        error.retry_after_secs = *retry_after_secs;
    }
    error
}

/// The specific code for a provider failure.
fn debrid_code(e: &DebridError) -> ErrorCode {
    use voltget_debrid::RemoteFailure as R;
    use ErrorCode as C;
    match e {
        DebridError::NotConfigured => C::DebridNotConnected,
        DebridError::Unauthorized => C::DebridTokenRejected,
        DebridError::Forbidden => C::DebridNotPermitted,
        DebridError::UnsupportedHost => C::DebridUnsupportedHost,
        DebridError::HostUnavailable => C::DebridHostUnavailable,
        DebridError::RateLimited { .. } => C::DebridRateLimited,
        DebridError::ActiveLimit => C::DebridActiveLimit,
        DebridError::Remote { .. } => C::DebridRefused,
        DebridError::Temporary(_) => C::DebridUnreachable,
        DebridError::Malformed(_) => C::DebridMalformed,
        DebridError::Unsupported => C::DebridUnsupported,
        DebridError::RemoteFailed(R::InvalidSource) => C::DebridSourceInvalid,
        DebridError::RemoteFailed(R::NoSources) => C::DebridNoSources,
        DebridError::RemoteFailed(R::Malware) => C::DebridMalware,
        DebridError::RemoteFailed(R::Refused) => C::DebridContentRefused,
        DebridError::RemoteFailed(R::Other) => C::DebridRemoteError,
        DebridError::RemoteGone => C::DebridTaskGone,
        DebridError::Stalled => C::DebridStalled,
        DebridError::FileListMismatch => C::DebridFileMismatch,
        DebridError::Cancelled => C::Cancelled,
    }
}

/// Whether a transfer from an account's link failed because the link ran out
/// rather than because the download went wrong. A generated link is
/// short-lived by design, and a hoster says so in any of these.
pub(crate) fn link_expired(e: &voltget_core::Error) -> bool {
    matches!(e, voltget_core::Error::Status { status, .. } if matches!(status, 401 | 403 | 404 | 410))
}

/// The failure that sends a download whose account link ran out back for a
/// fresh one, at once.
pub(crate) fn expired_link_error() -> DownloadError {
    let mut error = DownloadError::new(DownloadErrorKind::Network, "the debrid link ran out; a fresh one is being fetched")
        .retryable(true)
        .code(ErrorCode::DebridLinkExpired);
    error.retry_after_secs = Some(0);
    error
}

/// A provider failure as a refused command.
pub(crate) fn map_command_error(e: &DebridError) -> CoreApiError {
    match e {
        DebridError::Unauthorized | DebridError::Forbidden | DebridError::NotConfigured => {
            CoreApiError::InvalidRequest(voltget_debrid::redact(&e.to_string()))
        }
        _ => CoreApiError::Engine(voltget_debrid::redact(&e.to_string())),
    }
}

// ── the Core's debrid surface ──────────────────────────────────────────────

impl CoreState {
    /// The debrid provider's API root.
    pub(crate) fn debrid_api_base(&self) -> String {
        self.config.debrid_api_base.clone().unwrap_or_else(|| voltget_debrid::realdebrid::API_BASE.to_string())
    }

    /// Build the configured provider, or `None` when there is nothing to
    /// build: no account, or one whose token cannot be unsealed on this
    /// Windows account.
    ///
    /// Cheap enough to call per operation — an `Arc` and a string — so there
    /// is no cached instance to invalidate when the account changes.
    pub(crate) async fn debrid_provider(&self) -> Option<Arc<dyn Provider>> {
        let (settings, sealed) = {
            let inner = self.inner.lock().await;
            (inner.settings.debrid.clone(), inner.debrid.secret.clone())
        };
        let settings = settings?;
        let sealed = sealed?;
        let token = match crate::secret::open(crate::secret::Purpose::DebridToken, &hex::decode(sealed).ok()?) {
            Ok(bytes) => String::from_utf8(bytes).ok()?,
            Err(e) => {
                tracing::warn!(error = %e, "the saved debrid token could not be read on this Windows account");
                return None;
            }
        };
        let base = self.debrid_api_base();
        Some(match to_provider_id(settings.provider) {
            ProviderId::RealDebrid => Arc::new(RealDebrid::new(self.debrid_transport.clone(), token, base)),
        })
    }

    /// Connect an account: validate the token with the provider, then keep it.
    ///
    /// Nothing is stored until the provider has accepted it, so a typo leaves
    /// the previous account — or no account — exactly as it was.
    pub async fn connect_debrid(&self, provider: DebridProvider, token: String) -> ApiResult<DebridAccount> {
        let token = token.trim().to_string();
        if token.is_empty() || token.len() > MAX_TOKEN || token.chars().any(char::is_control) {
            return Err(CoreApiError::InvalidRequest("that is not a usable token".into()));
        }
        let base = self.debrid_api_base();
        let candidate: Arc<dyn Provider> = match to_provider_id(provider) {
            ProviderId::RealDebrid => Arc::new(RealDebrid::new(self.debrid_transport.clone(), token.clone(), base)),
        };
        let account = candidate.account().await.map_err(|e| map_command_error(&e))?;
        let sealed = hex::encode(crate::secret::seal(crate::secret::Purpose::DebridToken, token.as_bytes()).map_err(|e| CoreApiError::Store(e.to_string()))?);

        {
            let mut inner = self.inner.lock().await;
            let previously_enabled = inner.settings.debrid.as_ref().is_some_and(|d| d.enabled);
            inner.settings.debrid = Some(DebridSettings {
                provider,
                connected: true,
                // Connecting alone never starts spending the account: the
                // user turns it on, and a reconnection keeps their answer.
                enabled: previously_enabled,
                account: Some(to_dto_account(account.clone())),
                capabilities: to_dto_capabilities(candidate.capabilities()),
                host_count: 0,
                attention: None,
            });
            inner.debrid.secret = Some(sealed);
            inner.debrid.hosts = HostList::default();
        }
        self.changed().await?;
        // The hoster list, in the background: the window should not wait on
        // it, and not having it only means Auto stays native for a moment.
        self.refresh_debrid_hosts_soon();
        Ok(self.inner.lock().await.settings.debrid.as_ref().and_then(|d| d.account.clone()).expect("just set"))
    }

    /// Ask the provider who the stored token belongs to, and record it.
    pub async fn verify_debrid(&self) -> ApiResult<DebridAccount> {
        let provider = self.debrid_provider().await.ok_or(CoreApiError::InvalidRequest(
            "no debrid account is connected".into(),
        ))?;
        let account = match provider.account().await {
            Ok(account) => account,
            Err(e) => {
                self.debrid_account_refused(&e).await;
                return Err(map_command_error(&e));
            }
        };
        let dto = to_dto_account(account);
        {
            let mut inner = self.inner.lock().await;
            if let Some(d) = inner.settings.debrid.as_mut() {
                d.account = Some(dto.clone());
                d.capabilities = to_dto_capabilities(provider.capabilities());
                // Accepted again: whatever was wrong has been put right.
                d.attention = None;
            }
        }
        self.changed().await?;
        self.refresh_debrid_hosts_soon();
        Ok(dto)
    }

    /// Forget the account and its token.
    ///
    /// Downloads already running are not touched: one that is partly on disk
    /// stays where it is, and the next start goes native or fails according
    /// to the route the user chose for it.
    pub async fn disconnect_debrid(&self) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            inner.settings.debrid = None;
            inner.debrid.secret = None;
            inner.debrid.hosts = HostList::default();
        }
        self.changed().await
    }

    /// Turn the account on or off for downloads.
    pub async fn set_debrid_enabled(&self, on: bool) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let Some(d) = inner.settings.debrid.as_mut() else {
                return Err(CoreApiError::InvalidRequest("no debrid account is connected".into()));
            };
            d.enabled = on;
        }
        self.changed().await?;
        if on {
            self.refresh_debrid_hosts_soon();
        }
        Ok(())
    }

    /// Whether the connected provider serves this link's host.
    ///
    /// Answers from the cache and never waits on the network, because the Add
    /// window asks on every keystroke. `false` when nothing is connected, when
    /// the list has not arrived, or when it is not a link.
    pub async fn debrid_supports(&self, url: &str) -> bool {
        let Some(host) = voltget_debrid::host_of(url) else { return false };
        let inner = self.inner.lock().await;
        inner.settings.debrid.as_ref().is_some_and(|d| d.connected && d.enabled) && inner.debrid.hosts.serves(&host)
    }

    /// Fetch the hoster list when it is missing or old. Does nothing without
    /// an account, and never fails a caller: a stale list goes on being used.
    pub async fn refresh_debrid_hosts(&self) {
        let stale = {
            let inner = self.inner.lock().await;
            let configured = inner.settings.debrid.as_ref().is_some_and(|d| d.connected);
            configured && inner.debrid.hosts.is_stale()
        };
        if !stale {
            return;
        }
        let Some(provider) = self.debrid_provider().await else { return };
        if !provider.capabilities().host_list {
            return;
        }
        match provider.hosts().await {
            Ok(domains) => {
                let list = HostList::new(domains);
                let count = list.len() as u32;
                let mut inner = self.inner.lock().await;
                inner.debrid.hosts = list;
                if let Some(d) = inner.settings.debrid.as_mut() {
                    d.host_count = count;
                }
                drop(inner);
                self.emit(CoreEvent::ConfigurationChanged);
            }
            // Keeping the old list is the point: see the module docs.
            Err(e) => tracing::debug!(error = %e, "the debrid hoster list could not be refreshed"),
        }
    }

    /// Refresh the hoster list without making the caller wait for it.
    fn refresh_debrid_hosts_soon(&self) {
        let Some(core) = self.me.upgrade() else { return };
        tokio::spawn(async move { core.refresh_debrid_hosts().await });
    }

    /// Ask the provider for a direct link.
    ///
    /// The returned URL is a secret with a short life: it is used at once and
    /// never written anywhere.
    pub(crate) async fn debrid_unrestrict(&self, url: &str) -> Result<voltget_debrid::DirectLink, DebridError> {
        let provider = self.debrid_provider().await.ok_or(DebridError::NotConfigured)?;
        if !provider.capabilities().unrestrict_links {
            return Err(DebridError::Unsupported);
        }
        let result = provider.unrestrict(url).await;
        if let Err(e) = &result {
            self.debrid_account_refused(e).await;
        }
        result
    }

    /// The provider refused the account itself while it was in use: a
    /// revoked token, a subscription that ended. Recorded on the account, so
    /// Settings says so and nothing more is routed through it until the user
    /// reconnects or verifies it. Anything else is about one download, not
    /// the account, and changes nothing here.
    pub(crate) async fn debrid_account_refused(&self, e: &DebridError) {
        let Some(attention) = account_attention(e) else { return };
        let noted = note_attention(&mut *self.inner.lock().await, attention);
        if noted {
            self.attention_noted(attention).await;
        }
    }

    /// The account was just marked as needing attention ([`note_attention`]):
    /// say so, and keep it.
    pub(crate) async fn attention_noted(&self, attention: crate::dto::DebridAttention) {
        tracing::warn!(?attention, "the debrid provider refused the account; it needs the user's attention");
        if let Err(e) = self.changed().await {
            tracing::error!(error = %e, "could not persist the debrid account's state");
        }
    }

    /// Mark a download as going through the account, and say which hoster it
    /// turned out to be.
    pub(crate) async fn begin_debrid_link(&self, id: crate::DownloadId, host: String) {
        let provider = {
            let inner = self.inner.lock().await;
            inner.settings.debrid.as_ref().map(|d| d.provider)
        };
        let Some(provider) = provider else { return };
        let mut inner = self.inner.lock().await;
        if let Some(job) = inner.jobs.get_mut(&id) {
            let mut record = crate::debrid_job::DebridJob::link(provider);
            record.phase = crate::dto::DebridPhase::Downloading;
            record.used = true;
            record.host = (!host.is_empty()).then_some(host);
            record.note = job.debrid.as_ref().and_then(|d| d.note);
            job.debrid = Some(record);
        }
    }

    /// Record why a download that could have gone through the account is not
    /// going through it. Kept on the job so Properties can say so after the
    /// fact, and so a support question has an answer.
    pub(crate) async fn record_debrid_note(&self, id: crate::DownloadId, note: Option<DebridNote>) {
        let mut inner = self.inner.lock().await;
        if let Some(job) = inner.jobs.get_mut(&id) {
            match job.debrid.as_mut() {
                Some(d) => d.note = note,
                // Not a debrid download, but it was considered: the note is
                // the whole of what there is to say about it.
                None => {
                    if let (Some(note), Some(provider)) =
                        (note, inner.settings.debrid.as_ref().map(|d| d.provider))
                    {
                        let mut record = crate::debrid_job::DebridJob::link(provider);
                        record.phase = crate::dto::DebridPhase::Downloading;
                        record.note = Some(note);
                        if let Some(job) = inner.jobs.get_mut(&id) {
                            job.debrid = Some(record);
                        }
                    }
                }
            }
        }
    }

    /// The route a request will actually take, and why not, when the answer
    /// is not the one that was asked for.
    ///
    /// `Auto` is the only one that can change its mind: it chooses the
    /// account when the account is on and serves this source, and goes
    /// native otherwise. That is the policy, not a fallback — nothing has
    /// failed. An explicit choice is honoured or refused, never swapped.
    pub(crate) async fn route_for(&self, req: &CreateDownloadRequest) -> Routed {
        let wanted = req.policy.route.unwrap_or_default();
        let (connected, enabled, torrents, attention) = {
            let inner = self.inner.lock().await;
            match inner.settings.debrid.as_ref() {
                Some(d) => (d.connected, d.enabled, d.capabilities.torrents, d.attention),
                None => (false, false, false, None),
            }
        };
        let is_torrent = req.torrent.is_some();
        match wanted {
            DownloadRoute::Native => Routed::Native(None),
            DownloadRoute::Debrid => {
                if !connected {
                    Routed::Refuse(DebridError::NotConfigured)
                } else if let Some(attention) = attention {
                    // Asking again with an account the provider has refused
                    // would only be refused again; the user fixes it first.
                    Routed::Refuse(match attention {
                        crate::dto::DebridAttention::TokenRejected => DebridError::Unauthorized,
                        crate::dto::DebridAttention::NotPermitted => DebridError::Forbidden,
                    })
                } else if is_torrent && !torrents {
                    Routed::Refuse(DebridError::Unsupported)
                } else {
                    Routed::Debrid
                }
            }
            DownloadRoute::Auto => {
                if !connected || !enabled {
                    return Routed::Native(None);
                }
                if is_torrent {
                    // A torrent is never routed through a paid account by
                    // Auto: the two paths have materially different privacy
                    // and cost, and VoltGet can do it itself. The user asks
                    // for the account by name.
                    return Routed::Native(None);
                }
                if self.debrid_supports(&req.url).await {
                    if attention.is_some() {
                        // It would have gone through the account; it goes
                        // direct, and says why.
                        return Routed::Native(Some(DebridNote::AccountNeedsAttention));
                    }
                    Routed::Debrid
                } else {
                    Routed::Native(Some(DebridNote::HostNotSupported))
                }
            }
        }
    }
}

/// What [`CoreState::route_for`] decided.
pub(crate) enum Routed {
    /// Go direct. The note, when there is one, says why the account was not
    /// used, so the download can record it.
    Native(Option<DebridNote>),
    Debrid,
    /// The user asked for the account and it cannot be used.
    Refuse(DebridError),
}

/// How long to wait between asking a provider about a remote task.
///
/// Never shorter than the provider's own floor, and longer as a task drags
/// on: a torrent the provider is fetching for twenty minutes does not need
/// to be asked about two hundred times.
pub(crate) fn poll_interval(polls: u32) -> Duration {
    let floor = voltget_debrid::realdebrid::MIN_POLL_INTERVAL;
    let grown = floor.saturating_mul(1 + (polls / 10).min(3));
    grown.min(Duration::from_secs(15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polling_starts_at_the_providers_floor_and_slows_down() {
        assert_eq!(poll_interval(0), Duration::from_secs(3));
        assert_eq!(poll_interval(9), Duration::from_secs(3));
        assert_eq!(poll_interval(10), Duration::from_secs(6));
        assert_eq!(poll_interval(30), Duration::from_secs(12));
        assert_eq!(poll_interval(10_000), Duration::from_secs(12), "and stops slowing down");
    }

    #[test]
    fn a_provider_failure_becomes_a_failure_the_user_can_act_on() {
        assert_eq!(map_error(&DebridError::Unauthorized).kind, DownloadErrorKind::AuthRequired);
        assert_eq!(map_error(&DebridError::UnsupportedHost).kind, DownloadErrorKind::Unsupported);
        assert_eq!(map_error(&DebridError::RateLimited { retry_after_secs: None }).kind, DownloadErrorKind::Network);
        assert!(map_error(&DebridError::RateLimited { retry_after_secs: None }).retryable, "waiting helps");
        assert!(!map_error(&DebridError::UnsupportedHost).retryable, "waiting does not");
        assert_eq!(map_error(&DebridError::RateLimited { retry_after_secs: Some(42) }).retry_after_secs, Some(42));
        assert!(map_error(&DebridError::RemoteGone).retryable, "submitting again can work");
        assert!(!map_error(&DebridError::Stalled).retryable, "a dead torrent stays dead");
        assert!(!map_error(&DebridError::Malformed("x".into())).retryable);
    }

    #[test]
    fn a_failure_message_carries_no_link() {
        let e = DebridError::Remote { message: "could not fetch https://sg1.example.com/d/ABCDEF123456GHIJKL/x.bin".into() };
        let mapped = map_error(&e);
        assert!(!mapped.message.contains("ABCDEF123456GHIJKL"), "{}", mapped.message);
    }
}
