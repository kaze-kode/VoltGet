// SPDX-License-Identifier: AGPL-3.0-only
//! One export, start to verified finish, whatever the provider.
//!
//! The driver owns what every provider shares: that the local file is still
//! the one the export began with, the provider's size limit, reading one
//! chunk at a time, pacing to a speed limit, cancellation, bounded retries
//! that honour `Retry-After`, refreshing an expired token once, and the
//! final comparison of the provider's record of the file with the local
//! file. A provider module only speaks its API (`gdrive`, `onedrive`,
//! `dropbox`, `s3`, `telegram`, `webdav` for Nextcloud and any WebDAV
//! server, `mediafire`, `boxcom`, `pcloud`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::http::{CloudRequest, CloudResponse, CloudTransport, RetryPolicy};
use crate::oauth::{self, OAuthEndpoints};
use crate::{unix_now, CloudError, Conflict, Credentials, LocalIdentity, RemoteFile, Target, UploadSession, Verified};

/// Where each provider's API lives. Defaults are the providers' own; tests
/// point them at fakes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub google_api: String,
    pub google_upload: String,
    pub graph: String,
    pub dropbox_api: String,
    pub dropbox_content: String,
    pub telegram: String,
    pub google_oauth: OAuthEndpoints,
    pub microsoft_oauth: OAuthEndpoints,
    pub dropbox_oauth: OAuthEndpoints,
    /// MediaFire's Core API.
    pub mediafire: String,
    pub box_api: String,
    pub box_upload: String,
    /// Box's sign-in. Its token address is the build's token service
    /// (`CloudApps`), which holds the app's confidential secret: Box's code
    /// exchange and refresh need it, and a desktop program cannot keep one.
    pub box_oauth: OAuthEndpoints,
    /// pCloud's API hosts, United States first, then Europe: the only hosts a
    /// pCloud token is ever sent to.
    pub pcloud_hosts: Vec<String>,
    /// pCloud's sign-in; its token address is the build's token service, as
    /// Box's.
    pub pcloud_oauth: OAuthEndpoints,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            google_api: "https://www.googleapis.com".into(),
            google_upload: "https://www.googleapis.com".into(),
            graph: "https://graph.microsoft.com/v1.0".into(),
            dropbox_api: "https://api.dropboxapi.com".into(),
            dropbox_content: "https://content.dropboxapi.com".into(),
            telegram: "https://api.telegram.org".into(),
            google_oauth: OAuthEndpoints::google(),
            microsoft_oauth: OAuthEndpoints::microsoft(),
            dropbox_oauth: OAuthEndpoints::dropbox(),
            mediafire: "https://www.mediafire.com/api/1.5".into(),
            box_api: "https://api.box.com/2.0".into(),
            box_upload: "https://upload.box.com/api/2.0".into(),
            box_oauth: OAuthEndpoints::box_com(),
            pcloud_hosts: vec!["https://api.pcloud.com".into(), "https://eapi.pcloud.com".into()],
            pcloud_oauth: OAuthEndpoints::pcloud(),
        }
    }
}

/// What an export is doing, for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Preparing,
    Authenticating,
    Uploading,
    Verifying,
}

/// How an export reports back while it runs. Called from the export's own
/// task; implementations must not block.
pub trait Progress: Send + Sync {
    fn phase(&self, phase: Phase);
    /// Bytes the provider has accepted, and the session that continues from
    /// there. The caller keeps both (sealed) so a restart can resume.
    fn committed(&self, bytes: u64, session: &UploadSession);
    /// The credentials changed (a refreshed token); the caller re-seals them.
    fn credentials(&self, creds: &Credentials);
}

/// A checksum the provider keeps for the uploaded file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteHash {
    Sha256(String),
    QuickXor(String),
    Dropbox(String),
    /// Box's and pCloud's SHA-1 of the stored file.
    Sha1(String),
    /// The provider keeps none VoltGet can compare; size only (S3 checks each
    /// part's SHA-256 as it arrives instead; Telegram keeps none).
    None,
}

/// What a provider module hands back when the upload is done.
#[derive(Debug, Clone)]
pub struct Finished {
    pub remote: RemoteFile,
    pub hash: RemoteHash,
}

