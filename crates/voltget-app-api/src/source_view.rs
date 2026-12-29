// SPDX-License-Identifier: AGPL-3.0-only
//! How a download's source reads to a person: who serves it, and how that
//! source is doing. What the Source column, the details pane and the
//! Progress window's SOURCE figure show, computed here so the shell never
//! looks at a URL, a host or a provider to decide it.
//!
//! **The label** names the source the user added (the canonical source), never
//! the link bytes arrive from, and never anything of a URL beyond its site: a
//! provider's or well-known site's display name, else the registrable domain
//! (`files.example.co.uk` → `example.co.uk`). An address with no domain (an IP
//! literal, a machine on the LAN) has no label; its origin says what it is.
//! The display names are presentation only: resolution never reads them
//! (`voltget_core::source` understands behaviour, not names), and a site not
//! listed reads as its domain, correctly, with no code change.
//!
//! **The health** is read from facts the Core and the job already hold:
//! probing is resolving; a network getting or checking a link of its own is
//! refreshing or verifying; a source that answered as the file (a probe
//! recorded its identity) is verified; a login it waits for, or refused; a
//! source gone, or a file that changed. Nothing is inferred beyond them.

use serde::{Deserialize, Serialize};

use crate::dto::{DownloadError, DownloadState, ErrorCode, VoltBoostTelemetry};
use crate::queues::WaitReason;

/// Who serves a download, and how that source is doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourcePresentation {
    /// A provider's or site's display name, or the registrable domain.
    /// Absent where the origin says it all (an address with no domain, a
    /// torrent). Never a URL, path, query or token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub origin: SourceOrigin,
    pub health: SourceHealth,
}

/// What kind of source the label names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceOrigin {
    /// A web site, by its display name or domain.
    #[default]
    Site,
    /// A direct address with no domain: an IP literal or a LAN name.
    Address,
    /// A BitTorrent swarm.
    Torrent,
    /// A file on this computer or a share.
    Local,
}

/// How the source is doing, as far as VoltGet knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceHealth {
    /// Not asked yet (queued, never probed).
    #[default]
    Pending,
    /// Being asked what it serves: the probe, and the page or redirect it
    /// may lead through.
    Resolving,
    /// A network is getting a link of its own.
    Refreshing,
    /// A network's fresh link is being checked against the bytes on disk.
    Verifying,
    /// It answered as the file: its identity (length, validator) is known,
    /// and every link any network uses was proven to serve it.
    Verified,
    /// Waiting for a login the site or proxy refused.
    WaitingSignIn,
    /// It needs a sign-in VoltGet does not have.
    SignInRequired,
    /// It no longer serves the file, or offered nothing that could safely be
    /// taken as the file.
    Unavailable,
    /// It serves another file (or another version) than the one begun.
    Mismatch,
}

/// Display names of well-known sites, by host suffix. Presentation only.
const DISPLAY_NAMES: &[(&str, &str)] = &[
    ("mediafire.com", "MediaFire"),
    ("github.com", "GitHub"),
    ("githubusercontent.com", "GitHub"),
    ("drive.google.com", "Google Drive"),
    ("drive.usercontent.google.com", "Google Drive"),
    ("docs.google.com", "Google Docs"),
    ("dropbox.com", "Dropbox"),
    ("dropboxusercontent.com", "Dropbox"),
    ("1drv.ms", "OneDrive"),
    ("onedrive.live.com", "OneDrive"),
    ("sharepoint.com", "SharePoint"),
    ("box.com", "Box"),
    ("pixeldrain.com", "PixelDrain"),
    ("gofile.io", "GoFile"),
    ("wetransfer.com", "WeTransfer"),
    ("mega.nz", "MEGA"),
    ("sourceforge.net", "SourceForge"),
    ("gitlab.com", "GitLab"),
    ("archive.org", "Internet Archive"),
    ("youtube.com", "YouTube"),
];

