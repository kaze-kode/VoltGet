// SPDX-License-Identifier: AGPL-3.0-only
//! The Cloud File Explorer in the Core: browsing a connected Nextcloud or
//! WebDAV account, changing what is in it, uploading files into it and
//! downloading files from it, without a browser.
//!
//! * **Browsing and changes** go through `voltget_cloud::explore` on the
//!   destination's own transport (its proxy, TLS, private-network consent),
//!   with its sealed credentials: one call per change, bounded, cancellable.
//!   A refused password marks the account "sign in again"
//!   (`cloud_status`), as an export's would.
//! * **Uploads** are a queue of their own, kept in `cloud-transfers.json`
//!   (each upload's resumable session sealed, never shown): at most the Cloud
//!   setting's number at once (1–4), sharing the exports' upload limit, one
//!   chunk in memory each. An interrupted Nextcloud upload goes on from the
//!   chunks the server holds; a generic WebDAV one starts again, and says
//!   so. A batch's files go one by one into the queue, never all at once.
//! * **Downloads** are ordinary VoltGet downloads (`CreateDownloadRequest::
//!   cloud_file`): the engine's resume, staging, free-space checks, queue
//!   slots and completion all apply. The download's record holds which
//!   account and which file, never a password: the `Authorization` is made
//!   from the account's sealed credentials each time it starts, and goes to
//!   that server's origin only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use voltget_cloud::explore::{self, ErrorCode, Remote};
use voltget_cloud::upload::Phase;
use voltget_cloud::{CloudError, CloudTransport, Conflict, Credentials, Export, LocalIdentity, ProviderKind, Target, UploadSession};

use crate::cloud::{save_secrets, seal_credentials, unseal_credentials};
use crate::{secret, unix_now, ApiResult, CoreApiError, CoreState, DownloadId};

pub use voltget_cloud::explore::{
    Capabilities as ExplorerCapabilities, Checksums as ExplorerChecksums, Deleted as ExplorerDeleted, ErrorCode as ExplorerErrorCode, ExploreError as ExplorerError, Item as ExplorerItem, Listing as ExplorerListing,
    Permissions as ExplorerPermissions, ServerKind as ExplorerServerKind,
};

/// The most files one upload or download request may name, folders
/// expanded.
pub const MAX_BATCH: usize = 10_000;
/// How deep a folder is walked for an upload or a download.
pub const MAX_WALK_DEPTH: usize = 32;
/// Changes (move, delete) made at once in a bulk action.
const BULK_AT_ONCE: usize = 4;
/// Finished uploads kept in the list (newest first) before the oldest go.
const KEEP_FINISHED: usize = 500;
/// Waits before an upload that failed for a passing reason goes again.
const RETRY_WAITS: [u64; 3] = [5, 20, 60];

const TRANSFERS_FILE: &str = "cloud-transfers.json";

// ── what crosses the boundary ──────────────────────────────────────────────

/// The file a download takes from an account. No secret: which account,
/// and which file in it (`CreateDownloadRequest::cloud_file`). Additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudFileSource {
    pub destination: u32,
    /// Its segments under the account's WebDAV root.
    pub path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

/// An account opened in the explorer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorerAccount {
    pub destination: u32,
    pub label: String,
    pub provider: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub capabilities: ExplorerCapabilities,
    /// Where it opens: the export folder when it is there, else the top.
    pub start: Vec<String>,
    /// The destination's export folder.
    pub export_folder: Vec<String>,
}

/// An item a bulk action names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorerItemRef {
    pub path: Vec<String>,
    pub folder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default)]
    pub checksums: ExplorerChecksums,
}

/// How one item of a bulk action went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorerOutcome {
    pub path: Vec<String>,
    pub ok: bool,
    /// Where it is now (a move).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_path: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExplorerError>,
    /// A delete: it was already gone.
    #[serde(default)]
    pub already_gone: bool,
    /// A folder delete: members the server would not remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<(Vec<String>, u16)>,
}

/// What an upload does when the name is taken.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadConflict {
    /// Upload it beside, under the first free "name (n)".
    #[default]
    KeepBoth,
    /// Leave the file there alone and do not upload this one.
    Skip,
    /// Replace the file there (the user chose to).
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferState {
    Queued,
    Running,
    Verifying,
    /// Failed for a reason that may pass; goes again at `retry_at_unix`.
    Retrying,
    Completed,
    /// A file of that name was there and the user chose Skip.
    Skipped,
    Failed,
    Cancelled,
}

impl TransferState {
    pub fn is_finished(self) -> bool {
        matches!(self, TransferState::Completed | TransferState::Skipped | TransferState::Failed | TransferState::Cancelled)
    }
}

/// One upload, as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferSummary {
    pub id: u64,
    pub batch: u64,
    pub destination: u32,
    /// The file's name at the destination as asked.
    pub name: String,
    pub local_path: String,
    pub folder: Vec<String>,
    pub size: u64,
    /// Bytes sent so far, live: the server's accepted bytes plus what the
    /// request in flight has handed to the network.
    pub sent: u64,
    /// Bytes the server has accepted (what an interruption keeps, on a
    /// server that can continue).
    pub committed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_bps: Option<u64>,
    pub state: TransferState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExplorerError>,
    /// Its name there once uploaded (a "keep both" may have numbered it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_name: Option<String>,
    /// An interruption continues where it stopped (Nextcloud) rather than
    /// starting the file again (generic WebDAV).
    pub resumable: bool,
    pub conflict: UploadConflict,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_unix: Option<u64>,
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_unix: Option<u64>,
}

/// What an upload request queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadsQueued {
    pub batch: u64,
    pub queued: Vec<u64>,
    /// Local paths that could not be queued, and why.
    pub refused: Vec<(String, ExplorerError)>,
}

/// What a download request made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadsQueued {
    pub created: Vec<DownloadId>,
    pub refused: Vec<(Vec<String>, ExplorerError)>,
}

fn err(code: ErrorCode, m: impl Into<String>) -> ExplorerError {
    ExplorerError::new(code, m)
}

// ── the upload queue ───────────────────────────────────────────────────────

