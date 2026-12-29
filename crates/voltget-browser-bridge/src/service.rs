// SPDX-License-Identifier: AGPL-3.0-only
//! Answers browser requests using the app API.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreApiError, CreateDownloadRequest, DownloadHold, DownloadId, DownloadSource, DownloadSourceKind,
    DownloadState, VoltGetCore, MediaKind, MediaQuality, MediaRequest,
};
use voltget_browser::origin::CallerOrigin;
use voltget_browser::protocol::{
    Add, AddKind, AddResult, Added, BrowserKind, CandidateKind, ErrorCode, Handoff, HandoffAccepted, HandoffRef, HandoffRejected,
    HandoffReleased, HandoffStateOk, HelloOk, MediaAnalysisOk, MediaAnalyze, MediaDownload, OutputFormat, MediaQueued, Observed, ObservedRelation,
    PairPending, Paired, ProtocolError, Quality, RejectReason, Request, RequestEnvelope, Response, ResponseEnvelope, StatusOk, FEATURES,
};
use voltget_browser::validate::{self, ValidationError};
use voltget_browser::PROTOCOL_VERSION;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::pairing::{PairedClient, Pairing, PairingError, PendingPairing, PollOutcome};
use crate::trusted::{self, TrustedSites, TrustedSitesError};

/// Policy the user controls from VoltGet's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgePolicy {
    /// Accept handoffs that started in a private/incognito window. Their
    /// cookies are never written to disk either way.
    pub allow_private: bool,
    /// Browsers whose downloads VoltGet does not take, whatever their
    /// extension says. The browser keeps each one. Policies from before this
    /// load with none.
    #[serde(default)]
    pub refused_browsers: Vec<BrowserKind>,
}

impl Default for BridgePolicy {
    fn default() -> Self {
        Self { allow_private: true, refused_browsers: Vec::new() }
    }
}

impl BridgePolicy {
    fn accepts(&self, browser: BrowserKind) -> bool {
        !self.refused_browsers.contains(&browser)
    }
}

/// Where the policy is kept, beside the pairing and trusted-site lists.
pub const POLICY_FILE: &str = "browser-policy.json";

impl BridgePolicy {
    /// The saved policy, or the default when there is none. An unreadable
    /// file is not a reason to refuse to start: it is reported, and the next
    /// change writes a good one.
    fn load(state_dir: &Path) -> Self {
        let path = state_dir.join(POLICY_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::warn!(error = %e, "browser policy unreadable; using the default");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    fn save(&self, state_dir: &Path) -> std::io::Result<()> {
        // A first change on a fresh install comes before anything else has
        // made the folder.
        std::fs::create_dir_all(state_dir)?;
        let path = state_dir.join(POLICY_FILE);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, &path)
    }
}

/// Events for the desktop UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum BridgeEvent {
    PairingRequested(PendingPairing),
    PairingResolved { pairing_id: String, approved: bool },
    ClientsChanged,
    /// A browser download over plain HTTP is waiting for the user.
    InsecureDownloadHeld(HeldDownload),
    /// The user decided; the prompt for this download can close.
    InsecureDownloadResolved { download_id: u64 },
    /// One download the user sent from the browser on its own was accepted
    /// to start now. The desktop shows its progress the same way it does for
    /// a download started in the app. Not sent for several at once.
    DownloadStarted { download_id: u64 },
    /// The browser asked for a download that VoltGet confirms first (the
    /// video tab, the context menu): nothing exists until the user starts it
    /// from the confirmation. Only what the confirmation shows is carried.
    ConfirmDownload(ConfirmView),
    /// Confirmed or dismissed: the confirmation can close.
    ConfirmResolved { confirm_id: String },
    /// The link the browser sent while a download's Refresh Download Address
    /// waited for one from its site (ENG-045): for that download's dialog,
    /// not a new download. Carries the site's cookie: for the main window
    /// only, never logged.
    RefreshCaptured { download_id: u64, link: ReviewLink },
    /// The user chose "Download with VoltGet" on these links (Owner Override
    /// 05): checked as any browser link is, and nothing created — the desktop
    /// opens its Add Download window with them filled in, for the user to see
    /// what each is and confirm. Carries the site's cookie for the link, as a
    /// browser download would send it: for the main window only, never logged.
    ReviewRequested(Vec<ReviewLink>),
}

/// A link the user asked VoltGet to download from the browser's menu, as
/// the Add Download window takes it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewLink {
    pub url: String,
    pub referrer: Option<String>,
    /// The `Cookie` header the browser would send for this link, if any.
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    pub file_name: Option<String>,
    /// Display name of the browser that sent it, e.g. `Brave`.
    #[serde(default)]
    pub browser: Option<String>,
    /// Sent from a private/incognito window.
    #[serde(default)]
    pub private: bool,
}

impl ReviewLink {
    /// Who chose this address: a web page, through the browser. The window
    /// that shows the link to the user creates the download with this, so
    /// the Core gives it a page-chosen address's rules (no Windows logon for
    /// looking like an intranet site, never this computer), exactly as for a
    /// link the extension adds without the window (run-2 lead 1).
    pub fn source(&self) -> DownloadSource {
        DownloadSource { kind: DownloadSourceKind::BrowserAdd, browser: self.browser.clone(), private: self.private }
    }
}

/// Never the cookie: a log or a panic message must not carry a session.
impl std::fmt::Debug for ReviewLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewLink")
            .field("url", &"<redacted>")
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("file_name", &self.file_name)
            .finish_non_exhaustive()
    }
}

