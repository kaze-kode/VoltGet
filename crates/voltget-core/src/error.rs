// SPDX-License-Identifier: AGPL-3.0-only
//! Error taxonomy for the VoltGet core.
//!
//! Errors are deliberately *classified* rather than stringly-typed, because the
//! retry policy and the scheduler both make decisions from them: a TCP reset on
//! one adapter should recycle the range onto another adapter, while a 416 or a
//! changed ETag must stop the download instead of being retried forever.

use std::io;

use thiserror::Error;

/// What the retry layer should do with a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retryability {
    /// Transient; retry on the same interface after a backoff.
    Transient,
    /// The interface itself looks unhealthy; recycle the work to another link.
    SwitchInterface,
    /// Permanent for this resource; stop and surface to the user.
    Fatal,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] io::Error),

    #[error("invalid url: {}", crate::redact::urls(.0))]
    InvalidUrl(String),

    #[error("unsupported scheme: {}", crate::redact::urls(.0))]
    UnsupportedScheme(String),

    #[error("dns resolution failed for {host}: {source}")]
    Dns { host: String, source: io::Error },

    #[error("tls: {}", crate::redact::urls(.0))]
    Tls(String),

    /// The server's certificate was refused (ENG-051): revoked, expired,
    /// for another name, or not issued by an authority this computer
    /// trusts. Says which, and is never retried: the certificate does not
    /// change by asking again.
    #[error("{0}")]
    Certificate(String),

    #[error("http: {}", crate::redact::urls(.0))]
    Http(String),

    #[error("request timed out after {0:?}")]
    Timeout(std::time::Duration),

    /// A response stopped delivering body bytes for longer than the
    /// inactivity limit, without closing. Measured since the last byte, so a
    /// slow body that keeps moving never trips it.
    #[error("connection stalled: no data for {0:?}")]
    Stalled(std::time::Duration),

    /// Server answered, but with a status we cannot use.
    #[error("unexpected status {status} for {}", crate::redact::urls(context))]
    Status { status: u16, context: String },

    /// The origin ignored `Range:` and sent the whole body.
    #[error("origin ignored Range request (returned 200)")]
    RangeIgnored,
    /// A range request of a link that had led to the file was answered with
    /// something else: a page, or a body of another length. The link no
    /// longer leads to the file (it expired, or it was issued to another
    /// address); the network it failed on asks for a link of its own.
    #[error("the link no longer leads to the file: HTTP {status} answered with {what}")]
    NotTheFile { status: u16, what: &'static str },

    /// The server compressed the body (the content coding named here)
    /// although every request asks for the file's own bytes
    /// (`Accept-Encoding: identity`). Saving it would write the compressed
    /// form, or for ranges splice compressed slices at the file's offsets,
    /// so nothing of it is written.
    #[error("the server sent the file {0}-compressed although VoltGet asked for its own bytes; nothing of it was saved")]
    EncodedBody(String),

    /// `Content-Range` did not describe the range we asked for.
    #[error("content-range mismatch: asked {asked}, got {got:?}")]
    ContentRangeMismatch {
        asked: String,
        got: Option<String>,
    },

    /// The resource changed underneath us (ETag / Last-Modified / size moved).
    #[error("resource changed while downloading: {0}")]
    ResourceChanged(String),

    /// Requested range is no longer satisfiable.
    #[error("range not satisfiable (416)")]
    RangeNotSatisfiable,

    #[error("too many redirects ({0})")]
    TooManyRedirects(u32),

    /// The origin asked us to wait longer than we are willing to wait
    /// automatically.
    ///
    /// This is deliberately *not* retryable. A valid `Retry-After` is an
    /// instruction, not a suggestion: we may not retry before it expires. So
    /// when the wait is longer than a user would sit through, the only honest
    /// options are to hold the download open for hours or to stop and say why.
    /// We stop, and carry the deadline so the caller can offer "try again
    /// later" with a real time on it.
    ///
    /// Also what a probe or a single stream returns for any valid
    /// `Retry-After` on a 429 or 503: those requests hold no link to park,
    /// so the wait is handed to the caller rather than lost.
    #[error("origin asked us to wait {}s before retrying (HTTP {status})", retry_after.as_secs())]
    ThrottledTooLong {
        status: u16,
        retry_after: std::time::Duration,
    },

    #[error("no usable network interface: {0}")]
    NoUsableInterface(String),

    /// An HTTPS download redirected to plain HTTP, for a download that may
    /// not be downgraded. Carries the host only.
    #[error("{0} redirected this download from HTTPS to HTTP")]
    InsecureRedirect(String),

    /// The host resolved only to addresses this download may not reach (a
    /// browser-sourced download pointing at this machine).
    #[error("{0} resolves to an address on this computer, which this download may not reach")]
    BlockedDestination(String),

    #[error("interface {0} is no longer usable")]
    InterfaceLost(String),

    #[error("resume state is corrupt or unreadable: {0}")]
    ResumeCorrupt(String),

    #[error("resume state format version {found} is newer than supported {supported}")]
    ResumeVersion { found: u32, supported: u32 },

    #[error("disk write failed at offset {offset}: {source}")]
    DiskWrite { offset: u64, source: io::Error },

    #[error("integrity check failed: {0}")]
    Integrity(String),

    /// The finished file failed its digest check after mirrors had written
    /// part of it. What they wrote is no longer committed and mirrors are off
    /// for this download (`session::Mirror`): another attempt fetches only
    /// that, from the download's own address. The file never took its name.
    #[error("integrity check failed: {0}")]
    MirrorBytesDiscarded(String),

    /// The download's own source served more than one version of the file
    /// under one identity: bytes two of its requests both received for the
    /// same offsets differed, or a window fetched again before publishing
    /// differs from what was written (IDM-REA feature 1). Nothing on disk is
    /// trusted any more and none of it is kept, and a bounded ladder decides
    /// the next attempt (`ResumeManifest::inconsistent_restarts`): segmented
    /// the first time, one stream the second (`single_stream`); the third
    /// time it is `ResourceChanged` instead, not fetched again by itself. The
    /// file never took its name.
    #[error("the server sent different bytes for the same part of the file: {0}")]
    InconsistentSource(String),

    /// The proxy refused or failed the tunnel. Never includes credentials.
    #[error("proxy: {0}")]
    Proxy(String),

    /// The proxy answered `CONNECT` with this status: it will not open the
    /// tunnel (its policy, not the origin's). Treated as [`Error::Proxy`].
    #[error("the proxy refused the connection (HTTP {status})")]
    ProxyRefused { status: u16 },

    /// The proxy did not accept VoltGet's user name and password.
    #[error("the proxy did not accept the user name or password")]
    ProxyAuth,

    #[error("cancelled")]
    Cancelled,

    /// No link to the file could be had safely from the download's address:
    /// a page offering nothing that stands out, one that needs the browser's
    /// sign-in, a link that may not be followed. Carries no URL.
    #[error("the download's source could not be resolved safely: {}", .0.describe())]
    Unresolved(crate::source::ResolveError),
    /// Every link of the download failed, and this is what they saw: the
    /// failure that says most, its HTTP status when there was one, the
    /// resolver's reason when a network could not get a link of its own, and
    /// the per-link detail (adapter names and their errors; no URL).
    #[error("{detail}")]
    EveryLinkFailed {
        failure: LinkFailure,
        status: Option<u16>,
        resolve: Option<crate::source::ResolveError>,
        detail: String,
    },

    #[error("{0}")]
    Other(String),
}

