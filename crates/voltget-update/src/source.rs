// SPDX-License-Identifier: AGPL-3.0-only
//! Where releases are published, and which addresses a release may use.
//!
//! This module is the whole of what VoltGet knows about GitHub. The service
//! asks an [`UpdateSource`] for one manifest address and one [`AssetPolicy`];
//! it never builds a GitHub URL, calls the GitHub API or reads a release page.
//!
//! Releases are on GitHub ([`GitHubReleases`]) with a fallback copy on the
//! product's own domain ([`DistributionSite`]). Both hold the same files:
//!
//! | | GitHub | site |
//! |---|---|---|
//! | app manifest | `releases/download/updates/<target>.json` | `/updates/<channel>/<target>.json` |
//! | packages | `releases/download/<tag>/…` | `/downloads/…` |
//! | media tools | `releases/download/media-tools/…` | `/media-tools/…` |
//!
//! The `updates` and `media-tools` releases are fixed tags whose files are
//! replaced, so no platform's release moves another platform's manifest.

use std::fmt;

use url::Url;

use crate::manifest::Target;
use crate::{FaultCode, Result, UpdateError};

/// Longest URL accepted anywhere in the updater.
pub const MAX_URL: usize = 2048;

/// A release channel. Stable is the only one; the type exists so a second
/// channel is a new variant and a new manifest address, not a rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    #[default]
    Stable,
}

impl Channel {
    /// As manifests and addresses write it.
    pub fn id(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
        }
    }
}

/// Which addresses an update package may be downloaded from.
///
/// This is defence in depth, not trust: the signature is what decides
/// whether a package is installed. It stops a hostile or broken manifest
/// from sending VoltGet to an arbitrary scheme, host or local path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPolicy {
    hosts: Vec<String>,
    path_prefix: String,
    allow_http: bool,
    any_port: bool,
}

impl AssetPolicy {
    /// HTTPS on port 443, one of `hosts`, under `path_prefix`.
    pub fn https<I, S>(hosts: I, path_prefix: impl Into<String>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            hosts: hosts.into_iter().map(|h| h.into().to_ascii_lowercase()).collect(),
            path_prefix: path_prefix.into(),
            allow_http: false,
            any_port: false,
        }
    }

    /// Plain HTTP to one host, on any port. For a local QA server and tests
    /// only: a release build never constructs one (the shell's dev seam that
    /// calls this is compiled out of it).
    #[doc(hidden)]
    pub fn insecure_for_testing(host: impl Into<String>) -> Self {
        Self { hosts: vec![host.into().to_ascii_lowercase()], path_prefix: "/".into(), allow_http: true, any_port: true }
    }

    /// Also accept HTTPS on a port other than 443. Tests only, for a local
    /// HTTPS origin on an ephemeral port.
    #[doc(hidden)]
    pub fn allowing_any_port_for_testing(mut self) -> Self {
        self.any_port = true;
        self
    }

    /// Parse and check an address a manifest gave, for a file ending `suffix`.
    pub fn check(&self, raw: &str, suffix: &str) -> Result<Url> {
        if raw.len() > MAX_URL {
            return Err(UpdateError::new(FaultCode::MalformedManifest, "asset URL too long"));
        }
        let url = Url::parse(raw).map_err(|_| UpdateError::new(FaultCode::MalformedManifest, "asset URL does not parse"))?;
        match url.scheme() {
            "https" => {}
            "http" if self.allow_http => {}
            _ => return Err(UpdateError::new(FaultCode::InsecureUrl, "asset URL is not HTTPS")),
        }
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err(UpdateError::new(FaultCode::UntrustedHost, "asset URL carries credentials or a fragment"));
        }
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        if !self.hosts.contains(&host) {
            return Err(UpdateError::new(FaultCode::UntrustedHost, format!("asset host {host} is not the release source")));
        }
        if !self.any_port && url.port().is_some_and(|p| p != 443) {
            return Err(UpdateError::new(FaultCode::UntrustedHost, "asset URL names a port"));
        }
        let path = url.path();
        // `Url` has already resolved `.` and `..`; an encoded one is refused
        // rather than trusted to mean nothing.
        let lower = path.to_ascii_lowercase();
        if !path.starts_with(&self.path_prefix) || lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
            return Err(UpdateError::new(FaultCode::UntrustedHost, "asset URL is outside the release source"));
        }
        if !lower.ends_with(suffix) {
            return Err(UpdateError::new(FaultCode::NoWindowsAsset, "asset is not the expected kind of file"));
        }
        Ok(url)
    }
}

/// Where one channel's manifest is, and what its assets may be.
pub trait UpdateSource: Send + Sync + fmt::Debug {
    /// A short name for logs and the docs: "github", "manifest".
    fn kind(&self) -> &'static str;
    fn manifest_url(&self, channel: Channel, target: &Target) -> String;
    fn asset_policy(&self) -> &AssetPolicy;
    /// A media tool's manifest and where its files may be. `None`: this
    /// source has none.
    fn media_tool(&self, _file: &str) -> Option<(String, AssetPolicy)> {
        None
    }
}

