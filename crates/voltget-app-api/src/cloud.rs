// SPDX-License-Identifier: AGPL-3.0-only
//! Cloud Export in the Core: where a finished download can be sent, the
//! accounts that send it, and each export as a stage of its download.
//!
//! An export is never part of the download. It starts from a completed
//! local file, has its own states (`ExportState`), its own slots (at most
//! `CloudSettings::max_concurrent` at once, apart from downloads), its own
//! progress (bytes the provider accepted, never added to the download's
//! speed or progress), and a failed export leaves the local file exactly as
//! it was. Removing the local copy afterwards is done only when the export
//! asked for it, only once the provider's record of the file was compared
//! with the local one, and only if the local file is still that file.
//!
//! Secrets (OAuth tokens, S3 keys, bot tokens) are sealed with the OS secret
//! store and kept in their own file in the state folder
//! (`cloud-secrets.json`), never in settings, a job record, an event, the
//! local API or a log. An interrupted upload's session URL is kept sealed in
//! its export's record (`ExportJob::sealed_session`), so the upload can resume
//! after a restart; it is never shown. A backup made without credentials
//! drops each export's sealed session (O-CLD-D9).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use voltget_cloud::oauth::{self, DevicePoll, DeviceSignIn};
use voltget_cloud::upload::Phase;
use voltget_cloud::{CloudError, CloudRequest, CloudResponse, CloudTransport, Conflict, Credentials, Export, LocalIdentity, ProviderKind, RemoteFile, Target, TransportError, UploadSession};

use crate::{secret, unix_now, ApiResult, CoreApiError, CoreState, DownloadId, DownloadState};

/// What a shell needs to name providers, places and app registrations.
pub use voltget_cloud::mediafire::MediaFireApp;
pub use voltget_cloud::{Conflict as CloudConflict, OAuthClient, ProviderKind as CloudProvider, Target as CloudTarget};

// ── what the user configures (no secrets) ───────────────────────────────

/// A place exports can go: a provider, where in it, and whose account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDestination {
    pub id: u32,
    /// The user's name for it ("Work Drive", "Backups bucket").
    pub label: String,
    pub target: Target,
    #[serde(default)]
    pub conflict: Conflict,
    /// Who it is signed in as, as the provider names the account (an email,
    /// a bot's @name, an access key id's first characters). Never a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Something the user must do before it can be used again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<CloudAttention>,
    /// When the provider last accepted this destination's account in a
    /// connection test or an export (Unix seconds). History, not a claim:
    /// whether it is connected now is `CloudConnection`'s to say, from a
    /// check made since VoltGet started. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_unix: Option<u64>,
}

impl CloudDestination {
    pub fn provider(&self) -> ProviderKind {
        self.target.provider()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudAttention {
    /// The provider refused the credentials: connect again.
    SignInAgain,
    /// The account's storage is full.
    StorageFull,
}

/// Cloud Export settings. Additive to contract 3.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSettings {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<CloudDestination>,
    /// Exports at once. `None`: 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u8>,
    /// Upload speed limit for exports, bytes a second, shared by all of
    /// them. `None`: unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_limit_bps: Option<u64>,
}

impl CloudSettings {
    pub fn concurrency(&self) -> usize {
        usize::from(self.max_concurrent.unwrap_or(2).clamp(1, 4))
    }
}

/// The OAuth app registrations this build carries, per provider. Supplied
/// by the shell (build-time configuration); a provider without one cannot
/// be connected and says so.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloudApps {
    pub google: Option<OAuthClient>,
    pub microsoft: Option<OAuthClient>,
    pub dropbox: Option<OAuthClient>,
    /// Box: the app's client id and the build's token service, which holds
    /// its client secret (Box's code exchange and refresh need one, and a
    /// program handed to the public cannot keep one).
    pub box_com: Option<TokenServiceApp>,
    /// pCloud, as Box: its code exchange needs the app's secret.
    pub pcloud: Option<TokenServiceApp>,
    /// MediaFire: the app this build registered with MediaFire.
    pub mediafire: Option<voltget_cloud::mediafire::MediaFireApp>,
}

/// An OAuth app whose secret stays with a token service the build names
/// (`https://…`): it adds the secret to the code exchange and to every
/// refresh. Box's browser comes back to `{service}/box/callback`, a page
/// that shows the code to paste into VoltGet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenServiceApp {
    pub client: OAuthClient,
    pub service: String,
}

impl CloudApps {
    fn for_provider(&self, p: ProviderKind) -> Option<&OAuthClient> {
        match p {
            ProviderKind::GoogleDrive => self.google.as_ref(),
            ProviderKind::OneDrive => self.microsoft.as_ref(),
            ProviderKind::Dropbox => self.dropbox.as_ref(),
            ProviderKind::Box => self.box_com.as_ref().map(|a| &a.client),
            ProviderKind::PCloud => self.pcloud.as_ref().map(|a| &a.client),
            _ => None,
        }
    }

    /// Box's page that shows the code (where Box sends the browser back).
    fn box_redirect(&self) -> Option<String> {
        self.box_com.as_ref().map(|a| format!("{}/box/callback", a.service.trim_end_matches('/')))
    }
}

/// How a provider is connected, for the UI to offer the right form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInKind {
    /// A code to enter on the provider's own page (Google, Microsoft).
    Device,
    /// Approve on the provider's page, paste back the code it shows (Dropbox).
    PasteCode,
    /// An access key id and secret (S3).
    Keys,
    /// A bot token (Telegram).
    BotToken,
    /// A server address, then signing in on the server's own page in the
    /// browser (Nextcloud Login Flow v2, two-factor included), or an app
    /// password typed instead. Additive.
    ServerLogin,
    /// A server address, a user name and a password or app password
    /// (generic WebDAV). Additive.
    UserPassword,
    /// The account's email and password, sent once to the provider for a
    /// session and never kept (MediaFire). Additive.
    EmailPassword,
    /// Not available in this build.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudProviderInfo {
    pub provider: ProviderKind,
    pub sign_in: SignInKind,
    /// Why it is unavailable, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// What it is and what VoltGet can promise about it (storage or a chat
    /// delivery, resumable, how a finished export is checked, the largest
    /// file, whether "fail if the name is taken" applies, whether this build
    /// ships it). Additive to contract 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<voltget_cloud::ProviderFacts>,
    /// S3 only: the S3-compatible services VoltGet knows the address
    /// pattern of. Additive to contract 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<voltget_cloud::s3::S3Preset>,
}

/// A new destination, or new settings for one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDestinationInput {
    pub label: String,
    pub target: Target,
    #[serde(default)]
    pub conflict: Conflict,
}

/// A secret for a destination that is not signed in through a browser.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CloudSecretInput {
    S3Keys {
        access_key_id: String,
        secret_access_key: String,
        /// Temporary credentials (STS) carry a session token as well. They
        /// stop working when it expires; the destination then asks for new
        /// keys. Additive to contract 3.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<String>,
    },
    BotToken { token: String },
    /// A WebDAV or Nextcloud account's user name and (app) password.
    /// Additive.
    #[serde(rename = "webdav_password")]
    WebDavPassword { username: String, password: String },
    /// MediaFire's email and password: used once for a session, not kept.
    /// Additive.
    #[serde(rename = "mediafire_password")]
    MediaFirePassword { email: String, password: String },
    /// The credentials a connection test of this same form just verified
    /// (`test_cloud_connection`), so saving does not send the password
    /// again. Additive.
    Tested { handle: u32 },
}

impl std::fmt::Debug for CloudSecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CloudSecretInput(<redacted>)")
    }
}

/// A sign-in under way, as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CloudSignInStart {
    /// Open `verification_uri` and enter `user_code`.
    Device { handle: u32, user_code: String, verification_uri: String, expires_unix: u64 },
    /// Open `authorize_url`, approve, paste the code back.
    PasteCode { handle: u32, authorize_url: String },
    /// Sign in on the server's own page (`login_url`, opened in the
    /// browser); VoltGet learns when it is done. Additive.
    Browser { handle: u32, login_url: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CloudSignInState {
    Waiting,
    Connected { destination: u32 },
    Denied,
    Expired,
    Failed { message: String },
}

/// A sign-in in flight. Its secrets (the device code, the PKCE verifier)
/// stay here, in memory.
pub(crate) struct PendingSignIn {
    input: CloudDestinationInput,
    reconnect: Option<u32>,
    client: OAuthClient,
    device: Option<DeviceSignIn>,
    verifier: Option<String>,
    /// Nextcloud's Login Flow v2 under way.
    login: Option<voltget_cloud::webdav::LoginFlow>,
    /// Box and pCloud: the sign-in's `state`, checked against what is
    /// pasted back.
    oauth_state: Option<String>,
    /// The provider's page the user signs in on.
    page: String,
    state: CloudSignInState,
    /// When it began: a sign-in nobody finished or read is let go
    /// (`sweep_sign_ins`).
    started: Instant,
}

// ── an export, as part of its download's record ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportState {
    Waiting,
    Preparing,
    Authenticating,
    Uploading,
    Verifying,
    /// Failed for now; tried again at `retry_at_unix`.
    Retrying,
    /// Verified at the destination.
    Completed,
    Failed,
    /// The account must be connected again; resumes by itself after.
    AuthRequired,
    QuotaExceeded,
    Cancelled,
}

impl ExportState {
    pub fn is_active(self) -> bool {
        matches!(self, ExportState::Preparing | ExportState::Authenticating | ExportState::Uploading | ExportState::Verifying)
    }

    pub fn is_finished(self) -> bool {
        matches!(self, ExportState::Completed | ExportState::Failed | ExportState::Cancelled | ExportState::QuotaExceeded)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportError {
    /// `voltget_cloud::CloudError::code`.
    pub code: String,
    pub message: String,
}

/// One export of one download, kept in its record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExportJob {
    pub seq: u32,
    pub destination: u32,
    /// The destination's name and provider when the export was made.
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    pub state: ExportState,
    /// Bytes the provider has accepted.
    #[serde(default)]
    pub committed: u64,
    #[serde(default)]
    pub total: u64,
    /// The local file as the export first found it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<LocalIdentity>,
    /// The provider's session to continue, sealed (it can grant access).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExportError>,
    /// Remove the local copy once the export is verified.
    #[serde(default)]
    pub delete_local: bool,
    #[serde(default)]
    pub local_removed: bool,
    /// Asked to remove the local copy, and why it was kept instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_kept: Option<LocalKept>,
    /// Verified and asked to remove the local copy while another export of
    /// the same download still needed it: it goes once every export is done
    /// (`settle_local_copies`, O-CLD-D1).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_deferred: bool,
    /// Started by a rule rather than by hand: it waits for a clean scan.
    #[serde(default)]
    pub by_rule: bool,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_unix: Option<u64>,
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_unix: Option<u64>,
}

/// An export as a row, the details and the API show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSummary {
    pub seq: u32,
    pub destination: u32,
    /// The destination's label at the time it is shown.
    pub label: String,
    pub provider: Option<ProviderKind>,
    pub state: ExportState,
    pub committed: u64,
    pub total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExportError>,
    /// The file's name at the destination, once there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_name: Option<String>,
    /// How the destination's copy was checked against the local file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_by: Option<String>,
    pub delete_local: bool,
    pub local_removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_kept: Option<LocalKept>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_unix: Option<u64>,
}

/// Why a verified export that asked for the local copy to go left it where
/// it is. The local copy goes only when the destination vouched for its
/// contents, not just its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalKept {
    /// The destination confirms the size, not the contents (Telegram; a
    /// Drive file without its SHA-256).
    SizeOnly,
    /// The local file changed after it was sent, or cannot be shown to be the
    /// one the download made.
    Changed,
    /// Removing it failed (in use, or no longer permitted).
    NotRemoved,
    /// An extraction still reads it. It goes once that has ended, if it is
    /// still the file that was exported (MP3 Phase L, IR-2).
    Extracting,
}

/// A destination form's field the Core would refuse, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudFieldIssue {
    pub field: String,
    pub message: String,
}

/// A rule that exports to a destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudRuleUse {
    pub rule: u32,
    pub name: String,
    pub enabled: bool,
    pub destination: u32,
}

/// How an export came to rest, for a notification (`CoreEvent::ExportEnded`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportEnded {
    pub id: DownloadId,
    pub seq: u32,
    pub destination: u32,
    /// The destination's name.
    pub label: String,
    /// `Completed`, `Failed`, `AuthRequired` or `QuotaExceeded`.
    pub state: ExportState,
    /// The file's name at the destination, once there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExportError>,
    /// The local copy was removed after the verified export, as asked.
    pub local_removed: bool,
}

/// An export a download asks for when it is created (a rule's, or the
/// caller's). Additive to contract 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRequest {
    pub destination: u32,
    #[serde(default)]
    pub delete_local: bool,
}

