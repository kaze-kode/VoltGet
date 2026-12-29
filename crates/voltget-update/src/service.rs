// SPDX-License-Identifier: AGPL-3.0-only
//! The update state machine.
//!
//! ```text
//!   Idle ─► Checking ─► UpToDate
//!               │
//!               └─► Available ─► Downloading ─► Verifying ─► Ready ─► Installing
//!                                     │              │          │
//!                                     └──── Failed ◄─┴──────────┘
//! ```
//!
//! One operation at a time: a check while a check or a download is running
//! returns the state as it is rather than starting a second one. Nothing
//! here polls; the shell calls [`UpdateService::check`] when
//! [`UpdateService::next_check_in`] says it is due, and the user calls it
//! whenever they like.
//!
//! **What survives a restart** (`updater.json`, next to the job store): the
//! automatic-check setting, when the last check succeeded, the release that
//! was found (its normalized fields, never the response body), the staged
//! package's identity, and whether the user had asked for the download or
//! handed a version to the installer. On start, [`UpdateService::restore`]:
//!
//! * a check that was running is simply forgotten;
//! * a partial download of the release still on offer is kept, with the
//!   server's version tag it was fetched under, and resumed if the user had
//!   asked for it; any other partial download is deleted (see
//!   [`run_download`](UpdateService::download) for what makes a resumed
//!   package trustworthy);
//! * a staged package is verified again before it is offered as Ready;
//! * a version handed to the installer that is now running means the update
//!   took; one that is not means it did not, and the package is offered
//!   again.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};

use crate::manifest::{self, Release, Rules, Target, MAX_MANIFEST_BYTES, MAX_PACKAGE_BYTES};
use crate::source::{Channel, UpdateSource};
use crate::stage::{StagedPackage, Staging};
use crate::verify::TrustedKey;
use crate::version::AppVersion;
use crate::{Asset, FaultCode, NetFault, Resume, Transport, UpdateError};

/// Longest `updater.json` read back.
const MAX_STATE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    Ready,
    Installing,
    Failed,
}

/// How much VoltGet does about updates by itself. The user's choice, kept in
/// `updater.json` and so across updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    /// Check, download, and install once nothing is running, where the
    /// system lets a program update itself unasked
    /// ([`ServiceConfig::unattended_install`]); elsewhere as [`Download`](Self::Download).
    Automatic,
    /// Check and download; ask before installing. On a metered connection as
    /// [`Notify`](Self::Notify): what costs money waits for the user.
    Download,
    /// Check and say so.
    #[default]
    Notify,
    /// Only when the user asks.
    Manual,
}

impl UpdateMode {
    fn checks(self) -> bool {
        self != UpdateMode::Manual
    }
    fn downloads(self) -> bool {
        matches!(self, UpdateMode::Automatic | UpdateMode::Download)
    }
}

/// How long "Remind me later" lasts. Under a day, so the check a day later
/// finds it over.
const REMIND_AFTER: Duration = Duration::from_secs(20 * 60 * 60);

/// A release as the UI sees it: no URL, no signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub published: Option<String>,
    pub notes: String,
    pub size: Option<u64>,
}

/// Something the user may want to hear about even with VoltGet hidden.
/// Present in exactly the status that reports the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateNotice {
    /// Found by an automatic check, the first time for this version.
    Available,
    /// Downloaded and verified.
    Ready,
    /// A download, verification or installation failed.
    Failed,
}

/// Everything the UI shows about updating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub state: UpdateState,
    /// This build has an update source and a key.
    pub configured: bool,
    pub current_version: String,
    pub release: Option<ReleaseInfo>,
    pub received: u64,
    pub total: Option<u64>,
    pub fault: Option<FaultCode>,
    /// The fault is a failure of trust.
    pub security: bool,
    pub last_checked_unix: Option<u64>,
    /// `mode` is not `manual`.
    pub auto_check: bool,
    pub mode: UpdateMode,
    /// The user said Later to this release, this session.
    pub dismissed: bool,
    /// Install once no download, extraction or scan is running.
    pub waiting_for_idle: bool,
    /// The running version was installed by the updater since last time.
    pub just_updated: bool,
    /// The last check was the user's.
    pub manual: bool,
    pub notice: Option<UpdateNotice>,
    /// Changes with every status, so a listener can tell two apart.
    pub seq: u64,
}

pub struct ServiceConfig {
    pub current: AppVersion,
    pub channel: Channel,
    /// What this installation is, and so which releases fit it.
    pub target: Target,
    /// Where a build number decides what is newer (Android's version code):
    /// this build's.
    pub current_build: Option<u64>,
    /// Whether this installation can be updated with nobody there: no
    /// password, no system question.
    pub unattended_install: bool,
    pub source: Option<Arc<dyn UpdateSource>>,
    /// Asked only when `source` cannot be reached or has nothing.
    pub mirror: Option<Arc<dyn UpdateSource>>,
    pub key: Option<TrustedKey>,
    /// Where `updater.json` lives; the staging folder is `updates` in it.
    pub dir: PathBuf,
    pub check_timeout: Duration,
    /// A download fails if nothing arrives for this long.
    pub idle_timeout: Duration,
    /// Between automatic checks.
    pub check_interval: Duration,
    /// After an automatic check fails.
    pub retry_after_failure: Duration,
}

impl ServiceConfig {
    pub fn new(current: AppVersion, dir: impl Into<PathBuf>) -> Self {
        Self {
            current,
            channel: Channel::Stable,
            target: Target::WINDOWS_X64,
            current_build: None,
            unattended_install: true,
            source: None,
            mirror: None,
            key: None,
            dir: dir.into(),
            check_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(60),
            check_interval: Duration::from_secs(24 * 60 * 60),
            retry_after_failure: Duration::from_secs(6 * 60 * 60),
        }
    }