/// One upload as it is kept (`cloud-transfers.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    id: u64,
    batch: u64,
    destination: u32,
    local: PathBuf,
    folder: Vec<String>,
    name: String,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<LocalIdentity>,
    #[serde(default)]
    committed: u64,
    #[serde(default)]
    conflict: UploadConflict,
    state: TransferState,
    #[serde(default)]
    attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<ExplorerError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_name: Option<String>,
    /// The provider's session to continue from, sealed (it can grant access).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed_session: Option<String>,
    #[serde(default)]
    resumable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_at_unix: Option<u64>,
    created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_unix: Option<u64>,
    /// Turned by a cancel or a retry: a run that began before it ends without
    /// a say in the upload's state (a cancel then a quick retry must not be
    /// undone by the cancelled run's late end).
    #[serde(default)]
    generation: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    next_batch: u64,
    #[serde(default)]
    uploads: Vec<Record>,
}

/// A running upload's live numbers.
struct Live {
    cancel: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
    /// (bytes, when) the speed was last read at, and the reading.
    speed: (u64, Instant, Option<u64>),
}

#[derive(Default)]
struct Table {
    loaded: bool,
    next_id: u64,
    next_batch: u64,
    uploads: Vec<Record>,
    running: BTreeMap<u64, Live>,
    /// When each upload was last announced.
    announced: BTreeMap<u64, Instant>,
}

/// The explorer's state in the Core.
#[derive(Default)]
pub(crate) struct Explorer {
    table: std::sync::Mutex<Table>,
    /// Bulk actions and listings in flight, by the window's operation id.
    ops: std::sync::Mutex<BTreeMap<u32, Arc<AtomicBool>>>,
    /// One save of the queue at a time.
    saving: tokio::sync::Mutex<()>,
}

impl Explorer {
    fn table(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn summary(r: &Record, live: Option<&Live>) -> TransferSummary {
    let in_flight = live.map_or(0, |l| l.sent.load(Ordering::Relaxed));
    TransferSummary {
        id: r.id,
        batch: r.batch,
        destination: r.destination,
        name: r.name.clone(),
        local_path: r.local.to_string_lossy().into_owned(),
        folder: r.folder.clone(),
        size: r.size,
        sent: if r.state == TransferState::Completed { r.size } else { (r.committed + in_flight).min(r.size) },
        committed: r.committed,
        speed_bps: live.and_then(|l| l.speed.2),
        state: r.state,
        error: r.error.clone(),
        remote_name: r.remote_name.clone(),
        resumable: r.resumable,
        conflict: r.conflict,
        attempts: r.attempts,
        retry_at_unix: r.retry_at_unix,
        created_unix: r.created_unix,
        finished_unix: r.finished_unix,
    }
}

/// Live progress of one upload, into its record.
struct Reporter {
    core: std::sync::Weak<CoreState>,
    id: u64,
    destination: u32,
}

impl voltget_cloud::Progress for Reporter {
    fn phase(&self, phase: Phase) {
        let Some(core) = self.core.upgrade() else { return };
        let mut t = core.explorer.table();
        if let Some(r) = t.uploads.iter_mut().find(|r| r.id == self.id) {
            r.state = if phase == Phase::Verifying { TransferState::Verifying } else { TransferState::Running };
        }
    }
    fn committed(&self, bytes: u64, session: &UploadSession) {
        let Some(core) = self.core.upgrade() else { return };
        let mut t = core.explorer.table();
        if let Some(r) = t.uploads.iter_mut().find(|r| r.id == self.id) {
            r.committed = bytes;
            r.sealed_session = match session {
                UploadSession::None => None,
                s => serde_json::to_vec(s).ok().and_then(|plain| secret::seal(secret::Purpose::CloudUploadSession, &plain).ok()).map(hex::encode),
            };
        }
    }
    fn credentials(&self, creds: &Credentials) {
        let Some(core) = self.core.upgrade() else { return };
        let creds = creds.clone();
        let dest = self.destination;
        tokio::spawn(async move { core.explorer_keep_credentials(dest, &creds).await });
    }
}

fn unseal_session(sealed: &str) -> Option<UploadSession> {
    let bytes = hex::decode(sealed).ok()?;
    serde_json::from_slice(&secret::open(secret::Purpose::CloudUploadSession, &bytes).ok()?).ok()
}

/// The status a failed upload goes to, and whether it is tried again.
fn failed_state(e: &CloudError, conflict: UploadConflict, attempts: u32) -> (TransferState, Option<u64>) {
    match e {
        CloudError::Cancelled => (TransferState::Cancelled, None),
        CloudError::AlreadyExists if conflict == UploadConflict::Skip => (TransferState::Skipped, None),
        e if e.is_transient() && (attempts as usize) <= RETRY_WAITS.len() => {
            let wait = match e {
                CloudError::RateLimited { retry_after_secs: Some(s) } => (*s).max(RETRY_WAITS[attempts.saturating_sub(1) as usize]),
                _ => RETRY_WAITS[attempts.saturating_sub(1) as usize],
            };
            (TransferState::Retrying, Some(unix_now().saturating_add(wait)))
        }
        _ => (TransferState::Failed, None),
    }
}

/// Every file under the local paths given, with the folders it is in below
/// the one given (`a/b/c.txt` from `a`: `["a", "b"]`), bounded.
fn walk_local(paths: &[PathBuf], refused: &mut Vec<(String, ExplorerError)>) -> Vec<(PathBuf, Vec<String>)> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, Vec<String>, usize)> = paths.iter().rev().map(|p| (p.clone(), Vec::new(), 0)).collect();
    while let Some((p, rel, depth)) = stack.pop() {
        if out.len() >= MAX_BATCH {
            refused.push((p.to_string_lossy().into_owned(), err(ErrorCode::TooLarge, format!("more than {MAX_BATCH} files at once"))));
            break;
        }
        let meta = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) => {
                refused.push((p.to_string_lossy().into_owned(), err(ErrorCode::NotFound, format!("it cannot be read: {e}"))));
                continue;
            }
        };
        // A link or a junction is not followed: it could lead anywhere,
        // even round in a circle.
        if meta.file_type().is_symlink() {
            refused.push((p.to_string_lossy().into_owned(), err(ErrorCode::Unsupported, "a link is not followed")));
            continue;
        }
        if meta.is_file() {
            out.push((p, rel));
            continue;
        }
        if meta.is_dir() {
            if depth >= MAX_WALK_DEPTH {
                refused.push((p.to_string_lossy().into_owned(), err(ErrorCode::TooLarge, "the folder is too deep")));
                continue;
            }
            let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            let mut below = rel.clone();
            below.push(name);
            let mut children: Vec<PathBuf> = match std::fs::read_dir(&p) {
                Ok(it) => it.filter_map(|e| e.ok().map(|e| e.path())).collect(),
                Err(e) => {
                    refused.push((p.to_string_lossy().into_owned(), err(ErrorCode::Forbidden, format!("the folder cannot be read: {e}"))));
                    continue;
                }
            };
            children.sort();
            for c in children.into_iter().rev() {
                stack.push((c, below.clone(), depth + 1));
            }
        }
    }
    out
}

