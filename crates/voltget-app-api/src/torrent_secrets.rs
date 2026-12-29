// SPDX-License-Identifier: AGPL-3.0-only
//! A torrent job's addresses that may carry a secret, on disk only sealed.
//!
//! A private tracker's passkey sits in its announce address; a web seed may
//! be a signed or tokenised URL; either may carry a login. Owner decision
//! (2026-10-08): such an address is never written in plain text. The job
//! store's copy of a torrent job — its link, its torrent details, the
//! user's own tracker list — is written without them, and the originals go
//! into one blob sealed with Windows DPAPI for the current user
//! (`secret::seal`), exactly as a cookie or a site login is. In memory the
//! job keeps them as they were; they are opened again when the store is read.
//!
//! **Fail closed.** When sealing fails (or the download came from a private
//! browser window), nothing of them is written and the store records only
//! that something was not kept. When that mark is read, or a sealed blob does
//! not open (another user, another machine, a damaged store), the job does
//! not run without them — it would not reach the tracker, or would reach it
//! as someone else: it stops with `TorrentSecretUnavailable` and asks for its
//! link or `.torrent` again. Adding either again gives it back what it lost
//! (`revive`).

use serde::{Deserialize, Serialize};
use voltget_torrent::share::without_secrets;
use voltget_torrent::MagnetLink;

use crate::dto::{DownloadError, DownloadErrorKind, ErrorCode};
use crate::{secret, DownloadState, JobRecord, StateChange};

/// What the plain-text copy left out: the originals, whole.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TorrentSecrets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info_trackers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info_web_seeds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_trackers: Option<Vec<String>>,
}

/// The sentence the job's error carries (technical detail; the UI says it in
/// the user's language from the code). Never the address itself.
pub(crate) const LOST: &str = "an address of this torrent carried a secret (a passkey, a login or a signed link) that could not be kept; add its link or .torrent again";

impl TorrentSecrets {
    /// Take out of `job` (the copy about to be written) every address that
    /// may carry a secret. `None` when it has none.
    pub(crate) fn take(job: &mut JobRecord) -> Option<Self> {
        let t = job.torrent.as_mut()?;
        let private = t.info.as_ref().is_some_and(|i| i.private);
        let mut out = Self::default();
        if let Ok(m) = MagnetLink::parse(&job.request.url) {
            let (tr, a) = without_secrets(&m.trackers, private);
            let (ws, b) = without_secrets(&m.web_seeds, false);
            if a + b > 0 {
                out.url = Some(std::mem::replace(&mut job.request.url, MagnetLink { trackers: tr, web_seeds: ws, ..m }.to_uri()));
            }
        }
        if let Some(info) = t.info.as_mut() {
            let (tr, a) = without_secrets(&info.trackers, private);
            if a > 0 {
                out.info_trackers = Some(std::mem::replace(&mut info.trackers, tr));
            }
            let (ws, b) = without_secrets(&info.web_seeds, false);
            if b > 0 {
                out.info_web_seeds = Some(std::mem::replace(&mut info.web_seeds, ws));
            }
        }
        if let Some(list) = t.trackers.as_mut() {
            let (tr, a) = without_secrets(list, private);
            if a > 0 {
                out.user_trackers = Some(std::mem::replace(list, tr));
            }
        }
        (out != Self::default()).then_some(out)
    }

    /// Put the originals back (the job as it was in memory).
    pub(crate) fn restore(self, job: &mut JobRecord) {
        if let Some(url) = self.url {
            job.request.url = url;
        }
        if let Some(t) = job.torrent.as_mut() {
            if let Some(info) = t.info.as_mut() {
                if let Some(tr) = self.info_trackers {
                    info.trackers = tr;
                }
                if let Some(ws) = self.info_web_seeds {
                    info.web_seeds = ws;
                }
            }
            if let Some(list) = self.user_trackers {
                t.trackers = Some(list);
            }
        }
    }

    /// Sealed for the current Windows user, as hex. `None`: could not be.
    pub(crate) fn seal(&self) -> Option<String> {
        let json = serde_json::to_vec(self).ok()?;
        secret::seal(secret::Purpose::TorrentAddresses, &json).ok().map(hex::encode)
    }

    #[allow(dead_code)]
    pub(crate) fn open(sealed: &str) -> Option<Self> {
        Self::open_with(sealed, &secret::open).ok()
    }

    /// [`Self::open`] with the opener given, saying why not (L4):
    /// `Unsupported` when no key is available now (the keyring is locked or
    /// absent: the blob is kept and the job waits for it, never runs without
    /// it), `InvalidData` when the blob does not open or is not one.
    pub(crate) fn open_with(sealed: &str, open: &dyn Fn(secret::Purpose, &[u8]) -> std::io::Result<Vec<u8>>) -> Result<Self, std::io::ErrorKind> {
        let blob = hex::decode(sealed).map_err(|_| std::io::ErrorKind::InvalidData)?;
        let bytes = open(secret::Purpose::TorrentAddresses, &blob).map_err(|e| e.kind())?;
        serde_json::from_slice(&bytes).map_err(|_| std::io::ErrorKind::InvalidData)
    }
}

/// Whether a job stopped because it lost an address with a secret.
pub(crate) fn is_lost(job: &JobRecord) -> bool {
    job.error.as_ref().is_some_and(|e| e.code == ErrorCode::TorrentSecretUnavailable)
}

/// The job lost an address with a secret: it does not run, or seed, without
/// it. A finished one keeps its files and stays finished; one not finished
/// stops. Either says why and asks for its link or `.torrent` again.
pub(crate) fn mark_lost(job: &mut JobRecord, unix_now: u64) {
    job.error = Some(DownloadError {
        kind: DownloadErrorKind::AuthRequired,
        code: ErrorCode::TorrentSecretUnavailable,
        message: LOST.to_string(),
        retryable: false,
        retry_after_secs: None,
        security: None,
    });
    job.wanted = false;
    if let Some(t) = job.torrent.as_mut() {
        t.seeding = None;
        t.share_when_checked = false;
    }
    if job.state != DownloadState::Completed {
        job.state = DownloadState::Failed;
    }
    job.history.push(StateChange { at_unix: unix_now, state: job.state, reason: Some("needs its link or .torrent again".into()) });
}

/// Its link (and, for a `.torrent`, its details) given again: what it lost
/// is back. A job not finished is queued to carry on.
pub(crate) fn revive(job: &mut JobRecord, url: String, info: Option<voltget_torrent::TorrentInfo>, start: bool) {
    job.request.url = url;
    // A blob kept sealed while the keyring was locked (L4) is replaced by
    // what the user gave now; it is sealed again from that at the next save.
    job.sealed_torrent = None;
    if let (Some(t), Some(info)) = (job.torrent.as_mut(), info) {
        if let Some(have) = t.info.as_mut() {
            have.trackers = info.trackers;
            have.web_seeds = info.web_seeds;
        }
    }
    job.error = None;
    if job.state == DownloadState::Failed {
        job.state = if start { DownloadState::Queued } else { DownloadState::Paused };
        job.wanted = start;
    }
}