impl Error {
    /// How the retry layer should treat this error.
    ///
    /// Getting this classification wrong is expensive in both directions:
    /// retrying a `Fatal` burns the user's bandwidth forever, and treating a
    /// `Transient` as fatal fails a download that would have succeeded.
    pub fn retryability(&self) -> Retryability {
        match self {
            // Never retry: the answer will not change.
            Error::RangeNotSatisfiable
            | Error::ResourceChanged(_)
            | Error::UnsupportedScheme(_)
            | Error::InvalidUrl(_)
            | Error::ResumeVersion { .. }
            | Error::Integrity(_)
            | Error::ThrottledTooLong { .. }
            | Error::BlockedDestination(_)
            | Error::InsecureRedirect(_)
            | Error::ProxyAuth
            | Error::EncodedBody(_)
            | Error::Certificate(_)
            | Error::Cancelled => Retryability::Fatal,

            // Disk problems are ours, not the network's — surfacing beats retrying.
            Error::DiskWrite { .. } => Retryability::Fatal,

            // The origin is not doing ranges; the caller must fall back to a
            // single stream rather than retry the ranged request.
            Error::RangeIgnored => Retryability::Fatal,

            // Only the download's own source is left to fetch what mirrors
            // wrote: worth another attempt.
            Error::MirrorBytesDiscarded(_) => Retryability::Transient,

            // Everything was let go, and the ladder (segmented, then one
            // stream) bounds the attempts it is worth.
            Error::InconsistentSource(_) => Retryability::Transient,

            // The link looks broken — move the work rather than hammer it.
            Error::InterfaceLost(_) | Error::NoUsableInterface(_) => Retryability::SwitchInterface,
            Error::Dns { .. } => Retryability::SwitchInterface,
            Error::Io(e) => match e.kind() {
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::NetworkDown
                // The source address we bind to is not on this host any more:
                // the adapter has gone away. Retrying the same adapter just
                // fails the same way, and the binding is deliberately
                // unconditional, so there is no fallback route to drift onto —
                // moving the work to another link is the only thing that helps.
                | io::ErrorKind::AddrNotAvailable => Retryability::SwitchInterface,

                // A filesystem failure must never be retried as if it were the
                // network. None of these gets better by asking the origin
                // again: the destination is read-only, or gone, or full, or the
                // path names something that is not a file. Retrying burns the
                // user's bandwidth and buries the one message that would tell
                // them what to fix.
                io::ErrorKind::PermissionDenied
                | io::ErrorKind::NotFound
                | io::ErrorKind::AlreadyExists
                | io::ErrorKind::InvalidInput
                | io::ErrorKind::IsADirectory
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::DirectoryNotEmpty
                | io::ErrorKind::ReadOnlyFilesystem
                | io::ErrorKind::StorageFull
                | io::ErrorKind::FileTooLarge
                | io::ErrorKind::QuotaExceeded
                | io::ErrorKind::WriteZero => Retryability::Fatal,

                // Genuinely worth another go: an interrupted syscall, a
                // temporarily unavailable resource, a timeout.
                _ => Retryability::Transient,
            },

            // The link no longer leads to the file on this network: its own
            // link is asked for, or the work moves, as for a refusal.
            Error::NotTheFile { .. } => Retryability::SwitchInterface,
            // What the links saw, after every one of them failed.
            Error::EveryLinkFailed { failure, status, resolve, .. } => match failure {
                LinkFailure::ConnectionFailed => Retryability::Transient,
                LinkFailure::SourceUnavailable if resolve.is_some_and(|e| e.is_transient()) => Retryability::Transient,
                LinkFailure::Unavailable if matches!(status, Some(408 | 429) | Some(500..=599)) => Retryability::Transient,
                _ => Retryability::Fatal,
            },
            Error::Status { status, .. } => match status {
                // Auth / forbidden: retrying the same way will not help, but a
                // different egress IP legitimately can (some CDNs rate-limit per IP).
                401 | 403 => Retryability::SwitchInterface,
                // Gone / not found / bad request: permanent.
                400 | 404 | 405 | 410 => Retryability::Fatal,
                // Rate limited or server-side: back off and retry.
                408 | 429 => Retryability::Transient,
                s if *s >= 500 => Retryability::Transient,
                _ => Retryability::Transient,
            },

            // Everything else gets a bounded retry.
            Error::ContentRangeMismatch { .. } => Retryability::Transient,
            Error::Timeout(_) => Retryability::Transient,
            // The range goes back to the pool and the link retries after a
            // backoff; a link that keeps stalling accrues errors like any other.
            Error::Stalled(_) => Retryability::Transient,
            Error::Tls(_) => Retryability::Transient,
            Error::Http(_) => Retryability::Transient,
            // The proxy is the only path; another adapter reaches the same one.
            Error::Proxy(_) | Error::ProxyRefused { .. } => Retryability::Transient,
            Error::TooManyRedirects(_) => Retryability::Fatal,
            Error::ResumeCorrupt(_) => Retryability::Fatal,
            Error::Other(_) => Retryability::Transient,
            Error::Unresolved(e) if e.is_transient() => Retryability::Transient,
            Error::Unresolved(_) => Retryability::Fatal,
        }
    }