impl CoreState {
    // ── the account ─────────────────────────────────────────────────────

    /// The destination's target, credentials and transport, for a Nextcloud
    /// or WebDAV account.
    async fn explorer_parts(&self, destination: u32) -> Result<(Target, Credentials, Arc<dyn CloudTransport>), ExplorerError> {
        let (target, sealed) = {
            let inner = self.inner.lock().await;
            let d = inner.settings.cloud.destinations.iter().find(|d| d.id == destination).ok_or_else(|| err(ErrorCode::NotFound, "the account was removed"))?;
            (d.target.clone(), inner.cloud_secrets.get(&destination).cloned())
        };
        if !matches!(target.provider(), ProviderKind::Nextcloud | ProviderKind::WebDav) {
            return Err(err(ErrorCode::Unsupported, "only Nextcloud and WebDAV accounts can be browsed"));
        }
        let creds = sealed.as_deref().and_then(unseal_credentials).ok_or_else(|| err(ErrorCode::AuthRequired, "this account has no saved sign-in: sign in again"))?;
        let transport = self.cloud_transport(Some(&target));
        Ok((target, creds, transport))
    }

    /// Credentials an explorer call renewed (Nextcloud's user id, learned),
    /// sealed and kept.
    pub(crate) async fn explorer_keep_credentials(&self, destination: u32, creds: &Credentials) {
        let Some(sealed) = seal_credentials(creds) else { return };
        let mut inner = self.inner.lock().await;
        if !inner.settings.cloud.destinations.iter().any(|d| d.id == destination) {
            return;
        }
        inner.cloud_secrets.insert(destination, sealed);
        let _ = save_secrets(&self.config.state_dir, &inner.cloud_secrets);
    }

    /// What a browse call showed of the account's connection: a refused
    /// password is "sign in again", an unreachable server is offline; an
    /// answer of any kind shows the account works.
    async fn explorer_noted<T>(&self, destination: u32, r: &Result<T, ExplorerError>) {
        let outcome = match r {
            Ok(_) => Ok(()),
            Err(e) => match e.code {
                ErrorCode::AuthRequired => Err(CloudError::AuthRequired),
                ErrorCode::Offline => Err(CloudError::Temporary(e.message.clone())),
                ErrorCode::Untrusted => Err(CloudError::Untrusted(e.message.clone())),
                ErrorCode::Cancelled | ErrorCode::InvalidName | ErrorCode::TooLarge => return,
                // The server answered: the account itself works.
                _ => Ok(()),
            },
        };
        self.connection_from_browse(destination, outcome).await;
    }

    /// Run `f` on the account's opened WebDAV, cancellable by `op`.
    async fn with_remote<T, F>(&self, destination: u32, op: Option<u32>, f: F) -> Result<T, ExplorerError>
    where
        F: for<'r> FnOnce(&'r Remote<'r>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, ExplorerError>> + Send + 'r>>,
    {
        let result = async {
            let (target, creds, transport) = self.explorer_parts(destination).await?;
            let cancel = self.explorer_op(op);
            let (remote, renewed) = Remote::open(transport.as_ref(), &target, creds).await?;
            if let Some(c) = renewed {
                self.explorer_keep_credentials(destination, &c).await;
            }
            let remote = remote.abort_with(cancel);
            f(&remote).await
        }
        .await;
        self.explorer_op_done(op);
        self.explorer_noted(destination, &result).await;
        result
    }