/// Releases on GitHub, read as static assets: no API, no token, no page
/// scraping.
#[derive(Debug, Clone)]
pub struct GitHubReleases {
    base: String,
    path: String,
    policy: AssetPolicy,
}

impl GitHubReleases {
    pub fn new(owner: &str, repo: &str) -> Result<Self> {
        let ok = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s != "."
                && s != ".."
                && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        if !ok(owner) || !ok(repo) {
            return Err(UpdateError::new(FaultCode::NotConfigured, "not a GitHub owner/repository"));
        }
        Ok(Self {
            base: format!("https://github.com/{owner}/{repo}/releases/download"),
            path: format!("/{owner}/{repo}/releases/download/"),
            // GitHub answers a release download with a redirect to its own
            // storage host; the transport follows it over HTTPS. The address
            // a manifest may name is the repository's own.
            policy: AssetPolicy::https(["github.com"], format!("/{owner}/{repo}/releases/download/")),
        })
    }

    /// `"owner/repo"`.
    pub fn parse(spec: &str) -> Result<Self> {
        let (owner, repo) =
            spec.split_once('/').ok_or_else(|| UpdateError::new(FaultCode::NotConfigured, "expected owner/repo"))?;
        Self::new(owner, repo)
    }
}

impl UpdateSource for GitHubReleases {
    fn kind(&self) -> &'static str {
        "github"
    }
    fn manifest_url(&self, channel: Channel, target: &Target) -> String {
        match channel {
            Channel::Stable => format!("{}/updates/{}.json", self.base, target.id()),
        }
    }
    fn asset_policy(&self) -> &AssetPolicy {
        &self.policy
    }
    fn media_tool(&self, file: &str) -> Option<(String, AssetPolicy)> {
        Some((format!("{}/media-tools/{file}", self.base), AssetPolicy::https(["github.com"], format!("{}media-tools/", self.path))))
    }
}

/// The product's own distribution address, laid out as in the table above.
#[derive(Debug, Clone)]
pub struct DistributionSite {
    origin: String,
    host: String,
    policy: AssetPolicy,
}

impl DistributionSite {
    /// `https://host`, nothing more.
    pub fn new(origin: &str) -> Result<Self> {
        let bad = || UpdateError::new(FaultCode::NotConfigured, "not an https:// site address");
        let url = Url::parse(origin).map_err(|_| bad())?;
        let host = url.host_str().unwrap_or_default().to_string();
        if origin.trim_end_matches('/') != format!("https://{host}") || host.is_empty() {
            return Err(bad());
        }
        let policy = AssetPolicy::https([host.clone()], "/downloads/");
        Ok(Self { origin: format!("https://{host}"), host, policy })
    }
}

impl UpdateSource for DistributionSite {
    fn kind(&self) -> &'static str {
        "site"
    }
    fn manifest_url(&self, channel: Channel, target: &Target) -> String {
        format!("{}/updates/{}/{}.json", self.origin, channel.id(), target.id())
    }
    fn asset_policy(&self) -> &AssetPolicy {
        &self.policy
    }
    fn media_tool(&self, file: &str) -> Option<(String, AssetPolicy)> {
        Some((format!("{}/media-tools/{file}", self.origin), AssetPolicy::https([self.host.clone()], "/media-tools/")))
    }
}

/// A manifest at a fixed address, whatever the target. For tests and QA.
#[derive(Debug, Clone)]
pub struct ManifestSource {
    manifest: String,
    policy: AssetPolicy,
}

impl ManifestSource {
    /// The manifest must itself be HTTPS.
    pub fn new(manifest: &str, policy: AssetPolicy) -> Result<Self> {
        let url = Url::parse(manifest).map_err(|_| UpdateError::new(FaultCode::NotConfigured, "manifest URL does not parse"))?;
        if url.scheme() != "https" || manifest.len() > MAX_URL {
            return Err(UpdateError::new(FaultCode::InsecureUrl, "manifest URL is not HTTPS"));
        }
        Ok(Self { manifest: manifest.to_string(), policy })
    }

    /// A plain-HTTP manifest and assets on its own host. QA and tests only.
    #[doc(hidden)]
    pub fn insecure_for_testing(manifest: &str) -> Result<Self> {
        let url = Url::parse(manifest).map_err(|_| UpdateError::new(FaultCode::NotConfigured, "manifest URL does not parse"))?;
        let host = url.host_str().unwrap_or_default().to_string();
        Ok(Self { manifest: manifest.to_string(), policy: AssetPolicy::insecure_for_testing(host) })
    }
}

