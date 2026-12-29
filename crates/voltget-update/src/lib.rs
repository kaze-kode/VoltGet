// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's application updater.
//!
//! ```text
//!   UpdateSource ──► manifest ──► Release ──► download to staging
//!   (GitHub, then     (signed,      (checked     │
//!    the product's     bounded,      policy)     ▼
//!    own site)         hostile)               signature, SHA-256 ──► Ready ──► installer
//! ```
//!
//! **Trust.** A package is installed because its minisign signature verifies
//! against the public key built into VoltGet, and for no other reason: not
//! because it came from GitHub, over HTTPS, or with a plausible manifest. The
//! signature format is the official Tauri updater's (`tauri signer`), so the
//! release tooling stays the supported one. The signed trusted comment names
//! the file that was signed, and that name carries the version: a manifest
//! that pairs a new version number with an older signed package is refused
//! ([`verify`]).
//!
//! **The boundary.** Everything specific to where releases live stops at an
//! [`UpdateSource`]: [`GitHubReleases`] first, and [`DistributionSite`] when
//! that cannot be reached. A source that answers with something untrue is
//! not "unavailable": a failed signature, version or checksum ends the
//! attempt and the other source is never asked instead.
//!
//! **Every platform.** A [`Target`] says which manifest an installation reads
//! and which kind of package it takes. How the verified package is installed
//! is the shell's: the installer on Windows, the package manager or the
//! user's own folder on Linux, the system's installer on Android.
//!
//! **No network stack.** The Core hands the service a [`Transport`], so the
//! user's proxy and VoltGet's TLS apply, while debrid, torrents, the download
//! queue and multi-link acceleration never see update traffic.

pub mod launch;
pub mod manifest;
pub mod service;
pub mod source;
pub mod stage;
pub mod verify;
pub mod version;
#[cfg(feature = "test-support")]
pub mod testing;

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use manifest::{Asset, Release, Target};
pub use service::{ServiceConfig, UpdateMode, UpdateNotice, UpdateService, UpdateState, UpdateStatus};
pub use source::{AssetPolicy, Channel, DistributionSite, GitHubReleases, ManifestSource, UpdateSource};
pub use stage::{StagedPackage, Staging};
pub use verify::TrustedKey;
pub use version::AppVersion;

/// The product name in signed package names: `VoltGet_1.2.3_x64-setup.exe`.
pub const PRODUCT: &str = "VoltGet";

/// A boxed future, so [`Transport`] stays object-safe.
pub type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why an update step did not succeed. Serialised for the UI, which words it;
/// nothing here carries a URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultCode {
    /// This build has no update source or no public key.
    NotConfigured,
    /// No connection, DNS failure, refused, reset.
    Offline,
    Timeout,
    /// The server answered 5xx, or something unexpected.
    ServerError,
    /// GitHub (or a CDN) said too many requests.
    RateLimited,
    /// No release published where the source looks.
    NotFound,
    MalformedManifest,
    ManifestTooLarge,
    /// The release has no Windows installer.
    NoWindowsAsset,
    /// An asset URL that is not HTTPS.
    InsecureUrl,
    /// An asset URL outside the source's own place.
    UntrustedHost,
    /// No signature for the package.
    SignatureMissing,
    /// The signature does not verify with VoltGet's key: tampered, corrupted,
    /// or signed by someone else.
    SignatureInvalid,
    /// The package is validly signed, but for another version than the one
    /// announced.
    VersionMismatch,
    /// Validly signed, but not the file the manifest describes.
    HashMismatch,
    /// A genuine manifest, older than one already seen: served from a stale
    /// copy, or replayed. Nothing in it is offered.
    StaleManifest,
    /// Bigger than the release said, or than any installer may be.
    PackageTooLarge,
    /// Not the size the release said.
    SizeMismatch,
    /// Not a Windows executable.
    NotAnInstaller,
    DiskFull,
    /// The staging folder could not be used.
    Storage,
    Cancelled,
    /// The installer could not be started, or the update did not take.
    InstallFailed,
}

impl FaultCode {
    /// The source could not be reached or has nothing there: the fallback is
    /// asked. Nothing else moves on to it — above all not a signature, a
    /// version or a checksum that does not hold.
    pub fn is_unavailable(self) -> bool {
        matches!(
            self,
            FaultCode::Offline | FaultCode::Timeout | FaultCode::ServerError | FaultCode::RateLimited | FaultCode::NotFound
        )
    }