impl ExportJob {
    pub fn summary(&self) -> ExportSummary {
        ExportSummary {
            seq: self.seq,
            destination: self.destination,
            label: self.label.clone(),
            provider: self.provider,
            state: self.state,
            committed: self.committed,
            total: self.total,
            error: self.error.clone(),
            remote_name: self.remote.as_ref().map(|r| r.name.clone()),
            checked_by: self.remote.as_ref().and_then(|r| r.checked_by.clone()),
            delete_local: self.delete_local,
            local_removed: self.local_removed,
            local_kept: self.local_kept,
            retry_at_unix: self.retry_at_unix,
        }
    }

    /// After a restart: an export that was running did not finish, and goes
    /// on from its session.
    pub fn recover(&mut self) {
        if self.state.is_active() {
            self.state = ExportState::Waiting;
        }
    }
}

// ── the secrets file ─────────────────────────────────────────────────────

const SECRETS_FILE: &str = "cloud-secrets.json";

pub(crate) fn secrets_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SECRETS_FILE)
}

/// Every destination's credentials, sealed, by destination id.
pub(crate) fn load_secrets(state_dir: &Path) -> BTreeMap<u32, String> {
    std::fs::read(secrets_path(state_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub(crate) fn save_secrets(state_dir: &Path, secrets: &BTreeMap<u32, String>) -> std::io::Result<()> {
    use std::io::Write;
    let path = secrets_path(state_dir);
    let tmp = path.with_extension("tmp");
    // Synced before the rename, as the job store: a crash right after a save
    // must leave the credentials, not an empty file (MIG-2).
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(secrets).unwrap_or_default())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, &path)
}

fn seal<T: Serialize>(purpose: secret::Purpose, v: &T) -> Option<String> {
    let plain = serde_json::to_vec(v).ok()?;
    secret::seal(purpose, &plain).ok().map(hex::encode)
}

fn unseal<T: serde::de::DeserializeOwned>(purpose: secret::Purpose, sealed: &str) -> Option<T> {
    let bytes = hex::decode(sealed).ok()?;
    serde_json::from_slice(&secret::open(purpose, &bytes).ok()?).ok()
}

/// A destination's credentials, sealed for the secrets file.
pub(crate) fn seal_credentials(c: &Credentials) -> Option<String> {
    seal(secret::Purpose::CloudCredentials, c)
}

pub(crate) fn unseal_credentials(sealed: &str) -> Option<Credentials> {
    unseal(secret::Purpose::CloudCredentials, sealed)
}

// ── the transport: VoltGet's own client ─────────────────────────────────

/// Requests through the Core's client: the user's proxy, the adapters a
/// download may use, rustls, the local-address and downgrade rules. Redirects
/// are not followed (a provider's `308 Resume Incomplete` is an answer).
pub(crate) struct CoreCloudTransport {
    core: Weak<CoreState>,
    /// The address the user typed for this destination (an S3-compatible
    /// endpoint, a self-hosted Bot API server, a WebDAV or Nextcloud
    /// server), if any: the one place on this computer its requests may go.
    typed: Option<String>,
    /// For a server the user names (WebDAV, Nextcloud): whether they said it
    /// is their own, on their own network (O-CLD-NET). `None` for every
    /// other provider.
    private: Option<bool>,
}

/// The place on this computer a destination's requests may reach: the
/// address the user typed for it, and nothing a provider answers with.
fn typed_address(target: Option<&Target>) -> Option<String> {
    target?.typed_server().map(str::to_string)
}

/// Whether `uri` is the address typed for this destination: its host (or a
/// bucket under it) and its port, over https.
fn is_typed(uri: &http::Uri, typed: Option<&str>) -> bool {
    typed.and_then(|t| t.parse::<http::Uri>().ok()).is_some_and(|t| {
        let (Some(want), Some(got)) = (t.host(), uri.host()) else { return false };
        let (want, got) = (want.to_ascii_lowercase(), got.to_ascii_lowercase());
        let host = got == want || got.ends_with(&format!(".{want}"));
        host && t.scheme_str() == Some("https") && t.port_u16().unwrap_or(443) == uri.port_u16().unwrap_or(443)
    })
}

/// Where a request to a server the user names may go (WebDAV, Nextcloud).
/// With their consent that this is their own server on their own network,
/// its typed address may be private, or this computer; without it, neither
/// the typed address nor anything else may resolve into a private network
/// or here (checked on every connection's resolved address, so a public
/// name that re-resolves into the LAN is refused too).
fn reach_user_server(uri: &http::Uri, aims_here: bool, typed: Option<&str>, consent: bool) -> Result<voltget_core::net::context::LocalDestinations, TransportError> {
    use voltget_core::net::context::LocalDestinations;
    if uri.scheme_str() != Some("https") {
        return Err(TransportError::Refused("a server's address must be https".into()));
    }
    if consent && is_typed(uri, typed) {
        return Ok(LocalDestinations::Allow);
    }
    if aims_here {
        return Err(TransportError::Refused(PRIVATE_REFUSED.into()));
    }
    Ok(LocalDestinations::DenyPrivate)
}

/// Said when a server the user named is on their own network or computer
/// and they have not said it is theirs.
pub(crate) const PRIVATE_REFUSED: &str = "this server is on this computer or a private network; if it is your own server, tick \"This is my own server on my network\" for this destination";

/// Where an export's request may go. Only `https`, whoever named the
/// address: a provider's session or `Location` never moves an upload to
/// plain HTTP. This computer only when it is the address the user typed for
/// this destination (the same host, or a bucket under it, and the same
/// port); an address a provider answered with may not reach it.
fn reach(uri: &http::Uri, aims_here: bool, typed: Option<&str>) -> Result<voltget_core::net::context::LocalDestinations, TransportError> {
    use voltget_core::net::context::LocalDestinations;
    if uri.scheme_str() != Some("https") {
        return Err(TransportError::Refused("a provider address must be https".into()));
    }
    if !aims_here {
        return Ok(LocalDestinations::Deny);
    }
    let typed_here = is_typed(uri, typed);
    if typed_here {
        Ok(LocalDestinations::Allow)
    } else {
        Err(TransportError::Refused("points at this computer; only an address typed for this destination may".into()))
    }
}

/// The most of an answer read: providers answer uploads with small JSON.
const MAX_ANSWER: u64 = 4 * 1024 * 1024;
/// The most a request may ask to read (`CloudRequest::answer_limit`: a
/// folder listing of the File Explorer).
const MAX_ANSWER_ASKED: u64 = 64 * 1024 * 1024;

impl CloudTransport for CoreCloudTransport {
    fn send<'a>(&'a self, request: CloudRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CloudResponse, TransportError>> + Send + 'a>> {
        Box::pin(async move {
            let core = self.core.upgrade().ok_or(TransportError::Cancelled)?;
            let uri: http::Uri = request.url.parse().map_err(|_| TransportError::Refused("bad provider address".into()))?;
            let proxy = core.engine_proxy(&request.url).await.map_err(|e| TransportError::Refused(e.to_string()))?;
            let proxied = proxy.is_some();
            let adapters = core.select_interfaces(&crate::dto::DownloadPolicy::default(), false).await.adapters;
            // A lane is an adapter the policy allows now; the rules below are
            // the same whichever it is.
            let iface = match request.lane {
                Some(lane) => adapters.iter().find(|a| a.id.if_index == lane).cloned().ok_or(TransportError::LaneGone)?,
                None => adapters.first().cloned().ok_or_else(|| TransportError::Refused("no usable network adapter is available".into()))?,
            };
            let tls = voltget_core::net::tls::client_config().map_err(|e| TransportError::Refused(e.to_string()))?;
            let opts = voltget_core::net::client::ClientConfigOpts { proxy, ..Default::default() };
            let client = voltget_core::net::InterfaceClient::new(iface, tls, opts, Arc::new(std::sync::atomic::AtomicU64::new(0)));
            let mut ctx = voltget_core::net::context::RequestContext::for_url(&request.url).map_err(|_| TransportError::Refused("bad provider address".into()))?;
            ctx.insecure_redirects = voltget_core::net::context::InsecureRedirects::Refuse;
            let here = crate::aims_at_this_computer(&request.url, proxied).await;
            ctx.local_destinations = match self.private {
                Some(consent) => reach_user_server(&uri, here, self.typed.as_deref(), consent)?,
                None => reach(&uri, here, self.typed.as_deref())?,
            };
            let method = match request.method {
                voltget_cloud::Method::Get => http::Method::GET,
                voltget_cloud::Method::Head => http::Method::HEAD,
                voltget_cloud::Method::Post => http::Method::POST,
                voltget_cloud::Method::Put => http::Method::PUT,
                voltget_cloud::Method::Patch => http::Method::PATCH,
                voltget_cloud::Method::Delete => http::Method::DELETE,
                voltget_cloud::Method::Options => http::Method::OPTIONS,
                // WebDAV's own methods (RFC 4918).
                m => http::Method::from_bytes(m.as_str().as_bytes()).map_err(|_| TransportError::Refused("a method VoltGet cannot send".into()))?,
            };
            let mut builder = ctx.request_builder_for(method.clone(), &uri).map_err(|e| TransportError::Refused(e.to_string()))?;
            for (k, v) in &request.headers {
                builder = builder.header(k.as_str(), v.as_str());
            }
            if request.body_len() > 0 || matches!(method, http::Method::PUT | http::Method::POST) || method.as_str() == "MKCOL" {
                builder = builder.header(http::header::CONTENT_LENGTH, request.body_len());
            }
            let work = async {
                let sent = match &request.file {
                    // Read from the file as it goes out, opened afresh for
                    // this request.
                    // A form's framing around the file (Box, pCloud): read as
                    // one body, the file still read as it goes out.
                    Some(part) if !part.prefix.is_empty() || !part.suffix.is_empty() => {
                        use tokio::io::{AsyncReadExt, AsyncSeekExt};
                        let mut file = tokio::fs::File::open(&part.path).await.map_err(|_| TransportError::Refused("the part of the file to send could not be read".into()))?;
                        let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
                        if part.offset.checked_add(part.len).is_none_or(|end| end > size) {
                            return Err(TransportError::Refused("the part asked for runs past the end of the file".into()));
                        }
                        file.seek(std::io::SeekFrom::Start(part.offset)).await.map_err(|_| TransportError::Refused("the part of the file to send could not be read".into()))?;
                        let reader = std::io::Cursor::new(part.prefix.clone()).chain(file.take(part.len)).chain(std::io::Cursor::new(part.suffix.clone()));
                        let body = voltget_core::net::UploadBody::new(reader, part.body_len());
                        let req = builder.body(body).map_err(|e| TransportError::Refused(e.to_string()))?;
                        client.send_upload(req).await
                    }
                    Some(part) => {
                        let mut body = voltget_core::net::UploadBody::from_file(&part.path, part.offset, part.len)
                            .await
                            .map_err(|_| TransportError::Refused("the part of the file to send could not be read".into()))?;
                        if let Some(abort) = &request.abort {
                            body = body.cancel_with(abort.clone());
                        }
                        // What the body hands to the connection, copied out
                        // for the caller's live progress while it goes.
                        let mirror = request.sent.clone().map(|out| {
                            let live = body.sent();
                            tokio::spawn(async move {
                                loop {
                                    out.store(live.load(Ordering::Relaxed), Ordering::Relaxed);
                                    if Arc::strong_count(&live) == 1 {
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                }
                            })
                        });
                        let req = builder.body(body).map_err(|e| TransportError::Refused(e.to_string()))?;
                        let sent = client.send_upload(req).await;
                        if let Some(m) = mirror {
                            m.abort();
                        }
                        sent
                    }
                    None => {
                        let req = builder.body(http_body_util::Full::new(request.body.clone())).map_err(|e| TransportError::Refused(e.to_string()))?;
                        client.send(req).await
                    }
                };
                let private = self.private.is_some();
                let sent = sent.map_err(|e| match e {
                    voltget_core::Error::Timeout(_) | voltget_core::Error::Stalled(_) => TransportError::Timeout,
                    // A certificate refused is never passed over or retried.
                    voltget_core::Error::Certificate(m) => TransportError::Untrusted(voltget_core::redact::urls(&m)),
                    // A server the user named that resolved into their own
                    // network without their say-so: told, not retried.
                    voltget_core::Error::BlockedDestination(_) if private => TransportError::Refused(PRIVATE_REFUSED.into()),
                    e => TransportError::Network(voltget_core::redact::urls(&e.to_string())),
                })?;
                let response = sent.response;
                let status = response.status().as_u16();
                let mut headers = BTreeMap::new();
                for (name, value) in response.headers() {
                    if let Ok(text) = value.to_str() {
                        headers.entry(name.as_str().to_ascii_lowercase()).or_insert_with(|| text.to_string());
                    }
                }
                use http_body_util::BodyExt;
                let limit = request.answer_limit.map_or(MAX_ANSWER, |l| l.min(MAX_ANSWER_ASKED));
                let body = if method == http::Method::HEAD {
                    bytes::Bytes::new()
                } else {
                    match http_body_util::Limited::new(response.into_body(), limit as usize).collect().await {
                        Ok(b) => b.to_bytes(),
                        Err(e) if e.downcast_ref::<http_body_util::LengthLimitError>().is_some() => return Err(TransportError::AnswerTooLarge),
                        Err(_) => return Err(TransportError::Network("the provider's answer could not be read".into())),
                    }
                };
                if let Some(sent) = &request.sent {
                    sent.store(0, Ordering::Relaxed);
                }
                Ok(CloudResponse { status, headers, body })
            };
            // A set abort flag ends the request at once (the File Explorer's
            // cancel), its body included.
            let aborted = async {
                match &request.abort {
                    Some(flag) => loop {
                        if flag.load(Ordering::Relaxed) {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    },
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                r = tokio::time::timeout(request.timeout, work) => match r {
                    Ok(r) => r,
                    Err(_) => Err(TransportError::Timeout),
                },
                () = aborted => Err(TransportError::Cancelled),
            }
        })
    }

    /// The adapters the policy allows now, by interface index.
    fn lanes<'a>(&'a self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<voltget_cloud::Lane>> + Send + 'a>> {
        Box::pin(async move {
            let Some(core) = self.core.upgrade() else { return Vec::new() };
            let mut lanes: Vec<_> = core.select_interfaces(&crate::dto::DownloadPolicy::default(), false).await.adapters.iter().map(|a| a.id.if_index).collect();
            lanes.sort_unstable();
            lanes.dedup();
            lanes
        })
    }
}

// ── live progress of a running export ────────────────────────────────────

#[derive(Default)]
struct Live {
    phase: Option<Phase>,
    committed: Option<(u64, UploadSession)>,
    credentials: Option<Credentials>,
}

struct Reporter {
    live: std::sync::Mutex<Live>,
}

impl voltget_cloud::Progress for Reporter {
    fn phase(&self, phase: Phase) {
        self.live.lock().unwrap().phase = Some(phase);
    }
    fn committed(&self, bytes: u64, session: &UploadSession) {
        self.live.lock().unwrap().committed = Some((bytes, session.clone()));
    }
    fn credentials(&self, creds: &Credentials) {
        self.live.lock().unwrap().credentials = Some(creds.clone());
    }
}

/// How long to wait before trying an export again, by how many times it has
/// failed: 30 s, 1, 2, 5 and 10 minutes, then it fails for good.
const RETRY_WAITS: [u64; 5] = [30, 60, 120, 300, 600];

/// A number for a new destination that nothing names yet. Rules and downloads keep the number of a destination
/// that was removed; given to the next account, "export here, then delete the local file" would go there unasked.
fn unnamed_destination(inner: &crate::Inner) -> u32 {
    let mut named: std::collections::BTreeSet<u32> = inner.settings.cloud.destinations.iter().map(|d| d.id).collect();
    for a in inner.rules.rules().iter().flat_map(|r| &r.actions) {
        if let crate::rules::Action::ExportTo { destination, .. } = a {
            named.insert(*destination);
        }
    }
    for j in inner.jobs.values() {
        named.extend(j.exports.iter().map(|e| e.destination));
        named.extend(j.request.exports.iter().map(|e| e.destination));
    }
    let last = inner.settings.cloud.destinations.iter().map(|d| d.id).max().unwrap_or(0);
    (last.saturating_add(1)..=u32::MAX).chain(1..=last).find(|n| !named.contains(n)).unwrap_or(u32::MAX)
}

impl CoreState {
    /// The transport for one destination's requests (`None`: an OAuth
    /// sign-in, which only talks to the provider's own servers).
    pub(crate) fn cloud_transport(&self, target: Option<&Target>) -> Arc<dyn CloudTransport> {
        match &self.config.cloud_transport {
            Some(t) => t.clone(),
            None => Arc::new(CoreCloudTransport {
                core: self.me.clone(),
                typed: typed_address(target),
                private: target.filter(|t| t.provider().user_server()).map(Target::private_network),
            }),
        }
    }

    pub(crate) fn cloud_endpoints(&self) -> voltget_cloud::Endpoints {
        let mut e = self.config.cloud_endpoints.clone().unwrap_or_default();
        // The build's token services, where the provider's own sign-in is
        // not a test's fake.
        let apps = &self.config.cloud_apps;
        if e.box_oauth.token.is_empty() {
            if let Some(a) = &apps.box_com {
                e.box_oauth.token = format!("{}/box/token", a.service.trim_end_matches('/'));
            }
        }
        if e.pcloud_oauth.token.is_empty() {
            if let Some(a) = &apps.pcloud {
                e.pcloud_oauth.token = format!("{}/pcloud/token", a.service.trim_end_matches('/'));
            }
        }
        e
    }

    /// Every provider and how it is connected in this build.
    pub fn cloud_providers(&self) -> Vec<CloudProviderInfo> {
        let apps = &self.config.cloud_apps;
        let e = self.cloud_endpoints();
        let unregistered = || (SignInKind::Unavailable, Some("this build carries no app registration for this provider".to_string()));
        ProviderKind::ALL
            .into_iter()
            .map(|p| {
                let (sign_in, note) = match p {
                    ProviderKind::GoogleDrive | ProviderKind::OneDrive if apps.for_provider(p).is_some() => (SignInKind::Device, None),
                    ProviderKind::Dropbox if apps.for_provider(p).is_some() => (SignInKind::PasteCode, None),
                    // Box and pCloud need their token service as well.
                    ProviderKind::Box if apps.for_provider(p).is_some() && !e.box_oauth.token.is_empty() && apps.box_redirect().is_some() => (SignInKind::PasteCode, None),
                    ProviderKind::PCloud if apps.for_provider(p).is_some() && !e.pcloud_oauth.token.is_empty() => (SignInKind::PasteCode, None),
                    ProviderKind::Box | ProviderKind::PCloud => (SignInKind::Unavailable, Some("this build carries no app registration and token service for this provider".to_string())),
                    ProviderKind::GoogleDrive | ProviderKind::OneDrive | ProviderKind::Dropbox => unregistered(),
                    ProviderKind::MediaFire if apps.mediafire.is_some() => (SignInKind::EmailPassword, None),
                    ProviderKind::MediaFire => unregistered(),
                    ProviderKind::S3 => (SignInKind::Keys, None),
                    ProviderKind::Telegram => (SignInKind::BotToken, None),
                    ProviderKind::Nextcloud => (SignInKind::ServerLogin, None),
                    ProviderKind::WebDav => (SignInKind::UserPassword, None),
                    ProviderKind::Mega => (SignInKind::Unavailable, Some("not available in this build".to_string())),
                };
                let presets = if p == ProviderKind::S3 { voltget_cloud::s3::presets() } else { Vec::new() };
                CloudProviderInfo { provider: p, sign_in, note, facts: Some(p.facts()), presets }
            })
            .collect()
    }

    pub async fn cloud_destinations(&self) -> Vec<CloudDestination> {
        self.inner.lock().await.settings.cloud.destinations.clone()
    }

    /// What a destination form holds that the Core would refuse, and in
    /// which field (`label`, `conflict`, or the target's `bucket`,
    /// `endpoint`, `chat_id`…), without saving anything or asking the
    /// provider. `None`: nothing (GUI-105).
    pub fn check_cloud_destination(&self, input: &CloudDestinationInput) -> Option<CloudFieldIssue> {
        let input = &Self::new_input(input.clone());
        let issue = |field: &str, message: String| Some(CloudFieldIssue { field: field.to_string(), message });
        let label = input.label.trim();
        if label.is_empty() || label.chars().count() > 60 {
            return issue("label", "a destination's name is 1 to 60 characters".into());
        }
        if let Err(i) = input.target.check() {
            return issue(i.field, i.message);
        }
        match Self::validated(input.clone()) {
            Ok(_) => None,
            Err(e) => issue(if input.conflict == Conflict::Fail { "conflict" } else { "provider" }, e.to_string()),
        }
    }

    pub(crate) fn validated_input(input: CloudDestinationInput) -> ApiResult<CloudDestinationInput> {
        Self::validated(input)
    }

    /// A form for a destination not yet saved, as it is to be used: a
    /// Nextcloud address copied from the browser (`…/index.php/apps/files/
    /// ?dir=/`) becomes the server's own address. Never applied to a saved
    /// destination's record, which keeps the address it was saved with.
    pub(crate) fn new_input(mut input: CloudDestinationInput) -> CloudDestinationInput {
        if let Target::Nextcloud { server, .. } = &mut input.target {
            if let Some(base) = voltget_cloud::webdav::nextcloud_server(server) {
                *server = base;
            }
        }
        input
    }

    fn validated(input: CloudDestinationInput) -> ApiResult<CloudDestinationInput> {
        let label = input.label.trim().to_string();
        if label.is_empty() || label.chars().count() > 60 {
            return Err(CoreApiError::InvalidRequest("a destination's name is 1 to 60 characters".into()));
        }
        let target = input.target.validated().map_err(CoreApiError::InvalidRequest)?;
        if target.provider() == ProviderKind::Mega {
            // docs/CLOUD-EXPORT.md: no maintained library; deferred.
            return Err(CoreApiError::InvalidRequest("MEGA is not available in this version of VoltGet".into()));
        }
        if input.conflict == Conflict::Fail && !target.provider().honours_conflict_fail() {
            // A chat keeps every message: "fail if the name is taken" could
            // never fail there, so it is not accepted as a setting.
            return Err(CoreApiError::InvalidRequest("this destination keeps every file it is sent; \"fail if the name is taken\" does not apply to it".into()));
        }
        Ok(CloudDestinationInput { label, target, conflict: input.conflict })
    }

    /// Store a destination with its credentials (sealed), new or replacing
    /// `id`'s. Returns its id.
    async fn save_destination(&self, id: Option<u32>, input: CloudDestinationInput, creds: &Credentials, account: Option<String>) -> ApiResult<u32> {
        let sealed = seal(secret::Purpose::CloudCredentials, creds).ok_or_else(|| CoreApiError::Engine(format!("the credentials could not be sealed with {}", secret::STORE)))?;
        let id = {
            let mut inner = self.inner.lock().await;
            let id = id.unwrap_or_else(|| unnamed_destination(&inner));
            let d = CloudDestination { id, label: input.label, target: input.target, conflict: input.conflict, account, attention: None, verified_unix: None };
            match inner.settings.cloud.destinations.iter_mut().find(|x| x.id == id) {
                Some(x) => *x = d,
                None => inner.settings.cloud.destinations.push(d),
            }
            inner.cloud_secrets.insert(id, sealed);
            save_secrets(&self.config.state_dir, &inner.cloud_secrets).map_err(|e| CoreApiError::Store(e.to_string()))?;
            // New credentials: whatever was known of the old ones is not
            // known of these (Rule B); the caller says what was verified.
            self.connection_reset(id);
            // Exports that waited for this account go on.
            for job in inner.jobs.values_mut() {
                for e in job.exports.iter_mut().filter(|e| e.destination == id && e.state == ExportState::AuthRequired) {
                    e.state = ExportState::Waiting;
                    e.error = None;
                }
            }
            id
        };
        self.persist().await?;
        self.emit(crate::CoreEvent::ConfigurationChanged);
        self.pump_exports_soon();
        Ok(id)
    }

    /// Add (or, with `id`, replace) a destination signed in with a key or a
    /// token. The credentials are checked with the provider first. See
    /// [`Self::connect_cloud_destination`] for the address it was saved at.
    pub async fn add_cloud_destination(&self, id: Option<u32>, input: CloudDestinationInput, secret: CloudSecretInput) -> ApiResult<u32> {
        self.connect_cloud_destination(id, input, secret).await.map(|saved| saved.id)
    }

    /// [`Self::add_cloud_destination`], also naming the address the
    /// destination was saved at when it is not the one typed (Finish without
    /// a test adopted another, as a test would have): the user is told, as
    /// the test's result names it (RC2 issue 08, review).
    pub async fn connect_cloud_destination(&self, id: Option<u32>, input: CloudDestinationInput, secret: CloudSecretInput) -> ApiResult<crate::cloud_status::CloudSaved> {
        let typed = input.target.clone();
        let id = self.save_cloud_destination(id, input, secret).await?;
        let saved = self.inner.lock().await.settings.cloud.destinations.iter().find(|d| d.id == id).map(|d| d.target.clone());
        let endpoint = saved.filter(|t| *t != typed).and_then(|t| t.typed_server().map(str::to_string));
        Ok(crate::cloud_status::CloudSaved { id, endpoint })
    }

    async fn save_cloud_destination(&self, id: Option<u32>, input: CloudDestinationInput, secret: CloudSecretInput) -> ApiResult<u32> {
        // A reconnect keeps the record's address as it was saved.
        let input = if id.is_none() { Self::new_input(input) } else { input };
        let input = Self::validated(input)?;
        // The credentials a test of this same form verified: saved without
        // sending the password again.
        if let CloudSecretInput::Tested { handle } = secret {
            let (tested, report) = self.take_tested(handle, &input).await?;
            let account = report.as_ref().and_then(|r| r.account.clone());
            let saved = self.save_destination(id, input, &tested, account).await?;
            if let Some(r) = report {
                self.connection_verified(saved, &r).await;
            }
            return Ok(saved);
        }
        let creds = self.credentials_from_secret(&input, secret).await?;
        // Finished without a test: a form not yet saved is checked as its
        // test checks it (connect::check_new), so a WebDAV address that leads
        // to the folder meant (same origin, https; or this account's folder
        // on the Nextcloud it belongs to) is saved as that folder. A
        // reconnect, or a form holding a saved destination's place, is
        // checked as it is and never rewritten.
        let fresh = id.is_none() && !self.inner.lock().await.settings.cloud.destinations.iter().any(|d| d.target == input.target);
        let (account, report, adopted) = self.verify_new(&input.target, &creds, fresh).await?;
        let input = match adopted {
            Some(target) => CloudDestinationInput { target: target.validated().map_err(CoreApiError::InvalidRequest)?, ..input },
            None => input,
        };
        let creds = report.as_ref().and_then(|r| r.renewed.clone()).unwrap_or(creds);
        let saved = self.save_destination(id, input, &creds, account).await?;
        if let Some(r) = report {
            self.connection_verified(saved, &r).await;
        }
        Ok(saved)
    }

    /// The credentials a typed secret stands for. MediaFire's email and
    /// password are sent to MediaFire here, once, for a session; they go no
    /// further.
    pub(crate) async fn credentials_from_secret(&self, input: &CloudDestinationInput, secret: CloudSecretInput) -> ApiResult<Credentials> {
        let creds = match (&input.target, secret) {
            (Target::Nextcloud { .. } | Target::WebDav { .. }, CloudSecretInput::WebDavPassword { username, password }) => {
                let username = username.trim().to_string();
                if username.is_empty() || password.is_empty() || username.len() > 256 || password.len() > 1024 || username.chars().any(char::is_control) || password.chars().any(|c| c == '\r' || c == '\n') {
                    return Err(CoreApiError::InvalidRequest("a user name and a password (or app password) are needed".into()));
                }
                Credentials::WebDav { username, password, user_id: None, issued: false }
            }
            (Target::MediaFire { .. }, CloudSecretInput::MediaFirePassword { email, password }) => {
                let app = self.config.cloud_apps.mediafire.clone().ok_or_else(|| CoreApiError::InvalidRequest("this build carries no MediaFire app registration".into()))?;
                let base = self.cloud_endpoints().mediafire;
                voltget_cloud::mediafire::sign_in(self.cloud_transport(Some(&input.target)).as_ref(), &base, &app, &email, &password).await.map_err(|e| match e {
                    e if e.is_transient() => CoreApiError::Engine(voltget_cloud::redact(&e.to_string())),
                    e => CoreApiError::InvalidRequest(voltget_cloud::redact(&e.to_string())),
                })?
            }
            (target, secret) => return self.key_credentials(target, secret),
        };
        Ok(creds)
    }

    fn key_credentials(&self, target: &Target, secret: CloudSecretInput) -> ApiResult<Credentials> {
        let creds = match (target, secret) {
            (Target::S3 { .. }, CloudSecretInput::S3Keys { access_key_id, secret_access_key, session_token }) => {
                let (a, s) = (access_key_id.trim().to_string(), secret_access_key.trim().to_string());
                if a.is_empty() || s.is_empty() || a.len() > 128 || s.len() > 256 {
                    return Err(CoreApiError::InvalidRequest("an access key id and secret are needed".into()));
                }
                // An STS session token is long (hundreds to a few thousand
                // characters) and printable; it goes into a signed header.
                let token = session_token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
                if token.as_ref().is_some_and(|t| t.len() > 8192 || !t.bytes().all(|b| b.is_ascii_graphic())) {
                    return Err(CoreApiError::InvalidRequest("that is not a session token".into()));
                }
                Credentials::S3 { access_key_id: a, secret_access_key: s, session_token: token }
            }
            (Target::Telegram { .. }, CloudSecretInput::BotToken { token }) => {
                let t = token.trim().to_string();
                let ok = t.split_once(':').is_some_and(|(id, rest)| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && rest.len() >= 20 && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
                if !ok {
                    return Err(CoreApiError::InvalidRequest("that is not a bot token (123456:ABC…)".into()));
                }
                Credentials::Telegram { bot_token: t }
            }
            _ => return Err(CoreApiError::InvalidRequest("this provider is connected by signing in, not with a key".into())),
        };
        Ok(creds)
    }

    /// New credentials, checked with the provider before anything is kept:
    /// refused credentials are refused; a provider that cannot be reached
    /// now leaves them kept (said, and checked again later). The account's
    /// name, the test's report when there was one, and (`fresh`: a form not
    /// yet saved) the place tested instead of the one typed, as
    /// [`voltget_cloud::connect::check_new`] found it.
    async fn verify_new(&self, target: &Target, creds: &Credentials, fresh: bool) -> ApiResult<(Option<String>, Option<voltget_cloud::connect::Report>, Option<Target>)> {
        if matches!(target, Target::S3 { .. } | Target::Telegram { .. }) {
            // As before: the keys' and the bot's own checks, with their
            // messages; then the test, for the status.
            let account = self.check_account(target, creds).await?;
            let report = voltget_cloud::connect::check(self.cloud_transport(Some(target)).as_ref(), &self.cloud_endpoints(), target, creds).await.ok();
            return Ok((account.or_else(|| report.as_ref().and_then(|r| r.account.clone())), report, None));
        }
        let t = self.cloud_transport(Some(target));
        let e = self.cloud_endpoints();
        let checked = if fresh {
            voltget_cloud::connect::check_new(t.as_ref(), &e, target, creds).await
        } else {
            voltget_cloud::connect::check(t.as_ref(), &e, target, creds).await.map(|report| voltget_cloud::connect::NewCheck { report, adopted: None })
        };
        match checked {
            Ok(found) => Ok((found.report.account.clone(), Some(found.report), found.adopted)),
            Err(e) if e.is_transient() => {
                tracing::info!(code = e.code(), "the new account could not be checked now; kept");
                Ok((None, None, None))
            }
            Err(CloudError::AuthRequired) => Err(CoreApiError::InvalidRequest(if target.provider().user_server() {
                "the server did not accept the user name and password; if the account uses two-factor authentication, use an app password made in the server's security settings".into()
            } else {
                "the provider did not accept these credentials".into()
            })),
            Err(e) => Err(CoreApiError::InvalidRequest(voltget_cloud::redact(&e.to_string()))),
        }
    }

    /// Ask the provider who the credentials belong to; refuse them if it
    /// refuses them.
    pub(crate) async fn check_account(&self, target: &Target, creds: &Credentials) -> ApiResult<Option<String>> {
        let t = self.cloud_transport(Some(target));
        let e = self.cloud_endpoints();
        let refused = |what: &str| CoreApiError::InvalidRequest(format!("the provider did not accept {what}"));
        match (target, creds) {
            (Target::Telegram { api_base, .. }, Credentials::Telegram { bot_token }) => {
                let base = api_base.clone().unwrap_or(e.telegram).trim_end_matches('/').to_string();
                let r = t.send(CloudRequest::new(voltget_cloud::Method::Get, format!("{base}/bot{bot_token}/getMe"))).await;
                match r {
                    Ok(r) if r.ok() => {
                        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap_or_default();
                        Ok(v.pointer("/result/username").and_then(|u| u.as_str()).map(|u| format!("@{u}")))
                    }
                    Ok(r) if r.status == 401 || r.status == 404 => Err(refused("the bot token")),
                    // Unreachable now: kept, and an export says why if it stays so.
                    _ => Ok(None),
                }
            }
            (Target::S3 { .. }, Credentials::S3 { access_key_id, session_token, .. }) => {
                // Signed GET of a name that is not there: the keys, the
                // bucket, the region and the right to look names up, checked
                // before anything is kept. Unreachable now: kept, as for
                // Telegram, and an export says why if it stays so.
                match voltget_cloud::s3::check_access(t.as_ref(), target, creds).await {
                    Ok(()) => {}
                    Err(CloudError::AuthRequired) => return Err(refused(if session_token.is_some() { "these temporary keys (they may have expired)" } else { "these keys" })),
                    Err(err) if err.is_transient() => tracing::info!(code = err.code(), "the S3 keys could not be checked now; kept"),
                    Err(CloudError::InvalidDestination(why) | CloudError::Permanent(why)) => return Err(CoreApiError::InvalidRequest(voltget_cloud::redact(&why))),
                    Err(err) => return Err(CoreApiError::InvalidRequest(voltget_cloud::redact(&err.to_string()))),
                }
                // The key id's first characters, never the secret.
                Ok(Some(format!("{}…", access_key_id.chars().take(8).collect::<String>())))
            }
            _ => Ok(None),
        }
    }

    /// Start connecting an account through the provider's own sign-in.
    pub async fn begin_cloud_sign_in(&self, input: CloudDestinationInput, reconnect: Option<u32>) -> ApiResult<CloudSignInStart> {
        let input = if reconnect.is_none() { Self::new_input(input) } else { input };
        let input = Self::validated(input)?;
        let provider = input.target.provider();
        let handle = self.next_sign_in.fetch_add(1, Ordering::Relaxed);
        self.sweep_sign_ins().await;
        if let Target::Nextcloud { server, .. } = &input.target {
            // The server's own sign-in page, in the browser: two-factor and
            // single sign-on happen there; VoltGet gets an app password.
            let server = server.clone();
            let flow = voltget_cloud::webdav::login_start(self.cloud_transport(Some(&input.target)).as_ref(), &server).await.map_err(|e| CoreApiError::InvalidRequest(voltget_cloud::redact(&e.to_string())))?;
            let login_url = flow.login.clone();
            let client = OAuthClient { client_id: String::new(), client_secret: None };
            self.cloud_sign_ins.lock().await.insert(handle, PendingSignIn { input, reconnect, client, device: None, verifier: None, login: Some(flow), oauth_state: None, page: login_url.clone(), state: CloudSignInState::Waiting, started: Instant::now() });
            self.poll_login(handle);
            return Ok(CloudSignInStart::Browser { handle, login_url });
        }
        let client = self.config.cloud_apps.for_provider(provider).cloned().ok_or_else(|| CoreApiError::InvalidRequest("this build cannot sign in to that provider".into()))?;
        let e = self.cloud_endpoints();
        let t = self.cloud_transport(None);
        let start = match provider {
            ProviderKind::GoogleDrive | ProviderKind::OneDrive => {
                let ep = if provider == ProviderKind::GoogleDrive { &e.google_oauth } else { &e.microsoft_oauth };
                let d = oauth::device_start(t.as_ref(), ep, &client).await.map_err(|e| CoreApiError::Engine(e.to_string()))?;
                let start = CloudSignInStart::Device { handle, user_code: d.user_code.clone(), verification_uri: d.verification_uri.clone(), expires_unix: d.expires_unix };
                let page = d.verification_uri.clone();
                self.cloud_sign_ins.lock().await.insert(handle, PendingSignIn { input, reconnect, client, device: Some(d), verifier: None, login: None, oauth_state: None, page, state: CloudSignInState::Waiting, started: Instant::now() });
                self.poll_sign_in(handle);
                start
            }
            ProviderKind::Dropbox => {
                let (verifier, challenge) = oauth::pkce();
                let url = oauth::authorize_url(&e.dropbox_oauth, &client, &challenge).map_err(|e| CoreApiError::Engine(e.to_string()))?;
                self.cloud_sign_ins.lock().await.insert(handle, PendingSignIn { input, reconnect, client, device: None, verifier: Some(verifier), login: None, oauth_state: None, page: url.clone(), state: CloudSignInState::Waiting, started: Instant::now() });
                CloudSignInStart::PasteCode { handle, authorize_url: url }
            }
            ProviderKind::Box | ProviderKind::PCloud => {
                if (provider == ProviderKind::Box && e.box_oauth.token.is_empty()) || (provider == ProviderKind::PCloud && e.pcloud_oauth.token.is_empty()) {
                    return Err(CoreApiError::InvalidRequest("this build has no token service for that provider".into()));
                }
                let state = oauth::new_state();
                let (ep, redirect) = if provider == ProviderKind::Box { (&e.box_oauth, self.config.cloud_apps.box_redirect()) } else { (&e.pcloud_oauth, None) };
                let url = oauth::code_url(ep, &client, redirect.as_deref(), &state).map_err(|e| CoreApiError::Engine(e.to_string()))?;
                self.cloud_sign_ins.lock().await.insert(handle, PendingSignIn { input, reconnect, client, device: None, verifier: None, login: None, oauth_state: Some(state), page: url.clone(), state: CloudSignInState::Waiting, started: Instant::now() });
                CloudSignInStart::PasteCode { handle, authorize_url: url }
            }
            _ => return Err(CoreApiError::InvalidRequest("this provider is connected with a key, not a sign-in".into())),
        };
        Ok(start)
    }

    fn poll_sign_in(&self, handle: u32) {
        let me = self.me.clone();
        tokio::spawn(async move {
            let mut interval = 5u64;
            loop {
                let Some(core) = me.upgrade() else { return };
                let (provider, client, device) = {
                    let pending = core.cloud_sign_ins.lock().await;
                    let Some(p) = pending.get(&handle) else { return };
                    if p.state != CloudSignInState::Waiting {
                        return;
                    }
                    let Some(d) = p.device.clone() else { return };
                    interval = interval.max(d.interval_secs);
                    (p.input.target.provider(), p.client.clone(), d)
                };
                drop(core);
                tokio::time::sleep(Duration::from_secs(interval)).await;
                let Some(core) = me.upgrade() else { return };
                let e = core.cloud_endpoints();
                let ep = if provider == ProviderKind::GoogleDrive { e.google_oauth.clone() } else { e.microsoft_oauth.clone() };
                let polled = oauth::device_poll(core.cloud_transport(None).as_ref(), &ep, &client, &device).await;
                let state = match polled {
                    Ok(DevicePoll::Pending) => continue,
                    Ok(DevicePoll::SlowDown) => {
                        interval += 5;
                        continue;
                    }
                    Ok(DevicePoll::Approved(creds)) => core.connected(handle, creds).await,
                    Ok(DevicePoll::Denied) => CloudSignInState::Denied,
                    Ok(DevicePoll::Expired) => CloudSignInState::Expired,
                    Err(err) if err.is_transient() => continue,
                    Err(err) => CloudSignInState::Failed { message: err.to_string() },
                };
                if let Some(p) = core.cloud_sign_ins.lock().await.get_mut(&handle) {
                    p.state = state;
                }
                return;
            }
        });
    }

    /// Poll Nextcloud's Login Flow until the user signed in, it expired (20
    /// minutes), or the sign-in was given up.
    fn poll_login(&self, handle: u32) {
        let me = self.me.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(core) = me.upgrade() else { return };
                let (target, flow) = {
                    let pending = core.cloud_sign_ins.lock().await;
                    let Some(p) = pending.get(&handle) else { return };
                    if p.state != CloudSignInState::Waiting {
                        return;
                    }
                    let Some(flow) = p.login.clone() else { return };
                    (p.input.target.clone(), flow)
                };
                if started.elapsed() > Duration::from_secs(20 * 60) {
                    if let Some(p) = core.cloud_sign_ins.lock().await.get_mut(&handle) {
                        p.state = CloudSignInState::Expired;
                    }
                    return;
                }
                let Target::Nextcloud { server, .. } = &target else { return };
                let polled = voltget_cloud::webdav::login_poll(core.cloud_transport(Some(&target)).as_ref(), server, &flow).await;
                let state = match polled {
                    Ok(voltget_cloud::webdav::LoginPoll::Pending) => continue,
                    Ok(voltget_cloud::webdav::LoginPoll::Done(creds)) => core.connected(handle, creds).await,
                    Err(e) if e.is_transient() => continue,
                    Err(e) => CloudSignInState::Failed { message: voltget_cloud::redact(&e.to_string()) },
                };
                if let Some(p) = core.cloud_sign_ins.lock().await.get_mut(&handle) {
                    p.state = state;
                }
                return;
            }
        });
    }

    /// A sign-in that produced credentials: test them, then save the
    /// destination, connected as far as the test showed.
    async fn connected(&self, handle: u32, creds: Credentials) -> CloudSignInState {
        let Some((input, reconnect)) = self.cloud_sign_ins.lock().await.get(&handle).map(|p| (p.input.clone(), p.reconnect)) else {
            return CloudSignInState::Failed { message: "the sign-in is gone".into() };
        };
        // Whose account it is and whether the place can be used, asked of
        // the provider. A provider that does not answer now leaves the name
        // out and the status unverified; it is asked again later.
        let t = self.cloud_transport(Some(&input.target));
        let report = match voltget_cloud::connect::check(t.as_ref(), &self.cloud_endpoints(), &input.target, &creds).await {
            Ok(r) => Some(r),
            Err(e) if e.is_transient() => {
                tracing::info!(code = e.code(), "a new sign-in could not be checked now; kept");
                None
            }
            Err(e) => return CloudSignInState::Failed { message: voltget_cloud::redact(&e.to_string()) },
        };
        let creds = report.as_ref().and_then(|r| r.renewed.clone()).unwrap_or(creds);
        let account = report.as_ref().and_then(|r| r.account.clone());
        match self.save_destination(reconnect, input, &creds, account).await {
            Ok(id) => {
                if let Some(r) = report {
                    self.connection_verified(id, &r).await;
                }
                CloudSignInState::Connected { destination: id }
            }
            Err(e) => CloudSignInState::Failed { message: e.to_string() },
        }
    }

    /// The provider's page for a sign-in under way, for the shell to open in
    /// the user's browser: only an `https` page the provider named.
    pub async fn cloud_sign_in_page(&self, handle: u32) -> Option<String> {
        self.cloud_sign_ins.lock().await.get(&handle).map(|p| p.page.clone()).filter(|p| voltget_cloud::webdav::openable_page(p))
    }

    /// Where a sign-in has got to.
    pub async fn cloud_sign_in_state(&self, handle: u32) -> Option<CloudSignInState> {
        self.cloud_sign_ins.lock().await.get(&handle).map(|p| p.state.clone())
    }

    /// Finish a paste-the-code sign-in (Dropbox, Box, pCloud).
    pub async fn finish_cloud_sign_in(&self, handle: u32, code: &str) -> ApiResult<u32> {
        let (client, verifier, state, provider) = {
            let pending = self.cloud_sign_ins.lock().await;
            let p = pending.get(&handle).ok_or_else(|| CoreApiError::InvalidRequest("that sign-in has ended".into()))?;
            if p.verifier.is_none() && p.oauth_state.is_none() {
                return Err(CoreApiError::InvalidRequest("that sign-in takes no code".into()));
            }
            (p.client.clone(), p.verifier.clone(), p.oauth_state.clone(), p.input.target.provider())
        };
        let e = self.cloud_endpoints();
        let t = self.cloud_transport(None);
        let refused = |e: CloudError| CoreApiError::InvalidRequest(voltget_cloud::redact(&e.to_string()));
        let creds = match (provider, verifier, state) {
            (ProviderKind::Box, _, Some(state)) => {
                // The token service's page shows `state:code`; another
                // sign-in's code is refused before it is used.
                let code = oauth::pasted_code(code, &state, true).map_err(refused)?;
                let v = oauth::exchange_with_service(t.as_ref(), &e.box_oauth, &client, code, self.config.cloud_apps.box_redirect().as_deref()).await.map_err(refused)?;
                oauth::credentials_from(&v, client.clone()).map_err(refused)?
            }
            (ProviderKind::PCloud, _, Some(state)) => {
                // pCloud shows the code alone.
                let code = oauth::pasted_code(code, &state, false).map_err(refused)?;
                let v = oauth::exchange_with_service(t.as_ref(), &e.pcloud_oauth, &client, code, None).await.map_err(refused)?;
                voltget_cloud::pcloud::credentials_from(t.as_ref(), &e.pcloud_hosts, &v).await.map_err(refused)?
            }
            (_, Some(verifier), _) => oauth::exchange_code(t.as_ref(), &e.dropbox_oauth, &client, code, &verifier).await.map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?,
            _ => return Err(CoreApiError::InvalidRequest("that sign-in takes no code".into())),
        };
        match self.connected(handle, creds).await {
            CloudSignInState::Connected { destination } => {
                self.cloud_sign_ins.lock().await.remove(&handle);
                Ok(destination)
            }
            CloudSignInState::Failed { message } => Err(CoreApiError::Engine(message)),
            _ => Err(CoreApiError::Engine("the sign-in did not finish".into())),
        }
    }

    /// End a sign-in the user gave up on.
    pub async fn cancel_cloud_sign_in(&self, handle: u32) {
        self.cloud_sign_ins.lock().await.remove(&handle);
    }

    /// End every sign-in under way: the window that showed them closed, so
    /// none can be finished from it and none keeps polling the provider
    /// (GUI-106). A device code the user still enters afterwards connects
    /// nothing. Returns how many ended.
    pub async fn cancel_all_cloud_sign_ins(&self) -> usize {
        let mut pending = self.cloud_sign_ins.lock().await;
        let n = pending.values().filter(|p| p.state == CloudSignInState::Waiting).count();
        pending.clear();
        n
    }

    /// Let go of sign-ins nobody will finish or read: any older than an
    /// hour (no provider's device code lives longer), and finished ones
    /// after ten minutes.
    async fn sweep_sign_ins(&self) {
        self.cloud_sign_ins.lock().await.retain(|_, p| {
            let age = p.started.elapsed();
            age < Duration::from_secs(3600) && (p.state == CloudSignInState::Waiting || age < Duration::from_secs(600))
        });
    }

    /// A destination's name, conflict policy or place, without signing in
    /// again: its account stays (GUI-100).
    ///
    /// A new place (bucket, endpoint, folder, chat) is checked with the
    /// account's credentials first, as a new destination's is. Exports to it
    /// that have not finished start their upload again at the new place: an
    /// upload session belongs to the place it was opened at (a Drive session
    /// to its folder, an S3 multipart to its bucket), so continuing one would
    /// put the file where the user no longer wants it. An unfinished S3
    /// upload at the old place is abandoned. While an export to it is running
    /// the place cannot change; its name and conflict policy can.
    pub async fn update_cloud_destination(&self, id: u32, input: CloudDestinationInput) -> ApiResult<()> {
        let input = Self::validated(input)?;
        let (old_target, sealed_creds) = {
            let inner = self.inner.lock().await;
            let d = inner.settings.cloud.destinations.iter().find(|d| d.id == id).ok_or_else(|| CoreApiError::InvalidRequest("there is no such destination".into()))?;
            if d.target.provider() != input.target.provider() {
                return Err(CoreApiError::InvalidRequest("a destination keeps its provider; add a new one instead".into()));
            }
            // A password goes to the server it was given for: a destination
            // moved to another server signs in there afresh. So do S3 keys and
            // a Telegram bot token: a changed endpoint or bot API address is
            // never sent the stored secret (SEC-16).
            if d.target.provider().user_server() || matches!(d.target, Target::S3 { .. } | Target::Telegram { .. }) {
                let origin = |t: &Target| t.typed_server().and_then(voltget_cloud::webdav::origin_of);
                if origin(&d.target) != origin(&input.target) {
                    return Err(CoreApiError::InvalidRequest("another server needs its own sign-in; connect again, or add it as a new destination".into()));
                }
            }
            (d.target.clone(), inner.cloud_secrets.get(&id).cloned())
        };
        let moved = old_target != input.target;
        if moved {
            if self.inner.lock().await.exporting.keys().any(|k| k.2 == id) {
                return Err(CoreApiError::InvalidRequest("an export to this destination is running; its place can change once it has finished or been cancelled".into()));
            }
            if matches!(input.target, Target::S3 { .. } | Target::Telegram { .. }) {
                let creds: Credentials = sealed_creds
                    .as_deref()
                    .and_then(|s| unseal(secret::Purpose::CloudCredentials, s))
                    .ok_or_else(|| CoreApiError::InvalidRequest("this destination's credentials could not be read; connect it again".into()))?;
                self.check_account(&input.target, &creds).await?;
            }
        }
        {
            let mut inner = self.inner.lock().await;
            if moved && inner.exporting.keys().any(|k| k.2 == id) {
                return Err(CoreApiError::InvalidRequest("an export to this destination is running; its place can change once it has finished or been cancelled".into()));
            }
            let creds = inner.cloud_secrets.get(&id).cloned();
            let d = inner.settings.cloud.destinations.iter_mut().find(|d| d.id == id).ok_or_else(|| CoreApiError::InvalidRequest("there is no such destination".into()))?;
            d.label = input.label;
            d.target = input.target;
            d.conflict = input.conflict;
            if moved {
                // Every export a retry could still continue (a failed one
                // keeps its session for the Retry button). One that failed
                // because the old place could not be used goes again now.
                let mut sessions = Vec::new();
                for job in inner.jobs.values_mut() {
                    for e in job.exports.iter_mut().filter(|e| e.destination == id && !matches!(e.state, ExportState::Completed | ExportState::Cancelled)) {
                        sessions.extend(e.sealed_session.take());
                        e.committed = 0;
                        e.remote = None;
                        let unusable_place = e.state == ExportState::Failed && e.error.as_ref().is_some_and(|x| x.code == "invalid_destination");
                        if e.state == ExportState::Retrying || unusable_place {
                            e.finished_unix = None;
                            e.state = ExportState::Waiting;
                            e.error = None;
                            e.attempts = 0;
                            e.retry_at_unix = None;
                        }
                    }
                }
                for s in sessions {
                    self.abandon_upload(old_target.clone(), creds.clone(), Some(s));
                }
            }
        }
        self.persist().await?;
        self.emit(crate::CoreEvent::ConfigurationChanged);
        if moved {
            // What was verified was the old place: the new one is checked.
            self.connection_reset(id);
            self.test_cloud_destination_soon(id);
            self.pump_exports_soon();
        }
        Ok(())
    }

    /// Forget a destination and its credentials. Exports to it that had not
    /// finished stop; finished ones keep their record.
    pub async fn remove_cloud_destination(&self, id: u32) -> ApiResult<()> {
        // Said at once, and any test of it ends: no answer about it can
        // land after it is gone (Rule E, F).
        self.connection_disconnecting(id).await;
        {
            let mut inner = self.inner.lock().await;
            let target = inner.settings.cloud.destinations.iter().find(|d| d.id == id).map(|d| d.target.clone());
            let creds = inner.cloud_secrets.get(&id).cloned();
            if let Some(target) = target {
                for job in inner.jobs.values_mut() {
                    for e in job.exports.iter_mut().filter(|e| e.destination == id && !e.state.is_finished()) {
                        self.abandon_upload(target.clone(), creds.clone(), e.sealed_session.take());
                    }
                }
            }
            // Give the grant back at the provider (GUI-110). Google ends every
            // token of the user's grant to VoltGet at once, so not while
            // another destination may be signed in to the same account.
            if let Some(gone) = inner.settings.cloud.destinations.iter().find(|d| d.id == id) {
                let p = gone.provider();
                let shares_account = inner.settings.cloud.destinations.iter().any(|d| d.id != id && d.provider() == p && (d.account.is_none() || gone.account.is_none() || d.account == gone.account));
                if p.on_remove() == voltget_cloud::OnRemove::Revoked && !shares_account {
                    if let Some(creds) = creds.as_deref().and_then(|s| unseal::<Credentials>(secret::Purpose::CloudCredentials, s)) {
                        if let Target::Nextcloud { .. } = &gone.target {
                            self.revoke_app_password(gone.target.clone(), creds);
                        } else {
                            self.revoke_grant(p, creds);
                        }
                    }
                }
            }
            inner.settings.cloud.destinations.retain(|d| d.id != id);
            inner.cloud_secrets.remove(&id);
            save_secrets(&self.config.state_dir, &inner.cloud_secrets).map_err(|e| CoreApiError::Store(e.to_string()))?;
            let running: Vec<Arc<AtomicBool>> = inner.exporting.iter().filter(|(k, _)| k.2 == id).map(|(_, c)| c.clone()).collect();
            for c in running {
                c.store(true, Ordering::Relaxed);
            }
            for job in inner.jobs.values_mut() {
                for e in job.exports.iter_mut().filter(|e| e.destination == id && !e.state.is_finished()) {
                    e.state = ExportState::Cancelled;
                    e.error = Some(ExportError { code: "destination_removed".into(), message: "the destination was removed".into() });
                    e.sealed_session = None;
                }
            }
        }
        self.connection_forget(id).await;
        // Its File Explorer uploads stop and are forgotten.
        self.explorer_forget_destination(id).await;
        self.persist().await?;
        self.emit(crate::CoreEvent::ConfigurationChanged);
        Ok(())
    }

    pub async fn set_cloud_settings(&self, max_concurrent: Option<u8>, upload_limit_bps: Option<u64>) -> ApiResult<()> {
        let limit = voltget_core::limiter::validate_limit(upload_limit_bps).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;
        {
            let mut inner = self.inner.lock().await;
            inner.settings.cloud.max_concurrent = max_concurrent.map(|m| m.clamp(1, 4));
            inner.settings.cloud.upload_limit_bps = limit;
        }
        // Running exports keep to the new limit from their next chunk.
        self.cloud_pacer.set(limit);
        self.persist().await?;
        self.emit(crate::CoreEvent::ConfigurationChanged);
        self.pump_exports_soon();
        Ok(())
    }

    // ── exports ─────────────────────────────────────────────────────────

    /// Export a completed download to a destination. Returns the export's
    /// number on that download.
    pub async fn export_download(&self, id: DownloadId, destination: u32, delete_local: bool) -> ApiResult<u32> {
        let seq = self.add_export(id, destination, delete_local, false).await?;
        self.persist().await?;
        self.announce(id).await;
        self.pump_exports_soon();
        Ok(seq)
    }

    async fn add_export(&self, id: DownloadId, destination: u32, delete_local: bool, by_rule: bool) -> ApiResult<u32> {
        let mut inner = self.inner.lock().await;
        let Some((label, provider)) = inner.settings.cloud.destinations.iter().find(|d| d.id == destination).map(|d| (d.label.clone(), d.provider())) else {
            return Err(CoreApiError::InvalidRequest("there is no such destination".into()));
        };
        let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
        if job.state != DownloadState::Completed {
            return Err(CoreApiError::InvalidRequest("only a completed download can be exported".into()));
        }
        if job.torrent.as_ref().and_then(|t| t.info.as_ref()).is_some_and(|i| !i.single_file) {
            return Err(CoreApiError::InvalidRequest("a torrent of several files is a folder; Cloud Export sends single files".into()));
        }
        if job.exports.iter().any(|e| e.destination == destination && !e.state.is_finished()) {
            return Err(CoreApiError::InvalidRequest("this download is already being exported there".into()));
        }
        let seq = job.exports.iter().map(|e| e.seq).max().unwrap_or(0) + 1;
        job.exports.push(ExportJob {
            seq,
            destination,
            label,
            provider: Some(provider),
            state: ExportState::Waiting,
            committed: 0,
            total: 0,
            identity: None,
            sealed_session: None,
            remote: None,
            error: None,
            delete_local,
            local_removed: false,
            local_kept: None,
            delete_deferred: false,
            by_rule,
            attempts: 0,
            retry_at_unix: None,
            created_unix: unix_now(),
            finished_unix: None,
        });
        Ok(seq)
    }

    /// The exports a completed download asked for when it was created.
    pub(crate) async fn queue_planned_exports(&self, id: DownloadId) {
        // A destination that already has an export of this download (made by
        // a run that a crash cut off before it could say so, or by the user)
        // is not given a second one.
        let planned: Vec<ExportRequest> = self
            .inner
            .lock()
            .await
            .jobs
            .get(&id)
            .map(|j| j.request.exports.iter().filter(|p| !j.exports.iter().any(|e| e.destination == p.destination)).cloned().collect())
            .unwrap_or_default();
        let mut added = false;
        for p in planned {
            match self.add_export(id, p.destination, p.delete_local, true).await {
                Ok(_) => added = true,
                Err(e) => {
                    tracing::info!(%id, error = %e, "a planned export was not started");
                    // A rule's destination that was removed: said on the
                    // download, not only in the log (GUI-104).
                    added |= self.record_missing_destination(id, p).await;
                }
            }
        }
        if added {
            let _ = self.persist().await;
            self.announce(id).await;
            self.pump_exports_soon();
        }
    }

    /// A planned export whose destination no longer exists, kept on its
    /// download as a failed export that says so. `true` if one was added.
    async fn record_missing_destination(&self, id: DownloadId, p: ExportRequest) -> bool {
        let mut inner = self.inner.lock().await;
        if inner.settings.cloud.destinations.iter().any(|d| d.id == p.destination) {
            return false;
        }
        let Some(job) = inner.jobs.get_mut(&id) else { return false };
        if job.exports.iter().any(|e| e.destination == p.destination) {
            return false;
        }
        let seq = job.exports.iter().map(|e| e.seq).max().unwrap_or(0) + 1;
        let now = unix_now();
        job.exports.push(ExportJob {
            seq,
            destination: p.destination,
            label: String::new(),
            provider: None,
            state: ExportState::Failed,
            committed: 0,
            total: 0,
            identity: None,
            sealed_session: None,
            remote: None,
            error: Some(ExportError { code: "destination_removed".into(), message: "a rule asked for an export to a destination that has been removed".into() }),
            delete_local: p.delete_local,
            local_removed: false,
            local_kept: None,
            delete_deferred: false,
            by_rule: true,
            attempts: 0,
            retry_at_unix: None,
            created_unix: now,
            finished_unix: Some(now),
        });
        true
    }

    /// The rules that export to destination `id`, for the Remove dialog to
    /// name (GUI-104).
    pub async fn cloud_destination_rules(&self, id: u32) -> Vec<CloudRuleUse> {
        let inner = self.inner.lock().await;
        inner.rules.rules().iter().filter(|r| r.actions.iter().any(|a| matches!(a, crate::rules::Action::ExportTo { destination, .. } if *destination == id))).map(|r| CloudRuleUse { rule: r.id, name: r.name.clone(), enabled: r.enabled, destination: id }).collect()
    }

    /// The rules that export to a destination that no longer exists: each
    /// would fail every download it matches, so the Rules page warns.
    pub async fn cloud_rules_without_destination(&self) -> Vec<CloudRuleUse> {
        let inner = self.inner.lock().await;
        let known = |d: u32| inner.settings.cloud.destinations.iter().any(|x| x.id == d);
        let mut out = Vec::new();
        for r in inner.rules.rules() {
            for a in &r.actions {
                if let crate::rules::Action::ExportTo { destination, .. } = a {
                    if !known(*destination) {
                        out.push(CloudRuleUse { rule: r.id, name: r.name.clone(), enabled: r.enabled, destination: *destination });
                    }
                }
            }
        }
        out
    }

    pub async fn cancel_export(&self, id: DownloadId, seq: u32) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let running = match inner.exporting.iter().find(|(k, _)| k.0 == id && k.1 == seq) {
                Some((_, c)) => {
                    c.store(true, Ordering::Relaxed);
                    true
                }
                None => false,
            };
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let e = job.exports.iter_mut().find(|e| e.seq == seq).ok_or_else(|| CoreApiError::InvalidRequest("no such export".into()))?;
            let mut abandon = None;
            if !e.state.is_finished() {
                e.state = ExportState::Cancelled;
                e.finished_unix = Some(unix_now());
                if !running {
                    abandon = e.sealed_session.take().map(|s| (e.destination, s));
                }
            }
            if let Some((dest, session)) = abandon {
                let target = inner.settings.cloud.destinations.iter().find(|d| d.id == dest).map(|d| d.target.clone());
                if let Some(target) = target {
                    self.abandon_upload(target, inner.cloud_secrets.get(&dest).cloned(), Some(session));
                }
            }
        }
        // A verified export may have been waiting for this one to remove the
        // local copy (O-CLD-D1).
        self.settle_local_copies().await;
        self.persist().await?;
        self.announce(id).await;
        Ok(())
    }

    /// Try an export that stopped again, from where it got to.
    pub async fn retry_export(&self, id: DownloadId, seq: u32) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let destinations: Vec<u32> = inner.settings.cloud.destinations.iter().map(|d| d.id).collect();
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let e = job.exports.iter_mut().find(|e| e.seq == seq).ok_or_else(|| CoreApiError::InvalidRequest("no such export".into()))?;
            if e.state == ExportState::Completed || e.state.is_active() {
                return Err(CoreApiError::InvalidRequest("that export is not stopped".into()));
            }
            // Retrying could only fail again (GUI-104).
            if !destinations.contains(&e.destination) {
                return Err(CoreApiError::InvalidRequest("that export's destination has been removed; export the download to another one".into()));
            }
            e.state = ExportState::Waiting;
            e.error = None;
            e.attempts = 0;
            e.retry_at_unix = None;
        }
        self.persist().await?;
        self.announce(id).await;
        self.pump_exports_soon();
        Ok(())
    }

    /// Exports waiting to retry whose time has come wait for a slot now.
    /// On the retry ticker.
    pub(crate) async fn export_tick(&self) {
        let now = unix_now();
        let due = {
            let mut inner = self.inner.lock().await;
            let retry_now = |e: &ExportJob| e.state == ExportState::Retrying && e.retry_at_unix.is_some_and(|t| t <= now);
            // Read first, as `retry_due` does: this runs every second, and
            // only a download with an export that is due is changed.
            let due: Vec<DownloadId> = inner.jobs.values().filter(|j| j.exports.iter().any(retry_now)).map(|j| j.id).collect();
            for id in &due {
                let Some(job) = inner.jobs.get_mut(id) else { continue };
                for e in job.exports.iter_mut().filter(|e| retry_now(e)) {
                    e.state = ExportState::Waiting;
                }
            }
            !due.is_empty() || job_waiting(&inner)
        };
        if due {
            self.pump_exports().await;
        }
    }

    fn pump_exports_soon(&self) {
        let me = self.me.clone();
        tokio::spawn(async move {
            if let Some(core) = me.upgrade() {
                core.pump_exports().await;
            }
        });
    }

    /// Start waiting exports into free slots.
    pub(crate) fn pump_exports(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
        loop {
            let next = {
                let mut inner = self.inner.lock().await;
                if inner.exporting.len() >= inner.settings.cloud.concurrency() || self.shutting_down.load(Ordering::Relaxed) {
                    return;
                }
                let mut pick = None;
                'jobs: for job in inner.jobs.values() {
                    for e in &job.exports {
                        if e.state != ExportState::Waiting || inner.exporting.contains_key(&(job.id, e.seq, e.destination)) {
                            continue;
                        }
                        // A MediaFire session signs each call with a key the
                        // calls turn: one export on it at a time.
                        if e.provider == Some(ProviderKind::MediaFire) && inner.exporting.keys().any(|k| k.2 == e.destination) {
                            continue;
                        }
                        // A rule's export waits for the malware scan's verdict
                        // and never sends a file it refused.
                        if e.by_rule {
                            if let Some(scan) = &job.scan {
                                match scan.extraction_gate(false) {
                                    crate::scan_job::ExtractGate::Wait => continue,
                                    crate::scan_job::ExtractGate::Refuse => {
                                        pick = Some((job.id, e.seq, e.destination, true));
                                        break 'jobs;
                                    }
                                    crate::scan_job::ExtractGate::Go => {}
                                }
                            }
                        }
                        pick = Some((job.id, e.seq, e.destination, false));
                        break 'jobs;
                    }
                }
                let Some((id, seq, dest, refused)) = pick else { return };
                if refused {
                    if let Some(e) = inner.jobs.get_mut(&id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == seq)) {
                        e.state = ExportState::Failed;
                        e.error = Some(ExportError { code: "scan".into(), message: "the malware scan did not clear the file, so a rule does not send it".into() });
                    }
                    None
                } else {
                    let cancel = Arc::new(AtomicBool::new(false));
                    inner.exporting.insert((id, seq, dest), cancel.clone());
                    if let Some(e) = inner.jobs.get_mut(&id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == seq)) {
                        e.state = ExportState::Preparing;
                    }
                    Some((id, seq, dest, cancel))
                }
            };
            if let Some((id, seq, dest, cancel)) = next {
                let me = self.me.clone();
                tokio::spawn(async move {
                    if let Some(core) = me.upgrade() {
                        core.run_export(id, seq, dest, cancel).await;
                    }
                });
            }
        }
        })
    }

    async fn run_export(self: Arc<Self>, id: DownloadId, seq: u32, dest: u32, cancel: Arc<AtomicBool>) {
        let outcome = {
            // MediaFire's session takes one call at a time (its key turns):
            // an export holds it against a connection test.
            let serial = self.cloud_serial_for(dest).await;
            let _one_at_a_time = match &serial {
                Some(s) => Some(s.lock().await),
                None => None,
            };
            self.export_once(id, seq, dest, cancel.clone()).await
        };
        self.connection_from_export(dest, &outcome).await;
        let mut delete: Option<PathBuf> = None;
        let mut abandon: Option<String> = None;
        let mut attention_changed = false;
        // How it came to rest, read under the same lock that says so: a retry
        // that lands while the record is being saved must not swallow the
        // news (`announce_export_end`).
        let mut rest: Option<(ExportState, Option<ExportError>)> = None;
        {
            let mut inner = self.inner.lock().await;
            inner.exporting.remove(&(id, seq, dest));
            let attention = match &outcome {
                Err(CloudError::AuthRequired) => Some(CloudAttention::SignInAgain),
                Err(CloudError::QuotaExceeded) => Some(CloudAttention::StorageFull),
                _ => None,
            };
            if let Some(d) = inner.settings.cloud.destinations.iter_mut().find(|d| d.id == dest) {
                let was = d.attention;
                match (&outcome, attention) {
                    (_, Some(a)) => d.attention = Some(a),
                    // A verified export means the account works and has room:
                    // "Storage full" or "Sign in again" from an earlier one no
                    // longer holds (GUI-101).
                    (Ok(_), None) => d.attention = None,
                    _ => {}
                }
                attention_changed = was != d.attention;
            }
            let destination_path = inner.jobs.get(&id).map(|j| j.destination.clone());
            let extraction_needs_it = destination_path.as_deref().is_some_and(|p| crate::extraction_needs(&inner, p));
            // Another export of this download that has yet to send the file.
            let others_need_it = inner.jobs.get(&id).is_some_and(|j| j.exports.iter().any(|x| x.seq != seq && !x.state.is_finished()));
            // Its malware scan, or the rest of its pipeline, has yet to
            // settle (O-CLD-D2).
            let unsettled = inner.jobs.get(&id).is_some_and(|j| j.post_pending || j.scan.as_ref().is_some_and(|s| s.state.is_active()));
            if let Some(e) = inner.jobs.get_mut(&id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == seq)) {
                match outcome {
                    Ok(v) => {
                        let by_content = v.remote.checked_by.is_some();
                        e.state = ExportState::Completed;
                        e.committed = v.remote.size;
                        e.remote = Some(v.remote);
                        e.error = None;
                        e.sealed_session = None;
                        e.finished_unix = Some(unix_now());
                        e.retry_at_unix = None;
                        if e.delete_local {
                            // A matching size is not the same file: only a
                            // checksum the destination computed lets the
                            // user's copy go.
                            if !by_content {
                                e.local_kept = Some(LocalKept::SizeOnly);
                            } else if extraction_needs_it {
                                // It goes when the extraction is done with it.
                                e.local_kept = Some(LocalKept::Extracting);
                            } else if others_need_it || unsettled {
                                // It goes when the other exports (O-CLD-D1)
                                // and the scan (O-CLD-D2) are done with it.
                                e.delete_deferred = true;
                            } else {
                                delete = destination_path;
                            }
                        }
                    }
                    Err(CloudError::Cancelled) => {
                        if e.state != ExportState::Cancelled {
                            // Cancelled by shutdown: it goes on next time.
                            e.state = ExportState::Waiting;
                        } else {
                            // Cancelled by the user: nothing will continue it.
                            abandon = e.sealed_session.take();
                        }
                    }
                    Err(err) => {
                        let error = ExportError { code: err.code().into(), message: voltget_cloud::redact(&err.to_string()) };
                        e.error = Some(error);
                        if matches!(err, CloudError::LocalFileChanged) {
                            // The session belongs to another file now.
                            e.sealed_session = None;
                            e.identity = None;
                            e.committed = 0;
                        }
                        e.state = match err {
                            CloudError::AuthRequired => ExportState::AuthRequired,
                            CloudError::QuotaExceeded => ExportState::QuotaExceeded,
                            ref t if t.is_transient() && (e.attempts as usize) < RETRY_WAITS.len() => {
                                let wait = match t {
                                    CloudError::RateLimited { retry_after_secs: Some(s) } => (*s).max(RETRY_WAITS[e.attempts as usize]),
                                    _ => RETRY_WAITS[e.attempts as usize],
                                };
                                e.attempts += 1;
                                e.retry_at_unix = Some(unix_now().saturating_add(wait));
                                ExportState::Retrying
                            }
                            _ => {
                                e.finished_unix = Some(unix_now());
                                ExportState::Failed
                            }
                        };
                    }
                }
                rest = Some((e.state, e.error.clone()));
            }
        }
        if abandon.is_some() {
            let inner = self.inner.lock().await;
            if let Some(d) = inner.settings.cloud.destinations.iter().find(|d| d.id == dest) {
                self.abandon_upload(d.target.clone(), inner.cloud_secrets.get(&dest).cloned(), abandon);
            }
        }
        if let Some(path) = delete {
            self.remove_local_after_export(id, seq, &path).await;
        }
        // An archive deleted after extracting may have been waiting for this.
        self.settle_local_copies().await;
        let _ = self.persist().await;
        self.announce(id).await;
        if attention_changed {
            // The destination's chip lives in the settings snapshot.
            self.emit(crate::CoreEvent::ConfigurationChanged);
        }
        if let Some((state, error)) = rest {
            self.announce_export_end(id, seq, state, error).await;
        }
        if !self.shutting_down.load(Ordering::Relaxed) {
            self.pump_exports_soon();
        }
    }

    /// Say how an export that just stopped running came to rest, when that
    /// is something the user would want told: verified, failed for good, or
    /// waiting for them (a sign-in, room). A retry to come, a shutdown and
    /// the user's own cancel are not news. `state` and `error` are the ones it
    /// came to rest with; the rest is read now (the local copy may have gone
    /// since).
    async fn announce_export_end(&self, id: DownloadId, seq: u32, state: ExportState, error: Option<ExportError>) {
        if !matches!(state, ExportState::Completed | ExportState::Failed | ExportState::AuthRequired | ExportState::QuotaExceeded) {
            return;
        }
        let ended = {
            let inner = self.inner.lock().await;
            let Some(e) = inner.jobs.get(&id).and_then(|j| j.exports.iter().find(|e| e.seq == seq)) else { return };
            let label = inner.settings.cloud.destinations.iter().find(|d| d.id == e.destination).map_or_else(|| e.label.clone(), |d| d.label.clone());
            ExportEnded {
                id,
                seq,
                destination: e.destination,
                label,
                state,
                remote_name: e.remote.as_ref().map(|r| r.name.clone()),
                error,
                local_removed: e.local_removed,
            }
        };
        self.emit(crate::CoreEvent::ExportEnded(ended));
    }

    /// The verified export asked for the local copy to go: only if it is
    /// still exactly the file that was sent.
    pub(crate) async fn remove_local_after_export(&self, id: DownloadId, seq: u32, path: &Path) {
        let expected = self.inner.lock().await.jobs.get(&id).and_then(|j| j.exports.iter().find(|e| e.seq == seq)).and_then(|e| e.identity.clone());
        let now = LocalIdentity::of(path, None).ok();
        // The file that was sent, and one VoltGet made: what was exported can
        // have been another file at the download's place.
        let same = matches!((&expected, &now), (Some(a), Some(b)) if a.same_file(b)) && self.made_by_a_download(id, path).await;
        if !same {
            tracing::info!(%id, "the local file changed after its export, or is not shown to be the download's; it is kept");
            self.mark_local_kept(id, seq, LocalKept::Changed).await;
            return;
        }
        match tokio::fs::remove_file(path).await {
            Ok(()) => {
                tracing::info!(%id, "the local copy of a verified export was removed, as asked");
                if let Some(e) = self.inner.lock().await.jobs.get_mut(&id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == seq)) {
                    e.local_removed = true;
                }
            }
            Err(err) => {
                tracing::warn!(%id, error = %err, "the local copy of an export could not be removed; it is kept");
                self.mark_local_kept(id, seq, LocalKept::NotRemoved).await;
            }
        }
    }

    /// A cancelled S3 export's multipart upload, abandoned in the background
    /// so the bucket does not keep (and bill) parts nothing will complete.
    /// Best effort: a failure is logged, without the address.
    fn abandon_upload(&self, target: Target, sealed_creds: Option<String>, sealed_session: Option<String>) {
        let Some(session) = sealed_session.as_deref().and_then(|s| unseal::<UploadSession>(secret::Purpose::CloudUploadSession, s)) else { return };
        if !matches!(session, UploadSession::S3 { .. } | UploadSession::Nextcloud { .. } | UploadSession::WebDav { .. } | UploadSession::Box { .. }) {
            return;
        }
        let Some(creds) = sealed_creds.as_deref().and_then(|s| unseal::<Credentials>(secret::Purpose::CloudCredentials, s)) else { return };
        let transport = self.cloud_transport(Some(&target));
        let box_upload = self.cloud_endpoints().box_upload;
        tokio::spawn(async move {
            let done = match &session {
                UploadSession::S3 { .. } => voltget_cloud::s3::abort(transport.as_ref(), &target, &creds, &session).await,
                UploadSession::Box { .. } => voltget_cloud::boxcom::abort(transport.as_ref(), &box_upload, &creds, &session).await,
                _ => voltget_cloud::webdav::abort(transport.as_ref(), &target, &creds, &session).await,
            };
            match done {
                Ok(()) => tracing::info!("a cancelled export's multipart upload was abandoned"),
                Err(e) => tracing::warn!(error = %voltget_cloud::redact(&e.to_string()), "a cancelled export's multipart upload could not be abandoned; the bucket's lifecycle rules will remove it"),
            }
        });
    }

    /// A removed destination's grant, given back in the background. Best
    /// effort: a failure is logged without the token, and the Remove dialog
    /// already told the user where to remove VoltGet themselves.
    fn revoke_grant(&self, provider: ProviderKind, creds: Credentials) {
        let transport = self.cloud_transport(None);
        let endpoints = self.cloud_endpoints();
        tokio::spawn(async move {
            match voltget_cloud::account::revoke(transport.as_ref(), &endpoints, provider, &creds).await {
                Ok(true) => tracing::info!(%provider, "a removed destination's grant was given back"),
                Ok(false) => {}
                Err(e) => tracing::warn!(%provider, code = e.code(), "a removed destination's grant could not be given back; the user can remove VoltGet at the provider"),
            }
        });
    }

    /// A removed Nextcloud destination's app password, deleted at the
    /// server when VoltGet's own sign-in made it. Best effort.
    fn revoke_app_password(&self, target: Target, creds: Credentials) {
        let transport = self.cloud_transport(Some(&target));
        tokio::spawn(async move {
            let Target::Nextcloud { server, .. } = &target else { return };
            match voltget_cloud::webdav::revoke_app_password(transport.as_ref(), server, &creds).await {
                Ok(true) => tracing::info!("a removed destination's app password was deleted at the server"),
                Ok(false) => {}
                Err(e) => tracing::warn!(code = e.code(), "a removed destination's app password could not be deleted; the user can delete it in the server's security settings"),
            }
        });
    }

    async fn mark_local_kept(&self, id: DownloadId, seq: u32, why: LocalKept) {
        if let Some(e) = self.inner.lock().await.jobs.get_mut(&id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == seq)) {
            e.local_kept = Some(why);
        }
    }

    /// One attempt at an export: the upload and its verification.
    async fn export_once(&self, id: DownloadId, seq: u32, dest: u32, cancel: Arc<AtomicBool>) -> Result<voltget_cloud::Verified, CloudError> {
        let (path, name, sha, destination, sealed_creds, record) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CloudError::Cancelled)?;
            let destination = inner.settings.cloud.destinations.iter().find(|d| d.id == dest).cloned().ok_or_else(|| CloudError::NotConfigured("the destination was removed".into()))?;
            let e = job.exports.iter().find(|e| e.seq == seq).cloned().ok_or(CloudError::Cancelled)?;
            let name = job.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "download".into());
            (job.destination.clone(), name, job.sha256.clone(), destination, inner.cloud_secrets.get(&dest).cloned(), e)
        };
        let credentials: Credentials = sealed_creds.as_deref().and_then(|s| unseal(secret::Purpose::CloudCredentials, s)).ok_or(CloudError::AuthRequired)?;
        let now = LocalIdentity::of(&path, sha.clone()).map_err(|e| CloudError::LocalFile(e.to_string()))?;
        // The first attempt takes the file's identity; later ones hold it to it.
        let identity = match record.identity.clone() {
            Some(i) => i,
            None => {
                if let Some(e) = self.inner.lock().await.jobs.get_mut(&id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == seq)) {
                    e.identity = Some(now.clone());
                    e.total = now.size;
                }
                now
            }
        };
        let session: UploadSession = record.sealed_session.as_deref().and_then(|s| unseal(secret::Purpose::CloudUploadSession, s)).unwrap_or_default();
        let mut export = Export::new(destination.target.clone(), credentials, path, name, identity, session, record.committed, cancel.clone());
        export.endpoints = self.cloud_endpoints();
        export.conflict = destination.conflict;
        // One limit for every export together (the setting says "shared by
        // all of them"); each export kept to it alone before, so two at once
        // sent at twice it.
        self.cloud_pacer.set(self.inner.lock().await.settings.cloud.upload_limit_bps);
        export.pacer = Some(self.cloud_pacer.clone());
        if let Some(chunk) = self.config.cloud_chunk_override {
            export.chunk_override = Some(chunk);
        }
        let reporter = Arc::new(Reporter { live: Default::default() });
        // Copy what the export reports into its record twice a second, and
        // save the record (its session sealed) at most every two seconds.
        let flusher = {
            let me = self.me.clone();
            let reporter = reporter.clone();
            tokio::spawn(async move {
                let mut saved_at = Instant::now();
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let Some(core) = me.upgrade() else { return };
                    let changed = core.flush_export(id, seq, dest, &reporter).await;
                    if changed && saved_at.elapsed() >= Duration::from_secs(2) {
                        let _ = core.persist().await;
                        saved_at = Instant::now();
                    }
                }
            })
        };
        let transport = self.cloud_transport(Some(&destination.target));
        tracing::info!(%id, provider = %destination.provider(), "an export started");
        let result = export.run(transport.as_ref(), reporter.as_ref()).await;
        flusher.abort();
        self.flush_export(id, seq, dest, &reporter).await;
        match &result {
            Ok(v) => tracing::info!(%id, provider = %destination.provider(), checked_by = v.remote.checked_by.as_deref().unwrap_or("size"), "an export was verified at its destination"),
            Err(e) => tracing::info!(%id, provider = %destination.provider(), code = e.code(), "an export stopped"),
        }
        result
    }

    /// Move what a running export reported into its record. `true` when
    /// something worth saving changed.
    async fn flush_export(&self, id: DownloadId, seq: u32, dest: u32, reporter: &Reporter) -> bool {
        let live = std::mem::take(&mut *reporter.live.lock().unwrap());
        let mut changed = false;
        let mut save_secrets_now = false;
        {
            let mut inner = self.inner.lock().await;
            if let Some(creds) = &live.credentials {
                if let Some(sealed) = seal(secret::Purpose::CloudCredentials, creds) {
                    inner.cloud_secrets.insert(dest, sealed);
                    save_secrets_now = true;
                }
            }
            if let Some(e) = inner.jobs.get_mut(&id).and_then(|j| j.exports.iter_mut().find(|e| e.seq == seq)) {
                if let Some(p) = live.phase {
                    e.state = match p {
                        Phase::Preparing => ExportState::Preparing,
                        Phase::Authenticating => ExportState::Authenticating,
                        Phase::Uploading => ExportState::Uploading,
                        Phase::Verifying => ExportState::Verifying,
                    };
                }
                if let Some((bytes, session)) = &live.committed {
                    e.committed = *bytes;
                    e.sealed_session = match session {
                        UploadSession::None => None,
                        s => seal(secret::Purpose::CloudUploadSession, s),
                    };
                    changed = true;
                }
            }
            if save_secrets_now {
                let _ = save_secrets(&self.config.state_dir, &inner.cloud_secrets);
            }
        }
        if live.phase.is_some() || live.committed.is_some() {
            self.announce(id).await;
        }
        changed
    }
}