impl UpdateSource for ManifestSource {
    fn kind(&self) -> &'static str {
        "manifest"
    }
    fn manifest_url(&self, _channel: Channel, _target: &Target) -> String {
        self.manifest.clone()
    }
    fn asset_policy(&self) -> &AssetPolicy {
        &self.policy
    }
    fn media_tool(&self, file: &str) -> Option<(String, AssetPolicy)> {
        let (folder, _) = self.manifest.rsplit_once('/')?;
        Some((format!("{folder}/{file}"), self.policy.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh() -> GitHubReleases {
        GitHubReleases::new("voltget", "voltget").unwrap()
    }

    #[test]
    fn github_is_a_static_asset_not_the_api() {
        let s = gh();
        let url = s.manifest_url(Channel::Stable, &Target::WINDOWS_X64);
        assert_eq!(url, "https://github.com/voltget/voltget/releases/download/updates/windows-x86_64.json");
        assert_eq!(s.manifest_url(Channel::Stable, &Target::ANDROID_ARM64), "https://github.com/voltget/voltget/releases/download/updates/android-aarch64.json");
        let (tool, policy) = s.media_tool("yt-dlp-windows-x86_64.json").unwrap();
        assert_eq!(tool, "https://github.com/voltget/voltget/releases/download/media-tools/yt-dlp-windows-x86_64.json");
        assert!(policy.check("https://github.com/voltget/voltget/releases/download/media-tools/a.zip", ".zip").is_ok());
        assert!(policy.check("https://github.com/voltget/voltget/releases/download/v1/a.zip", ".zip").is_err());
        assert_eq!(s.kind(), "github");
    }

    #[test]
    fn a_github_package_must_be_that_repositorys_release_download() {
        let p = gh().policy;
        let ok = "https://github.com/voltget/voltget/releases/download/v1.2.3/VoltGet_1.2.3_x64-setup.exe";
        assert!(p.check(ok, ".exe").is_ok());
        let cases = [
            ("http://github.com/voltget/voltget/releases/download/v1/VoltGet_1.2.3_x64-setup.exe", FaultCode::InsecureUrl),
            ("file:///C:/Windows/System32/cmd.exe", FaultCode::InsecureUrl),
            ("ftp://github.com/voltget/voltget/releases/download/v1/a.exe", FaultCode::InsecureUrl),
            ("javascript:alert(1)", FaultCode::InsecureUrl),
            ("https://evil.example/voltget/voltget/releases/download/v1/a.exe", FaultCode::UntrustedHost),
            ("https://github.com.evil.example/voltget/voltget/releases/download/v1/a.exe", FaultCode::UntrustedHost),
            ("https://github.com/attacker/voltget/releases/download/v1/a.exe", FaultCode::UntrustedHost),
            ("https://github.com/voltget/voltget/releases/download/../../../attacker/x/releases/download/a.exe", FaultCode::UntrustedHost),
            ("https://github.com/voltget/voltget/releases/download/%2e%2e/a.exe", FaultCode::UntrustedHost),
            ("https://user:pw@github.com/voltget/voltget/releases/download/v1/a.exe", FaultCode::UntrustedHost),
            ("https://github.com:8443/voltget/voltget/releases/download/v1/a.exe", FaultCode::UntrustedHost),
            ("https://github.com/voltget/voltget/releases/download/v1/VoltGet.msi", FaultCode::NoWindowsAsset),
            ("https://github.com/voltget/voltget/releases/download/v1/VoltGet.zip", FaultCode::NoWindowsAsset),
            ("not a url", FaultCode::MalformedManifest),
        ];
        for (url, code) in cases {
            assert_eq!(p.check(url, ".exe").map_err(|e| e.code).err(), Some(code), "{url}");
        }
        let long = format!("https://github.com/voltget/voltget/releases/download/{}/a.exe", "a".repeat(MAX_URL));
        assert_eq!(p.check(&long, ".exe").unwrap_err().code, FaultCode::MalformedManifest);
    }

    #[test]
    fn github_names_are_validated() {
        for (o, r) in [("", "x"), ("x", ""), ("..", "x"), ("a/b", "x"), ("a b", "x"), ("x", "r?q=1"), ("x", "r#f")] {
            assert!(GitHubReleases::new(o, r).is_err(), "{o}/{r}");
        }
        assert!(GitHubReleases::parse("voltget/voltget").is_ok());
        assert!(GitHubReleases::parse("voltget").is_err());
    }

    #[test]
    fn the_products_own_site_is_the_fallback() {
        let s = DistributionSite::new("https://get.example.com").unwrap();
        assert_eq!(s.manifest_url(Channel::Stable, &Target::LINUX_X64_DEB), "https://get.example.com/updates/stable/linux-x86_64.json");
        assert_eq!(s.media_tool("t.json").unwrap().0, "https://get.example.com/media-tools/t.json");
        assert!(s.asset_policy().check("https://get.example.com/downloads/v2.0.0/VoltGet_2.0.0_x64-setup.exe", ".exe").is_ok());
        for bad in ["https://get.example.com/VoltGet_2.0.0_x64-setup.exe", "https://github.com/voltget/voltget/releases/download/v1/a.exe"] {
            assert!(s.asset_policy().check(bad, ".exe").is_err(), "{bad}");
        }
        for bad in ["http://get.example.com", "https://get.example.com/x", "https://get.example.com:444", "https://u@get.example.com", "x"] {
            assert!(DistributionSite::new(bad).is_err(), "{bad}");
        }
        assert!(ManifestSource::new("http://get.example.com/latest.json", AssetPolicy::https(["x"], "/")).is_err());
    }
}