    fn explorer_op(&self, op: Option<u32>) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        if let Some(op) = op {
            self.explorer.ops.lock().unwrap_or_else(|e| e.into_inner()).insert(op, flag.clone());
        }
        flag
    }

    fn explorer_op_done(&self, op: Option<u32>) {
        if let Some(op) = op {
            self.explorer.ops.lock().unwrap_or_else(|e| e.into_inner()).remove(&op);
        }
    }

    /// Stop an explorer operation the window started (a listing, a search, a
    /// bulk move or delete): its request in flight ends, and what it had not
    /// begun is not done.
    pub fn explorer_cancel(&self, op: u32) -> bool {
        match self.explorer.ops.lock().unwrap_or_else(|e| e.into_inner()).get(&op) {
            Some(f) => {
                f.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Open an account in the explorer: what its server offers, and where to
    /// start.
    pub async fn explorer_open(&self, destination: u32) -> Result<ExplorerAccount, ExplorerError> {
        let (label, target, account) = {
            let inner = self.inner.lock().await;
            let d = inner.settings.cloud.destinations.iter().find(|d| d.id == destination).ok_or_else(|| err(ErrorCode::NotFound, "the account was removed"))?;
            (d.label.clone(), d.target.clone(), d.account.clone())
        };
        let export_folder = explore::folder_path(&target);
        let ef = export_folder.clone();
        let (capabilities, start) = self
            .with_remote(destination, None, move |r| {
                Box::pin(async move {
                    let caps = r.capabilities().await?;
                    let start = match r.stat(&ef).await {
                        Ok(Some(i)) if i.folder => ef,
                        _ => Vec::new(),
                    };
                    Ok((caps, start))
                })
            })
            .await?;
        Ok(ExplorerAccount { destination, label, provider: target.provider(), account, capabilities, start, export_folder })
    }

    pub async fn explorer_list(&self, destination: u32, path: Vec<String>, op: Option<u32>) -> Result<ExplorerListing, ExplorerError> {
        self.with_remote(destination, op, move |r| Box::pin(async move { r.list(&path).await })).await
    }

    pub async fn explorer_search(&self, destination: u32, under: Vec<String>, query: String, op: Option<u32>) -> Result<Vec<ExplorerItem>, ExplorerError> {
        self.with_remote(destination, op, move |r| Box::pin(async move { r.search(&under, &query).await })).await
    }

    pub async fn explorer_mkdir(&self, destination: u32, parent: Vec<String>, name: String) -> Result<Vec<String>, ExplorerError> {
        self.with_remote(destination, None, move |r| Box::pin(async move { r.mkdir(&parent, name.trim()).await })).await
    }

    pub async fn explorer_rename(&self, destination: u32, path: Vec<String>, folder: bool, name: String) -> Result<Vec<String>, ExplorerError> {
        self.with_remote(destination, None, move |r| Box::pin(async move { r.rename(&path, folder, name.trim()).await })).await
    }

    /// Move each item into `into`, a few at a time. Each item's outcome is
    /// told; nothing is overwritten.
    pub async fn explorer_move(&self, destination: u32, items: Vec<ExplorerItemRef>, into: Vec<String>, op: Option<u32>) -> Result<Vec<ExplorerOutcome>, ExplorerError> {
        if items.len() > MAX_BATCH {
            return Err(err(ErrorCode::TooLarge, format!("more than {MAX_BATCH} items at once")));
        }
        self.with_remote(destination, op, move |r| {
            Box::pin(async move {
                Ok(bulk(items, |it| {
                    let into = into.clone();
                    async move {
                        match r.move_into(&it.path, it.folder, &into).await {
                            Ok(p) => ExplorerOutcome { path: it.path, ok: true, new_path: Some(p), error: None, already_gone: false, refused: Vec::new() },
                            Err(e) => ExplorerOutcome { path: it.path, ok: false, new_path: None, error: Some(e), already_gone: false, refused: Vec::new() },
                        }
                    }
                })
                .await)
            })
        })
        .await
    }

    /// Delete each item (a folder with everything in it), a few at a time,
    /// after the window asked the user. Partial failures are told per item.
    pub async fn explorer_delete(&self, destination: u32, items: Vec<ExplorerItemRef>, op: Option<u32>) -> Result<Vec<ExplorerOutcome>, ExplorerError> {
        if items.len() > MAX_BATCH {
            return Err(err(ErrorCode::TooLarge, format!("more than {MAX_BATCH} items at once")));
        }
        if items.iter().any(|i| i.path.is_empty()) {
            return Err(err(ErrorCode::Forbidden, "the account's top folder cannot be deleted"));
        }
        self.with_remote(destination, op, move |r| {
            Box::pin(async move {
                Ok(bulk(items, |it| async move {
                    match r.delete(&it.path, it.folder).await {
                        Ok(d) if d.removed => ExplorerOutcome { path: it.path, ok: true, new_path: None, error: None, already_gone: d.already_gone, refused: Vec::new() },
                        Ok(d) => ExplorerOutcome {
                            path: it.path,
                            ok: false,
                            new_path: None,
                            error: Some(err(ErrorCode::Locked, format!("{} item(s) in it could not be deleted", d.refused.len().max(1)))),
                            already_gone: false,
                            refused: d.refused,
                        },
                        Err(e) => ExplorerOutcome { path: it.path, ok: false, new_path: None, error: Some(e), already_gone: false, refused: Vec::new() },
                    }
                })
                .await)
            })
        })
        .await
    }

    // ── downloads ───────────────────────────────────────────────────────

    /// Download the items (folders with everything in them) into
    /// `local_dir`, keeping the folders' structure. Each file becomes an
    /// ordinary download; the account's password is never put in one.
    pub async fn explorer_download(&self, destination: u32, items: Vec<ExplorerItemRef>, local_dir: String, op: Option<u32>) -> Result<DownloadsQueued, ExplorerError> {
        let local_dir = local_dir.trim().to_string();
        if local_dir.is_empty() || !Path::new(&local_dir).is_absolute() {
            return Err(err(ErrorCode::InvalidName, "choose a folder on this computer to download to"));
        }
        let mut refused = Vec::new();
        // What to download: the files named, and every file below the
        // folders named.
        let files: Vec<(ExplorerItemRef, Vec<String>, String)> = self
            .with_remote(destination, op, |r| {
                Box::pin(async move {
                    let mut out = Vec::new();
                    let mut walk_refused = Vec::new();
                    for it in items {
                        if out.len() >= MAX_BATCH {
                            walk_refused.push((it.path.clone(), err(ErrorCode::TooLarge, format!("more than {MAX_BATCH} files at once"))));
                            continue;
                        }
                        if !it.folder {
                            explore::check_path(&it.path)?;
                            let url = r.url(&it.path, false);
                            out.push((it, Vec::new(), url));
                            continue;
                        }
                        let base = it.path.len().saturating_sub(1);
                        let mut stack = vec![it.path.clone()];
                        while let Some(dir) = stack.pop() {
                            if dir.len() - base > MAX_WALK_DEPTH {
                                walk_refused.push((dir, err(ErrorCode::TooLarge, "the folder is too deep")));
                                continue;
                            }
                            match r.list(&dir).await {
                                Ok(l) => {
                                    for i in l.items {
                                        if i.folder {
                                            stack.push(i.path);
                                        } else if out.len() < MAX_BATCH {
                                            let rel = i.path[base..i.path.len() - 1].to_vec();
                                            let url = r.url(&i.path, false);
                                            out.push((ExplorerItemRef { path: i.path, folder: false, size: i.size, etag: i.etag, checksums: i.checksums }, rel, url));
                                        } else {
                                            walk_refused.push((i.path, err(ErrorCode::TooLarge, format!("more than {MAX_BATCH} files at once"))));
                                        }
                                    }
                                }
                                Err(e) if e.code == ErrorCode::Cancelled || e.code == ErrorCode::AuthRequired => return Err(e),
                                Err(e) => walk_refused.push((dir, e)),
                            }
                        }
                    }
                    Ok((out, walk_refused))
                })
            })
            .await
            .map(|(out, walk_refused)| {
                refused.extend(walk_refused);
                out
            })?;
        let mut created = Vec::new();
        for (it, rel, url) in files {
            match self.explorer_download_one(destination, url, &it, &local_dir, &rel).await {
                Ok(id) => created.push(id),
                Err(e) => refused.push((it.path, e)),
            }
        }
        Ok(DownloadsQueued { created, refused })
    }

    async fn explorer_download_one(&self, destination: u32, url: String, it: &ExplorerItemRef, local_dir: &str, rel: &[String]) -> Result<DownloadId, ExplorerError> {
        explore::check_path(&it.path)?;
        let Some(name) = it.path.last() else { return Err(err(ErrorCode::InvalidName, "the account's top folder is not a file")) };
        let mut dir = PathBuf::from(local_dir);
        for seg in rel {
            dir.push(voltget_core::naming::sanitise_file_name(seg));
        }
        let mut req = crate::dto::CreateDownloadRequest::new(url, dir.to_string_lossy().into_owned());
        req.file_name = Some(voltget_core::naming::sanitise_file_name(name));
        req.size_hint = it.size;
        // A checksum a client recorded with the file: the finished download
        // is checked against it (it catches a damaged transfer).
        let sum = |algorithm, value: &String| crate::dto::ChecksumSpec { algorithm, value: value.clone(), trust: crate::dto::ChecksumTrust::SameSource };
        req.checksum = it.checksums.sha256.as_ref().map(|v| sum(crate::dto::ChecksumAlgorithm::Sha256, v)).or_else(|| it.checksums.md5.as_ref().map(|v| sum(crate::dto::ChecksumAlgorithm::Md5, v)));
        req.cloud_file = Some(Box::new(CloudFileSource { destination, path: it.path.clone(), size: it.size, etag: it.etag.clone() }));
        self.create_download(req).await.map_err(|e| err(ErrorCode::Failed, e.to_string()))
    }

    /// What a download from an account needs each time it starts: the
    /// `Authorization` for its server's origin and where it may connect.
    /// `Err` with the reason to show when it cannot start.
    pub(crate) async fn cloud_file_context(&self, src: &CloudFileSource, url: &str, ctx: &mut voltget_core::net::context::RequestContext) -> Result<(), String> {
        use voltget_core::net::context::{InsecureRedirects, LocalDestinations};
        explore::check_path(&src.path).map_err(|e| e.message)?;
        let (target, creds, transport) = self.explorer_parts(src.destination).await.map_err(|e| e.message)?;
        let (remote, renewed) = Remote::open(transport.as_ref(), &target, creds).await.map_err(|e| e.message)?;
        if let Some(c) = renewed {
            self.explorer_keep_credentials(src.destination, &c).await;
        }
        // The address must still be this account's file: an account edited
        // to another server (or user) never receives its old files'
        // requests, nor the password with them.
        if remote.url(&src.path, false) != url {
            return Err("the account now points at another server or folder; download the file again from the explorer".into());
        }
        ctx.authorization = remote.authorization();
        ctx.cookie = None;
        ctx.login = None;
        ctx.integrated = None;
        ctx.origin_headers = Vec::new();
        ctx.insecure_redirects = InsecureRedirects::Refuse;
        // Their own server on their own network only with their say-so, and
        // then only the address they typed; otherwise no private or local
        // address, checked on every connection (DNS rebinding included).
        let proxied = self.inner.lock().await.settings.proxy.is_some();
        let here = crate::aims_at_this_computer(url, proxied).await;
        ctx.local_destinations = if target.private_network() {
            LocalDestinations::Allow
        } else if here {
            return Err(crate::cloud::PRIVATE_REFUSED.into());
        } else {
            LocalDestinations::DenyPrivate
        };
        Ok(())
    }

    // ── uploads ─────────────────────────────────────────────────────────

    fn explorer_path(&self) -> PathBuf {
        self.config.state_dir.join(TRANSFERS_FILE)
    }

    /// Read the upload queue the last run left, once. What was running did
    /// not finish: it waits to go again.
    fn explorer_load(&self) {
        let mut t = self.explorer.table();
        if t.loaded {
            return;
        }
        t.loaded = true;
        let saved: Saved = std::fs::read(self.explorer_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        t.next_id = saved.next_id.max(saved.uploads.iter().map(|r| r.id).max().unwrap_or(0));
        t.next_batch = saved.next_batch.max(saved.uploads.iter().map(|r| r.batch).max().unwrap_or(0));
        t.uploads = saved.uploads;
        for r in t.uploads.iter_mut() {
            if matches!(r.state, TransferState::Running | TransferState::Verifying) {
                r.state = TransferState::Queued;
            }
        }
    }

    /// Save the upload queue (sessions sealed), synced before the rename.
    async fn explorer_save(&self) {
        let _one = self.explorer.saving.lock().await;
        let bytes = {
            let t = self.explorer.table();
            serde_json::to_vec(&Saved { next_id: t.next_id, next_batch: t.next_batch, uploads: t.uploads.clone() }).unwrap_or_default()
        };
        let path = self.explorer_path();
        let done = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            let tmp = path.with_extension("tmp");
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &path)
        })
        .await;
        if !matches!(done, Ok(Ok(()))) {
            tracing::warn!("the explorer's upload queue could not be saved");
        }
    }

    /// After a start: the queue the last run left goes on.
    pub(crate) fn explorer_boot(&self) {
        self.explorer_load();
        self.explorer_pump_soon();
    }

    /// At shutdown: running uploads stop where they are; they go on next
    /// time (Nextcloud from its chunks, WebDAV from the start).
    pub(crate) fn explorer_shutdown(&self) {
        for l in self.explorer.table().running.values() {
            l.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Every upload in the list, newest first.
    pub fn explorer_transfers(&self) -> Vec<TransferSummary> {
        self.explorer_load();
        let t = self.explorer.table();
        t.uploads.iter().rev().map(|r| summary(r, t.running.get(&r.id))).collect()
    }

    fn explorer_announce(&self, id: u64, force: bool) {
        let s = {
            let mut t = self.explorer.table();
            let now = Instant::now();
            if !force && t.announced.get(&id).is_some_and(|at| now.duration_since(*at) < Duration::from_millis(250)) {
                return;
            }
            t.announced.insert(id, now);
            let Some(r) = t.uploads.iter().find(|r| r.id == id) else { return };
            summary(r, t.running.get(&id))
        };
        self.emit(crate::CoreEvent::CloudTransfer(s));
    }

    /// Queue local files (folders with everything in them) for upload into
    /// `folder` of the account.
    pub async fn explorer_upload(&self, destination: u32, folder: Vec<String>, local: Vec<String>, conflict: UploadConflict) -> Result<UploadsQueued, ExplorerError> {
        explore::check_path(&folder)?;
        let (target, _, _) = self.explorer_parts(destination).await?;
        self.explorer_load();
        let resumable = target.provider() == ProviderKind::Nextcloud;
        let mut refused = Vec::new();
        if local.len() > MAX_BATCH {
            return Err(err(ErrorCode::TooLarge, format!("more than {MAX_BATCH} files at once")));
        }
        let mut paths = Vec::with_capacity(local.len());
        for l in &local {
            let p = PathBuf::from(l);
            if p.is_absolute() {
                paths.push(p);
            } else {
                refused.push((l.clone(), err(ErrorCode::InvalidName, "a file must be named by its full path")));
            }
        }
        let walked = tokio::task::spawn_blocking(move || {
            let mut refused = Vec::new();
            let files = walk_local(&paths, &mut refused);
            let files: Vec<(PathBuf, Vec<String>, std::io::Result<LocalIdentity>)> = files.into_iter().map(|(p, rel)| {
                let id = LocalIdentity::of(&p, None);
                (p, rel, id)
            }).collect();
            (files, refused)
        })
        .await
        .map_err(|_| err(ErrorCode::Failed, "the files could not be read"))?;
        refused.extend(walked.1);
        let now = unix_now();
        let mut queued = Vec::new();
        let batch = {
            let mut t = self.explorer.table();
            t.next_batch += 1;
            let batch = t.next_batch;
            for (p, rel, identity) in walked.0 {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut remote_folder = folder.clone();
                remote_folder.extend(rel);
                if let Err(e) = explore::check_name(&name).and_then(|_| explore::check_path(&remote_folder)) {
                    refused.push((p.to_string_lossy().into_owned(), e));
                    continue;
                }
                let identity = match identity {
                    Ok(i) => i,
                    Err(e) => {
                        refused.push((p.to_string_lossy().into_owned(), err(ErrorCode::NotFound, format!("it cannot be read: {e}"))));
                        continue;
                    }
                };
                t.next_id += 1;
                let id = t.next_id;
                t.uploads.push(Record {
                    id,
                    batch,
                    destination,
                    local: p,
                    folder: remote_folder,
                    name,
                    size: identity.size,
                    identity: Some(identity),
                    committed: 0,
                    conflict,
                    state: TransferState::Queued,
                    attempts: 0,
                    error: None,
                    remote_name: None,
                    sealed_session: None,
                    resumable,
                    retry_at_unix: None,
                    created_unix: now,
                    finished_unix: None,
                    generation: 0,
                });
                queued.push(id);
            }
            prune_finished(&mut t.uploads);
            batch
        };
        self.explorer_save().await;
        for id in &queued {
            self.explorer_announce(*id, true);
        }
        self.explorer_pump_soon();
        Ok(UploadsQueued { batch, queued, refused })
    }

    /// Stop an upload (running or waiting). A Nextcloud upload's chunks and
    /// a WebDAV upload's temporary file are removed at the server.
    pub async fn explorer_cancel_transfer(&self, id: u64) -> ApiResult<()> {
        self.explorer_load();
        let leftover = {
            let mut t = self.explorer.table();
            if let Some(l) = t.running.get(&id) {
                l.cancel.store(true, Ordering::Relaxed);
            }
            let r = t.uploads.iter_mut().find(|r| r.id == id).ok_or_else(|| CoreApiError::InvalidRequest("no such upload".into()))?;
            if r.state.is_finished() {
                return Ok(());
            }
            r.state = TransferState::Cancelled;
            r.finished_unix = Some(unix_now());
            r.retry_at_unix = None;
            r.generation += 1;
            r.sealed_session.take().map(|s| (r.destination, s, r.folder.clone()))
        };
        if let Some((dest, sealed, folder)) = leftover {
            self.explorer_abandon(dest, &sealed, &folder).await;
        }
        self.explorer_save().await;
        self.explorer_announce(id, true);
        Ok(())
    }

    /// The server-side leftover of an upload that will not finish. Best
    /// effort.
    async fn explorer_abandon(&self, destination: u32, sealed: &str, folder: &[String]) {
        let Some(session) = unseal_session(sealed) else { return };
        let Ok((target, creds, transport)) = self.explorer_parts(destination).await else { return };
        let Ok(target) = Remote::upload_target(&target, folder) else { return };
        tokio::spawn(async move {
            if let Err(e) = voltget_cloud::webdav::abort(transport.as_ref(), &target, &creds, &session).await {
                tracing::info!(code = e.code(), "a cancelled upload's leftover could not be removed from the server");
            }
        });
    }

    /// Try a failed or cancelled upload again (or one waiting to retry, now).
    pub async fn explorer_retry_transfer(&self, id: u64) -> ApiResult<()> {
        self.explorer_load();
        {
            let mut t = self.explorer.table();
            let r = t.uploads.iter_mut().find(|r| r.id == id).ok_or_else(|| CoreApiError::InvalidRequest("no such upload".into()))?;
            if !matches!(r.state, TransferState::Failed | TransferState::Cancelled | TransferState::Retrying) {
                return Ok(());
            }
            r.state = TransferState::Queued;
            r.error = None;
            r.attempts = 0;
            r.retry_at_unix = None;
            r.finished_unix = None;
            r.generation += 1;
        }
        self.explorer_save().await;
        self.explorer_announce(id, true);
        self.explorer_pump_soon();
        Ok(())
    }

    /// Take finished uploads off the list (one account's, or all).
    pub async fn explorer_clear_transfers(&self, destination: Option<u32>) -> usize {
        self.explorer_load();
        let n = {
            let mut t = self.explorer.table();
            let before = t.uploads.len();
            t.uploads.retain(|r| !(r.state.is_finished() && destination.is_none_or(|d| d == r.destination)));
            before - t.uploads.len()
        };
        if n > 0 {
            self.explorer_save().await;
        }
        n
    }

    /// A removed account's uploads stop and are forgotten.
    pub(crate) async fn explorer_forget_destination(&self, destination: u32) {
        self.explorer_load();
        {
            let mut t = self.explorer.table();
            for (id, l) in &t.running {
                if t.uploads.iter().any(|r| r.id == *id && r.destination == destination) {
                    l.cancel.store(true, Ordering::Relaxed);
                }
            }
            t.uploads.retain(|r| r.destination != destination);
        }
        self.explorer_save().await;
    }

    fn explorer_pump_soon(&self) {
        let me = self.me.clone();
        tokio::spawn(async move {
            if let Some(core) = me.upgrade() {
                core.explorer_pump().await;
            }
        });
    }

    /// Start waiting uploads into free slots: at most the Cloud setting's
    /// number at once.
    fn explorer_pump(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
        loop {
            if self.shutting_down.load(Ordering::Relaxed) {
                return;
            }
            let slots = self.inner.lock().await.settings.cloud.concurrency();
            let now = unix_now();
            let next = {
                let mut t = self.explorer.table();
                if t.running.len() >= slots {
                    return;
                }
                let pick = t.uploads.iter().position(|r| (r.state == TransferState::Queued || (r.state == TransferState::Retrying && r.retry_at_unix.is_none_or(|at| at <= now))) && !t.running.contains_key(&r.id));
                let Some(i) = pick else { return };
                let id = t.uploads[i].id;
                let generation = t.uploads[i].generation;
                t.uploads[i].state = TransferState::Running;
                t.uploads[i].retry_at_unix = None;
                t.uploads[i].attempts += 1;
                let committed = t.uploads[i].committed;
                t.running.insert(id, Live { cancel: Arc::new(AtomicBool::new(false)), sent: Arc::new(AtomicU64::new(0)), speed: (committed, Instant::now(), None) });
                (id, generation)
            };
            let (next, generation) = next;
            self.explorer_announce(next, true);
            let me = self.me.clone();
            tokio::spawn(async move {
                if let Some(core) = me.upgrade() {
                    core.explorer_run(next, generation).await;
                }
            });
        }
        })
    }

    /// One upload attempt, start to verified end.
    async fn explorer_run(&self, id: u64, generation: u64) {
        let result = self.explorer_attempt(id).await;
        let (retry_soon, destination) = {
            let mut t = self.explorer.table();
            t.running.remove(&id);
            let Some(r) = t.uploads.iter_mut().find(|r| r.id == id) else { return };
            let destination = r.destination;
            // Cancelled (and perhaps retried) by the user while it ran: this
            // run's end says nothing about the upload now.
            if r.generation != generation || r.state == TransferState::Cancelled {
                (false, None)
            } else {
                match &result {
                    Ok(v) => {
                        r.state = TransferState::Completed;
                        r.committed = r.size;
                        r.remote_name = Some(v.remote.name.clone());
                        r.error = None;
                        r.sealed_session = None;
                        r.finished_unix = Some(unix_now());
                    }
                    Err(e) => {
                        let shutdown = self.shutting_down.load(Ordering::Relaxed);
                        if shutdown && *e == CloudError::Cancelled {
                            // Stopped by the shutdown: it goes on next time.
                            r.state = TransferState::Queued;
                            r.attempts = r.attempts.saturating_sub(1);
                        } else {
                            let (state, retry) = failed_state(e, r.conflict, r.attempts);
                            r.state = state;
                            r.retry_at_unix = retry;
                            r.error = Some(ExplorerError::from(e.clone()));
                            if e == &CloudError::LocalFileChanged {
                                r.error = Some(err(ErrorCode::Failed, "the file on this computer changed after the upload began; upload it again"));
                            }
                            if state.is_finished() {
                                r.finished_unix = Some(unix_now());
                                if state != TransferState::Cancelled {
                                    // A failed upload's leftover goes; a
                                    // retried one keeps its chunks.
                                    r.sealed_session = None;
                                }
                            }
                        }
                    }
                }
                (r.state == TransferState::Retrying, Some(destination))
            }
        };
        let Some(destination) = destination else {
            self.explorer_pump().await;
            return;
        };
        match &result {
            Ok(_) => self.connection_from_browse(destination, Ok(())).await,
            Err(e) if matches!(e, CloudError::AuthRequired | CloudError::Untrusted(_)) || e.is_transient() => self.connection_from_browse(destination, Err(e.clone())).await,
            Err(_) => {}
        }
        self.explorer_save().await;
        self.explorer_announce(id, true);
        if retry_soon {
            let me = self.me.clone();
            let wait = self.explorer.table().uploads.iter().find(|r| r.id == id).and_then(|r| r.retry_at_unix).map_or(5, |at| at.saturating_sub(unix_now()).max(1));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                if let Some(core) = me.upgrade() {
                    core.explorer_pump().await;
                }
            });
        }
        self.explorer_pump().await;
    }

    async fn explorer_attempt(&self, id: u64) -> Result<voltget_cloud::Verified, CloudError> {
        let (record, cancel, sent) = {
            let t = self.explorer.table();
            let r = t.uploads.iter().find(|r| r.id == id).cloned().ok_or(CloudError::Cancelled)?;
            let l = t.running.get(&id).ok_or(CloudError::Cancelled)?;
            (r, l.cancel.clone(), l.sent.clone())
        };
        let (target, creds, transport) = self.explorer_parts(record.destination).await.map_err(|e| match e.code {
            ErrorCode::AuthRequired => CloudError::AuthRequired,
            _ => CloudError::NotConfigured(e.message),
        })?;
        let upload_target = Remote::upload_target(&target, &record.folder).map_err(|e| CloudError::InvalidDestination(e.message))?;
        let identity = record.identity.clone().ok_or_else(|| CloudError::LocalFile("the file was not read when it was queued".into()))?;
        let session = record.sealed_session.as_deref().and_then(unseal_session).unwrap_or_default();
        let mut export = Export::new(upload_target, creds, record.local.clone(), record.name.clone(), identity, session, record.committed, cancel);
        export.endpoints = self.cloud_endpoints();
        export.conflict = if record.conflict == UploadConflict::Skip { Conflict::Fail } else { Conflict::KeepBoth };
        export.overwrite = record.conflict == UploadConflict::Replace;
        export.sent = Some(sent);
        export.abort_requests = true;
        // One upload limit for exports and explorer uploads together.
        self.cloud_pacer.set(self.inner.lock().await.settings.cloud.upload_limit_bps);
        export.pacer = Some(self.cloud_pacer.clone());
        if let Some(chunk) = self.config.cloud_chunk_override {
            export.chunk_override = Some(chunk);
        }
        let reporter = Reporter { core: self.me.clone(), id, destination: record.destination };
        // The window hears of it four times a second while it runs.
        let ticker = {
            let me = self.me.clone();
            tokio::spawn(async move {
                let mut saved = Instant::now();
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let Some(core) = me.upgrade() else { return };
                    core.explorer_tick(id);
                    // The session (chunks the server has) is saved as it
                    // grows, so a crash keeps them.
                    if saved.elapsed() >= Duration::from_secs(2) {
                        core.explorer_save().await;
                        saved = Instant::now();
                    }
                }
            })
        };
        tracing::info!(id, provider = %target.provider(), "an explorer upload started");
        let result = export.run(transport.as_ref(), &reporter).await;
        ticker.abort();
        match &result {
            Ok(_) => tracing::info!(id, "an explorer upload was verified at the server"),
            Err(e) => tracing::info!(id, code = e.code(), "an explorer upload stopped"),
        }
        result
    }

    /// Read a running upload's speed and tell the window.
    fn explorer_tick(&self, id: u64) {
        {
            let mut t = self.explorer.table();
            let committed = t.uploads.iter().find(|r| r.id == id).map_or(0, |r| r.committed);
            let Some(l) = t.running.get_mut(&id) else { return };
            let now = Instant::now();
            let bytes = committed + l.sent.load(Ordering::Relaxed);
            let (last, at, prev) = l.speed;
            let dt = now.duration_since(at).as_secs_f64();
            if dt >= 0.9 {
                let inst = (bytes.saturating_sub(last) as f64 / dt) as u64;
                // Smoothed, so one slow second does not swing it.
                let bps = prev.map_or(inst, |p| (p * 3 + inst) / 4);
                l.speed = (bytes, now, Some(bps));
            }
        }
        self.explorer_announce(id, false);
    }
}

