// SPDX-License-Identifier: AGPL-3.0-only
//! The malware-scan facet: what happens to a finished download before
//! VoltGet's own Open will open it.
//!
//! A download that completes is queued for the scanner (`voltget-scan`),
//! whichever way it arrived — HTTP, a debrid link, a torrent, a debrid
//! torrent, a media download all end in the same `after_completion`. The
//! scanner is asked about the local file (or, for a torrent of several files,
//! the folder it wrote) and nothing else: never the URL, never a cookie or a
//! header, never a debrid link.
//!
//! One scan runs at a time, in its own slot: a scan is not a download and
//! never occupies a download's place in its queue. The Core records only a
//! normalized result — the state, the scanner's name, the threat's family
//! name, whether the scanner removed the file, a fault code — never the
//! scanner's output.
//!
//! **Time of check.** What was scanned is recorded as the file's identity
//! (how many files, how many bytes, the newest modification time). A file
//! that changed during its scan, or has changed since a clean one, is
//! `Changed`: the old result no longer describes it, and VoltGet says so
//! rather than go on showing "No threats detected". On NTFS the identity
//! also carries a fingerprint of each file's id and change time
//! (`voltget_core::file_id`), so a file swapped for another of the same size
//! with its time put back, or edited with its time put back, is `Changed`
//! too. That raises the bar; it is still not a cryptographic guarantee.
//!
//! **Restart.** A scan waiting or running when VoltGet closed is
//! `Interrupted`, never clean, and is queued again on the next start while
//! scanning is on.
//!
//! **Archives.** An archive is scanned as a file first, and extracting it
//! automatically waits for that result: a threat stops it, and so does a scan
//! that did not produce a verdict (the user can still extract by hand; that
//! is their decision). What an archive is extracted to is then scanned too.
//! Nothing here opens archives itself; the scanner looks inside what it
//! chooses to, and the archive safety limits are separate.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use voltget_scan::{Fault, ScanRequest, Verdict};

use crate::dto::{OpenGate, ScanFaultCode, ScanSettings, ScanState, ScanSummary};
use crate::{archive_job, unix_now, ApiResult, CoreApiError, CoreEvent, CoreState, DownloadId, DownloadState};

/// After a threat on a file that is still there, how long to wait before
/// each time the scanner is asked again whether it has since removed it:
/// real-time protection often quarantines after it detects (Defender, on this
/// project's QA machine, 5 and 18 seconds later in two runs). Checks at 5, 15,
/// 30, 60 and 120 seconds, then never again: a few one-off checks, not a poll.
pub const REMOVAL_CHECKS: [std::time::Duration; 5] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(30),
    std::time::Duration::from_secs(60),
];

/// Scans at once. One: the scanner reads the disk as hard as it can, two at
/// a time on one disk is not faster, and a machine's scanner is shared with
/// everything else on it.
pub const MAX_SCANS: usize = 1;

/// What was scanned, as the file system describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub files: u64,
    pub bytes: u64,
    /// The newest modification time among them, in nanoseconds since 1970.
    pub modified_ns: u64,
    /// Every file's NTFS id and change time, with its path, size and time,
    /// hashed together. `None` where the file system has no ids (FAT32,
    /// exFAT), and on a record written before there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<u64>,
}

impl Identity {
    /// Whether `now` is still what this recorded. The fingerprint decides when
    /// both have one. A record from before fingerprints matches on the rest,
    /// so an upgrade does not turn every clean result `Changed`. A file that
    /// had one and no longer does is not the same file.
    pub fn matches(&self, now: &Identity) -> bool {
        let fingerprint = match (self.fingerprint, now.fingerprint) {
            (Some(a), Some(b)) => a == b,
            (None, _) => true,
            (Some(_), None) => false,
        };
        self.files == now.files && self.bytes == now.bytes && self.modified_ns == now.modified_ns && fingerprint
    }
}

/// Whether a recorded identity still describes the files: both absent, or
/// both present and [`Identity::matches`].
pub fn same(recorded: Option<&Identity>, now: Option<&Identity>) -> bool {
    match (recorded, now) {
        (Some(r), Some(n)) => r.matches(n),
        (None, None) => true,
        _ => false,
    }
}

/// The identity of a finished download's file, or of every file in its
/// folder. `None` when nothing is there.
pub fn identity_of(path: &Path) -> Option<Identity> {
    identity_excluding(path, &Exclusions::default())
}

/// What a download's identity leaves out: what VoltGet extracted out of it,
/// and the staging folder an extraction of it is writing — or one a killed
/// extraction left behind. A torrent's archive extracts into the torrent's
/// own folder, and neither of those is a change to what was scanned.
///
/// Before the staging folder was left out, asking to open a torrent while
/// its archive was being extracted (or at any time after VoltGet had been
/// ended mid-extraction) counted files the scan never saw, and a clean
/// verdict became `Changed`.
#[derive(Debug, Clone, Default)]
pub struct Exclusions {
    outputs: Vec<PathBuf>,
    staging: Vec<(PathBuf, String)>,
}

