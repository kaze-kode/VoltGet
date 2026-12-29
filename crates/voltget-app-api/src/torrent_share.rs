// SPDX-License-Identifier: AGPL-3.0-only
//! Copy a torrent's link or identity, export its `.torrent` (prep/09
//! "Copy / export").
//!
//! Nothing that may carry a secret leaves by default: a tracker passkey, a
//! signed or tokenised web seed, a login in an address (`voltget_torrent::share`).
//! The link copied leaves such addresses out unless asked; the exported file
//! never holds them, asked or not. Only how many were left out is reported.
//! The info dictionary is exported byte for byte: the file re-adds as the
//! same torrent.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use voltget_torrent::share;
use voltget_torrent::MagnetLink;

use crate::torrent_create::{output_path, save_new};
use crate::{ApiResult, CoreApiError, CoreState, DownloadId};

/// A torrent's identities, as hex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentIdentities {
    pub v1: Option<String>,
    pub v2: Option<String>,
}

/// A magnet link to copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentLinkCopy {
    pub link: String,
    /// Addresses left out because they may carry a secret.
    pub omitted: usize,
}

/// A `.torrent` written out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedTorrent {
    pub path: String,
    /// Addresses left out because they may carry a secret.
    pub omitted: usize,
    /// A private torrent: its trackers (member-specific) are never written.
    pub private: bool,
}

/// What a torrent job knows about itself, for copying out.
struct Known {
    info: Option<voltget_torrent::TorrentInfo>,
    key: voltget_torrent::InfoHash,
    magnet: Option<MagnetLink>,
    user_trackers: Option<Vec<String>>,
}

fn none(id: DownloadId) -> CoreApiError {
    CoreApiError::UnknownDownload(id)
}

impl CoreState {
    async fn known(&self, id: DownloadId) -> ApiResult<Known> {
        let inner = self.inner.lock().await;
        let job = inner.jobs.get(&id).ok_or_else(|| none(id))?;
        let t = job.torrent.as_ref().ok_or_else(|| CoreApiError::InvalidRequest("this download is not a torrent".into()))?;
        Ok(Known { info: t.info.clone(), key: t.info_hash, magnet: MagnetLink::parse(&job.request.url).ok(), user_trackers: t.trackers.clone() })
    }

    /// Its v1 and v2 identities (a hybrid has both).
    pub async fn torrent_identities(&self, id: DownloadId) -> ApiResult<TorrentIdentities> {
        let k = self.known(id).await?;
        let h = match (&k.info, &k.magnet) {
            (Some(info), _) => info.hashes(),
            (None, Some(m)) => m.hashes,
            (None, None) => voltget_torrent::InfoHashes::of(k.key),
        };
        Ok(TorrentIdentities { v1: h.v1.map(hex::encode), v2: h.v2.map(hex::encode) })
    }

    /// A magnet link for it: every identity, its name, its trackers and web
    /// seeds — those that may carry a secret only when `with_secrets`.
    pub async fn torrent_link(&self, id: DownloadId, with_secrets: bool) -> ApiResult<TorrentLinkCopy> {
        let k = self.known(id).await?;
        let hashes = match (&k.info, &k.magnet) {
            (Some(info), _) => info.hashes(),
            (None, Some(m)) => m.hashes,
            (None, None) => voltget_torrent::InfoHashes::of(k.key),
        };
        let name = k.info.as_ref().map(|i| i.name.clone()).or_else(|| k.magnet.as_ref().and_then(|m| m.display_name.clone())).unwrap_or_default();
        let trackers = match &k.user_trackers {
            Some(list) => list.clone(),
            None => {
                let mut all = k.info.as_ref().map(|i| i.trackers.clone()).unwrap_or_default();
                for t in k.magnet.as_ref().map(|m| m.trackers.clone()).unwrap_or_default() {
                    if !all.contains(&t) {
                        all.push(t);
                    }
                }
                all
            }
        };
        let mut seeds = k.info.as_ref().map(|i| i.web_seeds.clone()).unwrap_or_default();
        for w in k.magnet.as_ref().map(|m| m.web_seeds.clone()).unwrap_or_default() {
            if !seeds.contains(&w) {
                seeds.push(w);
            }
        }
        let private = k.info.as_ref().is_some_and(|i| i.private);
        let (link, omitted) = share::magnet_link(&hashes, &name, &trackers, &seeds, private, with_secrets);
        Ok(TorrentLinkCopy { link, omitted })
    }

    /// Write its `.torrent` at `path` (never replacing a file), without any
    /// address that may carry a secret, its info dictionary exactly as it is.
    pub async fn export_torrent(&self, id: DownloadId, path: String) -> ApiResult<ExportedTorrent> {
        let out: PathBuf = output_path(&path)?;
        let k = self.known(id).await?;
        let info = k.info.as_ref().ok_or_else(|| CoreApiError::InvalidRequest("this torrent's details have not arrived yet".into()))?;
        let bytes = self.torrent_metadata(id, &k.key).await?.ok_or_else(|| CoreApiError::InvalidRequest("this torrent's details are not kept".into()))?;
        let (own_tiers, own_seeds) = share::addresses(&bytes).map_err(|e| CoreApiError::Engine(e.to_string()))?;
        let tiers: Vec<Vec<String>> = match &k.user_trackers {
            Some(list) => vec![list.clone()],
            None => {
                let mut tiers = own_tiers;
                let have: Vec<String> = tiers.iter().flatten().cloned().collect();
                let extra: Vec<String> = k.magnet.as_ref().map(|m| m.trackers.clone()).unwrap_or_default().into_iter().filter(|t| !have.contains(t)).collect();
                if !extra.is_empty() {
                    tiers.push(extra);
                }
                tiers
            }
        };
        let mut seeds = own_seeds;
        for w in k.magnet.as_ref().map(|m| m.web_seeds.clone()).unwrap_or_default() {
            if !seeds.contains(&w) {
                seeds.push(w);
            }
        }
        let cleaned = share::clean_torrent(&bytes, &tiers, &seeds).map_err(|e| CoreApiError::Engine(e.to_string()))?;
        let private = info.private;
        let written = tokio::task::spawn_blocking({
            let out = out.clone();
            move || save_new(&out, &cleaned.bytes).map(|_| cleaned.omitted)
        })
        .await
        .map_err(|e| CoreApiError::Engine(e.to_string()))?;
        match written {
            Ok(omitted) => Ok(ExportedTorrent { path: out.to_string_lossy().into_owned(), omitted, private }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(CoreApiError::InvalidRequest("a file of that name is already there; it is never replaced".into())),
            Err(e) => Err(CoreApiError::Store(format!("the torrent could not be saved: {e}"))),
        }
    }
}