/// Whether any export is waiting for a slot.
fn job_waiting(inner: &crate::Inner) -> bool {
    inner.jobs.values().any(|j| j.exports.iter().any(|e| e.state == ExportState::Waiting))
}

#[cfg(test)]
mod reach_tests {
    use super::{reach, reach_user_server};
    use voltget_core::net::context::LocalDestinations;

    fn at(url: &str, here: bool, typed: Option<&str>) -> Option<LocalDestinations> {
        reach(&url.parse().unwrap(), here, typed).ok()
    }

    #[test]
    fn plain_http_is_refused_whoever_named_it() {
        assert_eq!(at("http://s3.example.com/b/k", false, Some("https://s3.example.com")), None);
        assert_eq!(at("http://upload.example/session", false, None), None);
    }

    #[test]
    fn a_remote_provider_never_reaches_this_computer() {
        assert_eq!(at("https://www.googleapis.com/upload", false, None), Some(LocalDestinations::Deny));
        assert_eq!(at("https://s3.example.com/b/k", false, Some("https://s3.example.com")), Some(LocalDestinations::Deny));
    }

    #[test]
    fn this_computer_only_as_the_address_typed_for_this_destination() {
        // The user's own MinIO: its host, path or bucket style, its port.
        assert_eq!(at("https://localhost:9000/b/k", true, Some("https://localhost:9000")), Some(LocalDestinations::Allow));
        assert_eq!(at("https://bucket.localhost:9000/k", true, Some("https://localhost:9000")), Some(LocalDestinations::Allow));
        // Another port, another host, or nothing typed: a provider's answer
        // pointing here is refused.
        assert_eq!(at("https://localhost:8080/admin", true, Some("https://localhost:9000")), None);
        assert_eq!(at("https://127.0.0.1:9000/b/k", true, Some("https://localhost:9000")), None);
        assert_eq!(at("https://localhost/upload", true, None), None);
        assert_eq!(at("https://evil-localhost:9000/x", true, Some("https://localhost:9000")), None);
    }