impl Exclusions {
    pub fn of(archive: Option<&archive_job::ArchiveJob>) -> Self {
        Self { outputs: archive_job::extraction_outputs(archive), staging: archive_job::staging_homes(archive) }
    }

    fn skips(&self, file: &Path) -> bool {
        self.outputs.iter().any(|s| file.starts_with(s)) || archive_job::in_staging(file, &self.staging)
    }
}

/// The identity of a download without what VoltGet itself put beside it
/// ([`Exclusions`]). Every place that records or compares a download's
/// identity uses this, so both sides leave out the same things.
pub fn download_identity(path: &Path, archive: Option<&archive_job::ArchiveJob>) -> Option<Identity> {
    identity_excluding(path, &Exclusions::of(archive))
}

fn identity_excluding(path: &Path, skip: &Exclusions) -> Option<Identity> {
    let files: Vec<PathBuf> = archive_job::completed_files(path)
        .into_iter()
        .filter(|f| !skip.skips(f))
        .collect();
    if files.is_empty() {
        return None;
    }
    let mut id = Identity { files: 0, bytes: 0, modified_ns: 0, fingerprint: None };
    // In a fixed order, so the same files always hash the same way.
    let mut files = files;
    files.sort();
    let mut hasher = Some(<sha2::Sha256 as sha2::Digest>::new());
    for f in files {
        let Ok(meta) = std::fs::metadata(&f) else { continue };
        id.files += 1;
        id.bytes += meta.len();
        let ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        id.modified_ns = id.modified_ns.max(ns);
        // One file without an id means no fingerprint at all, rather than a
        // fingerprint of some of them.
        match (hasher.as_mut(), voltget_core::file_id::of(&f)) {
            (Some(h), Ok(fid)) => {
                use sha2::Digest;
                h.update(f.as_os_str().as_encoded_bytes());
                h.update([0u8]);
                h.update(meta.len().to_le_bytes());
                h.update(ns.to_le_bytes());
                h.update(fid.volume.to_le_bytes());
                h.update(fid.id.to_le_bytes());
                h.update(fid.changed.to_le_bytes());
                h.update(fid.created.to_le_bytes());
            }
            _ => hasher = None,
        }
    }
    id.fingerprint = hasher.map(|h| {
        let digest = sha2::Digest::finalize(h);
        u64::from_le_bytes(digest[..8].try_into().expect("a SHA-256 digest is 32 bytes"))
    });
    Some(id)
}

/// What the Core keeps about a download's scan.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScanJob {
    pub state: ScanState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threat: Option<String>,
    #[serde(default)]
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<ScanFaultCode>,
    /// What the verdict was about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_at_unix: Option<u64>,
    /// The scan of what an archive was extracted to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extracted: Option<ScanState>,
}

impl ScanJob {
    pub fn queued() -> Self {
        Self::default()
    }

    pub fn summary(&self) -> ScanSummary {
        ScanSummary {
            state: self.state,
            scanner: self.scanner.clone(),
            threat: self.threat.clone(),
            removed: self.removed,
            fault: self.fault,
            extracted: self.extracted,
            scanned_at_unix: self.scanned_at_unix,
        }
    }

    /// After a restart: nothing that was waiting or running finished.
    pub fn recover(&mut self) {
        if self.state.is_active() {
            self.state = ScanState::Interrupted;
        }
        if self.extracted.is_some_and(ScanState::is_active) {
            self.extracted = Some(ScanState::Interrupted);
        }
    }

    /// Whether VoltGet's Open may open the file now.
    pub fn gate(&self) -> OpenGate {
        if self.state == ScanState::Threat || self.extracted == Some(ScanState::Threat) {
            return OpenGate::Threat;
        }
        match self.state {
            ScanState::Queued | ScanState::Scanning => OpenGate::Scanning,
            // No scanner on the machine is the same as scanning being off.
            ScanState::Clean | ScanState::Unavailable => OpenGate::Allowed,
            // A scan that was stopped gave no verdict either: the user
            // decides, as for a failed one.
            ScanState::Cancelled | ScanState::Failed | ScanState::Interrupted | ScanState::Changed | ScanState::Threat => {
                OpenGate::Decide
            }
        }
    }