    fn rules<'a>(&'a self, source: &'a dyn UpdateSource) -> Rules<'a> {
        Rules {
            target: self.target,
            channel: self.channel.id(),
            primary: source.asset_policy(),
            mirror: self.mirror.as_ref().map(|m| m.asset_policy()),
        }
    }

    /// Whether `r` would be an update here. Another build of the same
    /// version is not, except where the system itself goes by build number.
    fn newer(&self, r: &Release) -> bool {
        match self.current_build {
            Some(current) => r.version >= self.current && r.build_number.is_some_and(|b| b > current),
            None => r.version > self.current,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReleaseRecord {
    version: String,
    build: Option<String>,
    build_number: Option<u64>,
    serial: u64,
    published: Option<String>,
    notes: String,
    url: String,
    mirror_url: Option<String>,
    signature: String,
    size: u64,
    sha256: String,
}

/// A partial download that may be resumed: the release it is a part of, and
/// the version tag the server sent it under. The bytes are in the staging
/// folder's one resumable name for that version; nothing here names a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PartialRecord {
    version: String,
    url: String,
    sha256: String,
    size: u64,
    validator: String,
}

impl PartialRecord {
    fn of(r: &Release, url: &str, validator: &str) -> Self {
        Self {
            version: r.version.to_string(),
            url: url.to_string(),
            sha256: r.asset.sha256.clone(),
            size: r.asset.size,
            validator: validator.to_string(),
        }
    }

    /// A part of exactly this release: the same version, content and size,
    /// from an address it still names. A re-published package (another
    /// SHA-256) makes an old part worthless.
    fn belongs_to(&self, r: &Release) -> bool {
        self.version == r.version.to_string()
            && (self.url == r.asset.url || Some(&self.url) == r.asset.mirror_url.as_ref())
            && self.sha256 == r.asset.sha256
            && self.size == r.asset.size
    }
}

/// A download failure that leaves what arrived worth resuming: the network,
/// not the package or the disk.
fn worth_resuming(f: &NetFault) -> bool {
    matches!(f.code(), FaultCode::Offline | FaultCode::Timeout | FaultCode::ServerError | FaultCode::RateLimited)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Persisted {
    #[serde(default = "yes")]
    auto_check: bool,
    /// Absent in a file from before there were four choices: `auto_check`
    /// says which of two it was.
    #[serde(default)]
    mode: Option<UpdateMode>,
    /// The highest manifest serial accepted: nothing older is, again.
    #[serde(default)]
    serial: u64,
    /// When "Remind me later" is over.
    #[serde(default)]
    remind_unix: Option<u64>,
    #[serde(default)]
    last_check_unix: Option<u64>,
    #[serde(default)]
    available: Option<ReleaseRecord>,
    /// The version whose package is staged and was verified.
    #[serde(default)]
    staged: Option<String>,
    /// The user asked for this version's download.
    #[serde(default)]
    download_requested: Option<String>,
    /// This version was handed to the installer.
    #[serde(default)]
    installing: Option<String>,
    /// And its build number, where that is what counts.
    #[serde(default)]
    installing_build: Option<u64>,
    /// The "available" notice was shown for this version.
    #[serde(default)]
    announced: Option<String>,
    /// A partial download that may be resumed.
    #[serde(default)]
    partial: Option<PartialRecord>,
}

fn yes() -> bool {
    true
}

impl Default for Persisted {
    fn default() -> Self {
        Self {
            auto_check: true,
            mode: None,
            serial: 0,
            remind_unix: None,
            last_check_unix: None,
            available: None,
            staged: None,
            download_requested: None,
            installing: None,
            installing_build: None,
            announced: None,
            partial: None,
        }
    }
}

impl Persisted {
    fn mode(&self) -> UpdateMode {
        self.mode.unwrap_or(if self.auto_check { UpdateMode::Notify } else { UpdateMode::Manual })
    }
}

/// How one transfer of the package ended.
enum Moved {
    Whole(PathBuf, u64),
    /// This address is unavailable and there is another.
    Elsewhere,
    /// Failed (already reported), or superseded.
    Over,
}

struct Machine {
    state: UpdateState,
    release: Option<Release>,
    received: u64,
    total: Option<u64>,
    fault: Option<FaultCode>,
    manual: bool,
    dismissed: bool,
    waiting_for_idle: bool,
    just_updated: bool,
    notice: Option<UpdateNotice>,
    /// When the last automatic check failed, for its back-off.
    failed_attempt: Option<tokio::time::Instant>,
    /// When the last check succeeded in this run. Within a run, timing is
    /// the runtime's clock; the stored wall-clock time is for the next run.
    checked_at: Option<tokio::time::Instant>,
    last_emit: Option<(Instant, u64)>,
    /// The download attempt that may change the state. A cancelled or
    /// superseded attempt's task changes nothing when it finishes.
    attempt: u64,
    seq: u64,
    persisted: Persisted,
}

/// The updater. Cheap to create; [`restore`](Self::restore) does the disk
/// work once the app is up.
pub struct UpdateService {
    cfg: ServiceConfig,
    transport: Arc<dyn Transport>,
    m: Mutex<Machine>,
    tx: watch::Sender<UpdateStatus>,
    download: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Woken when the automatic-check setting changes, so the shell's timer
    /// recomputes rather than waiting out an old delay.
    wake: Notify,
}

/// A number unique to one download attempt, for its partial file's name.
fn attempt_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    nanos ^ NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed).rotate_left(48)
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl ReleaseRecord {
    fn from_release(r: &Release) -> Self {
        Self {
            version: r.version.to_string(),
            build: r.build.clone(),
            build_number: r.build_number,
            serial: r.serial,
            published: r.published.clone(),
            notes: r.notes.clone(),
            url: r.asset.url.clone(),
            mirror_url: r.asset.mirror_url.clone(),
            signature: r.asset.signature.clone(),
            size: r.asset.size,
            sha256: r.asset.sha256.clone(),
        }
    }

    /// Back to a release, re-applying today's rules to yesterday's record.
    fn to_release(&self, rules: &Rules) -> Option<Release> {
        let version = AppVersion::parse(&self.version).ok()?;
        rules.primary.check(&self.url, rules.target.suffix).ok()?;
        let mirror_url = match (&self.mirror_url, rules.mirror) {
            (Some(u), Some(policy)) => {
                policy.check(u, rules.target.suffix).ok()?;
                Some(u.clone())
            }
            _ => None,
        };
        let sig_ok = !self.signature.is_empty() && self.signature.len() <= manifest::MAX_SIGNATURE_LEN;
        let size_ok = self.size > 0 && self.size <= MAX_PACKAGE_BYTES;
        (sig_ok && size_ok && manifest::is_sha256(&self.sha256)).then(|| Release {
            version,
            build: self.build.clone(),
            build_number: self.build_number,
            serial: self.serial,
            published: self.published.clone(),
            notes: manifest::clean_notes(&self.notes),
            asset: Asset {
                url: self.url.clone(),
                mirror_url,
                signature: self.signature.clone(),
                size: self.size,
                sha256: self.sha256.clone(),
            },
        })
    }
}

impl UpdateService {
    pub fn new(cfg: ServiceConfig, transport: Arc<dyn Transport>) -> Arc<Self> {
        let persisted = load(&cfg.dir).unwrap_or_default();
        let m = Machine {
            state: UpdateState::Idle,
            release: None,
            received: 0,
            total: None,
            fault: None,
            manual: false,
            dismissed: false,
            waiting_for_idle: false,
            just_updated: false,
            notice: None,
            failed_attempt: None,
            checked_at: None,
            last_emit: None,
            attempt: 0,
            seq: 0,
            persisted,
        };
        let first = Self::snapshot(&cfg, &m);
        let (tx, _) = watch::channel(first);
        Arc::new(Self { cfg, transport, m: Mutex::new(m), tx, download: Mutex::new(None), wake: Notify::new() })
    }

    pub fn configured(&self) -> bool {
        self.cfg.source.is_some() && self.cfg.key.is_some()
    }

    pub fn current_version(&self) -> &AppVersion {
        &self.cfg.current
    }

    fn staging(&self) -> crate::Result<Staging> {
        Staging::open(self.cfg.dir.join("updates"), self.cfg.target)
    }

    fn snapshot(cfg: &ServiceConfig, m: &Machine) -> UpdateStatus {
        UpdateStatus {
            state: m.state,
            configured: cfg.source.is_some() && cfg.key.is_some(),
            current_version: cfg.current.to_string(),
            release: m.release.as_ref().map(|r| ReleaseInfo {
                version: r.version.to_string(),
                published: r.published.clone(),
                notes: r.notes.clone(),
                size: Some(r.asset.size),
            }),
            received: m.received,
            total: m.total,
            fault: m.fault,
            security: m.fault.is_some_and(FaultCode::is_security),
            last_checked_unix: m.persisted.last_check_unix,
            auto_check: m.persisted.mode().checks(),
            mode: m.persisted.mode(),
            dismissed: m.dismissed,
            waiting_for_idle: m.waiting_for_idle,
            just_updated: m.just_updated,
            manual: m.manual,
            notice: m.notice,
            seq: m.seq,
        }
    }

    /// Publish the machine's state; the notice goes out once.
    fn emit(&self, m: &mut Machine) {
        m.seq += 1;
        let status = Self::snapshot(&self.cfg, m);
        m.notice = None;
        self.tx.send_replace(status);
    }

    fn save(&self, m: &Machine) {
        if let Err(e) = store(&self.cfg.dir, &m.persisted) {
            tracing::warn!(error = %e, "could not save the updater state");
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.tx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<UpdateStatus> {
        self.tx.subscribe()
    }

    /// Resolves when the automatic-check setting changes.
    pub async fn settings_changed(&self) {
        self.wake.notified().await
    }

    /// Recover from the last run. Call once, after start-up.
    pub async fn restore(self: &Arc<Self>) {
        let me = self.clone();
        let applied = tokio::task::spawn_blocking(move || me.restore_blocking()).await.unwrap_or(false);
        if !applied {
            return;
        }
        let (resume, unasked) = {
            let m = self.m.lock().unwrap();
            let resume = m.state == UpdateState::Available
                && m.persisted.download_requested.is_some()
                && m.persisted.download_requested == m.release.as_ref().map(|r| r.version.to_string());
            (resume, m.persisted.mode().downloads())
        };
        if resume && (!unasked || self.transport.unmetered().await) {
            tracing::info!("restarting the update download VoltGet closed on");
            self.download();
        }
    }

    /// Returns whether the recovery was applied: it is not if the user has
    /// already checked, downloaded or otherwise acted since start-up — what
    /// they did is newer than what the last run left.
    fn restore_blocking(&self) -> bool {
        let staging = self.staging().ok();
        // Verify outside the lock: hashing a package takes a moment, and
        // everything else waits on the lock.
        let (seq, pending) = {
            let m = self.m.lock().unwrap();
            if m.state != UpdateState::Idle {
                return false;
            }
            let staged = m.persisted.staged.clone();
            let release = match (&self.cfg.source, &m.persisted.available) {
                (Some(s), Some(rec)) => rec.to_release(&self.cfg.rules(s.as_ref())),
                _ => None,
            };
            (m.seq, (staged, release))
        };
        let verified = match (&pending.1, &pending.0, &staging, &self.cfg.key) {
            (Some(r), Some(staged), Some(staging), Some(key)) if *staged == r.version.to_string() => {
                match staging.open_verified(&r.version, &r.asset, key) {
                    Ok(package) => {
                        drop(package);
                        true
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "the staged update no longer verifies; it is discarded");
                        false
                    }
                }
            }
            _ => false,
        };
        let mut m = self.m.lock().unwrap();
        if m.seq != seq || m.state != UpdateState::Idle {
            tracing::info!("the user acted before recovery finished; the last run's state is not applied");
            return false;
        }
        let current = self.cfg.current.clone();

        // Handed to the installer last time.
        let build = m.persisted.installing_build.take();
        if let Some(v) = m.persisted.installing.take().and_then(|v| AppVersion::parse(&v).ok()) {
            let took = match (self.cfg.current_build, build) {
                (Some(now), Some(b)) => now >= b,
                _ => current >= v,
            };
            if took {
                tracing::info!(version = %v, "the update was installed");
                m.just_updated = true;
                m.persisted.available = None;
                m.persisted.staged = None;
                m.persisted.download_requested = None;
            } else {
                tracing::warn!(version = %v, "the installer ran but this is still the old version");
                m.fault = Some(FaultCode::InstallFailed);
            }
        }

        let release = if m.persisted.available.is_some() { pending.1 } else { None };
        let release = release.filter(|r| self.cfg.newer(r));
        let ready = verified && release.is_some();
        if !ready {
            m.persisted.staged = None;
        }
        // A partial download is kept only for the release still on offer, and
        // only while nothing is staged for it.
        let partial_kept = !ready
            && match (&m.persisted.partial, &release) {
                (Some(p), Some(r)) => p.belongs_to(r),
                _ => false,
            };
        if !partial_kept {
            m.persisted.partial = None;
        }
        if let Some(staging) = &staging {
            let kept = if ready { release.as_ref().map(|r| &r.version) } else { None };
            let partial = if partial_kept { release.as_ref().map(|r| &r.version) } else { None };
            let removed = staging.sweep_keeping(kept, partial);
            if removed > 0 {
                tracing::info!(removed, "removed old update files");
            }
        }

        match release {
            Some(r) => {
                m.total = Some(r.asset.size);
                // Not after an installer that failed: that would try again at
                // every start.
                m.waiting_for_idle = ready && self.installs_itself(&m) && m.fault != Some(FaultCode::InstallFailed);
                m.state = if ready { UpdateState::Ready } else { UpdateState::Available };
                m.release = Some(r);
                if !ready && m.fault == Some(FaultCode::InstallFailed) {
                    m.fault = None;
                }
            }
            None => {
                m.persisted.available = None;
                m.persisted.download_requested = None;
                m.fault = None;
                m.state = if m.persisted.last_check_unix.is_some() { UpdateState::UpToDate } else { UpdateState::Idle };
            }
        }
        self.save(&m);
        self.emit(&mut m);
        true
    }

    /// How long until an automatic check is due, or `None` when automatic
    /// checks are off or impossible. Zero means now.
    pub fn next_check_in(&self) -> Option<Duration> {
        if !self.configured() {
            return None;
        }
        let m = self.m.lock().unwrap();
        if !m.persisted.mode().checks() {
            return None;
        }
        if let Some(failed) = m.failed_attempt {
            return Some(self.cfg.retry_after_failure.saturating_sub(failed.elapsed()));
        }
        if let Some(at) = m.checked_at {
            return Some(self.cfg.check_interval.saturating_sub(at.elapsed()));
        }
        let Some(last) = m.persisted.last_check_unix else { return Some(Duration::ZERO) };
        let since = Duration::from_secs(now_unix().saturating_sub(last));
        Some(self.cfg.check_interval.saturating_sub(since))
    }

    /// Whether a Ready update is installed without asking.
    fn installs_itself(&self, m: &Machine) -> bool {
        m.persisted.mode() == UpdateMode::Automatic && self.cfg.unattended_install
    }

    /// Run the automatic checks for as long as VoltGet runs: wait
    /// `first_after` (start-up is left alone), check once for this start,
    /// then sleep until each check is due and make it. Nothing polls: the only wake-ups are a due check
    /// and a change of the setting. A due check the service declines —
    /// busy downloading, or an update already Ready — is looked at again
    /// after `busy_retry`, not immediately.
    pub async fn run_schedule(self: Arc<Self>, first_after: Duration, busy_retry: Duration) {
        tokio::time::sleep(first_after).await;
        if self.next_check_in().is_some() {
            self.check(false).await;
        }
        loop {
            match self.next_check_in() {
                None => self.settings_changed().await,
                Some(wait) if wait.is_zero() => {
                    self.check(false).await;
                    if self.next_check_in() == Some(Duration::ZERO) {
                        tokio::select! {
                            _ = tokio::time::sleep(busy_retry) => {}
                            _ = self.settings_changed() => {}
                        }
                    }
                }
                Some(wait) => {
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = self.settings_changed() => {}
                    }
                }
            }
        }
    }

    /// The user's choice of how much happens by itself. What is already known
    /// is acted on now: a found release is downloaded, a ready one waits to
    /// be installed.
    pub fn set_mode(self: &Arc<Self>, mode: UpdateMode) -> UpdateStatus {
        let start = {
            let mut m = self.m.lock().unwrap();
            m.persisted.mode = Some(mode);
            m.persisted.auto_check = mode.checks();
            m.waiting_for_idle = m.state == UpdateState::Ready && self.installs_itself(&m);
            self.save(&m);
            self.emit(&mut m);
            mode.downloads() && m.state == UpdateState::Available
        };
        self.wake.notify_waiters();
        if start {
            let me = self.clone();
            tokio::spawn(async move {
                if me.transport.unmetered().await && me.status().mode.downloads() {
                    me.download();
                }
            });
        }
        self.status()
    }

    /// Automatic checks on or off, for a surface with one switch.
    pub fn set_auto_check(self: &Arc<Self>, on: bool) {
        let mode = self.m.lock().unwrap().persisted.mode();
        self.set_mode(match (on, mode) {
            (false, _) => UpdateMode::Manual,
            (true, UpdateMode::Manual) => UpdateMode::Notify,
            (true, other) => other,
        });
    }

    /// Fetch and verify the manifest: from the source, or from the fallback
    /// if the source is unavailable. An answer that is wrong is final.
    async fn find(&self, source: &dyn UpdateSource) -> crate::Result<Release> {
        let key = self.cfg.key.as_ref().ok_or_else(|| UpdateError::new(FaultCode::NotConfigured, "no key"))?;
        let rules = self.cfg.rules(source);
        let mut first = None;
        for s in std::iter::once(source).chain(self.cfg.mirror.as_deref()) {
            let url = s.manifest_url(self.cfg.channel, &self.cfg.target);
            match self.transport.fetch(&url, MAX_MANIFEST_BYTES, self.cfg.check_timeout).await {
                Ok(body) => return manifest::read(&body, &rules, key),
                Err(NetFault::TooLarge) => return Err(UpdateError::new(FaultCode::ManifestTooLarge, "manifest over the size limit")),
                Err(e) if e.code().is_unavailable() => {
                    tracing::info!(source = s.kind(), error = %e, "an update source is unavailable");
                    first.get_or_insert(UpdateError::new(e.code(), e.to_string()));
                }
                Err(e) => return Err(UpdateError::new(e.code(), e.to_string())),
            }
        }
        Err(first.unwrap_or_else(|| UpdateError::new(FaultCode::NotConfigured, "no source")))
    }

    /// Ask the source whether there is a newer release. `manual`: the user
    /// asked, so a failure is reported; an automatic check that fails leaves
    /// the state as it was and tries again later.
    pub async fn check(self: &Arc<Self>, manual: bool) -> UpdateStatus {
        let (source, previous) = {
            let mut m = self.m.lock().unwrap();
            match m.state {
                UpdateState::Checking
                | UpdateState::Downloading
                | UpdateState::Verifying
                | UpdateState::Installing
                | UpdateState::Ready => {
                    if manual && m.state == UpdateState::Checking {
                        m.manual = true;
                    }
                    return Self::snapshot(&self.cfg, &m);
                }
                _ => {}
            }
            let (Some(source), true) = (self.cfg.source.clone(), self.cfg.key.is_some()) else {
                if manual {
                    m.state = UpdateState::Failed;
                    m.fault = Some(FaultCode::NotConfigured);
                    m.manual = true;
                    self.emit(&mut m);
                }
                return Self::snapshot(&self.cfg, &m);
            };
            let previous = (m.state, m.fault);
            m.state = UpdateState::Checking;
            m.manual = manual;
            m.fault = None;
            self.emit(&mut m);
            (source, previous)
        };

        let parsed = self.find(source.as_ref()).await;
        let unmetered = !manual && parsed.is_ok() && self.transport.unmetered().await;

        let staging = self.staging().ok();
        let mut m = self.m.lock().unwrap();
        let parsed = parsed.and_then(|r| match r.serial >= m.persisted.serial {
            true => Ok(r),
            false => Err(UpdateError::new(FaultCode::StaleManifest, format!("manifest {} after {}", r.serial, m.persisted.serial))),
        });
        let mut start = false;
        match parsed {
            Ok(release) => {
                m.persisted.serial = release.serial;
                m.persisted.last_check_unix = Some(now_unix());
                m.checked_at = Some(tokio::time::Instant::now());
                m.failed_attempt = None;
                m.fault = None;
                if self.cfg.newer(&release) {
                    let same = m.release.as_ref().is_some_and(|r| r.version == release.version && r.build_number == release.build_number);
                    // After a restart only the record knows what was put off.
                    if m.persisted.available.as_ref().is_none_or(|a| a.version != release.version.to_string()) {
                        m.persisted.remind_unix = None;
                    }
                    if !same {
                        m.dismissed = false;
                        m.persisted.staged = None;
                        m.persisted.download_requested = None;
                        if let Some(s) = &staging {
                            s.sweep(None);
                        }
                    }
                    let version = release.version.to_string();
                    m.total = Some(release.asset.size);
                    m.received = 0;
                    m.persisted.available = Some(ReleaseRecord::from_release(&release));
                    m.release = Some(release);
                    m.state = UpdateState::Available;
                    let remind = m.persisted.remind_unix.is_some_and(|t| now_unix() >= t);
                    if unmetered && m.persisted.mode().downloads() {
                        // Said when it is ready, not twice.
                        start = true;
                    } else if !manual && (remind || m.persisted.announced.as_deref() != Some(version.as_str())) {
                        m.persisted.announced = Some(version);
                        m.persisted.remind_unix = None;
                        m.dismissed = false;
                        m.notice = Some(UpdateNotice::Available);
                    }
                } else {
                    if release.version < self.cfg.current {
                        // A stale or tampered source. Refused, not offered.
                        tracing::warn!(offered = %release.version, current = %self.cfg.current, "refusing an older release");
                    }
                    m.release = None;
                    m.persisted.available = None;
                    m.persisted.staged = None;
                    m.persisted.download_requested = None;
                    if let Some(s) = &staging {
                        s.sweep(None);
                    }
                    m.state = UpdateState::UpToDate;
                }
            }
            Err(e) => {
                tracing::info!(error = %e, manual, "update check failed");
                if manual {
                    m.state = UpdateState::Failed;
                    m.fault = Some(e.code);
                    // It was the check that failed, not the download of a release
                    // known before; the saved one is offered again after the next.
                    m.release = None;
                } else {
                    m.failed_attempt = Some(tokio::time::Instant::now());
                    (m.state, m.fault) = previous;
                    if m.state == UpdateState::Checking {
                        m.state = UpdateState::Idle;
                    }
                }
            }
        }
        self.save(&m);
        self.emit(&mut m);
        if start {
            drop(m);
            return self.download();
        }
        Self::snapshot(&self.cfg, &m)
    }

    /// Download the available release to staging, then verify it. Returns at
    /// once; progress arrives as status.
    pub fn download(self: &Arc<Self>) -> UpdateStatus {
        {
            let mut m = self.m.lock().unwrap();
            let retry = m.state == UpdateState::Failed && m.release.is_some() && !m.fault.is_some_and(FaultCode::is_security);
            if !(m.state == UpdateState::Available || retry) {
                return Self::snapshot(&self.cfg, &m);
            }
            let Some(release) = m.release.clone() else { return Self::snapshot(&self.cfg, &m) };
            m.state = UpdateState::Downloading;
            m.received = 0;
            m.total = Some(release.asset.size);
            m.fault = None;
            m.dismissed = false;
            m.last_emit = None;
            m.persisted.download_requested = Some(release.version.to_string());
            m.attempt += 1;
            self.save(&m);
            self.emit(&mut m);
            // Spawned and recorded under the lock, so a cancel can never
            // miss a task that is already running.
            let me = self.clone();
            let attempt = m.attempt;
            let task = tokio::spawn(async move { me.run_download(release, attempt).await });
            *self.download.lock().unwrap() = Some(task);
        }
        self.status()
    }

    /// Download `release` to staging and verify it.
    ///
    /// **Resuming.** An attempt continues the release's partial download when
    /// one was kept for exactly this release (version, address, signature and
    /// size) with the server's version tag, asking for the rest only if the
    /// server still has that version (`If-Range`); anything else starts the
    /// file over. What arrived is kept when the network fails (offline, a
    /// timeout, a server error or rate limit), never when the package is
    /// refused, too big, gone, or the disk is full.
    ///
    /// **Two addresses.** The fallback's copy is asked for when the source's
    /// is unavailable, whole or for the rest of what was already begun there.
    ///
    /// **Trust is unchanged.** A resumed package passes exactly the checks a
    /// whole one does, on the whole file: size, `MZ`, the signature and the
    /// signed version. A resumed file that fails them may be a stale or
    /// damaged part rather than a tampered release, so it is discarded and
    /// the package fetched once more from its first byte; only that fresh
    /// copy's verdict counts, and a failure of trust there is reported as
    /// one, as before. A `.part` file is never offered or started.
    async fn run_download(self: Arc<Self>, release: Release, attempt: u64) {
        let staging = match self.staging() {
            Ok(s) => s,
            Err(e) => return self.fail_download(&release, e, None, attempt),
        };
        let max = release.asset.size;
        let resumable = staging.resumable_part_path(&release.version);
        let recorded = {
            let mut m = self.m.lock().unwrap();
            if m.persisted.partial.as_ref().is_some_and(|p| !p.belongs_to(&release)) {
                m.persisted.partial = None;
                self.save(&m);
            }
            m.persisted.partial.clone()
        };
        staging.sweep_keeping(None, recorded.as_ref().map(|_| &release.version));
        if recorded.is_none() {
            let _ = std::fs::remove_file(&resumable);
        }
        // Where a download was begun is where it is finished, if that works.
        let mut addresses: Vec<String> = std::iter::once(release.asset.url.clone()).chain(release.asset.mirror_url.clone()).collect();
        if recorded.as_ref().is_some_and(|p| p.url != addresses[0]) {
            addresses.reverse();
        }
        let mut at = 0;
        let mut resume = self.resumable_from(&resumable, &addresses[at], max);
        let key = match self.cfg.key.clone() {
            Some(k) => k,
            None => return self.fail_download(&release, UpdateError::new(FaultCode::NotConfigured, "no key"), None, attempt),
        };
        loop {
            let resumed = resume.is_some();
            let more = at + 1 < addresses.len();
            let (part, n) = match self.transfer(&staging, &release, &addresses[at], attempt, resume.take(), more).await {
                Moved::Whole(part, n) => (part, n),
                Moved::Elsewhere => {
                    at += 1;
                    resume = self.resumable_from(&resumable, &addresses[at], max);
                    continue;
                }
                Moved::Over => return,
            };
            if release.asset.size != n {
                if resumed {
                    tracing::warn!(received = n, "a resumed update is the wrong size; fetching it again from the start");
                    self.forget_partial(&part);
                    continue;
                }
                let e = UpdateError::new(FaultCode::SizeMismatch, format!("received {n} bytes"));
                return self.fail_download(&release, e, Some(&part), attempt);
            }
            {
                let mut m = self.m.lock().unwrap();
                if m.attempt != attempt || m.state != UpdateState::Downloading {
                    // Cancelled while the last bytes arrived: this attempt is over.
                    drop(m);
                    let _ = std::fs::remove_file(&part);
                    return;
                }
                m.state = UpdateState::Verifying;
                m.received = n;
                self.emit(&mut m);
            }
            let checked = {
                let staging = staging.clone();
                let r = release.clone();
                let part = part.clone();
                let key = key.clone();
                tokio::task::spawn_blocking(move || {
                    staging
                        .open_verified_at(part.clone(), &r.version, &r.asset, &key)
                        .map(drop)
                        .and_then(|_| staging.promote(&part, &r.version).map(drop))
                })
                .await
                .unwrap_or_else(|e| Err(UpdateError::new(FaultCode::Storage, e.to_string())))
            };
            match checked {
                Ok(()) => break,
                Err(e) if resumed && e.code != FaultCode::Storage => {
                    tracing::warn!(error = %e, "a resumed update did not verify; fetching it again from the start");
                    self.forget_partial(&part);
                    let mut m = self.m.lock().unwrap();
                    if m.attempt != attempt {
                        return;
                    }
                    m.state = UpdateState::Downloading;
                    m.received = 0;
                    self.emit(&mut m);
                    continue;
                }
                Err(e) => return self.fail_download(&release, e, Some(&part), attempt),
            }
        }
        let mut m = self.m.lock().unwrap();
        if m.attempt != attempt {
            return;
        }
        m.state = UpdateState::Ready;
        m.persisted.staged = Some(release.version.to_string());
        m.persisted.download_requested = None;
        m.persisted.partial = None;
        if self.installs_itself(&m) {
            m.waiting_for_idle = true;
        } else {
            m.notice = Some(UpdateNotice::Ready);
        }
        self.save(&m);
        self.emit(&mut m);
        tracing::info!(version = %release.version, "update downloaded and verified");
    }

    /// What is left to ask `url` for, if the partial file was begun there.
    fn resumable_from(&self, part: &std::path::Path, url: &str, max: u64) -> Option<Resume> {
        let validator = self.m.lock().unwrap().persisted.partial.as_ref().filter(|p| p.url == url)?.validator.clone();
        let meta = std::fs::symlink_metadata(part).ok()?;
        (meta.is_file() && meta.len() > 0 && meta.len() <= max).then_some(Resume { offset: meta.len(), validator })
    }

    /// One transfer of the package into staging, from `url`. `more`: there is
    /// another address to try if this one is unavailable.
    async fn transfer(
        self: &Arc<Self>,
        staging: &Staging,
        release: &Release,
        url: &str,
        attempt: u64,
        resume: Option<Resume>,
        more: bool,
    ) -> Moved {
        let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progress = {
            let me = self.clone();
            move |n: u64| me.progress(n, attempt)
        };
        let started = {
            let me = self.clone();
            let release = release.clone();
            let url = url.to_string();
            let answered = answered.clone();
            move |validator: Option<&str>, from: u64| {
                answered.store(true, std::sync::atomic::Ordering::SeqCst);
                me.started(&release, &url, validator, from, attempt)
            }
        };
        let resumable = staging.resumable_part_path(&release.version);
        // A file just written and deleted is often still open in an
        // antivirus scan for a moment, and Windows refuses to create it
        // again until the scan lets go. Brief retries under fresh names
        // (which are never resumed), then a real failure.
        let mut tries = 0;
        let mut resume = resume;
        let (part, transfer) = loop {
            let part = if tries == 0 { resumable.clone() } else { staging.part_path(&release.version, attempt_id()) };
            let t = self
                .transport
                .download(url, &part, resume.take(), release.asset.size, self.cfg.idle_timeout, &started, &progress)
                .await;
            match &t.result {
                Err(NetFault::Storage(_)) if tries < 3 => {
                    if part != resumable {
                        let _ = std::fs::remove_file(&part);
                    }
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(300 * tries)).await;
                }
                _ => break (part, t),
            }
        };
        match transfer.result {
            Ok(n) => Moved::Whole(part, n),
            Err(e) => {
                // Begun here with a version tag; or never answered, and what
                // an earlier attempt left is untouched.
                let tagged = match answered.load(std::sync::atomic::Ordering::SeqCst) {
                    true => transfer.validator.is_some(),
                    false => self.m.lock().unwrap().persisted.partial.is_some(),
                };
                let kept = part == resumable && tagged && worth_resuming(&e) && std::fs::metadata(&part).is_ok_and(|m| m.len() > 0);
                if !kept {
                    self.forget_partial(&part);
                }
                if more && e.code().is_unavailable() {
                    tracing::info!(error = %e, "the update's address is unavailable; trying the other one");
                    return Moved::Elsewhere;
                }
                if kept {
                    tracing::info!(error = %e, "the update download was interrupted; what arrived is kept to resume");
                }
                self.fail_download(release, UpdateError::new(e.code(), e.to_string()), None, attempt);
                Moved::Over
            }
        }
    }

    /// The server answered: record the version tag the partial file is being
    /// written under, before any byte is, so an attempt cut off by VoltGet
    /// closing can be resumed on the next start.
    fn started(&self, release: &Release, url: &str, validator: Option<&str>, from: u64, attempt: u64) {
        let mut m = self.m.lock().unwrap();
        if m.attempt != attempt {
            return;
        }
        m.persisted.partial = validator.map(|v| PartialRecord::of(release, url, v));
        m.received = from;
        self.save(&m);
    }

    /// Discard a partial download and its record: it will not be resumed.
    fn forget_partial(&self, part: &std::path::Path) {
        let _ = std::fs::remove_file(part);
        self.forget_partial_record();
    }

    fn forget_partial_record(&self) {
        let mut m = self.m.lock().unwrap();
        if m.persisted.partial.take().is_some() {
            self.save(&m);
        }
    }

    fn progress(&self, n: u64, attempt: u64) {
        let mut m = self.m.lock().unwrap();
        if m.state != UpdateState::Downloading || m.attempt != attempt {
            return;
        }
        m.received = n;
        let step = m.total.map(|t| (t / 200).max(64 * 1024)).unwrap_or(256 * 1024);
        let due = match m.last_emit {
            None => true,
            Some((at, last)) => at.elapsed() >= Duration::from_millis(250) || n.saturating_sub(last) >= step,
        };
        if due {
            m.last_emit = Some((Instant::now(), n));
            self.emit(&mut m);
        }
    }

    fn fail_download(&self, release: &Release, e: UpdateError, part: Option<&std::path::Path>, attempt: u64) {
        // An invalid or partial package is not kept anywhere. Only this
        // attempt's file: a newer attempt may be writing its own.
        if let Some(part) = part {
            let _ = std::fs::remove_file(part);
        }
        let mut m = self.m.lock().unwrap();
        if m.attempt != attempt {
            return;
        }
        if e.code.is_security() {
            tracing::error!(error = %e, version = %release.version, "update package rejected");
            // Not offered again from this release record: a new check is
            // the only way back.
            m.release = None;
            m.persisted.available = None;
        } else {
            tracing::warn!(error = %e, "update download failed");
        }
        if e.code.is_security() {
            m.persisted.partial = None;
        }
        m.state = UpdateState::Failed;
        m.fault = Some(e.code);
        m.persisted.download_requested = None;
        m.persisted.staged = None;
        m.notice = Some(UpdateNotice::Failed);
        self.save(&m);
        self.emit(&mut m);
    }

    /// Stop a download in progress. The partial file is removed and the
    /// release is offered again.
    pub fn cancel_download(&self) -> UpdateStatus {
        let task = self.download.lock().unwrap().take();
        let mut m = self.m.lock().unwrap();
        if m.state != UpdateState::Downloading {
            // Put it back: verification is quick and is left to finish.
            *self.download.lock().unwrap() = task;
            return Self::snapshot(&self.cfg, &m);
        }
        if let Some(task) = task {
            task.abort();
        }
        m.attempt += 1;
        if let (Some(r), Ok(s)) = (&m.release, self.staging()) {
            s.discard(&r.version);
        }
        // Cancelled by the user: nothing is kept to resume.
        m.persisted.partial = None;
        m.state = UpdateState::Available;
        m.received = 0;
        m.persisted.download_requested = None;
        self.save(&m);
        self.emit(&mut m);
        Self::snapshot(&self.cfg, &m)
    }

    /// VoltGet is closing. A transfer in progress stops where it is and
    /// nothing is recorded about it: the next start finds the download the
    /// user asked for and its partial file exactly as a closed VoltGet leaves
    /// them. A verification already running is left to finish, as a cancel
    /// leaves it. Returns once the download task has ended, so it holds no
    /// staging file.
    ///
    /// Dropping the service is not enough: the task holds the service.
    pub async fn shutdown(&self) {
        let task = {
            let mut m = self.m.lock().unwrap();
            let task = self.download.lock().unwrap().take();
            if let (Some(task), UpdateState::Downloading) = (&task, m.state) {
                // Under the lock: the task cannot reach Verifying first.
                m.attempt += 1;
                task.abort();
            }
            task
        };
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// Remind me later. The release stays known; the prompt goes away until
    /// a check most of a day from now, or one that finds something newer.
    pub fn later(&self) -> UpdateStatus {
        let mut m = self.m.lock().unwrap();
        m.dismissed = true;
        m.persisted.remind_unix = Some(now_unix() + REMIND_AFTER.as_secs());
        self.save(&m);
        m.waiting_for_idle = false;
        if m.state == UpdateState::Failed && m.release.is_some() && !m.fault.is_some_and(FaultCode::is_security) {
            m.state = UpdateState::Available;
            m.fault = None;
        } else if m.state == UpdateState::Failed {
            m.state = if m.persisted.last_check_unix.is_some() { UpdateState::UpToDate } else { UpdateState::Idle };
            m.fault = None;
        }
        self.emit(&mut m);
        Self::snapshot(&self.cfg, &m)
    }

    pub fn set_waiting_for_idle(&self, waiting: bool) -> UpdateStatus {
        let mut m = self.m.lock().unwrap();
        m.waiting_for_idle = waiting && m.state == UpdateState::Ready;
        if waiting {
            m.dismissed = false;
        }
        self.emit(&mut m);
        Self::snapshot(&self.cfg, &m)
    }

    /// Verify the staged package once more and hold it, for the installer.
    /// On success the state is Installing and the version is recorded, so
    /// the next start can tell whether the update took.
    ///
    /// Blocking (it hashes the package): call it off the async runtime.
    /// The state is Installing while it verifies, which refuses every other
    /// action; the lock is not held while hashing.
    pub fn prepare_install(&self) -> crate::Result<StagedPackage> {
        let (release, key) = {
            let mut m = self.m.lock().unwrap();
            let (Some(release), UpdateState::Ready) = (m.release.clone(), m.state) else {
                return Err(UpdateError::new(FaultCode::InstallFailed, "no verified update is ready"));
            };
            let key = self.cfg.key.clone().ok_or_else(|| UpdateError::new(FaultCode::NotConfigured, "no key"))?;
            m.state = UpdateState::Installing;
            m.waiting_for_idle = false;
            self.emit(&mut m);
            (release, key)
        };
        let checked = self
            .staging()
            .and_then(|s| s.open_verified(&release.version, &release.asset, &key));
        let mut m = self.m.lock().unwrap();
        match checked {
            Ok(package) => {
                m.fault = None;
                m.waiting_for_idle = false;
                m.persisted.installing = Some(release.version.to_string());
                m.persisted.installing_build = release.build_number;
                self.save(&m);
                self.emit(&mut m);
                Ok(package)
            }
            Err(e) => {
                tracing::error!(error = %e, "the staged update did not verify before installing");
                if let Ok(s) = self.staging() {
                    s.discard(&release.version);
                }
                m.persisted.staged = None;
                if e.code.is_security() {
                    m.release = None;
                    m.persisted.available = None;
                }
                m.state = UpdateState::Failed;
                m.fault = Some(e.code);
                m.notice = Some(UpdateNotice::Failed);
                self.save(&m);
                self.emit(&mut m);
                Err(e)
            }
        }
    }

    /// The installer could not be started. The verified package is still
    /// staged and is offered again.
    pub fn install_failed(&self, why: &str) {
        tracing::error!(why, "the update installer could not be started");
        let mut m = self.m.lock().unwrap();
        m.persisted.installing = None;
        m.persisted.installing_build = None;
        m.waiting_for_idle = false;
        m.state = if m.release.is_some() && m.persisted.staged.is_some() { UpdateState::Ready } else { UpdateState::Failed };
        m.fault = Some(FaultCode::InstallFailed);
        m.notice = Some(UpdateNotice::Failed);
        self.save(&m);
        self.emit(&mut m);
    }

    /// The staging folder, for the shell's cleanup and tests.
    pub fn staging_dir(&self) -> PathBuf {
        self.cfg.dir.join("updates")
    }
}

fn state_file(dir: &std::path::Path) -> PathBuf {
    dir.join("updater.json")
}

fn load(dir: &std::path::Path) -> Option<Persisted> {
    let path = state_file(dir);
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > MAX_STATE_BYTES {
        tracing::warn!("updater.json is oversized and was ignored");
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(error = %e, "updater.json did not parse and was ignored");
            None
        }
    }
}

fn store(dir: &std::path::Path, p: &Persisted) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = state_file(dir);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(p).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, &path)
}