    fn user(url: &str, here: bool, typed: &str, consent: bool) -> Option<LocalDestinations> {
        reach_user_server(&url.parse().unwrap(), here, Some(typed), consent).ok()
    }

    #[test]
    fn a_server_the_user_names_reaches_their_network_only_with_their_consent() {
        // Without consent: nothing here, and no private address on any
        // connection (checked on each resolved address: DNS rebinding).
        assert_eq!(user("https://nas.example/dav/a", false, "https://nas.example/dav", false), Some(LocalDestinations::DenyPrivate));
        assert_eq!(user("https://localhost:8443/dav/a", true, "https://localhost:8443/dav", false), None, "this computer refused");
        // With consent: the typed server, and only it, may be private or here.
        assert_eq!(user("https://192.168.1.20/dav/a", false, "https://192.168.1.20/dav", true), Some(LocalDestinations::Allow));
        assert_eq!(user("https://localhost:8443/dav/a", true, "https://localhost:8443/dav", true), Some(LocalDestinations::Allow));
        assert_eq!(user("https://other.lan/dav/a", false, "https://192.168.1.20/dav", true), Some(LocalDestinations::DenyPrivate), "another host gets no exception");
        assert_eq!(user("https://192.168.1.20:8080/x", false, "https://192.168.1.20/dav", true), Some(LocalDestinations::DenyPrivate), "another port neither");
        // Plain HTTP never, consent or not.
        assert_eq!(user("http://192.168.1.20/dav/a", false, "https://192.168.1.20/dav", true), None);
    }
}