/// One export of one local file to one target.
pub struct Export {
    pub target: Target,
    pub credentials: Credentials,
    pub endpoints: Endpoints,
    /// The completed local file.
    pub path: PathBuf,
    /// The name it gets at the destination.
    pub name: String,
    /// What the local file was when the export was first started.
    pub identity: LocalIdentity,
    /// Where a previous attempt got to: its session and the bytes the
    /// provider had accepted.
    pub session: UploadSession,
    pub committed: u64,
    pub conflict: Conflict,
    pub cancelled: Arc<AtomicBool>,
    /// Upload speed limit, bytes a second, for this export alone. Ignored
    /// when `pacer` is set.
    pub max_bps: Option<u64>,
    /// An upload speed limit this export shares with every other export
    /// that holds the same pacer: what they send together keeps to it, and a
    /// new rate applies from the next chunk any of them sends.
    pub pacer: Option<Arc<Pacer>>,
    pub retry: RetryPolicy,
    /// Tests only: a smaller chunk than the provider's own (it must still be
    /// a multiple the provider accepts).
    pub chunk_override: Option<u64>,
    /// Where each request's transport keeps, live, the bytes it has sent
    /// (the File Explorer's progress of one large request). `None` for an
    /// export.
    pub sent: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// A cancel stops the request in flight, not only the next one (the
    /// File Explorer). Exports keep stopping between requests.
    pub abort_requests: bool,
    /// Replace a file already at the name, instead of keeping both or
    /// failing: only when the user chose to (the File Explorer), and only
    /// where the provider can do it as one step (WebDAV `MOVE` with
    /// `Overwrite: T`).
    pub overwrite: bool,
    /// The pacer `max_bps` makes, when no shared one is given.
    own_pacer: Option<Arc<Pacer>>,
}

/// An upload speed limit, in bytes a second, kept by every sender that
/// holds it, together. Each sender reports what it sent and waits as long
/// as the shared budget asks; idle time earns at most [`Pacer::BURST`] of
/// credit, so a pause never turns into a burst over the limit.
#[derive(Debug, Default)]
pub struct Pacer {
    /// 0: unlimited.
    bps: std::sync::atomic::AtomicU64,
    /// When the budget is free again.
    next: std::sync::Mutex<Option<Instant>>,
}

impl Pacer {
    /// Credit an idle limit keeps: one second of sending.
    pub const BURST: Duration = Duration::from_secs(1);

    pub fn new(bps: Option<u64>) -> Self {
        let p = Self::default();
        p.set(bps);
        p
    }

    /// A new rate (`None` or 0: unlimited). Senders keep to it from their
    /// next chunk.
    pub fn set(&self, bps: Option<u64>) {
        self.bps.store(bps.unwrap_or(0), Ordering::Relaxed);
    }

    pub fn limit(&self) -> Option<u64> {
        Some(self.bps.load(Ordering::Relaxed)).filter(|b| *b > 0)
    }

    /// `bytes` were sent at `now`: how long the sender waits before it sends
    /// more.
    pub fn reserve(&self, bytes: u64, now: Instant) -> Duration {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let Some(bps) = self.limit() else {
            *next = None;
            return Duration::ZERO;
        };
        let floor = now.checked_sub(Self::BURST).unwrap_or(now);
        let base = next.map_or(floor, |n| n.max(floor));
        let free = base + Duration::from_secs_f64(bytes as f64 / bps as f64);
        *next = Some(free);
        free.saturating_duration_since(now)
    }
}