/// Run `f` on each item, [`BULK_AT_ONCE`] at a time, in the items' order.
async fn bulk<F, Fut>(items: Vec<ExplorerItemRef>, f: F) -> Vec<ExplorerOutcome>
where
    F: Fn(ExplorerItemRef) -> Fut,
    Fut: std::future::Future<Output = ExplorerOutcome>,
{
    let mut out = Vec::with_capacity(items.len());
    let mut it = items.into_iter();
    loop {
        let chunk: Vec<ExplorerItemRef> = it.by_ref().take(BULK_AT_ONCE).collect();
        if chunk.is_empty() {
            return out;
        }
        let futs: Vec<Fut> = chunk.into_iter().map(&f).collect();
        out.extend(join_all(futs).await);
    }
}

/// Every future, run together, in order.
async fn join_all<Fut: std::future::Future>(futs: Vec<Fut>) -> Vec<Fut::Output> {
    let mut futs: Vec<std::pin::Pin<Box<Fut>>> = futs.into_iter().map(Box::pin).collect();
    let mut done: Vec<Option<Fut::Output>> = (0..futs.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in futs.iter_mut().enumerate() {
            if done[i].is_none() {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => done[i] = Some(v),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    done.into_iter().map(|v| v.expect("every future finished")).collect()
}

/// Keep the newest finished uploads, at most [`KEEP_FINISHED`].
fn prune_finished(uploads: &mut Vec<Record>) {
    let finished = uploads.iter().filter(|r| r.state.is_finished()).count();
    if finished <= KEEP_FINISHED {
        return;
    }
    let mut drop = finished - KEEP_FINISHED;
    uploads.retain(|r| {
        if drop > 0 && r.state.is_finished() {
            drop -= 1;
            false
        } else {
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_upload_retries_only_for_what_may_pass_and_only_a_few_times() {
        let t = |e: CloudError, c: UploadConflict, n: u32| failed_state(&e, c, n).0;
        assert_eq!(t(CloudError::Temporary("x".into()), UploadConflict::KeepBoth, 1), TransferState::Retrying);
        assert_eq!(t(CloudError::Temporary("x".into()), UploadConflict::KeepBoth, 4), TransferState::Failed, "three retries, then the user decides");
        assert_eq!(t(CloudError::AuthRequired, UploadConflict::KeepBoth, 1), TransferState::Failed);
        assert_eq!(t(CloudError::AlreadyExists, UploadConflict::Skip, 1), TransferState::Skipped);
        assert_eq!(t(CloudError::AlreadyExists, UploadConflict::KeepBoth, 1), TransferState::Failed);
        assert_eq!(t(CloudError::Cancelled, UploadConflict::KeepBoth, 1), TransferState::Cancelled);
        let (_, at) = failed_state(&CloudError::RateLimited { retry_after_secs: Some(40) }, UploadConflict::KeepBoth, 1);
        assert!(at.is_some_and(|at| at >= unix_now() + 39), "a server's wait is kept to");
    }

    #[test]
    fn a_local_walk_keeps_the_structure_and_follows_no_links() {
        let root = std::env::temp_dir().join(format!("voltget-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Album/Disc 1")).unwrap();
        std::fs::write(root.join("Album/cover.jpg"), b"c").unwrap();
        std::fs::write(root.join("Album/Disc 1/01 – été.flac"), b"m").unwrap();
        std::fs::write(root.join("single.txt"), b"s").unwrap();
        let mut refused = Vec::new();
        let got = walk_local(&[root.join("Album"), root.join("single.txt"), root.join("missing.bin")], &mut refused);
        let rel: Vec<(String, Vec<String>)> = got.iter().map(|(p, r)| (p.file_name().unwrap().to_string_lossy().into_owned(), r.clone())).collect();
        assert_eq!(rel, vec![("01 – été.flac".to_string(), vec!["Album".to_string(), "Disc 1".to_string()]), ("cover.jpg".into(), vec!["Album".into()]), ("single.txt".into(), vec![])]);
        assert_eq!(refused.len(), 1, "the missing one is told");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finished_uploads_are_pruned_oldest_first_and_unfinished_never() {
        let r = |id: u64, state: TransferState| Record {
            id,
            batch: 1,
            destination: 1,
            local: PathBuf::new(),
            folder: Vec::new(),
            name: String::new(),
            size: 0,
            identity: None,
            committed: 0,
            conflict: UploadConflict::KeepBoth,
            state,
            attempts: 0,
            error: None,
            remote_name: None,
            sealed_session: None,
            resumable: false,
            retry_at_unix: None,
            created_unix: 0,
            finished_unix: None,
            generation: 0,
        };
        let mut v: Vec<Record> = (0..KEEP_FINISHED as u64 + 3).map(|i| r(i, TransferState::Completed)).collect();
        v.insert(1, r(9_999, TransferState::Queued));
        prune_finished(&mut v);
        assert_eq!(v.iter().filter(|r| r.state.is_finished()).count(), KEEP_FINISHED);
        assert!(v.iter().any(|r| r.id == 9_999));
        assert!(!v.iter().any(|r| r.id == 0), "the oldest went");
    }
}