    /// True when the failure means this download can never succeed as configured.
    pub fn is_fatal(&self) -> bool {
        self.retryability() == Retryability::Fatal
    }

    /// What kind of failure this is for the link it happened on, in the
    /// terms a person can act on. Only says *what* happened; how it is
    /// retried is [`Self::retryability`]'s business.
    pub fn link_failure(&self) -> LinkFailure {
        match self {
            // Refused outright, or a range request answered with a redirect:
            // the link it was probed on already followed every redirect, so
            // being sent elsewhere now is the server turning this network
            // away. File hosts whose links are issued for one address answer
            // every other address this way.
            Error::Status { status: 401 | 403 | 451 | 300..=399, .. } => LinkFailure::Refused,
            Error::Status { .. } => LinkFailure::Unavailable,
            Error::NotTheFile { .. } => LinkFailure::Refused,
            Error::EveryLinkFailed { failure, .. } => *failure,
            Error::RangeIgnored => LinkFailure::NoRanges,
            Error::Io(_)
            | Error::Dns { .. }
            | Error::Tls(_)
            | Error::Http(_)
            | Error::Timeout(_)
            | Error::Stalled(_)
            | Error::InterfaceLost(_)
            | Error::NoUsableInterface(_)
            | Error::Proxy(_)
            | Error::ProxyRefused { .. }
            | Error::ProxyAuth => LinkFailure::ConnectionFailed,
            _ => LinkFailure::Unavailable,
        }
    }