impl Export {
    #[allow(clippy::too_many_arguments)]
    pub fn new(target: Target, credentials: Credentials, path: PathBuf, name: String, identity: LocalIdentity, session: UploadSession, committed: u64, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            target,
            credentials,
            endpoints: Endpoints::default(),
            path,
            name,
            identity,
            session,
            committed,
            conflict: Conflict::default(),
            cancelled,
            max_bps: None,
            pacer: None,
            retry: RetryPolicy::default(),
            chunk_override: None,
            sent: None,
            abort_requests: false,
            overwrite: false,
            own_pacer: None,
        }
    }

    /// Upload, then check the provider's record against the local file.
    pub async fn run(mut self, t: &dyn CloudTransport, p: &dyn Progress) -> Result<Verified, CloudError> {
        p.phase(Phase::Preparing);
        self.check_local()?;
        let provider = self.target.provider();
        if let Some(limit) = provider.max_file_bytes() {
            if self.identity.size > limit {
                return Err(CloudError::TooLarge { provider: provider.as_str(), limit });
            }
        }
        if oauth::expired(&self.credentials) {
            p.phase(Phase::Authenticating);
            self.refresh(t, p).await?;
        }
        p.phase(Phase::Uploading);
        let finished = match self.target.clone() {
            Target::GoogleDrive { folder } => crate::gdrive::upload(&mut self, t, p, &folder).await?,
            Target::OneDrive { folder } => crate::onedrive::upload(&mut self, t, p, &folder).await?,
            Target::Dropbox { folder } => crate::dropbox::upload(&mut self, t, p, &folder).await?,
            Target::S3 { .. } => crate::s3::upload(&mut self, t, p).await?,
            Target::Telegram { chat_id, api_base } => crate::telegram::upload(&mut self, t, p, &chat_id, api_base.as_deref()).await?,
            Target::Nextcloud { .. } | Target::WebDav { .. } => crate::webdav::upload(&mut self, t, p).await?,
            Target::MediaFire { folder } => crate::mediafire::upload(&mut self, t, p, &folder).await?,
            Target::Box { folder } => crate::boxcom::upload(&mut self, t, p, &folder).await?,
            Target::PCloud { folder } => crate::pcloud::upload(&mut self, t, p, &folder).await?,
            Target::Mega { .. } => return Err(CloudError::NotConfigured("MEGA uploads are not available in this build".into())),
        };
        p.phase(Phase::Verifying);
        self.verify(finished).await
    }

    /// The local file is still the one the export began with.
    pub(crate) fn check_local(&self) -> Result<(), CloudError> {
        let now = LocalIdentity::of(&self.path, None).map_err(|e| CloudError::LocalFile(e.to_string()))?;
        if !self.identity.same_file(&now) {
            return Err(CloudError::LocalFileChanged);
        }
        Ok(())
    }

    async fn verify(&self, f: Finished) -> Result<Verified, CloudError> {
        // Unchanged while it was read: what was sent is this file.
        self.check_local()?;
        if f.remote.size != self.identity.size {
            return Err(CloudError::Mismatch(format!("the provider holds {} bytes of {}", f.remote.size, self.identity.size)));
        }
        let mut remote = f.remote;
        let cancelled = self.cancelled.clone();
        let stop = move || cancelled.load(Ordering::Relaxed);
        let compare = |kind: &str, ours: &str, theirs: &str| -> Result<(), CloudError> {
            if ours.eq_ignore_ascii_case(theirs) {
                Ok(())
            } else {
                Err(CloudError::Mismatch(format!("its {kind} differs from the local file's")))
            }
        };
        match &f.hash {
            RemoteHash::None => {}
            RemoteHash::Sha256(theirs) if self.identity.sha256.is_some() => {
                compare("SHA-256", self.identity.sha256.as_deref().unwrap_or_default(), theirs)?;
                remote.checked_by = Some("sha256".into());
            }
            RemoteHash::Sha1(theirs) => {
                let ours = crate::hash::sha1_file(&self.path, &stop).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        CloudError::Cancelled
                    } else {
                        CloudError::LocalFile(e.to_string())
                    }
                })?;
                compare("SHA-1", &ours, theirs)?;
                remote.checked_by = Some("sha1".into());
            }
            hash => {
                let ours = crate::hash::hash_file(&self.path, &stop).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        CloudError::Cancelled
                    } else {
                        CloudError::LocalFile(e.to_string())
                    }
                })?;
                let (kind, mine, theirs) = match hash {
                    RemoteHash::Sha256(v) => ("sha256", ours.sha256, v),
                    RemoteHash::QuickXor(v) => ("quick_xor", ours.quick_xor, v),
                    RemoteHash::Dropbox(v) => ("dropbox_content_hash", ours.dropbox, v),
                    RemoteHash::None | RemoteHash::Sha1(_) => unreachable!(),
                };
                compare(kind, &mine, theirs)?;
                remote.checked_by = Some(kind.into());
            }
        }
        Ok(Verified { remote, verified_unix: unix_now() })
    }

    /// The chunk size to use: the provider's own, or a test's.
    pub(crate) fn chunk(&self, provider_default: u64) -> u64 {
        self.chunk_override.unwrap_or(provider_default)
    }

    /// `len` bytes of the local file from `offset` (fewer at its end).
    pub(crate) async fn read_chunk(&self, offset: u64, len: u64) -> Result<Bytes, CloudError> {
        let io = |e: std::io::Error| CloudError::LocalFile(e.to_string());
        let mut f = tokio::fs::File::open(&self.path).await.map_err(io)?;
        f.seek(std::io::SeekFrom::Start(offset)).await.map_err(io)?;
        let mut buf = Vec::with_capacity(len as usize);
        (&mut f).take(len).read_to_end(&mut buf).await.map_err(io)?;
        if (buf.len() as u64) < len.min(self.identity.size.saturating_sub(offset)) {
            return Err(CloudError::LocalFileChanged);
        }
        Ok(Bytes::from(buf))
    }

    /// Wait as long as the speed limit asks after `bytes` more were sent.
    pub(crate) async fn pace(&mut self, bytes: u64) -> Result<(), CloudError> {
        let pacer = match (&self.pacer, self.max_bps.filter(|b| *b > 0)) {
            (Some(shared), _) => shared.clone(),
            (None, Some(bps)) => self.own_pacer.get_or_insert_with(|| Arc::new(Pacer::new(Some(bps)))).clone(),
            (None, None) => return Ok(()),
        };
        let wait = pacer.reserve(bytes, Instant::now());
        if !wait.is_zero() {
            self.sleep(wait).await?;
        }
        Ok(())
    }

    /// Count `bytes` already sent against a shared limit without waiting.
    pub(crate) fn count_sent(&self, bytes: u64) {
        if let Some(p) = &self.pacer {
            p.reserve(bytes, Instant::now());
        }
    }

    /// Sleep, waking for a cancel within a tenth of a second.
    pub(crate) async fn sleep(&self, d: Duration) -> Result<(), CloudError> {
        let until = Instant::now() + d;
        while Instant::now() < until {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(CloudError::Cancelled);
            }
            tokio::time::sleep((until - Instant::now()).min(Duration::from_millis(100))).await;
        }
        Ok(())
    }

    fn oauth_endpoints(&self) -> Option<&OAuthEndpoints> {
        match self.target.provider() {
            crate::ProviderKind::GoogleDrive => Some(&self.endpoints.google_oauth),
            crate::ProviderKind::OneDrive => Some(&self.endpoints.microsoft_oauth),
            crate::ProviderKind::Dropbox => Some(&self.endpoints.dropbox_oauth),
            crate::ProviderKind::Box => Some(&self.endpoints.box_oauth),
            _ => None,
        }
    }

    /// Replace the credentials (a provider that renews its own, as
    /// MediaFire's signing key), and tell the caller to keep the new ones.
    pub(crate) fn renewed(&mut self, p: &dyn Progress, creds: Credentials) {
        self.credentials = creds;
        p.credentials(&self.credentials);
    }

    async fn refresh(&mut self, t: &dyn CloudTransport, p: &dyn Progress) -> Result<(), CloudError> {
        let e = self.oauth_endpoints().cloned().ok_or(CloudError::AuthRequired)?;
        let fresh = oauth::refresh(t, &e, &self.credentials).await?;
        self.credentials = fresh;
        p.credentials(&self.credentials);
        Ok(())
    }

    /// Send a request, with the policy's retries. `build` makes the request
    /// from the current credentials (a refresh changes them); `classify`
    /// says what an answer means, `None` for one the caller handles itself.
    /// A `401` refreshes the token once and asks again.
    pub(crate) async fn call(
        &mut self,
        t: &dyn CloudTransport,
        p: &dyn Progress,
        build: &(dyn Fn(&Credentials) -> CloudRequest + Send + Sync),
        classify: &(dyn Fn(&CloudResponse) -> Option<CloudError> + Send + Sync),
    ) -> Result<CloudResponse, CloudError> {
        let mut attempt = 1u32;
        let mut refreshed = false;
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(CloudError::Cancelled);
            }
            let mut request = build(&self.credentials);
            if let Some(sent) = &self.sent {
                request.sent = Some(sent.clone());
            }
            if self.abort_requests {
                request.abort = Some(self.cancelled.clone());
            }
            let error = match t.send(request).await {
                Ok(r) => match classify(&r) {
                    None => return Ok(r),
                    Some(e) => e,
                },
                Err(e) => CloudError::from(e),
            };
            if error == CloudError::AuthRequired && !refreshed && self.oauth_endpoints().is_some() {
                refreshed = true;
                p.phase(Phase::Authenticating);
                self.refresh(t, p).await?;
                p.phase(Phase::Uploading);
                continue;
            }
            attempt += 1;
            match self.retry.delay_before(attempt, &error) {
                Some(d) => {
                    tracing::info!(provider = %self.target.provider(), attempt, wait_ms = d.as_millis() as u64, code = error.code(), "an export request will be tried again");
                    self.sleep(d).await?;
                }
                None => return Err(error),
            }
        }
    }
}

