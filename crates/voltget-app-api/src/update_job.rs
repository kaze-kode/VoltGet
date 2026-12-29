// SPDX-License-Identifier: AGPL-3.0-only
//! The application updater, as the Core hosts it.
//!
//! The state machine, verification and staging are `voltget-update`'s. What
//! the Core adds is the network — the product's proxy and TLS, over one
//! ordinary adapter — and the answer to "is VoltGet busy?" that decides when
//! an update may be installed.
//!
//! Update traffic is its own subsystem. It is not a download: it never
//! appears in the list or the history, never goes through a queue, a debrid
//! account, the torrent engine or multi-link acceleration, and the clipboard
//! monitor and malware scan never see it. The package's signature is its
//! trust; Windows may still inspect the file as it would any other.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http::Uri;
use voltget_core::limiter::RateLimits;
use voltget_core::net::client::ClientConfigOpts;
use voltget_core::net::context::{InsecureRedirects, LocalDestinations, RequestContext};
use voltget_core::net::fetch::{fetch, fetch_to_file_resumable, FetchLimits};
use voltget_core::net::InterfaceClient;
use voltget_update::{Fut, NetFault, Resume, Transfer, Transport, UpdateSource};

use crate::dto::{ActiveWork, DownloadPolicy};
use crate::CoreState;

/// What the updater needs from the shell: the running version, where
/// releases are published, and the key they must be signed with. A build
/// without a source or a key has an updater that says so and never checks.
#[derive(Clone)]
pub struct UpdaterConfig {
    /// The version this build is, as the About window shows it.
    pub current_version: String,
    pub source: Option<Arc<dyn UpdateSource>>,
    /// Asked when `source` is unavailable.
    pub mirror: Option<Arc<dyn UpdateSource>>,
    /// What this installation is updated with.
    pub target: voltget_update::Target,
    /// Android's version code; elsewhere the version decides.
    pub current_build: Option<u64>,
    /// Whether the system lets this installation be replaced unasked.
    pub unattended_install: bool,
    /// The Tauri updater public key (base64 of the `.pub` file).
    pub public_key: Option<String>,
    /// Let update traffic reach this machine. Tests only: a release is
    /// never fetched from loopback, and refusing it defends against a name
    /// that resolves there.
    #[doc(hidden)]
    pub allow_local: bool,
    /// Tests shorten the service's timings.
    #[doc(hidden)]
    pub tune: Option<fn(&mut voltget_update::ServiceConfig)>,
}

impl std::fmt::Debug for UpdaterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdaterConfig")
            .field("current_version", &self.current_version)
            .field("source", &self.source.as_ref().map(|s| s.kind()))
            .field("public_key", &self.public_key.as_ref().map(|_| "<set>"))
            .finish_non_exhaustive()
    }
}

impl UpdaterConfig {
    pub fn new(current_version: impl Into<String>) -> Self {
        Self { current_version: current_version.into(), source: None, mirror: None, target: voltget_update::Target::WINDOWS_X64, current_build: None, unattended_install: true, public_key: None, allow_local: false, tune: None }
    }

    /// As this build was made: the addresses and the public key of
    /// `updater.json`, or of `VOLTGET_UPDATER_*` while building. Without a
    /// key there is no source either, and no request is ever made.
    pub fn built(current_version: impl Into<String>, target: voltget_update::Target) -> Self {
        #[derive(serde::Deserialize, Default)]
        struct Built {
            #[serde(default)]
            github: String,
            #[serde(default)]
            site: String,
            #[serde(default)]
            pubkey: String,
        }
        let b: Built = serde_json::from_str(include_str!("../../../apps/desktop/src-tauri/updater.json")).unwrap_or_default();
        let github = option_env!("VOLTGET_UPDATER_GITHUB").unwrap_or(&b.github);
        let site = option_env!("VOLTGET_UPDATER_SITE").unwrap_or(&b.site);
        let key = option_env!("VOLTGET_UPDATER_PUBKEY").unwrap_or(&b.pubkey).trim();
        let mut cfg = Self::new(current_version);
        cfg.target = target;
        if !key.is_empty() {
            cfg.public_key = Some(key.to_string());
            cfg.source = voltget_update::GitHubReleases::parse(github.trim()).ok().map(|s| Arc::new(s) as Arc<dyn UpdateSource>);
            cfg.mirror = voltget_update::DistributionSite::new(site.trim()).ok().map(|s| Arc::new(s) as Arc<dyn UpdateSource>);
        }
        cfg
    }
}