/// The label and origin for a download added from `url`.
pub fn label_for(url: &str) -> (Option<String>, SourceOrigin) {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("magnet:") || lower.ends_with(".torrent") && !lower.contains("://") {
        return (None, SourceOrigin::Torrent);
    }
    if lower.starts_with("file:") || lower.starts_with("\\\\") || lower.get(1..3) == Some(":\\") {
        return (None, SourceOrigin::Local);
    }
    let Ok(uri) = url.trim().parse::<http::Uri>() else { return (None, SourceOrigin::Site) };
    let Some(host) = uri.host().map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase()) else { return (None, SourceOrigin::Site) };
    if host.parse::<std::net::IpAddr>().is_ok() || !host.contains('.') {
        return (None, SourceOrigin::Address);
    }
    let known = DISPLAY_NAMES.iter().find(|(suffix, _)| host == *suffix || host.ends_with(&format!(".{suffix}")));
    let label = known.map(|(_, name)| (*name).to_string()).unwrap_or_else(|| voltget_core::source::page::site_of(&host));
    (Some(label), SourceOrigin::Site)
}

/// What a job knows, for [`health`].
pub struct HealthFacts<'a> {
    pub state: DownloadState,
    pub waiting: Option<WaitReason>,
    pub error: Option<&'a DownloadError>,
    /// A probe recorded the source's identity (its validator, `none` or not).
    pub probed: bool,
    /// The live per-network telemetry, while it runs.
    pub boost: Option<&'a VoltBoostTelemetry>,
}