    /// What this scan says about extracting the archive it looked at now:
    /// asked for by the user (`by_user`) or by the automatic policy.
    ///
    /// Only a clean verdict, or no scanner on the machine, lets an archive
    /// extract by itself. A threat stops it whoever asks. Anything else that
    /// is not a verdict — failed, cancelled, interrupted, changed since —
    /// is the user's call, never the policy's.
    pub fn extraction_gate(&self, by_user: bool) -> ExtractGate {
        match self.state {
            ScanState::Queued | ScanState::Scanning => ExtractGate::Wait,
            ScanState::Threat => ExtractGate::Refuse,
            ScanState::Clean | ScanState::Unavailable => ExtractGate::Go,
            ScanState::Failed | ScanState::Cancelled | ScanState::Interrupted | ScanState::Changed => {
                if by_user {
                    ExtractGate::Go
                } else {
                    ExtractGate::Refuse
                }
            }
        }
    }

    /// An archive found after this scan may be marked for automatic
    /// extraction: the scan is still to decide, or it already allowed it.
    /// Detection runs while the scan does, and a scan that failed first has
    /// already had its say.
    pub fn leaves_auto_extraction_open(&self) -> bool {
        self.extraction_gate(false) != ExtractGate::Refuse
    }
}

/// Whether an archive may be extracted now, as its scans say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExtractGate {
    Go,
    /// A scan is still to decide.
    Wait,
    /// Not now, and not by itself later: the request is withdrawn.
    Refuse,
}

/// Make the scan of what `id`'s archive was extracted to due, when
/// scanning, and scanning what is extracted, are on. `true` if it now is.
pub(crate) fn mark_extracted_scan(inner: &mut crate::Inner, id: DownloadId) -> bool {
    let (enabled, extracted) = (inner.settings.scan.enabled, inner.settings.scan.scan_extracted);
    match inner.jobs.get_mut(&id).and_then(|j| j.scan.as_mut()) {
        Some(scan) if enabled && extracted && !scan.extracted.is_some_and(ScanState::is_active) => {
            scan.extracted = Some(ScanState::Queued);
            true
        }
        _ => false,
    }
}

impl ExtractGate {
    /// The gate of a download with no scan at all: scanning was off when it
    /// finished, so there is nothing to wait for.
    pub fn of(scan: Option<&ScanJob>, by_user: bool) -> Self {
        scan.map_or(ExtractGate::Go, |s| s.extraction_gate(by_user))
    }

    /// Two gates on one archive (a set of volumes from several downloads):
    /// the stricter wins.
    pub fn and(self, other: Self) -> Self {
        self.max(other)
    }
}

/// A verdict as the Core records it.
fn recorded(verdict: &Verdict) -> (ScanState, Option<ScanFaultCode>, Option<String>, bool) {
    match verdict {
        Verdict::Clean => (ScanState::Clean, None, None, false),
        Verdict::Threat { name, removed } => (ScanState::Threat, None, name.clone(), *removed),
        Verdict::Cancelled => (ScanState::Cancelled, None, None, false),
        Verdict::Failed(Fault::Unavailable) => (ScanState::Unavailable, None, None, false),
        Verdict::Failed(f) => (
            ScanState::Failed,
            Some(match f {
                Fault::AccessDenied => ScanFaultCode::AccessDenied,
                Fault::Missing => ScanFaultCode::Missing,
                Fault::ProcessFailed => ScanFaultCode::ProcessFailed,
                Fault::Timeout => ScanFaultCode::Timeout,
                Fault::Unknown | Fault::Unavailable => ScanFaultCode::Unknown,
            }),
            None,
            false,
        ),
    }
}

/// The most serious of several verdicts (the several places one archive
/// was extracted to).
fn worst(a: Verdict, b: Verdict) -> Verdict {
    let rank = |v: &Verdict| match v {
        Verdict::Threat { .. } => 4,
        Verdict::Failed(_) => 3,
        Verdict::Cancelled => 2,
        Verdict::Clean => 1,
    };
    if rank(&b) > rank(&a) {
        b
    } else {
        a
    }
}

/// What one scan is of.
enum Target {
    /// The download's own file or folder, and what to leave out of its
    /// identity (what VoltGet itself put beside it).
    Download(PathBuf, Exclusions),
    /// What its archive was extracted to.
    Extracted(Vec<PathBuf>),
}

/// One scan in flight.
pub struct Scanning {
    pub cancel: Arc<AtomicBool>,
    /// Kept so shutdown can end it; not aborted on drop, for the same reason
    /// an extraction's is not.
    pub task: tokio::task::JoinHandle<()>,
}

impl CoreState {
    /// A download finished: queue it for the scanner, if scanning is on.
    /// A second completion of the same download while its scan is still
    /// waiting or running adds nothing.
    pub(crate) async fn queue_scan(&self, id: DownloadId) {
        let queued = {
            let mut inner = self.inner.lock().await;
            let enabled = inner.settings.scan.enabled;
            match inner.jobs.get_mut(&id) {
                Some(job) if enabled && job.state == DownloadState::Completed => {
                    if job.scan.as_ref().is_some_and(|s| s.state.is_active()) {
                        false
                    } else {
                        job.scan = Some(ScanJob::queued());
                        true
                    }
                }
                _ => false,
            }
        };
        if queued {
            self.announce(id).await;
            if let Err(e) = self.persist().await {
                tracing::warn!(error = %e, "could not record a queued scan");
            }
            self.pump_scans().await;
        }
    }