    /// A failure of trust rather than of transport. Never retried
    /// automatically, never offered "install anyway".
    pub fn is_security(self) -> bool {
        matches!(
            self,
            FaultCode::SignatureMissing
                | FaultCode::SignatureInvalid
                | FaultCode::VersionMismatch
                | FaultCode::HashMismatch
                | FaultCode::NotAnInstaller
                | FaultCode::InsecureUrl
                | FaultCode::UntrustedHost
        )
    }
}

/// A fault and, for the log only, what happened.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{code:?}: {detail}")]
pub struct UpdateError {
    pub code: FaultCode,
    pub detail: String,
}

impl UpdateError {
    pub fn new(code: FaultCode, detail: impl Into<String>) -> Self {
        Self { code, detail: detail.into() }
    }
}

pub type Result<T> = std::result::Result<T, UpdateError>;

/// What a transport reports. Mapped to a [`FaultCode`] by the service.
#[derive(Debug, Clone, thiserror::Error)]
pub enum NetFault {
    #[error("offline: {0}")]
    Offline(String),
    #[error("timed out")]
    Timeout,
    #[error("HTTP {0}")]
    Status(u16),
    #[error("more than the allowed bytes")]
    TooLarge,
    #[error("refused: {0}")]
    Refused(String),
    #[error("disk full")]
    DiskFull,
    #[error("storage: {0}")]
    Storage(String),
}

impl NetFault {
    pub fn code(&self) -> FaultCode {
        match self {
            NetFault::Offline(_) => FaultCode::Offline,
            NetFault::Timeout => FaultCode::Timeout,
            NetFault::Status(403 | 429) => FaultCode::RateLimited,
            NetFault::Status(404 | 410) => FaultCode::NotFound,
            NetFault::Status(_) => FaultCode::ServerError,
            NetFault::TooLarge => FaultCode::PackageTooLarge,
            NetFault::Refused(_) => FaultCode::InsecureUrl,
            NetFault::DiskFull => FaultCode::DiskFull,
            NetFault::Storage(_) => FaultCode::Storage,
        }
    }

    /// From a local I/O error while writing the package.
    pub fn from_io(e: &std::io::Error) -> Self {
        // ERROR_HANDLE_DISK_FULL (39) and ERROR_DISK_FULL (112), Windows' numbers.
        if (cfg!(windows) && matches!(e.raw_os_error(), Some(39 | 112))) || e.kind() == std::io::ErrorKind::StorageFull {
            NetFault::DiskFull
        } else {
            NetFault::Storage(e.to_string())
        }
    }
}

/// Where an interrupted package download left off: the bytes already in
/// the partial file, and the server's own version tag for what it was
/// sending (a strong `ETag`, or failing that its `Last-Modified` date).
/// The rest is asked for only *if* the server still has that version
/// (`If-Range`); anything else starts the file again from its first byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    pub offset: u64,
    pub validator: String,
}

/// What a package download did, whether or not it finished.
#[derive(Debug, Clone)]
pub struct Transfer {
    /// The partial file's full length on success; the failure otherwise,
    /// with whatever arrived left in the file.
    pub result: std::result::Result<u64, NetFault>,
    /// The version tag the server sent with the package, if it sent a
    /// usable one: what a later attempt may resume against.
    pub validator: Option<String>,
    /// Where this attempt continued from; 0 when it started the file over.
    pub resumed_from: u64,
}

/// How update traffic reaches the network. The Core's implementation uses
/// the product's proxy, TLS and one ordinary adapter; tests use a script.
pub trait Transport: Send + Sync {
    /// GET `url` and return the body, refusing more than `max_bytes`.
    fn fetch<'a>(&'a self, url: &'a str, max_bytes: u64, timeout: Duration) -> Fut<'a, std::result::Result<Vec<u8>, NetFault>>;

    /// GET `url` into `to`, refusing a file longer than `max_bytes`,
    /// failing if no data arrives for `idle`. With `resume`, the file's
    /// first `offset` bytes are kept and only the rest is asked for, if the
    /// server still has the same version; otherwise, and without `resume`,
    /// the file is written from its first byte. `started` is told, once the
    /// server has answered and before any byte is written, the version tag
    /// it sent and where the file continues from; `progress` gets the
    /// file's running length. A partial file is the caller's to keep or
    /// remove.
    #[allow(clippy::too_many_arguments)]
    fn download<'a>(
        &'a self,
        url: &'a str,
        to: &'a Path,
        resume: Option<Resume>,
        max_bytes: u64,
        idle: Duration,
        started: &'a (dyn Fn(Option<&str>, u64) + Send + Sync),
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> Fut<'a, Transfer>;

    /// Whether what `download` would use now is not paid for by the byte. A
    /// package is fetched unasked only then.
    fn unmetered(&self) -> Fut<'_, bool> {
        Box::pin(std::future::ready(true))
    }
}
