// SPDX-License-Identifier: AGPL-3.0-only
//! Sites the user has chosen to download from over plain HTTP without being
//! asked again.
//!
//! Only VoltGet's own window adds to this list — the user pressing "Download
//! anyway" with "Don't ask again for this site", or a settings page. Nothing a
//! browser or a web page sends can add to it, which is what keeps the warning
//! from being skipped by a site that wants it gone.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "http-trusted-sites.json";
/// A bound on the list, so a runaway UI loop cannot grow the file forever.
const MAX_SITES: usize = 1000;
const MAX_HOST_BYTES: usize = 253;

#[derive(Debug, thiserror::Error)]
pub enum TrustedSitesError {
    #[error("not a valid site name")]
    InvalidHost,
    #[error("too many trusted sites")]
    TooMany,
    #[error("trusted sites file: {0}")]
    Io(#[from] std::io::Error),
    #[error("trusted sites file is not valid: {0}")]
    Corrupt(#[from] serde_json::Error),
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct OnDisk {
    version: u32,
    hosts: BTreeSet<String>,
}

pub struct TrustedSites {
    path: PathBuf,
    hosts: BTreeSet<String>,
}

impl TrustedSites {
    pub fn load(state_dir: &Path) -> Result<Self, TrustedSitesError> {
        let path = state_dir.join(FILE_NAME);
        let hosts = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<OnDisk>(&bytes)?
                .hosts
                .into_iter()
                .filter_map(|h| normalise(&h))
                .take(MAX_SITES)
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path, hosts })
    }

    /// An empty list that saves to the usual place.
    pub fn empty(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join(FILE_NAME),
            hosts: BTreeSet::new(),
        }
    }

    pub fn contains(&self, host: &str) -> bool {
        normalise(host).is_some_and(|h| self.hosts.contains(&h))
    }

    pub fn list(&self) -> Vec<String> {
        self.hosts.iter().cloned().collect()
    }

    pub fn add(&mut self, host: &str) -> Result<(), TrustedSitesError> {
        let h = normalise(host).ok_or(TrustedSitesError::InvalidHost)?;
        if self.hosts.contains(&h) {
            return Ok(());
        }
        if self.hosts.len() >= MAX_SITES {
            return Err(TrustedSitesError::TooMany);
        }
        self.hosts.insert(h.clone());
        if let Err(e) = self.save() {
            self.hosts.remove(&h);
            return Err(e);
        }
        Ok(())
    }

    pub fn remove(&mut self, host: &str) -> Result<bool, TrustedSitesError> {
        let Some(h) = normalise(host) else { return Ok(false) };
        if !self.hosts.remove(&h) {
            return Ok(false);
        }
        if let Err(e) = self.save() {
            self.hosts.insert(h);
            return Err(e);
        }
        Ok(true)
    }

    fn save(&self) -> Result<(), TrustedSitesError> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body = serde_json::to_vec_pretty(&OnDisk {
            version: 1,
            hosts: self.hosts.clone(),
        })?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// A host name as it is compared: lower case, no trailing dot, no port, no
/// brackets. Anything that is not a plausible host is refused rather than
/// stored.
pub fn normalise(host: &str) -> Option<String> {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let h = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(&h).to_string();
    let ok = !h.is_empty()
        && h.len() <= MAX_HOST_BYTES
        && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b':');
    ok.then_some(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_normalised_and_hostile_values_refused() {
        assert_eq!(normalise("NAS.Local."), Some("nas.local".into()));
        assert_eq!(normalise("[fd00::1]"), Some("fd00::1".into()));
        for bad in ["", "   ", "a/b", "a b", "a@b", "a?b", "a#b", &"x".repeat(300)] {
            assert_eq!(normalise(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_list_survives_a_reload_and_removal_is_durable() {
        let dir = std::env::temp_dir().join(format!("voltget-trusted-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut t = TrustedSites::load(&dir).unwrap();
        assert!(!t.contains("nas.local"));
        t.add("NAS.local").unwrap();
        assert!(TrustedSites::load(&dir).unwrap().contains("nas.local"));
        assert!(t.remove("nas.local").unwrap());
        assert!(!TrustedSites::load(&dir).unwrap().contains("nas.local"));
        assert!(t.add("not a host").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