    /// Scan `id` again: after a failure, after the file changed, or because
    /// the user asked.
    pub async fn rescan(&self, id: DownloadId) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let running = inner.scanning.contains_key(&id);
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.state != DownloadState::Completed {
                return Err(CoreApiError::InvalidTransition { action: "scan", state: job.state });
            }
            if running || job.scan.as_ref().is_some_and(|s| s.state.is_active()) {
                return Ok(());
            }
            let extracted = job.scan.as_ref().and_then(|s| s.extracted);
            job.scan = Some(ScanJob { extracted, ..ScanJob::queued() });
        }
        self.announce(id).await;
        self.persist().await?;
        self.pump_scans().await;
        Ok(())
    }

    /// Stop `id`'s scan. It is recorded as cancelled — not clean.
    pub async fn cancel_scan(&self, id: DownloadId) -> ApiResult<()> {
        let live = {
            let mut inner = self.inner.lock().await;
            let live = inner.scanning.get(&id).map(|s| s.cancel.clone());
            if live.is_none() {
                if let Some(scan) = inner.jobs.get_mut(&id).and_then(|j| j.scan.as_mut()) {
                    if scan.state.is_active() {
                        scan.state = ScanState::Cancelled;
                    }
                    if scan.extracted.is_some_and(ScanState::is_active) {
                        scan.extracted = Some(ScanState::Cancelled);
                    }
                }
            }
            live
        };
        match live {
            Some(cancel) => cancel.store(true, Ordering::Relaxed),
            None => {
                self.announce(id).await;
                let _ = self.persist().await;
            }
        }
        Ok(())
    }

    /// The scanning settings, with the scanner found and whether it can be
    /// used now.
    pub async fn scan_settings(&self) -> ScanSettings {
        let settings = self.inner.lock().await.settings.scan.clone();
        self.with_scanner(settings)
    }

    pub(crate) fn with_scanner(&self, mut settings: ScanSettings) -> ScanSettings {
        let found = self.current_scanner().availability();
        settings.scanner_name = (!found.name.is_empty()).then_some(found.name);
        settings.scanner_available = found.available;
        settings.scanner_problem = found.problem;
        settings
    }

    /// The scanner new scans use.
    pub(crate) fn current_scanner(&self) -> Arc<dyn voltget_scan::MalwareScanner> {
        self.scanner.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Use the user's own command-line scanner, or go back to the one found
    /// on this machine (`None`) (ENG-077).
    ///
    /// The scanner is checked before anything changes: a real `.exe` at an
    /// absolute path (no batch file or script), `{path}` in its arguments,
    /// and exit codes for clean and for a threat that do not overlap. One
    /// that is not is refused with the reason, and the scanner in use stays.
    /// A scan already running finishes with the scanner it started with.
    pub async fn set_scan_engine(&self, custom: Option<voltget_scan::custom::CustomScannerConfig>) -> ApiResult<ScanSettings> {
        let scratch = self.config.state_dir.join("scan");
        let scanner: Arc<dyn voltget_scan::MalwareScanner> = match &custom {
            Some(c) => Arc::new(voltget_scan::custom::CustomScanner::new(c.clone(), scratch).map_err(CoreApiError::InvalidRequest)?),
            None => match &self.config.scanner {
                // A shell (a test) that supplied its own keeps it.
                Some(s) => s.clone(),
                None => Arc::new(voltget_scan::defender::Defender::discover(scratch)),
            },
        };
        *self.scanner.write().unwrap_or_else(|e| e.into_inner()) = scanner;
        let settings = {
            let mut inner = self.inner.lock().await;
            inner.settings.scan.custom_scanner = custom;
            inner.settings.scan.clone()
        };
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(self.with_scanner(settings))
    }

    /// Turn scanning on or off. Off stops what is waiting or running: those
    /// downloads are recorded as not scanned, never as clean.
    pub async fn set_scan_settings(&self, update: ScanSettings) -> ApiResult<()> {
        let stop: Vec<DownloadId> = {
            let mut inner = self.inner.lock().await;
            inner.settings.scan.enabled = update.enabled;
            inner.settings.scan.enabled_chosen = true;
            inner.settings.scan.scan_extracted = update.scan_extracted;
            if update.enabled {
                Vec::new()
            } else {
                inner
                    .jobs
                    .values()
                    .filter(|j| j.scan.as_ref().is_some_and(|s| s.state.is_active() || s.extracted.is_some_and(ScanState::is_active)))
                    .map(|j| j.id)
                    .collect()
            }
        };
        for id in stop {
            self.cancel_scan(id).await?;
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        self.pump_scans().await;
        Ok(())
    }

    /// Whether VoltGet's Open may open `id` now. A clean result is checked
    /// against the file as it is now: one that changed since is `Changed`.
    pub async fn scan_gate(&self, id: DownloadId) -> ApiResult<OpenGate> {
        let (destination, scan, unscanned, skip) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let unscanned = job.scan.is_none() && job.state == DownloadState::Completed && inner.settings.scan.enabled;
            (job.destination.clone(), job.scan.clone(), unscanned, Exclusions::of(job.archive.as_ref()))
        };
        // Finished while scanning is on, but not queued yet: in the moment
        // between a download completing and its scan being queued, or after
        // VoltGet was ended in exactly that moment. It is scanned now, and
        // Open waits for it rather than slipping through.
        if unscanned {
            self.queue_scan(id).await;
            return Ok(OpenGate::Scanning);
        }
        let Some(scan) = scan else { return Ok(OpenGate::Allowed) };
        if scan.state != ScanState::Clean {
            return Ok(scan.gate());
        }
        let now = tokio::task::spawn_blocking(move || identity_excluding(&destination, &skip)).await.ok().flatten();
        if same(scan.identity.as_ref(), now.as_ref()) {
            return Ok(scan.gate());
        }
        {
            let mut inner = self.inner.lock().await;
            if let Some(s) = inner.jobs.get_mut(&id).and_then(|j| j.scan.as_mut()) {
                if s.state == ScanState::Clean {
                    s.state = ScanState::Changed;
                }
            }
        }
        self.announce(id).await;
        let _ = self.persist().await;
        Ok(OpenGate::Decide)
    }

    /// After a restart: scans that did not finish are queued again while
    /// scanning is on.
    pub(crate) async fn resume_scans(&self) {
        let any = {
            let mut inner = self.inner.lock().await;
            if !inner.settings.scan.enabled {
                return;
            }
            let mut any = false;
            for job in inner.jobs.values_mut() {
                if job.state != DownloadState::Completed {
                    continue;
                }
                if let Some(scan) = job.scan.as_mut() {
                    if scan.state == ScanState::Interrupted {
                        scan.state = ScanState::Queued;
                        any = true;
                    }
                    if scan.extracted == Some(ScanState::Interrupted) {
                        scan.extracted = Some(ScanState::Queued);
                        any = true;
                    }
                }
            }
            any
        };
        if any {
            self.pump_scans().await;
        }
    }

    /// Start waiting scans while there is a free slot. The same shape as
    /// `pump_extractions`, and for the same reason written out as a boxed
    /// future: pump starts a task, the task finishes and pumps again.
    pub(crate) fn pump_scans(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _guard = self.scan_lock.lock().await;
            loop {
                let next = {
                    let inner = self.inner.lock().await;
                    if inner.scanning.len() >= MAX_SCANS || self.shutting_down.load(Ordering::Relaxed) {
                        return;
                    }
                    inner
                        .jobs
                        .values()
                        .filter(|j| j.state == DownloadState::Completed && !inner.scanning.contains_key(&j.id))
                        .find(|j| {
                            j.scan.as_ref().is_some_and(|s| s.state == ScanState::Queued || s.extracted == Some(ScanState::Queued))
                        })
                        .map(|j| j.id)
                };
                let Some(id) = next else { return };
                self.spawn_scan(id).await;
            }
        })
    }

    async fn spawn_scan(&self, id: DownloadId) {
        let target = {
            let mut inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get_mut(&id) else { return };
            let outputs: Vec<PathBuf> = job
                .archive
                .as_ref()
                .map(|a| a.tasks.iter().filter_map(|t| t.output.clone()).collect())
                .unwrap_or_default();
            let destination = job.destination.clone();
            let skip = Exclusions::of(job.archive.as_ref());
            let Some(scan) = job.scan.as_mut() else { return };
            if scan.state == ScanState::Queued {
                scan.state = ScanState::Scanning;
                Target::Download(destination, skip)
            } else {
                scan.extracted = Some(ScanState::Scanning);
                Target::Extracted(outputs)
            }
        };

        let scanner = self.current_scanner();
        let cancel = Arc::new(AtomicBool::new(false));
        let run_cancel = cancel.clone();
        let me = self.me.clone();
        // Taken before the task starts and held until it is recorded, as for
        // extractions: a quick scan must not remove itself before it is in.
        let mut running = self.inner.lock().await;
        let task = tokio::spawn(async move {
            let name = scanner.availability().name;
            let (verdict, before, after) = match &target {
                Target::Download(path, skip) => {
                    let (p, s) = (path.clone(), skip.clone());
                    let before = tokio::task::spawn_blocking(move || identity_excluding(&p, &s)).await.ok().flatten();
                    let timeout = voltget_scan::timeout_for(before.map(|i| i.bytes).unwrap_or(0));
                    let verdict = scanner.scan(ScanRequest { path, timeout, cancel: run_cancel.clone() }).await;
                    let (p, s) = (path.clone(), skip.clone());
                    let after = tokio::task::spawn_blocking(move || identity_excluding(&p, &s)).await.ok().flatten();
                    (verdict, before, after)
                }
                Target::Extracted(paths) => {
                    let mut verdict = Verdict::Clean;
                    for path in paths {
                        let p = path.clone();
                        let size = tokio::task::spawn_blocking(move || identity_of(&p)).await.ok().flatten();
                        let timeout = voltget_scan::timeout_for(size.map(|i| i.bytes).unwrap_or(0));
                        verdict = worst(verdict, scanner.scan(ScanRequest { path, timeout, cancel: run_cancel.clone() }).await);
                        if matches!(verdict, Verdict::Cancelled) {
                            break;
                        }
                    }
                    (verdict, None, None)
                }
            };
            // "No scanner" from a scanner that says it is there is a failure
            // of this scan, not the absence of a scanner: it gets a
            // decision, not a pass.
            let verdict = match verdict {
                Verdict::Failed(Fault::Unavailable) if scanner.availability().available => Verdict::Failed(Fault::Unknown),
                other => other,
            };
            if let Some(core) = me.upgrade() {
                let extracted = matches!(target, Target::Extracted(_));
                core.finish_scan(id, extracted, verdict, before, after, name).await;
            }
        });
        running.scanning.insert(id, Scanning { cancel, task });
        drop(running);
        self.announce(id).await;
    }

    async fn finish_scan(
        &self,
        id: DownloadId,
        extracted: bool,
        verdict: Verdict,
        before: Option<Identity>,
        after: Option<Identity>,
        scanner: String,
    ) {
        let mut follow_up = None;
        let watch_waits;
        {
            let mut inner = self.inner.lock().await;
            inner.scanning.remove(&id);
            let closing = self.shutting_down.load(Ordering::Relaxed);
            let Some(job) = inner.jobs.get_mut(&id) else { return };
            // A watch's new version waits for this verdict before anything
            // the watch has is replaced or deleted (MED-D7). One whose
            // completion pipeline is still running is taken in at its end.
            watch_waits = !extracted && job.watch.is_some() && !job.post_pending;
            let destination = job.destination.clone();
            let Some(scan) = job.scan.as_mut() else { return };
            let (mut state, fault, threat, removed) = recorded(&verdict);
            if state == ScanState::Cancelled && closing {
                state = ScanState::Interrupted;
            }
            // The journal keeps every verdict; a threat's name is the
            // scanner's family name, never anything of the user's.
            self.journal.record(
                Some(id.0),
                crate::journal::EventKind::ScanStateChanged,
                Some(&crate::vault::snake(&state)),
                threat.as_deref().map(|t| if extracted { format!("in what was extracted: {t}") } else { t.to_string() }).as_deref(),
            );
            if extracted {
                scan.extracted = Some(state);
                if state == ScanState::Threat {
                    scan.threat = scan.threat.clone().or(threat);
                }
            } else {
                // The file changed while it was being read: the verdict is
                // about something that is no longer there.
                if state == ScanState::Clean && !same(before.as_ref(), after.as_ref()) {
                    state = ScanState::Changed;
                }
                scan.state = state;
                scan.fault = fault;
                scan.threat = threat;
                scan.removed = removed;
                if state == ScanState::Threat && !removed {
                    follow_up = Some(destination);
                }
                scan.identity = after;
                scan.scanner = (!scanner.is_empty() && state != ScanState::Unavailable).then_some(scanner);
                scan.scanned_at_unix = Some(unix_now());
                // An extraction waits for this; one the scan now refuses is
                // withdrawn here, and the pump checks the gate again before
                // anything starts, so the order the two happen in does not
                // matter.
                let gate = scan.extraction_gate(job.archive.as_ref().is_some_and(|a| a.by_user));
                if let Some(archive) = job.archive.as_mut() {
                    if gate == ExtractGate::Refuse && archive.wanted {
                        archive.wanted = false;
                    }
                }
            }
        }
        self.announce(id).await;
        if let Err(e) = self.persist().await {
            tracing::warn!(error = %e, "could not record a scan's result");
        }
        if let Some(path) = follow_up {
            self.watch_removal(id, path);
        }
        self.pump_scans().await;
        // Before extractions: a version taken in moves to its final name,
        // and an archive in it is extracted from there.
        if watch_waits {
            self.finish_watch_version(id, false).await;
        }
        self.pump_extractions().await;
        // An archive deleted after extracting waits for this verdict.
        self.settle_local_copies().await;
    }

    /// A threat on a file that was still there: ask the scanner a few times
    /// whether it has since removed it, so "Windows Security has removed or
    /// quarantined it" is said when it becomes true rather than never.
    fn watch_removal(&self, id: DownloadId, path: PathBuf) {
        let me = self.me.clone();
        let scanner = self.current_scanner();
        tokio::spawn(async move {
            for wait in REMOVAL_CHECKS {
                tokio::time::sleep(wait).await;
                let Some(core) = me.upgrade() else { return };
                let still = {
                    let inner = core.inner.lock().await;
                    inner.jobs.get(&id).and_then(|j| j.scan.as_ref()).is_some_and(|s| s.state == ScanState::Threat && !s.removed)
                };
                if !still {
                    return;
                }
                if scanner.was_removed(&path).await {
                    {
                        let mut inner = core.inner.lock().await;
                        if let Some(s) = inner.jobs.get_mut(&id).and_then(|j| j.scan.as_mut()) {
                            s.removed = true;
                        }
                    }
                    core.announce(id).await;
                    let _ = core.persist().await;
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clean_or_absent_scan_opens_without_asking() {
        let with = |state| ScanJob { state, ..ScanJob::queued() };
        assert_eq!(with(ScanState::Clean).gate(), OpenGate::Allowed);
        assert_eq!(with(ScanState::Unavailable).gate(), OpenGate::Allowed);
        assert_eq!(with(ScanState::Cancelled).gate(), OpenGate::Decide);
        assert_eq!(with(ScanState::Queued).gate(), OpenGate::Scanning);
        assert_eq!(with(ScanState::Scanning).gate(), OpenGate::Scanning);
        assert_eq!(with(ScanState::Threat).gate(), OpenGate::Threat);
        for s in [ScanState::Failed, ScanState::Interrupted, ScanState::Changed, ScanState::Cancelled] {
            assert_eq!(with(s).gate(), OpenGate::Decide, "{s:?}");
        }
        // A threat in what an archive held is a threat in the archive.
        let inner = ScanJob { state: ScanState::Clean, extracted: Some(ScanState::Threat), ..ScanJob::queued() };
        assert_eq!(inner.gate(), OpenGate::Threat);
    }

    #[test]
    fn a_restart_never_turns_a_scan_clean() {
        let mut s = ScanJob { state: ScanState::Scanning, extracted: Some(ScanState::Queued), ..ScanJob::queued() };
        s.recover();
        assert_eq!((s.state, s.extracted), (ScanState::Interrupted, Some(ScanState::Interrupted)));
        let mut done = ScanJob { state: ScanState::Clean, ..ScanJob::queued() };
        done.recover();
        assert_eq!(done.state, ScanState::Clean);
    }

    #[test]
    fn verdicts_are_recorded_without_turning_failures_clean() {
        assert_eq!(recorded(&Verdict::Clean).0, ScanState::Clean);
        let (s, _, name, removed) = recorded(&Verdict::Threat { name: Some("X".into()), removed: true });
        assert_eq!((s, name.as_deref(), removed), (ScanState::Threat, Some("X"), true));
        assert_eq!(recorded(&Verdict::Failed(Fault::Unavailable)).0, ScanState::Unavailable);
        for (f, code) in [
            (Fault::AccessDenied, ScanFaultCode::AccessDenied),
            (Fault::Missing, ScanFaultCode::Missing),
            (Fault::ProcessFailed, ScanFaultCode::ProcessFailed),
            (Fault::Timeout, ScanFaultCode::Timeout),
            (Fault::Unknown, ScanFaultCode::Unknown),
        ] {
            assert_eq!(recorded(&Verdict::Failed(f)), (ScanState::Failed, Some(code), None, false));
        }
        assert_eq!(recorded(&Verdict::Cancelled).0, ScanState::Cancelled);
    }

    #[test]
    fn the_worst_of_several_verdicts_wins() {
        let t = Verdict::Threat { name: None, removed: false };
        assert_eq!(worst(Verdict::Clean, t.clone()), t);
        assert_eq!(worst(t.clone(), Verdict::Failed(Fault::Timeout)), t);
        assert_eq!(worst(Verdict::Clean, Verdict::Failed(Fault::Timeout)), Verdict::Failed(Fault::Timeout));
        assert_eq!(worst(Verdict::Clean, Verdict::Clean), Verdict::Clean);
    }

    #[test]
    fn extraction_waits_for_the_scan_and_stops_for_a_threat() {
        use ExtractGate::{Go, Refuse, Wait};
        let with = |state| ScanJob { state, ..ScanJob::queued() };
        // (state, the policy's gate, the user's gate)
        for (state, auto, user) in [
            (ScanState::Queued, Wait, Wait),
            (ScanState::Scanning, Wait, Wait),
            (ScanState::Clean, Go, Go),
            (ScanState::Unavailable, Go, Go),
            (ScanState::Threat, Refuse, Refuse),
            // Cancelled is not clean: it never lets an archive extract by
            // itself.
            (ScanState::Cancelled, Refuse, Go),
            (ScanState::Failed, Refuse, Go),
            (ScanState::Interrupted, Refuse, Go),
            (ScanState::Changed, Refuse, Go),
        ] {
            assert_eq!(with(state).extraction_gate(false), auto, "{state:?} for the policy");
            assert_eq!(with(state).extraction_gate(true), user, "{state:?} for the user");
        }
        assert_eq!(ExtractGate::of(None, false), Go, "no scan: scanning was off");
        assert_eq!(Go.and(Wait), Wait);
        assert_eq!(Wait.and(Refuse), Refuse);
        // An archive found after the scan ended is held to that scan's result.
        assert!(with(ScanState::Scanning).leaves_auto_extraction_open());
        assert!(with(ScanState::Clean).leaves_auto_extraction_open());
        assert!(!with(ScanState::Cancelled).leaves_auto_extraction_open());
        assert!(!with(ScanState::Failed).leaves_auto_extraction_open());
    }

    #[test]
    fn identity_sees_a_file_change() {
        let dir = std::env::temp_dir().join(format!("voltget-scan-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let f = dir.join("sub").join("a.bin");
        std::fs::write(&f, b"one").unwrap();
        let first = identity_of(&dir).unwrap();
        assert_eq!((first.files, first.bytes), (1, 3));
        assert_eq!(identity_of(&f).unwrap().bytes, 3);
        std::fs::write(&f, b"three").unwrap();
        assert_ne!(identity_of(&dir), Some(first));
        assert_eq!(identity_of(&dir.join("gone")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A torrent's folder holds its archive; the extraction stages beside
    /// it, inside that folder. What the extraction is writing (or what a
    /// killed one left) is not a change to what was scanned — while a file
    /// of the torrent's own that changes still is, and so is a folder that
    /// only looks like another archive's staging.
    #[test]
    fn an_extractions_staging_folder_is_not_a_change_to_what_was_scanned() {
        use voltget_archive::{ArchiveFormat, ExtractionState};
        let dir = std::env::temp_dir().join(format!("voltget-scan-staging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let archive_path = dir.join("Release.zip");
        std::fs::write(&archive_path, b"PK\x03\x04 an archive").unwrap();
        std::fs::write(dir.join("readme.txt"), b"the torrent's own").unwrap();
        let archive = archive_job::ArchiveJob {
            state: ExtractionState::Extracting,
            tasks: vec![archive_job::TaskRecord {
                format: ArchiveFormat::Zip,
                volumes: vec![archive_path.clone()],
                stem: "Release".into(),
                total_bytes: None,
                encrypted: false,
                output: None,
                done: false,
                placing: None,
            }],
            current: 0,
            fault: None,
            engine_detail: None,
            permille: 0,
            wanted: true,
            by_user: false,
            delete_pending: false,
        };
        let scanned = download_identity(&dir, Some(&archive)).unwrap();

        // Mid-extraction: the staging folder fills up.
        std::fs::create_dir_all(dir.join(".Release.vgextract").join("Release")).unwrap();
        std::fs::write(dir.join(".Release.vgextract").join("Release").join("a.bin"), b"being written").unwrap();
        std::fs::create_dir_all(dir.join(".Release (1).vgextract")).unwrap();
        std::fs::write(dir.join(".Release (1).vgextract").join("b.bin"), b"left by a killed run").unwrap();
        assert_eq!(download_identity(&dir, Some(&archive)), Some(scanned), "the scanned files are what they were");
        assert_ne!(identity_of(&dir), Some(scanned), "the folder as a whole did change: the exclusion is doing the work");

        // A folder named like some other archive's staging is the torrent's own.
        std::fs::create_dir_all(dir.join(".Other.vgextract")).unwrap();
        std::fs::write(dir.join(".Other.vgextract").join("c.bin"), b"x").unwrap();
        assert_ne!(download_identity(&dir, Some(&archive)), Some(scanned));
        let _ = std::fs::remove_dir_all(dir.join(".Other.vgextract"));
        assert_eq!(download_identity(&dir, Some(&archive)), Some(scanned));

        // And a change to the torrent's own file is still a change.
        std::fs::write(dir.join("readme.txt"), b"the torrent's own, edited").unwrap();
        assert_ne!(download_identity(&dir, Some(&archive)), Some(scanned));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