/// What VoltGet's confirmation shows for a browser request. Never an address
/// beyond its host, never cookies or headers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmView {
    pub confirm_id: String,
    pub items: Vec<ConfirmItem>,
    pub browser: Option<String>,
    pub private: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmItem {
    /// The media's title, when known.
    pub title: Option<String>,
    /// The file name the browser suggested or the address implies.
    pub file_name: Option<String>,
    pub host: String,
    /// The chosen quality or output, in words ("1080p · H.264 · AAC").
    pub choice: Option<String>,
    pub size_bytes: Option<u64>,
    pub size_exact: bool,
    /// Peak disk space a media choice needs while it downloads and finishes.
    #[serde(default)]
    pub disk_bytes: Option<u64>,
    /// A media choice (video, audio, MP3) rather than a plain link.
    pub media: bool,
}

struct PendingDownload {
    created: Instant,
    requests: Vec<CreateDownloadRequest>,
    view: ConfirmView,
}

/// How long a confirmation waits for the user.
const CONFIRM_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_PENDING: usize = 16;

/// What the "Connection isn't secure" prompt shows. Deliberately little: the
/// site's host and the file name — never the path, query, cookies or
/// headers, which can carry tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldDownload {
    pub download_id: u64,
    pub host: String,
    pub file_name: String,
    pub browser: Option<String>,
    pub private: bool,
}

/// The user's answer to the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InsecureDecision {
    /// "Download anyway". With `trust_site`, later plain-HTTP downloads from
    /// the same host start without asking.
    Download { trust_site: bool },
    /// "Cancel": the download is removed.
    Cancel,
}

/// A download whose link the user asked to take from the browser again
/// (ENG-045): the next link the browser sends from one of its sites, before
/// `until`, is that download's new link. One link, then it is spent.
struct ArmedRefresh {
    download_id: u64,
    sites: Vec<String>,
    until: Instant,
}

/// How long Refresh Download Address waits for the browser's link.
pub const REFRESH_ARMED_FOR: Duration = Duration::from_secs(180);

/// Handoffs answered for a refresh, kept so the browser asking about one
/// later (`handoff_status`) is told it was taken; at most this many.
const MAX_REFRESH_HANDOFFS: usize = 64;

pub struct BridgeService {
    pending: Mutex<HashMap<String, PendingDownload>>,
    refresh_armed: Mutex<Option<ArmedRefresh>>,
    refresh_handoffs: Mutex<HashMap<String, u64>>,
    core: Arc<VoltGetCore>,
    pairing: Mutex<Pairing>,
    policy: Mutex<BridgePolicy>,
    trusted_http: Mutex<TrustedSites>,
    events: broadcast::Sender<BridgeEvent>,
    app_version: String,
    state_dir: std::path::PathBuf,
}

/// Prefix for handoff idempotency keys, so they can never collide with keys
/// other callers of the app API choose.
const HANDOFF_KEY_PREFIX: &str = "browser-handoff:";