/// The Core's cloud transport against a real origin (K9): a part read from
/// its file as it goes, on the adapter its lane names, under the same rules
/// whichever lane it is.
#[cfg(test)]
mod transport_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use voltget_cloud::{CloudRequest, Method, Target, TransportError};
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
    use voltget_testserver::{Behaviour, TestOrigin};

    use crate::{CoreConfig, InterfaceSource, VoltGetCore};

    fn adapter(index: u32, ip: &str) -> NetInterface {
        NetInterface {
            id: InterfaceId::new(index),
            ipv6_if_index: index,
            name: format!("Link{index}"),
            description: "synthetic test adapter".into(),
            kind: InterfaceKind::Ethernet,
            oper_state: OperState::Up,
            ipv4: vec![ip.parse().unwrap()],
            ipv6: vec![],
            has_gateway: true,
            link_speed_bps: Some(1_000_000_000),
            mtu: Some(1500),
            metered_hint: MeteredHint::Unmetered,
        }
    }

    fn sha256_hex(b: &[u8]) -> String {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(b))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_part_goes_out_on_the_lane_it_names_under_the_same_rules() {
        if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
            eprintln!("127.0.0.2 is not available here; skipped");
            return;
        }
        let (origin, ca) = TestOrigin::start_tls(Behaviour::serving(bytes::Bytes::new())).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca);
        let dir = std::env::temp_dir().join(format!("voltget-k9-seam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let file = dir.join("export.bin");
        let data = Behaviour::pseudo_random(6 * 1024 * 1024);
        std::fs::write(&file, &data).unwrap();

        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter(921, "127.0.0.2"), adapter(920, "127.0.0.1")]);
        cfg.network_probe = Some(Arc::new(|| true));
        let core = VoltGetCore::start(cfg).await.unwrap();
        // The address the user typed for this destination: the one place on
        // this computer its requests may go.
        let endpoint = origin.url("").trim_end_matches('/').to_string();
        let target = Target::S3 { endpoint: endpoint.clone(), region: "us-east-1".into(), bucket: "b".into(), prefix: String::new(), path_style: true };
        let t = core.cloud_transport(Some(&target));
        assert_eq!(t.lanes().await, vec![920, 921], "the adapters the policy allows, in a stable order");

        for (lane, from, offset, len) in [(921u32, "127.0.0.2", 0u64, 4 * 1024 * 1024u64), (920, "127.0.0.1", 1_234_567, 2 * 1024 * 1024)] {
            let before = origin.stats().upload_bytes_by_source().get(&from.parse().unwrap()).copied().unwrap_or(0);
            let req = CloudRequest::new(Method::Put, format!("{endpoint}/b/part-{lane}")).file_part(&file, offset, len).lane(lane).timeout(Duration::from_secs(60));
            let r = t.send(req).await.expect("sent");
            assert_eq!(r.status, 201, "lane {lane}");
            let part = &data[offset as usize..(offset + len) as usize];
            assert_eq!(r.header("etag"), Some(format!("\"{}\"", sha256_hex(part)).as_str()), "lane {lane}: exactly the part");
            let after = origin.stats().upload_bytes_by_source()[&from.parse().unwrap()];
            assert_eq!(after - before, len, "lane {lane} went out from {from}");
            let u = origin.stats().uploads().pop().unwrap();
            assert!(u.complete && !u.chunked && u.declared_len == Some(len), "{u:?}");
        }

        // A lane that is not available now says so, and nothing is sent.
        let gone = t.send(CloudRequest::new(Method::Put, format!("{endpoint}/b/x")).file_part(&file, 0, 10).lane(999)).await;
        assert_eq!(gone.err(), Some(TransportError::LaneGone));
        // The same rules on every lane: no plain HTTP, and no other place on
        // this computer than the address typed for this destination.
        for lane in [920u32, 921] {
            let plain = endpoint.replacen("https://", "http://", 1);
            let r = t.send(CloudRequest::new(Method::Put, format!("{plain}/b/x")).file_part(&file, 0, 10).lane(lane)).await;
            assert!(matches!(r, Err(TransportError::Refused(_))), "lane {lane}: plain http refused");
            let r = t.send(CloudRequest::new(Method::Put, "https://localhost:9/admin").file_part(&file, 0, 10).lane(lane)).await;
            assert!(matches!(r, Err(TransportError::Refused(_))), "lane {lane}: another place here refused");
        }
        assert_eq!(origin.stats().uploads().len(), 2, "only the two parts reached the origin");
        // A part past the end of its file is refused before anything is sent.
        let past = t.send(CloudRequest::new(Method::Put, format!("{endpoint}/b/y")).file_part(&file, 6 * 1024 * 1024 - 5, 10)).await;
        assert!(matches!(past, Err(TransportError::Refused(_))));
        core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