/// How the source is doing, from what the job and the engine report.
pub fn health(f: &HealthFacts<'_>) -> SourceHealth {
    use SourceHealth as H;
    if let Some(e) = f.error.filter(|_| matches!(f.state, DownloadState::Failed | DownloadState::Cancelled)) {
        return match e.code {
            ErrorCode::SourceSignInRequired | ErrorCode::HttpUnauthorized | ErrorCode::FtpNotLoggedIn => H::SignInRequired,
            ErrorCode::SourceUnresolved | ErrorCode::HttpNotFound | ErrorCode::HttpGone | ErrorCode::HttpForbidden => H::Unavailable,
            ErrorCode::ResourceChanged | ErrorCode::IntegrityMismatch => H::Mismatch,
            _ if f.probed => H::Verified,
            _ => H::Pending,
        };
    }
    if f.waiting == Some(WaitReason::Credentials) {
        return H::WaitingSignIn;
    }
    if f.state == DownloadState::Probing {
        return H::Resolving;
    }
    if f.state.is_active() {
        if let Some(b) = f.boost {
            let links = || b.interfaces.iter().filter_map(|i| i.source.as_deref());
            if links().any(|s| s == "verifying") {
                return H::Verifying;
            }
            if links().any(|s| s == "refreshing") {
                return H::Refreshing;
            }
        }
    }
    if f.probed || f.state == DownloadState::Completed {
        H::Verified
    } else {
        H::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{DownloadErrorKind, VoltBoostInterface};

    #[test]
    fn a_label_names_the_site_never_the_link() {
        let l = |u: &str| label_for(u);
        assert_eq!(l("https://download1234.mediafire.com/SECRET-PATH/abc123/sample-archive.zip"), (Some("MediaFire".into()), SourceOrigin::Site));
        assert_eq!(l("https://www.mediafire.com/file/abc123/sample-archive.zip/file").0.as_deref(), Some("MediaFire"));
        assert_eq!(l("https://github.com/o/r/releases/download/v1/a.zip").0.as_deref(), Some("GitHub"));
        assert_eq!(l("https://drive.google.com/uc?export=download&id=1AbC").0.as_deref(), Some("Google Drive"));
        assert_eq!(l("https://www.google.com/x").0.as_deref(), Some("google.com"), "not every Google host is Drive");
        // A site nobody listed reads as its domain: no code change needed.
        assert_eq!(l("https://cdn.files.example.co.uk/a/b.zip?sig=SECRET").0.as_deref(), Some("example.co.uk"));
        assert_eq!(l("https://example.com/f.zip"), (Some("example.com".into()), SourceOrigin::Site));
        assert_eq!(l("https://evilmediafire.com/f.zip").0.as_deref(), Some("evilmediafire.com"), "a suffix, not a substring");
        assert_eq!(l("http://192.168.1.20:8080/f.iso"), (None, SourceOrigin::Address));
        assert_eq!(l("http://nas/share/f.iso"), (None, SourceOrigin::Address));
        assert_eq!(l("magnet:?xt=urn:btih:abc"), (None, SourceOrigin::Torrent));
        for u in ["https://download1234.mediafire.com/SECRET-PATH/abc123/sample-archive.zip", "https://cdn.files.example.co.uk/a/b.zip?sig=SECRET"] {
            let (label, _) = l(u);
            let label = label.unwrap();
            assert!(!label.contains('/') && !label.contains("SECRET") && !label.contains('?'), "{label}");
        }
    }

    fn boost(sources: &[&str]) -> VoltBoostTelemetry {
        VoltBoostTelemetry {
            mode: crate::dto::Acceleration::Automatic,
            state: crate::dto::VoltBoostState::Active,
            active_connections: 4,
            active_segments: 4,
            active_interfaces: 2,
            useful_bps: 1,
            interfaces: sources
                .iter()
                .enumerate()
                .map(|(i, s)| VoltBoostInterface {
                    interface_id: i as u32,
                    name: format!("n{i}"),
                    kind: "ethernet".into(),
                    local_ip: None,
                    connections: 1,
                    useful_bps: 1,
                    state: String::new(),
                    target_connections: 1,
                    bytes: 0,
                    errors: 0,
                    failovers: 0,
                    rejoins: 0,
                    last_error: None,
                    failure: None,
                    http_status: None,
                    source: (!s.is_empty()).then(|| s.to_string()),
                })
                .collect(),
            reason: None,
            target_connections: 4,
            wire_bps: 0,
            wire: Default::default(),
            last_change: None,
            transport: None,
            requests: Vec::new(),
        }
    }

    #[test]
    fn health_is_read_from_what_the_job_and_the_engine_report() {
        let f = |state, waiting, error: Option<&DownloadError>, probed, boost: Option<&VoltBoostTelemetry>| health(&HealthFacts { state, waiting, error, probed, boost });
        use DownloadState as S;
        use SourceHealth as H;
        assert_eq!(f(S::Queued, None, None, false, None), H::Pending, "not asked yet");
        assert_eq!(f(S::Probing, None, None, false, None), H::Resolving);
        assert_eq!(f(S::Downloading, None, None, true, None), H::Verified);
        let b = boost(&["", "refreshing"]);
        assert_eq!(f(S::Downloading, None, None, true, Some(&b)), H::Refreshing);
        let b = boost(&["own", "verifying"]);
        assert_eq!(f(S::Downloading, None, None, true, Some(&b)), H::Verifying);
        let b = boost(&["own", "failed"]);
        assert_eq!(f(S::Downloading, None, None, true, Some(&b)), H::Verified, "a network out does not unverify the source");
        assert_eq!(f(S::Queued, Some(WaitReason::Credentials), None, true, None), H::WaitingSignIn);
        assert_eq!(f(S::Paused, None, None, true, None), H::Verified);
        assert_eq!(f(S::Completed, None, None, false, None), H::Verified);
        let err = |code| DownloadError::new(DownloadErrorKind::Rejected, "x").code(code);
        let e = err(ErrorCode::SourceSignInRequired);
        assert_eq!(f(S::Failed, None, Some(&e), false, None), H::SignInRequired);
        let e = err(ErrorCode::SourceUnresolved);
        assert_eq!(f(S::Failed, None, Some(&e), false, None), H::Unavailable);
        let e = err(ErrorCode::HttpNotFound);
        assert_eq!(f(S::Failed, None, Some(&e), true, None), H::Unavailable);
        let e = err(ErrorCode::ResourceChanged);
        assert_eq!(f(S::Failed, None, Some(&e), true, None), H::Mismatch);
        let e = err(ErrorCode::Timeout);
        assert_eq!(f(S::Failed, None, Some(&e), true, None), H::Verified, "a network failure says nothing against the source");
        assert_eq!(serde_json::to_string(&H::WaitingSignIn).unwrap(), "\"waiting_sign_in\"");
    }
}