impl BridgeService {
    pub fn new(core: Arc<VoltGetCore>, state_dir: &Path, app_version: impl Into<String>) -> Result<Self, PairingError> {
        let (events, _) = broadcast::channel(64);
        // An unreadable list fails safe: every plain-HTTP download asks again.
        let trusted_http = TrustedSites::load(state_dir).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "trusted HTTP sites unreadable; asking for every plain-HTTP download");
            TrustedSites::empty(state_dir)
        });
        Ok(Self {
            pending: Mutex::new(HashMap::new()),
            refresh_armed: Mutex::new(None),
            refresh_handoffs: Mutex::new(HashMap::new()),
            core,
            pairing: Mutex::new(Pairing::open(state_dir)?),
            // Kept across restarts: turning off private-window downloads is
            // a decision, not a setting for this session only.
            policy: Mutex::new(BridgePolicy::load(state_dir)),
            trusted_http: Mutex::new(trusted_http),
            events,
            app_version: app_version.into(),
            state_dir: state_dir.to_path_buf(),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BridgeEvent> {
        self.events.subscribe()
    }

    /// Refresh Download Address (ENG-045): the next link the browser sends
    /// from this download's sites, within [`REFRESH_ARMED_FOR`], is for it.
    /// Called only from VoltGet's own window. Arming another download
    /// replaces this one.
    pub async fn arm_refresh(&self, download_id: u64) -> Result<(), CoreApiError> {
        let sites = self.core.refresh_sites(DownloadId(download_id)).await;
        if sites.is_empty() {
            return Err(CoreApiError::InvalidRequest("that download has no web address to take again from the browser".into()));
        }
        *self.refresh_armed.lock().unwrap() = Some(ArmedRefresh { download_id, sites, until: Instant::now() + REFRESH_ARMED_FOR });
        Ok(())
    }

    /// The Refresh dialog closed: the browser's links are new downloads again.
    pub fn disarm_refresh(&self, download_id: u64) {
        let mut armed = self.refresh_armed.lock().unwrap();
        if armed.as_ref().is_some_and(|a| a.download_id == download_id) {
            *armed = None;
        }
    }

    /// Whether a link (or the page it came from) is from the armed
    /// download's sites, while it waits.
    fn refresh_wanted(&self, url: &str, referrer: Option<&str>) -> bool {
        let mut armed = self.refresh_armed.lock().unwrap();
        let Some(a) = armed.as_ref() else { return false };
        if Instant::now() >= a.until {
            *armed = None;
            return false;
        }
        let hit = |u: &str| voltget_app_api::sources::site_of_url(u).is_some_and(|s| a.sites.contains(&s));
        hit(url) || referrer.is_some_and(hit)
    }

    /// Spend the arming on `link`: the armed download's dialog gets it.
    fn take_refresh(&self, link: ReviewLink) -> Option<u64> {
        let id = self.refresh_armed.lock().unwrap().take()?.download_id;
        let _ = self.events.send(BridgeEvent::RefreshCaptured { download_id: id, link });
        Some(id)
    }

    /// How many handoffs' browser evidence the bridge holds now: none. What
    /// the browser observed (its final address, type, length and that
    /// origin's cookies) goes, in memory, with the download request it came
    /// with, for the resolver, and the bridge keeps no copy of it (API-D5):
    /// it held one for ten minutes that nothing read, in memory a crash dump
    /// would carry.
    pub fn evidence_held(&self) -> usize {
        0
    }

    // ── desktop-side controls ──────────────────────────────────────────────

    pub fn pending_pairings(&self) -> Vec<PendingPairing> {
        self.pairing.lock().unwrap().pending()
    }

    pub fn resolve_pairing(&self, pairing_id: &str, approve: bool) -> bool {
        let ok = self.pairing.lock().unwrap().resolve(pairing_id, approve);
        if ok {
            let _ = self.events.send(BridgeEvent::PairingResolved {
                pairing_id: pairing_id.to_string(),
                approved: approve,
            });
        }
        ok
    }

    pub fn clients(&self) -> Vec<PairedClient> {
        self.pairing.lock().unwrap().clients()
    }

    pub fn revoke(&self, install_id: &str) -> Result<bool, PairingError> {
        let removed = self.pairing.lock().unwrap().revoke(install_id)?;
        if removed {
            let _ = self.events.send(BridgeEvent::ClientsChanged);
        }
        Ok(removed)
    }

    pub fn policy(&self) -> BridgePolicy {
        self.policy.lock().unwrap().clone()
    }

    /// Change the policy and keep it. It applies at once either way; a
    /// failure to save is returned so the user can be told it will not last.
    pub fn set_policy(&self, policy: BridgePolicy) -> std::io::Result<()> {
        *self.policy.lock().unwrap() = policy.clone();
        policy.save(&self.state_dir)
    }

    // ── plain-HTTP downloads ─────────────────────────────────────────────

    /// Whether a browser download of `url` must wait for the user: plain HTTP
    /// from a site not on the trusted list.
    fn insecure_hold_for(&self, url: &http::Uri) -> Option<DownloadHold> {
        if url.scheme_str() != Some("http") {
            return None;
        }
        let host = url.host().unwrap_or("");
        if self.trusted_http.lock().unwrap().contains(host) {
            None
        } else {
            Some(DownloadHold::InsecureConnection)
        }
    }

    fn announce_held(&self, id: DownloadId, url: &http::Uri, client: &PairedClient, private: bool, file_name: Option<&str>) {
        let _ = self.events.send(BridgeEvent::InsecureDownloadHeld(HeldDownload {
            download_id: id.0,
            host: trusted::normalise(url.host().unwrap_or("")).unwrap_or_default(),
            file_name: file_name.map(str::to_string).unwrap_or_default(),
            browser: Some(client.browser.display_name().to_string()),
            private,
        }));
    }

    /// Plain-HTTP browser downloads waiting for the user, oldest first.
    pub async fn held_downloads(&self) -> Vec<HeldDownload> {
        let mut out: Vec<HeldDownload> = self
            .core
            .list_downloads()
            .await
            .into_iter()
            .filter(|s| s.hold == Some(DownloadHold::InsecureConnection))
            .map(|s| {
                let host = s
                    .url
                    .parse::<http::Uri>()
                    .ok()
                    .and_then(|u| u.host().and_then(trusted::normalise))
                    .unwrap_or_default();
                HeldDownload {
                    download_id: s.id.0,
                    host,
                    file_name: s.file_name,
                    browser: None,
                    private: false,
                }
            })
            .collect();
        out.sort_by_key(|h| h.download_id);
        out
    }

    /// Apply the user's decision. Called only from VoltGet's own window.
    pub async fn decide_insecure(&self, download_id: u64, decision: InsecureDecision) -> Result<(), CoreApiError> {
        let id = DownloadId(download_id);
        let summary = self
            .core
            .get_download(id)
            .await
            .ok_or(CoreApiError::UnknownDownload(id))?
            .summary;
        if summary.hold != Some(DownloadHold::InsecureConnection) {
            return Err(CoreApiError::InvalidRequest("that download is not waiting for this decision".into()));
        }
        let host = summary.url.parse::<http::Uri>().ok().and_then(|u| u.host().map(str::to_string));
        match decision {
            InsecureDecision::Download { trust_site } => {
                if trust_site {
                    if let Some(h) = &host {
                        self.trusted_http
                            .lock()
                            .unwrap()
                            .add(h)
                            .map_err(|e| CoreApiError::Store(e.to_string()))?;
                    }
                }
                self.core.release_hold(id, DownloadHold::InsecureConnection, true).await?;
                let _ = self.events.send(BridgeEvent::InsecureDownloadResolved { download_id });
                let _ = self.events.send(BridgeEvent::DownloadStarted { download_id });
                // Trusting a site answers every download from it that is
                // already waiting, so the user is not asked twice.
                if trust_site {
                    if let Some(h) = host.as_deref().and_then(trusted::normalise) {
                        for other in self.held_downloads().await.into_iter().filter(|o| o.host == h) {
                            if self
                                .core
                                .release_hold(DownloadId(other.download_id), DownloadHold::InsecureConnection, true)
                                .await
                                .is_ok()
                            {
                                let _ = self.events.send(BridgeEvent::InsecureDownloadResolved {
                                    download_id: other.download_id,
                                });
                            }
                        }
                    }
                }
            }
            InsecureDecision::Cancel => {
                self.core.remove(id, true).await?;
                let _ = self.events.send(BridgeEvent::InsecureDownloadResolved { download_id });
            }
        }
        Ok(())
    }

    pub fn trusted_http_sites(&self) -> Vec<String> {
        self.trusted_http.lock().unwrap().list()
    }

    /// Add a site from VoltGet's settings.
    pub fn trust_http_site(&self, host: &str) -> Result<(), TrustedSitesError> {
        self.trusted_http.lock().unwrap().add(host)
    }

    pub fn forget_http_site(&self, host: &str) -> Result<bool, TrustedSitesError> {
        self.trusted_http.lock().unwrap().remove(host)
    }

    // ── browser requests ───────────────────────────────────────────────────

    /// Answer one request from `origin`, which the transport has already
    /// established from the browser's launch arguments.
    pub async fn handle(&self, origin: &CallerOrigin, env: RequestEnvelope) -> ResponseEnvelope {
        self.handle_with(origin, env, None).await
    }

    /// [`Self::handle`], with somewhere for the answers a request may give
    /// before its last (`media_analyze` with `progress`).
    pub async fn handle_with(&self, origin: &CallerOrigin, env: RequestEnvelope, progress: Option<&(dyn Fn(Response) + Send + Sync)>) -> ResponseEnvelope {
        let id = env.id.clone();
        let body = self.dispatch(origin, env, progress).await;
        ResponseEnvelope::new(id, body)
    }

    async fn dispatch(&self, origin: &CallerOrigin, env: RequestEnvelope, progress: Option<&(dyn Fn(Response) + Send + Sync)>) -> Response {
        let client = match &env.auth {
            Some(a) => self
                .pairing
                .lock()
                .unwrap()
                .authenticate(origin, &a.install_id, &a.token)
                .cloned(),
            None => None,
        };
        if env.body.requires_auth() && client.is_none() {
            return Response::Unauthorized;
        }

        match env.body {
            Request::Hello(h) => {
                if let Err(e) = h.client.validate() {
                    return bad_request(e);
                }
                Response::HelloOk(HelloOk {
                    app_name: "VoltGet".into(),
                    app_version: self.app_version.clone(),
                    protocol: PROTOCOL_VERSION,
                    paired: client.is_some_and(|c| c.install_id == h.client.install_id),
                    features: {
                        let mut f: Vec<String> = FEATURES.iter().map(|f| f.to_string()).collect();
                        // What the popup may offer: combining separate video
                        // and audio needs FFmpeg.
                        if self
                            .core
                            .cached_media_helpers()
                            .is_some_and(|m| m.ffmpeg.status == voltget_app_api::HelperStatus::Ready)
                        {
                            f.push("ffmpeg".into());
                        }
                        f
                    },
                })
            }
            Request::PairRequest(p) => {
                if let Err(e) = p.client.validate() {
                    return bad_request(e);
                }
                let result = self.pairing.lock().unwrap().request(origin.clone(), p.client);
                match result {
                    Ok(view) => {
                        let _ = self.events.send(BridgeEvent::PairingRequested(view.clone()));
                        Response::PairPending(PairPending {
                            pairing_id: view.pairing_id,
                            code: view.code,
                            expires_in_secs: view.expires_in_secs,
                        })
                    }
                    Err(PairingError::TooManyPending) => error(ErrorCode::RateLimited, "too many pairing requests are waiting"),
                    Err(e) => error(ErrorCode::Internal, &e.to_string()),
                }
            }
            Request::PairPoll(p) => {
                if validate::uuid("install id", &p.install_id).is_err() || p.pairing_id.len() != 32 {
                    return error(ErrorCode::BadRequest, "invalid pairing poll");
                }
                let outcome = self.pairing.lock().unwrap().poll(origin, &p.install_id, &p.pairing_id);
                match outcome {
                    Ok(PollOutcome::Pending { code, expires_in_secs }) => Response::PairPending(PairPending {
                        pairing_id: p.pairing_id,
                        code,
                        expires_in_secs,
                    }),
                    Ok(PollOutcome::Approved { token }) => {
                        let _ = self.events.send(BridgeEvent::ClientsChanged);
                        Response::Paired(Paired { token })
                    }
                    Ok(PollOutcome::Denied) => Response::PairDenied,
                    Ok(PollOutcome::Expired) => Response::PairExpired,
                    Err(e) => error(ErrorCode::Internal, &e.to_string()),
                }
            }
            Request::Unpair => {
                let install = env.auth.map(|a| a.install_id).unwrap_or_default();
                match self.revoke(&install) {
                    Ok(_) => Response::Unpaired,
                    Err(e) => error(ErrorCode::Internal, &e.to_string()),
                }
            }
            Request::Status => {
                let downloads = self.core.list_downloads().await;
                Response::Status(StatusOk {
                    app_version: self.app_version.clone(),
                    active: downloads.iter().filter(|d| d.state.is_active()).count(),
                    queued: downloads.iter().filter(|d| d.state == DownloadState::Queued).count(),
                })
            }
            Request::Handoff(h) => self.handoff(client.expect("authenticated"), *h).await,
            Request::HandoffStatus(r) => self.handoff_status(client.expect("authenticated"), r).await,
            Request::HandoffRelease(r) => self.handoff_release(client.expect("authenticated"), r).await,
            Request::Add(a) => self.add(client.expect("authenticated"), a).await,
            Request::MediaAnalyze(m) => self.media_analyze(client.expect("authenticated"), *m, progress).await,
            // The connection's own work ([`crate::server`]): there is nothing
            // here to cancel.
            Request::MediaCancel(_) => Response::MediaCancelled,
            Request::MediaDownload(d) => self.media_download(client.expect("authenticated"), d).await,
            Request::ClientState(s) => {
                let install = client.expect("authenticated").install_id;
                match self.pairing.lock().unwrap().set_state(&install, s) {
                    Ok(changed) => {
                        if changed {
                            let _ = self.events.send(BridgeEvent::ClientsChanged);
                        }
                        Response::ClientStateOk
                    }
                    Err(e) => error(ErrorCode::Internal, &e.to_string()),
                }
            }
        }
    }

    async fn handoff(&self, client: PairedClient, h: Handoff) -> Response {
        let reject = |reason: RejectReason, message: String| {
            Response::HandoffRejected(HandoffRejected {
                handoff_id: h.handoff_id.clone(),
                reason,
                message,
            })
        };
        let url = match h.validate() {
            Ok(u) => u,
            Err(e @ ValidationError::BlockedAddress { .. }) => return reject(RejectReason::BlockedAddress, e.to_string()),
            Err(e) => return reject(RejectReason::InvalidRequest, e.to_string()),
        };
        if h.private && !self.policy().allow_private {
            return reject(
                RejectReason::PrivateNotAllowed,
                "VoltGet is set not to accept downloads from private windows".into(),
            );
        }
        // From the paired record, not from this message.
        if !self.policy().accepts(client.browser) {
            return reject(
                RejectReason::BrowserNotAccepted,
                format!("VoltGet is set not to take downloads from {}", client.browser.display_name()),
            );
        }
        // Partitioned cookies only within the page the download came from
        // (ENG-040).
        let page = h.referrer.as_deref().and_then(|r| r.parse::<http::Uri>().ok());
        let cookie = match validate::cookie_header_within(&url, &h.cookies, page.as_ref()) {
            Ok(c) => c,
            Err(e) => return reject(RejectReason::InvalidRequest, e.to_string()),
        };
        // Only a GET is ever repeated: a download a form's POST produced is
        // the browser's to finish.
        if h.observed.as_ref().is_some_and(|o| !o.repeatable()) {
            return reject(
                RejectReason::NotRepeatable,
                "this download was started by a form; it stays in the browser".into(),
            );
        }

        // Refresh Download Address waits for a link from this site (ENG-045):
        // this is that download's new link, not a new download. The browser's
        // own copy is cancelled as for any accepted handoff. Never a private
        // window's: its cookie would outlive the window in the download.
        if !h.private && self.refresh_wanted(&url.to_string(), h.referrer.as_deref()) {
            let link = ReviewLink {
                url: url.to_string(),
                referrer: h.referrer.clone(),
                cookie: cookie.clone(),
                user_agent: h.user_agent.clone(),
                file_name: h.file_name.clone(),
                browser: Some(client.browser.display_name().to_string()),
                private: false,
            };
            if let Some(id) = self.take_refresh(link) {
                let mut taken = self.refresh_handoffs.lock().unwrap();
                if taken.len() >= MAX_REFRESH_HANDOFFS {
                    taken.clear();
                }
                taken.insert(handoff_key(&client, &h.handoff_id), id);
                return Response::HandoffAccepted(HandoffAccepted { handoff_id: h.handoff_id.clone(), download_id: id, duplicate: true });
            }
        }

        // What the browser saw succeed, for the engine to verify and use if
        // the address turns out to lead to a page: memory only, with the
        // download it came with.
        let evidence = match h.observed.as_ref().map(|o| evidence_from(&url, &h, o)).transpose() {
            Ok(e) => e.flatten(),
            Err(e) => return reject(RejectReason::InvalidRequest, e.to_string()),
        };

        let hold = self.insecure_hold_for(&url);
        let req = CreateDownloadRequest {
            file_name: h.file_name.clone(),
            // What the browser knows about the file, for rules and
            // categories only; the download itself asks the origin.
            mime_hint: h.mime.clone(),
            size_hint: h.total_bytes,
            cookie,
            referer: h.referrer.clone(),
            user_agent: h.user_agent.clone(),
            start_immediately: hold.is_none(),
            hold,
            source: Some(DownloadSource {
                kind: DownloadSourceKind::BrowserHandoff,
                // From the paired record, not from this message.
                browser: Some(client.browser.display_name().to_string()),
                private: h.private,
            }),
            idempotency_key: Some(handoff_key(&client, &h.handoff_id)),
            browser_evidence: voltget_app_api::BrowserEvidenceSlot(evidence),
            ..CreateDownloadRequest::new(url.to_string(), "")
        };

        match self.core.create_download_keyed(req).await {
            Ok((id, duplicate)) => {
                if hold.is_some() && !duplicate {
                    self.announce_held(id, &url, &client, h.private, h.file_name.as_deref());
                } else if !duplicate {
                    let _ = self.events.send(BridgeEvent::DownloadStarted { download_id: id.0 });
                }
                Response::HandoffAccepted(HandoffAccepted {
                    handoff_id: h.handoff_id.clone(),
                    download_id: id.0,
                    duplicate,
                })
            }
            Err(CoreApiError::Store(e)) => {
                tracing::error!(error = %e, "a browser handoff could not be persisted; leaving it with the browser");
                reject(RejectReason::StoreFailure, "VoltGet could not save the download".into())
            }
            Err(CoreApiError::InvalidRequest(m)) => reject(RejectReason::InvalidRequest, m),
            Err(e) => reject(RejectReason::Internal, e.to_string()),
        }
    }

    async fn handoff_status(&self, client: PairedClient, r: HandoffRef) -> Response {
        if validate::uuid("handoff id", &r.handoff_id).is_err() {
            return error(ErrorCode::BadRequest, "invalid handoff id");
        }
        let key = handoff_key(&client, &r.handoff_id);
        // A handoff taken as a download's refreshed link (ENG-045) was taken.
        if let Some(id) = self.refresh_handoffs.lock().unwrap().get(&key).copied() {
            return Response::HandoffState(HandoffStateOk { handoff_id: r.handoff_id, download_id: Some(id) });
        }
        let found = self.core.find_by_idempotency_key(&key).await;
        Response::HandoffState(HandoffStateOk {
            handoff_id: r.handoff_id,
            download_id: found.map(|s| s.id.0),
        })
    }

    /// The browser finished the file itself before its copy could be
    /// cancelled. Keep the browser's copy and drop VoltGet's, unless VoltGet's
    /// already completed too — then there is nothing to undo.
    async fn handoff_release(&self, client: PairedClient, r: HandoffRef) -> Response {
        if validate::uuid("handoff id", &r.handoff_id).is_err() {
            return error(ErrorCode::BadRequest, "invalid handoff id");
        }
        let key = handoff_key(&client, &r.handoff_id);
        let found = self.core.find_by_idempotency_key(&key).await;
        let released = match found {
            Some(s) if s.state != DownloadState::Completed => {
                let removed = self.core.remove(s.id, true).await.is_ok();
                // Round 97 (B4): a held plain-HTTP download's prompt goes too.
                if removed && s.hold == Some(DownloadHold::InsecureConnection) {
                    let _ = self.events.send(BridgeEvent::InsecureDownloadResolved { download_id: s.id.0 });
                }
                removed
            }
            _ => false,
        };
        Response::HandoffReleased(HandoffReleased {
            handoff_id: r.handoff_id,
            released,
        })
    }

    async fn add(&self, client: PairedClient, a: Add) -> Response {
        if let Err(e) = a.validate() {
            return bad_request(e);
        }
        if a.private && !self.policy().allow_private {
            return error(ErrorCode::Forbidden, "VoltGet is set not to accept downloads from private windows");
        }
        if !self.policy().accepts(client.browser) {
            return error(ErrorCode::Forbidden, "VoltGet is set not to take downloads from this browser");
        }
        let mut results = Vec::with_capacity(a.items.len());
        let mut review = Vec::new();
        for (index, item) in a.items.iter().enumerate() {
            let result: Result<Option<u64>, String> = match item.validate() {
                Err(e) => Err(e.to_string()),
                // A video site's page is analysed (media_analyze), never added
                // blindly as a page.
                Ok(_) if item.kind == AddKind::MediaPage => {
                    Err("a video site's page is read through the VoltGet video tab, not added as a link".to_string())
                }
                Ok(url) => match validate::cookie_header_for(&url, &item.cookies) {
                    Err(e) => Err(e.to_string()),
                    // One link while Refresh Download Address waits for one
                    // from its site (ENG-045): that download's new link.
                    Ok(cookie) if a.items.len() == 1 && !a.private && self.refresh_wanted(&url.to_string(), item.referrer.as_deref()) => {
                        let link = ReviewLink {
                            url: url.to_string(),
                            referrer: item.referrer.clone(),
                            cookie,
                            user_agent: item.user_agent.clone(),
                            file_name: item.file_name.clone(),
                            browser: Some(client.browser.display_name().to_string()),
                            private: false,
                        };
                        self.take_refresh(link).map(Some).ok_or_else(|| "the refresh was no longer waiting".to_string())
                    }
                    // From the browser's menu: the user confirms in VoltGet's
                    // Add Download window, which creates it (or not).
                    Ok(cookie) if a.review => {
                        review.push(ReviewLink {
                            url: url.to_string(),
                            referrer: item.referrer.clone(),
                            cookie,
                            user_agent: item.user_agent.clone(),
                            file_name: item.file_name.clone(),
                            browser: Some(client.browser.display_name().to_string()),
                            private: a.private,
                        });
                        Ok(None)
                    }
                    Ok(cookie) => {
                        let hold = self.insecure_hold_for(&url);
                        let req = CreateDownloadRequest {
                            file_name: item.file_name.clone(),
                            cookie,
                            referer: item.referrer.clone(),
                            user_agent: item.user_agent.clone(),
                            start_immediately: a.start && hold.is_none(),
                            hold,
                            media: (item.kind == AddKind::Stream).then(|| {
                                let mut m = MediaRequest::new(MediaKind::Stream, media_quality(item.quality));
                                // The file the source delivers: a change of
                                // container is only ever asked for by name.
                                m.container = voltget_app_api::MediaContainer::Original;
                                m
                            }),
                            source: Some(DownloadSource {
                                kind: DownloadSourceKind::BrowserAdd,
                                browser: Some(client.browser.display_name().to_string()),
                                private: a.private,
                            }),
                            ..CreateDownloadRequest::new(url.to_string(), "")
                        };
                        let created = self.core.create_download(req).await;
                        if let (Ok(id), Some(_)) = (&created, hold) {
                            self.announce_held(*id, &url, &client, a.private, item.file_name.as_deref());
                        } else if let (Ok(id), true) = (&created, a.start && a.items.len() == 1) {
                            let _ = self.events.send(BridgeEvent::DownloadStarted { download_id: id.0 });
                        }
                        created.map(|id| Some(id.0)).map_err(|e| e.to_string())
                    }
                },
            };
            results.push(match result {
                Ok(id) => AddResult {
                    index,
                    download_id: id,
                    error: None,
                },
                Err(e) => AddResult {
                    index,
                    download_id: None,
                    error: Some(e),
                },
            });
        }
        if !review.is_empty() {
            let _ = self.events.send(BridgeEvent::ReviewRequested(review));
        }
        Response::Added(Added { results })
    }

    fn hold_for_confirmation(&self, requests: Vec<CreateDownloadRequest>, items: Vec<ConfirmItem>, client: &PairedClient, private: bool) -> ConfirmView {
        let confirm_id = random_id();
        let view = ConfirmView { confirm_id: confirm_id.clone(), items, browser: Some(client.browser.display_name().to_string()), private };
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, p| p.created.elapsed() < CONFIRM_TTL);
        if pending.len() >= MAX_PENDING {
            if let Some(oldest) = pending.iter().min_by_key(|(_, p)| p.created).map(|(k, _)| k.clone()) {
                pending.remove(&oldest);
            }
        }
        pending.insert(confirm_id, PendingDownload { created: Instant::now(), requests, view: view.clone() });
        view
    }

    /// The confirmation waiting under `confirm_id`, for the shell's window.
    pub fn pending_confirmation(&self, confirm_id: &str) -> Option<ConfirmView> {
        let pending = self.pending.lock().unwrap();
        pending.get(confirm_id).filter(|p| p.created.elapsed() < CONFIRM_TTL).map(|p| p.view.clone())
    }

    /// The user started it from the confirmation: create the downloads, in
    /// the folder and under the name the user chose there (one item only).
    pub async fn confirm_pending(&self, confirm_id: &str, destination_dir: Option<String>, file_name: Option<String>, start: bool) -> Result<Vec<u64>, String> {
        let p = self
            .pending
            .lock()
            .unwrap()
            .remove(confirm_id)
            .filter(|p| p.created.elapsed() < CONFIRM_TTL)
            .ok_or_else(|| "this request has expired; send it from the browser again".to_string())?;
        let single = p.requests.len() == 1;
        let mut ids = Vec::new();
        let mut first_error = None;
        for mut req in p.requests {
            if let Some(d) = destination_dir.clone().filter(|d| !d.trim().is_empty()) {
                req.destination_dir = d;
            }
            if single {
                if let Some(n) = file_name.clone().filter(|n| !n.trim().is_empty()) {
                    req.file_name = Some(n);
                }
            }
            req.start_immediately = start && req.hold.is_none();
            match self.core.create_download(req).await {
                Ok(id) => ids.push(id.0),
                Err(e) => {
                    first_error.get_or_insert(e.to_string());
                }
            }
        }
        let _ = self.events.send(BridgeEvent::ConfirmResolved { confirm_id: confirm_id.to_string() });
        if single && start {
            if let Some(id) = ids.first() {
                let _ = self.events.send(BridgeEvent::DownloadStarted { download_id: *id });
            }
        }
        match (ids.is_empty(), first_error) {
            (true, Some(e)) => Err(e),
            _ => Ok(ids),
        }
    }

    /// The user closed the confirmation without starting anything.
    pub fn dismiss_pending(&self, confirm_id: &str) {
        if self.pending.lock().unwrap().remove(confirm_id).is_some() {
            let _ = self.events.send(BridgeEvent::ConfirmResolved { confirm_id: confirm_id.to_string() });
        }
    }

    /// Read a page's media for a paired browser. With `progress`, answers
    /// usable before the last go there.
    async fn media_analyze(&self, client: PairedClient, m: MediaAnalyze, progress: Option<&(dyn Fn(Response) + Send + Sync)>) -> Response {
        if let Err(e) = m.validate() {
            return bad_request(e);
        }
        if m.private && !self.policy().allow_private {
            return error(ErrorCode::Forbidden, "VoltGet is set not to accept downloads from private windows");
        }
        if !self.policy().accepts(client.browser) {
            return error(ErrorCode::Forbidden, "VoltGet is set not to take downloads from this browser");
        }
        let page: http::Uri = match m.page_url.parse() {
            Ok(u) => u,
            Err(_) => return error(ErrorCode::BadRequest, "page url"),
        };
        let page_cookie = validate::cookie_header_for(&page, &m.cookies).ok().flatten();
        let mut candidates = Vec::new();
        for c in &m.candidates {
            let Ok(u) = c.url.parse::<http::Uri>() else { continue };
            candidates.push(voltget_app_api::MediaCandidate {
                url: c.url.clone(),
                kind: match c.kind {
                    CandidateKind::Hls => voltget_app_api::MediaCandidateKind::Hls,
                    CandidateKind::Dash => voltget_app_api::MediaCandidateKind::Dash,
                    CandidateKind::Video => voltget_app_api::MediaCandidateKind::Video,
                    CandidateKind::Audio => voltget_app_api::MediaCandidateKind::Audio,
                },
                mime: c.mime.clone(),
                size: c.size,
                cookie: validate::cookie_header_for(&u, &c.cookies).ok().flatten(),
            });
        }
        let req = voltget_app_api::MediaAnalyzeRequest {
            page_url: m.page_url.clone(),
            // A title only names the file: a long one is cut to what the Core
            // keeps, never a reason to refuse the page.
            page_title: m.page_title.as_ref().map(|t| t.chars().take(voltget_app_api::MAX_MEDIA_TITLE_CHARS).collect()),
            candidates,
            cookie: page_cookie,
            user_agent: m.user_agent.clone(),
            private: m.private,
            browser: Some(client.browser.display_name().to_string()),
            embedder_url: m.embedder_url.clone(),
            owner: Some(client.install_id.clone()),
            target: m.target.clone(),
            fresh: m.fresh,
            duration_ms: m.duration_ms,
            several: m.several,
        };
        let tell = |a: voltget_app_api::MediaAnalysis| {
            if let (Some(p), Ok(v)) = (progress, serde_json::to_value(&a)) {
                p(Response::MediaProgress(MediaAnalysisOk { analysis: v }));
            }
        };
        let wanted = (m.progress && progress.is_some()).then_some(&tell as &(dyn Fn(voltget_app_api::MediaAnalysis) + Send + Sync));
        match self.core.analyze_media_with(req, wanted).await {
            Ok(a) => match serde_json::to_value(&a) {
                Ok(v) => Response::MediaAnalysis(MediaAnalysisOk { analysis: v }),
                Err(e) => error(ErrorCode::Internal, &e.to_string()),
            },
            Err(e) => error(ErrorCode::BadRequest, &e.to_string()),
        }
    }

    async fn media_download(&self, client: PairedClient, d: MediaDownload) -> Response {
        if let Err(e) = d.validate() {
            return bad_request(e);
        }
        if d.private && !self.policy().allow_private {
            return error(ErrorCode::Forbidden, "VoltGet is set not to accept downloads from private windows");
        }
        if !self.policy().accepts(client.browser) {
            return error(ErrorCode::Forbidden, "VoltGet is set not to take downloads from this browser");
        }
        let choice = voltget_app_api::MediaChoice {
            option_id: d.option_id.clone(),
            audio_language: d.audio_language.clone(),
            subtitles: d.subtitles.clone(),
            subtitle_mode: match d.subtitle_mode {
                voltget_browser::protocol::SubtitleMode::Sidecar => voltget_app_api::SubtitleMode::Sidecar,
                voltget_browser::protocol::SubtitleMode::Embed => voltget_app_api::SubtitleMode::Embed,
            },
            container: match d.output {
                None => voltget_app_api::MediaContainer::Auto,
                Some(OutputFormat::Original) => voltget_app_api::MediaContainer::Original,
                Some(OutputFormat::Mp4) => voltget_app_api::MediaContainer::Mp4,
                Some(OutputFormat::Mkv) => voltget_app_api::MediaContainer::Mkv,
            },
            destination_dir: None,
            file_name: None,
            start: true,
        };
        let mut req = match self.core.media_request_of(Some(&client.install_id), &d.analysis_id, &choice) {
            Ok(r) => r,
            Err(e) => return error(ErrorCode::BadRequest, &e.to_string()),
        };
        if !d.confirm {
            // Straight from the page: plain HTTP from a site the user has not
            // trusted waits for them, as every other browser download does.
            let url: Option<http::Uri> = req.url.parse().ok();
            let hold = url.as_ref().and_then(|u| self.insecure_hold_for(u));
            req.start_immediately = hold.is_none();
            req.hold = hold;
            let title = req.media.as_ref().and_then(|m| m.title_hint.clone());
            return match self.core.create_download(req).await {
                Ok(id) if hold.is_some() => {
                    if let Some(u) = &url {
                        self.announce_held(id, u, &client, d.private, title.as_deref());
                    }
                    Response::MediaQueued(MediaQueued { download_id: Some(id.0), confirmation: "held".into() })
                }
                Ok(id) => {
                    let _ = self.events.send(BridgeEvent::DownloadStarted { download_id: id.0 });
                    Response::MediaQueued(MediaQueued { download_id: Some(id.0), confirmation: "started".into() })
                }
                Err(e) => error(ErrorCode::BadRequest, &e.to_string()),
            };
        }
        let summary = self.core.media_choice_summary(&d.analysis_id, &d.option_id);
        let host = req.url.parse::<http::Uri>().ok().and_then(|u| u.host().map(str::to_string)).unwrap_or_default();
        let item = ConfirmItem {
            title: req.media.as_ref().and_then(|m| m.title_hint.clone()),
            file_name: None,
            host,
            choice: summary.as_ref().map(|s| s.label.clone()),
            size_bytes: summary.as_ref().and_then(|s| s.size_bytes),
            size_exact: summary.as_ref().is_some_and(|s| s.size_exact),
            disk_bytes: summary.as_ref().and_then(|s| s.disk_bytes),
            media: true,
        };
        let view = self.hold_for_confirmation(vec![req], vec![item], &client, d.private);
        let _ = self.events.send(BridgeEvent::ConfirmDownload(view));
        Response::MediaQueued(MediaQueued { download_id: None, confirmation: "shown".into() })
    }
}