/// Build the service for a Core. `None` only if the running version itself
/// is not a release version, which is a build error, not a user's problem.
pub(crate) fn service(
    cfg: &UpdaterConfig,
    state_dir: &Path,
    core: std::sync::Weak<CoreState>,
) -> Option<Arc<voltget_update::UpdateService>> {
    let current = match voltget_update::AppVersion::parse(&cfg.current_version) {
        Ok(v) => v,
        Err(_) => {
            tracing::error!(version = %cfg.current_version, "this build's version is not MAJOR.MINOR.PATCH; updates are off");
            return None;
        }
    };
    let mut sc = voltget_update::ServiceConfig::new(current, state_dir);
    sc.source = cfg.source.clone();
    sc.mirror = cfg.mirror.clone();
    sc.target = cfg.target;
    sc.current_build = cfg.current_build;
    sc.unattended_install = cfg.unattended_install;
    sc.key = match cfg.public_key.as_deref().map(voltget_update::TrustedKey::from_tauri) {
        Some(Ok(k)) => Some(k),
        Some(Err(e)) => {
            tracing::error!(error = %e, "the updater public key does not parse; updates are off");
            None
        }
        None => None,
    };
    if let Some(tune) = cfg.tune {
        tune(&mut sc);
    }
    let transport = Arc::new(CoreUpdateTransport { core, allow_local: cfg.allow_local });
    Some(voltget_update::UpdateService::new(sc, transport))
}

/// The same transport, for a component update (the site reader, F17).
pub(crate) fn transport(core: std::sync::Weak<CoreState>, allow_local: bool) -> Arc<dyn Transport> {
    Arc::new(CoreUpdateTransport { core, allow_local })
}

/// Update traffic over the Core's network: its proxy, its TLS roots, and the
/// first adapter an ordinary download would use.
struct CoreUpdateTransport {
    core: std::sync::Weak<CoreState>,
    allow_local: bool,
}

impl CoreUpdateTransport {
    async fn client(&self, url: &str) -> Result<(Arc<CoreState>, Arc<InterfaceClient>), NetFault> {
        let core = self.core.upgrade().ok_or_else(|| NetFault::Offline("VoltGet is closing".into()))?;
        let proxy = core.engine_proxy(url).await.map_err(|e| NetFault::Offline(e.to_string()))?;
        // One adapter, chosen the way a download's would be; never several.
        let chosen = core.select_interfaces(&DownloadPolicy::default(), false).await;
        let iface = chosen
            .adapters
            .first()
            .cloned()
            .ok_or_else(|| NetFault::Offline("no usable network adapter".into()))?;
        let tls = voltget_core::net::tls::client_config().map_err(|e| NetFault::Offline(e.to_string()))?;
        let opts = ClientConfigOpts { proxy, ..Default::default() };
        let client = Arc::new(InterfaceClient::new(iface, tls, opts, Arc::new(std::sync::atomic::AtomicU64::new(0))));
        Ok((core, client))
    }

    fn context(&self, url: &str) -> Result<RequestContext, NetFault> {
        let mut ctx = RequestContext::for_url(url).map_err(|_| NetFault::Refused("bad update URL".into()))?;
        // Signed or not, an update never goes from HTTPS to HTTP.
        ctx.insecure_redirects = InsecureRedirects::Refuse;
        ctx.local_destinations = if self.allow_local { LocalDestinations::Allow } else { LocalDestinations::Deny };
        Ok(ctx)
    }
}

fn to_fault(e: voltget_core::Error) -> NetFault {
    use voltget_core::Error as E;
    match e {
        E::Timeout(_) | E::Stalled(_) => NetFault::Timeout,
        E::Status { status, .. } => NetFault::Status(status),
        E::ThrottledTooLong { status, .. } => NetFault::Status(status),
        E::InsecureRedirect(h) => NetFault::Refused(format!("{h} redirected to HTTP")),
        // A host that resolves to this machine (an ad-blocking resolver, a
        // hosts-file entry) or an odd redirect is a network problem, not a
        // failure of trust: the release stays on offer.
        E::UnsupportedScheme(s) => NetFault::Offline(format!("redirected to scheme {s}")),
        E::BlockedDestination(h) => NetFault::Offline(format!("{h} resolves to a local address")),
        // Sockets and files both surface as I/O errors: a refused or reset
        // connection is the network, and only the rest is this computer's
        // storage.
        E::Io(io) => {
            use std::io::ErrorKind as K;
            match io.kind() {
                K::ConnectionRefused
                | K::ConnectionReset
                | K::ConnectionAborted
                | K::NotConnected
                | K::AddrNotAvailable
                | K::BrokenPipe
                | K::UnexpectedEof
                | K::NetworkUnreachable
                | K::HostUnreachable
                | K::NetworkDown => NetFault::Offline(io.to_string()),
                K::TimedOut => NetFault::Timeout,
                _ => NetFault::from_io(&io),
            }
        }
        // The Core's cap message; everything else is a network failure.
        E::Http(m) if m.contains("allowed for this resource") => NetFault::TooLarge,
        other => NetFault::Offline(other.to_string()),
    }
}