    /// The HTTP status the server answered with, when the failure was one.
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Error::Status { status, .. } => Some(*status),
            Error::ThrottledTooLong { status, .. } => Some(*status),
            Error::RangeIgnored => Some(200),
            Error::NotTheFile { status, .. } => Some(*status),
            Error::EveryLinkFailed { status, .. } => *status,
            Error::RangeNotSatisfiable => Some(416),
            _ => None,
        }
    }
}

/// Why a link stopped getting work, as a person would put it. Carries no
/// message, address or URL: it is what the progress window says beside the
/// adapter's name and what the log records when a link is benched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkFailure {
    /// The server answered this network with a refusal (401, 403, 451) or
    /// sent it somewhere other than the file (a redirect).
    Refused,
    /// No usable connection: reset, refused, unreachable, DNS, TLS, a
    /// timeout or a stall.
    ConnectionFailed,
    /// The server sent the whole file where a part was asked for.
    NoRanges,
    /// The server was busy or failing (429, 5xx), or anything else.
    Unavailable,
    /// The link this network got for itself serves another file (or another
    /// version): it may never write into this one.
    SourceMismatch,
    /// This network could not get a link of its own from the provider.
    SourceUnavailable,
}

impl LinkFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkFailure::Refused => "refused",
            LinkFailure::ConnectionFailed => "connection_failed",
            LinkFailure::NoRanges => "no_ranges",
            LinkFailure::Unavailable => "unavailable",
            LinkFailure::SourceMismatch => "source_mismatch",
            LinkFailure::SourceUnavailable => "source_unavailable",
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A failure of this computer's own file, at `offset`: storage, never the
/// network. Local file calls sit beside socket calls that fail with the same
/// `io::Error`; one left as [`Error::Io`] reached the user as a connection
/// failure and was retried on a timer (a full disk, a drive that went away).
pub fn storage(offset: u64) -> impl FnOnce(io::Error) -> Error {
    move |source| Error::DiskWrite { offset, source }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filesystem_failure_is_never_retried_as_a_network_error() {
        // The retry layer treats `Transient` as "ask the origin again". None of
        // these gets better by doing that: the destination is read-only, gone,
        // full, or is not a file. Retrying costs the user bandwidth and buries
        // the one message that would tell them what to fix.
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::NotFound,
            io::ErrorKind::ReadOnlyFilesystem,
            io::ErrorKind::StorageFull,
            io::ErrorKind::QuotaExceeded,
            io::ErrorKind::FileTooLarge,
            io::ErrorKind::IsADirectory,
            io::ErrorKind::NotADirectory,
            io::ErrorKind::WriteZero,
        ] {
            let e = Error::Io(io::Error::new(kind, "injected"));
            assert_eq!(
                e.retryability(),
                Retryability::Fatal,
                "{kind:?} must not be retried"
            );
        }

        // A write that failed is storage, whatever its cause.
        let e = Error::DiskWrite {
            offset: 4096,
            source: io::Error::new(io::ErrorKind::StorageFull, "no space"),
        };
        assert_eq!(e.retryability(), Retryability::Fatal);
    }

    #[test]
    fn a_link_failure_is_named_for_what_a_person_can_do_about_it() {
        let status = |s: u16| Error::Status { status: s, context: "range request bytes=0-99".into() };
        // A redirect of a range request is the server turning this network
        // away (a file host's link issued for another address), as is 403.
        for s in [302, 301, 307, 401, 403, 451] {
            assert_eq!(status(s).link_failure(), LinkFailure::Refused, "{s}");
            assert_eq!(status(s).http_status(), Some(s));
        }
        for s in [429, 500, 503, 404] {
            assert_eq!(status(s).link_failure(), LinkFailure::Unavailable, "{s}");
        }
        assert_eq!(Error::RangeIgnored.link_failure(), LinkFailure::NoRanges);
        assert_eq!(Error::RangeIgnored.http_status(), Some(200));
        // A page where the file was: the link, not the file, is gone; the
        // network asks for its own, as for a refusal.
        let page = Error::NotTheFile { status: 200, what: "a page" };
        assert_eq!(page.link_failure(), LinkFailure::Refused);
        assert_eq!(page.retryability(), Retryability::SwitchInterface);
        assert_eq!(page.http_status(), Some(200));
        // Every link failed: what they saw is what the download reports.
        let all = Error::EveryLinkFailed { failure: LinkFailure::Refused, status: Some(403), resolve: None, detail: "every link failed".into() };
        assert_eq!(all.link_failure(), LinkFailure::Refused);
        assert_eq!(all.http_status(), Some(403));
        assert_eq!(all.retryability(), Retryability::Fatal);
        let busy = Error::EveryLinkFailed { failure: LinkFailure::Unavailable, status: Some(503), resolve: None, detail: String::new() };
        assert_eq!(busy.retryability(), Retryability::Transient);
        let down = Error::EveryLinkFailed { failure: LinkFailure::ConnectionFailed, status: None, resolve: None, detail: String::new() };
        assert_eq!(down.retryability(), Retryability::Transient);
        for e in [
            Error::Io(io::Error::new(io::ErrorKind::ConnectionReset, "x")),
            Error::Timeout(std::time::Duration::from_secs(1)),
            Error::Stalled(std::time::Duration::from_secs(1)),
            Error::Tls("handshake".into()),
        ] {
            assert_eq!(e.link_failure(), LinkFailure::ConnectionFailed, "{e}");
            assert_eq!(e.http_status(), None);
        }
        assert_eq!(serde_json::to_string(&LinkFailure::ConnectionFailed).unwrap(), "\"connection_failed\"");
        assert_eq!(LinkFailure::NoRanges.as_str(), "no_ranges");
    }

    #[test]
    fn a_broken_link_moves_the_work_rather_than_hammering_it() {
        for kind in [
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::AddrNotAvailable,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::NetworkDown,
        ] {
            let e = Error::Io(io::Error::new(kind, "injected"));
            assert_eq!(
                e.retryability(),
                Retryability::SwitchInterface,
                "{kind:?} should move to another link"
            );
        }
    }

    #[test]
    fn an_interrupted_or_timed_out_operation_is_worth_another_go() {
        for kind in [
            io::ErrorKind::Interrupted,
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
        ] {
            let e = Error::Io(io::Error::new(kind, "injected"));
            assert_eq!(e.retryability(), Retryability::Transient, "{kind:?}");
        }
    }
}