/// 128 random bits from the OS (the pairing tokens' source), as hex.
fn random_id() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    // Never fails on Windows; a failure leaves a time-based fallback that is
    // still unique within the process, and the id is not a secret.
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        b = t.to_le_bytes();
    }
    hex::encode(b)
}

/// The protocol's quality, in the Core's terms. No choice means the best.
fn media_quality(q: Option<Quality>) -> MediaQuality {
    match q.unwrap_or(Quality::Best) {
        Quality::Best => MediaQuality::Best,
        Quality::P2160 => MediaQuality::P2160,
        Quality::P1440 => MediaQuality::P1440,
        Quality::P1080 => MediaQuality::P1080,
        Quality::P720 => MediaQuality::P720,
        Quality::P480 => MediaQuality::P480,
        Quality::P360 => MediaQuality::P360,
        Quality::Audio => MediaQuality::Audio,
        Quality::Mp3 => MediaQuality::Mp3,
    }
}

/// What the browser saw succeed, as the engine's evidence: the URL the bytes
/// came from (a GET: anything else was refused before this), the address the
/// browser first asked, the page that asked, the cookie for that URL's own
/// origin and what came back. Cookies that do not belong to that origin
/// refuse the handoff, as the handoff's own do; evidence the engine will not
/// take is simply left out.
fn evidence_from(asked: &http::Uri, h: &Handoff, o: &Observed) -> Result<Option<voltget_app_api::BrowserEvidence>, ValidationError> {
    use voltget_app_api::{BrowserEvidence, EvidenceMethod, EvidenceRelation as Relation};
    let final_uri = o.validate()?;
    let cookie = validate::cookie_header_for(&final_uri, &o.cookies)?;
    let relation = match o.relation {
        ObservedRelation::Download => Relation::Download,
        ObservedRelation::Navigation => Relation::Navigation,
        ObservedRelation::Subresource => Relation::Subresource,
        ObservedRelation::Manifest => Relation::Manifest,
    };
    let built = BrowserEvidence::observed(&o.final_url, EvidenceMethod::Get, relation)
        .map(|e| e.started_from(Some(&asked.to_string())).referrer(h.referrer.as_deref()))
        .and_then(|e| e.cookie(cookie.as_deref()))
        .map(|e| e.response(o.mime.as_deref(), o.total_bytes));
    Ok(built.ok())
}

/// Handoffs belong to the paired browser profile that made them: another
/// profile, even one that learnt the id, can neither see nor release them.
fn handoff_key(client: &PairedClient, handoff_id: &str) -> String {
    format!("{HANDOFF_KEY_PREFIX}{}:{handoff_id}", client.install_id)
}

fn error(code: ErrorCode, message: &str) -> Response {
    Response::Error(ProtocolError {
        code,
        message: message.to_string(),
    })
}

fn bad_request(e: ValidationError) -> Response {
    error(ErrorCode::BadRequest, &e.to_string())
}