impl Transport for CoreUpdateTransport {
    fn fetch<'a>(&'a self, url: &'a str, max_bytes: u64, timeout: Duration) -> Fut<'a, Result<Vec<u8>, NetFault>> {
        Box::pin(async move {
            let uri: Uri = url.parse().map_err(|_| NetFault::Refused("bad update URL".into()))?;
            let ctx = self.context(url)?;
            let (_core, client) = self.client(url).await?;
            let limits = FetchLimits { max_bytes, idle: timeout };
            match tokio::time::timeout(timeout, fetch(&client, &ctx, &uri, None, limits)).await {
                Err(_) => Err(NetFault::Timeout),
                Ok(Ok(f)) => Ok(f.body.to_vec()),
                Ok(Err(e)) => Err(to_fault(e)),
            }
        })
    }

    fn download<'a>(
        &'a self,
        url: &'a str,
        to: &'a Path,
        resume: Option<Resume>,
        max_bytes: u64,
        idle: Duration,
        started: &'a (dyn Fn(Option<&str>, u64) + Send + Sync),
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> Fut<'a, Transfer> {
        Box::pin(async move {
            let seen: std::sync::Mutex<(Option<String>, u64)> = std::sync::Mutex::new((None, 0));
            let result = async {
                let uri: Uri = url.parse().map_err(|_| NetFault::Refused("bad update URL".into()))?;
                let ctx = self.context(url)?;
                let (_core, client) = self.client(url).await?;
                let limits = FetchLimits { max_bytes, idle };
                // Not the user's download budget: an update is not a download.
                let unlimited = RateLimits::none();
                let on_start = |validator: Option<&str>, from: u64| {
                    *seen.lock().unwrap() = (validator.map(str::to_string), from);
                    started(validator, from);
                };
                let resume = resume.as_ref().map(|r| (r.offset, r.validator.as_str()));
                let got = fetch_to_file_resumable(&client, &ctx, &uri, resume, limits, to, &unlimited, &on_start, progress).await;
                let got = match got {
                    // A server that answered the resume with the rest of
                    // another version: the file starts over, now.
                    Err(voltget_core::Error::ResourceChanged(why)) if resume.is_some() => {
                        tracing::warn!(why, "the update server sent another version; fetching the package from the start");
                        fetch_to_file_resumable(&client, &ctx, &uri, None, limits, to, &unlimited, &on_start, progress).await
                    }
                    other => other,
                };
                got.map(|saved| saved.bytes).map_err(to_fault)
            }
            .await;
            let (validator, resumed_from) = seen.into_inner().unwrap();
            Transfer { result, validator, resumed_from }
        })
    }

    fn unmetered(&self) -> Fut<'_, bool> {
        Box::pin(async move {
            let Some(core) = self.core.upgrade() else { return false };
            let chosen = core.select_interfaces(&DownloadPolicy::default(), false).await;
            chosen.adapters.first().is_some_and(|a| !matches!(a.metered_hint, voltget_core::interfaces::MeteredHint::LikelyMetered))
        })
    }
}

impl CoreState {
    /// What VoltGet is doing right now that an installation would interrupt.
    pub async fn active_work(&self) -> ActiveWork {
        let inner = self.inner.lock().await;
        let mut work = ActiveWork::default();
        for id in inner.running.keys() {
            let Some(job) = inner.jobs.get(id) else { continue };
            if job.torrent.is_some() && job.debrid.is_none() {
                work.torrents += 1;
            } else if job.debrid.is_some() {
                work.debrid += 1;
            } else {
                work.downloads += 1;
            }
        }
        work.extractions = inner.extracting.len() as u32;
        work.scans = inner.jobs.values().filter(|j| j.scan.as_ref().is_some_and(|s| s.state.is_active())).count() as u32;
        work
    }
}