/// The access token of OAuth credentials.
pub(crate) fn bearer(c: &Credentials) -> &str {
    match c {
        Credentials::OAuth { access_token, .. } => access_token,
        _ => "",
    }
}

/// JSON for an HTTP header: every non-ASCII character as `\uXXXX`
/// (Dropbox's `Dropbox-API-Arg`, which must be ASCII).
pub(crate) fn header_json(v: &serde_json::Value) -> String {
    let s = v.to_string();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() && !c.is_ascii_control() {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two senders on one pacer keep to its rate together, not each to it:
    /// the bug was one limit per export, so two exports sent at twice it.
    #[test]
    fn senders_on_one_pacer_share_its_rate() {
        let p = Pacer::new(Some(1_000_000));
        let t0 = Instant::now() + Duration::from_secs(10);
        let mut waited_until = t0;
        // A, then B, then A, then B: 1 MB each, sent the moment the last wait
        // ended. Four MB in all at 1 MB/s take three seconds after the first
        // second's credit.
        for _ in 0..4 {
            let now = waited_until;
            waited_until = now + p.reserve(1_000_000, now);
        }
        let took = waited_until - t0;
        assert!(took >= Duration::from_millis(2_999) && took <= Duration::from_millis(3_001), "{took:?}");
    }

    #[test]
    fn idle_time_earns_no_more_than_one_second_of_credit() {
        let p = Pacer::new(Some(1_000_000));
        let t0 = Instant::now() + Duration::from_secs(10);
        assert_eq!(p.reserve(1_000_000, t0), Duration::ZERO, "one second of credit");
        // Idle for a minute, then 5 MB at once: four seconds' wait, not none.
        let later = t0 + Duration::from_secs(60);
        let w = p.reserve(5_000_000, later);
        assert!(w >= Duration::from_millis(3_999) && w <= Duration::from_millis(4_001), "{w:?}");
    }

    #[test]
    fn a_new_rate_applies_from_the_next_chunk_and_none_means_unlimited() {
        let p = Pacer::new(Some(1_000_000));
        let t0 = Instant::now() + Duration::from_secs(10);
        p.reserve(1_000_000, t0);
        p.set(Some(500_000));
        let w = p.reserve(1_000_000, t0);
        assert!(w >= Duration::from_millis(1_999) && w <= Duration::from_millis(2_001), "{w:?}");
        p.set(None);
        assert_eq!(p.limit(), None);
        assert_eq!(p.reserve(100_000_000, t0), Duration::ZERO);
        p.set(Some(0));
        assert_eq!(p.limit(), None, "0 is unlimited too");
    }

    #[test]
    fn header_json_is_ascii() {
        let v = serde_json::json!({"path": "/VoltGet/Résumé – 日本.pdf"});
        let h = header_json(&v);
        assert!(h.is_ascii());
        assert_eq!(serde_json::from_str::<serde_json::Value>(&h).unwrap(), v, "still the same JSON");
    }
}
