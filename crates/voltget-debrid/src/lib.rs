// SPDX-License-Identifier: AGPL-3.0-only
//! Debrid providers, as VoltGet sees them.
//!
//! A debrid service is not a download protocol. It is a paid account that
//! turns a link VoltGet cannot use — a one-hoster page, a magnet — into plain
//! HTTP links VoltGet downloads with the engine it already has. So this crate
//! produces **links and file lists**, and nothing in it ever touches a socket
//! for a transfer: the local download is a normal VoltGet job.
//!
//! ```text
//!   original link ─┐
//!   magnet ────────┼─► DebridProvider ─► direct HTTP link(s) ─► VoltGet's engine
//!   .torrent ──────┘        (this crate)                       (voltget-core)
//! ```
//!
//! Three rules shape everything here:
//!
//! * **The provider's own vocabulary stops at this boundary.** Its JSON, its
//!   status strings, its numeric ids are private to a provider module. What
//!   leaves is [`Account`], [`DirectLink`], [`RemoteTorrent`] and
//!   [`RemotePhase`] — words VoltGet already has. The raw status travels only
//!   as [`RemoteTorrent::raw_status`], for diagnostics.
//! * **A token is a secret and a signed link is a secret.** Neither is ever
//!   put in an error, a log line or a `Debug`. [`redact`] is applied to
//!   anything that came from the network before it can be stored or shown,
//!   and the types that hold secrets write their own `Debug`.
//! * **No network stack of its own.** The Core passes a [`HttpTransport`], so
//!   these calls go through the product's proxy, TLS and adapter policy
//!   without this crate knowing any of them exist. It also makes a provider
//!   testable against a transport that never opens a socket.
//!
//! What a provider can do differs, and the UI must not guess: see
//! [`Capabilities`].

use std::future::Future;
use std::pin::Pin;

pub mod hosts;
pub mod http;
pub mod realdebrid;
#[cfg(feature = "test-support")]
pub mod testing;

pub use hosts::HostList;
pub use http::{HttpRequest, HttpResponse, HttpTransport, Method, RetryPolicy, TransportError};
pub use realdebrid::RealDebrid;

/// The return type of every provider call.
///
/// Written out rather than `async fn` in a trait: providers are used through
/// `dyn DebridProvider`, and an `async fn` in a trait is not dyn-compatible.
pub type Fut<'a, T> = Pin<Box<dyn Future<Output = Result<T, DebridError>> + Send + 'a>>;

/// Which service. One value per implementation; the string form is what is
/// persisted and what the UI names a provider by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    RealDebrid,
}

impl ProviderId {
    /// The provider's own name, for a log line. The UI localises instead.
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderId::RealDebrid => "real_debrid",
        }
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a provider can actually do.
///
/// The UI reads this, never the provider's identity: an account with no
/// torrent support must not be offered a Torrent choice, and that has to stay
/// true when a second provider arrives. See `model/transfer.ts`, which does
/// the same thing for protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Capabilities {
    /// Turns a supported hoster's link into a direct one.
    pub unrestrict_links: bool,
    /// Accepts magnet links and `.torrent` files.
    pub torrents: bool,
    /// Can be asked, before anything is submitted, whether it already holds
    /// a torrent's content. Not every provider offers this, and one that
    /// withdraws it must say so rather than have the UI guess.
    pub cached_lookup: bool,
    /// Lets the user choose which files of a torrent to fetch.
    pub file_selection: bool,
    /// Publishes the list of hosters it serves.
    pub host_list: bool,
}

/// An account, as much of it as is useful and safe to show.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Account {
    /// The name the service knows the user by. Absent when it gives none.
    pub username: Option<String>,
    pub kind: AccountKind,
    /// When the subscription runs out, in Unix seconds, when the service
    /// says. Never computed from anything else.
    pub expires_unix: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    /// A paying account: everything the provider offers is available.
    Premium,
    /// An account without a subscription. Most operations will be refused.
    Free,
    #[default]
    Unknown,
}

/// A link the provider has turned into something VoltGet can download.
///
/// [`DirectLink::url`] is a **secret**: it is signed, it is often tied to the
/// account and the address that asked for it, and it expires. It is never
/// persisted, never logged and never shown. `Debug` omits it.
#[derive(Clone, PartialEq, Eq)]
pub struct DirectLink {
    pub url: String,
    /// The name the provider says the file has. A file name, never a path;
    /// the caller still checks it.
    pub file_name: String,
    pub size: Option<u64>,
    /// The hoster the link belongs to, for showing where a download came from.
    pub host: String,
}

impl std::fmt::Debug for DirectLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectLink")
            .field("url", &"<redacted>")
            .field("file_name", &self.file_name)
            .field("size", &self.size)
            .field("host", &self.host)
            .finish()
    }
}

/// A torrent the provider is holding for us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTorrent {
    /// The provider's id for this task. VoltGet persists it, so a restart
    /// finds the task again instead of submitting a second one.
    pub id: String,
    pub name: String,
    /// Hex, lower case. Empty while the provider has not worked it out.
    pub info_hash: String,
    pub bytes: u64,
    pub phase: RemotePhase,
    /// How far the provider has got, in tenths of a percent. Its own
    /// progress, never mixed with VoltGet's.
    pub progress_permille: u16,
    pub files: Vec<RemoteFile>,
    /// Restricted links, one per selected file, in the same order as the
    /// selected entries of `files`. Empty until the torrent is ready.
    pub links: Vec<String>,
    /// Why the provider gave up, when `phase` is [`RemotePhase::Failed`].
    pub failure: Option<RemoteFailure>,
    /// The provider's own word for its state. Diagnostics only: never shown
    /// as a status, never sent to the UI, and never branched on outside a
    /// provider module.
    pub raw_status: String,
}

/// Why a provider gave up on a remote task, in VoltGet's words. The
/// provider's own status text never reaches the user; this does, as a fixed
/// sentence the UI translates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteFailure {
    /// The magnet link or `.torrent` could not be read.
    InvalidSource,
    /// Nobody is sharing it any more.
    NoSources,
    /// The provider's scan flagged it.
    Malware,
    /// The provider will not fetch it (a takedown, a banned file).
    Refused,
    /// Anything else the provider reports as an error.
    Other,
}

impl std::fmt::Display for RemoteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RemoteFailure::InvalidSource => "the link or torrent file is not valid",
            RemoteFailure::NoSources => "nobody is sharing it any more",
            RemoteFailure::Malware => "the provider flagged it as malware",
            RemoteFailure::Refused => "the provider will not fetch it",
            RemoteFailure::Other => "the provider reported an error",
        })
    }
}

/// One file inside a remote torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    /// The provider's id for the file, which is how it is selected. Opaque:
    /// it does not leave the Core.
    pub id: String,
    /// Relative path inside the torrent, `/` between components.
    pub path: String,
    pub bytes: u64,
    pub selected: bool,
}

/// Where a remote task is. Mapped from the provider's own states, which are
/// more numerous, less stable and not translatable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemotePhase {
    /// Submitted; the provider has not said anything about it yet.
    Submitting,
    /// The provider is asking the swarm what is in it.
    FetchingMetadata,
    /// It knows the files and is waiting to be told which ones to fetch.
    AwaitingFileSelection,
    /// Accepted and waiting its turn on the provider's side.
    QueuedRemotely,
    /// The provider is fetching it.
    DownloadingRemotely,
    /// Every chosen file is on the provider and can be linked.
    Ready,
    /// The provider gave up on it.
    Failed,
}

/// A provider.
///
/// One implementation per service. Everything specific to a service — its
/// URLs, its JSON, its ids, its rate limit — lives inside the implementation;
/// nothing above this trait may branch on [`ProviderId`].
pub trait DebridProvider: Send + Sync {
    fn id(&self) -> ProviderId;
    fn capabilities(&self) -> Capabilities;

    /// Who the token belongs to. This is also how a token is validated:
    /// there is no separate "check" call, because a check that does not do
    /// the same thing as real use proves nothing.
    fn account(&self) -> Fut<'_, Account>;

    /// Hosters this provider serves, as domain names in lower case.
    fn hosts(&self) -> Fut<'_, Vec<String>>;

    /// Turn a supported hoster's link into a direct one.
    fn unrestrict<'a>(&'a self, link: &'a str) -> Fut<'a, DirectLink>;

    /// Hand the provider a magnet link. Returns its id for the task.
    fn add_magnet<'a>(&'a self, magnet: &'a str) -> Fut<'a, String>;

    /// Hand the provider the bytes of a `.torrent` file.
    fn add_torrent_file<'a>(&'a self, bytes: &'a [u8]) -> Fut<'a, String>;

    /// Where a remote task has got to.
    fn torrent<'a>(&'a self, id: &'a str) -> Fut<'a, RemoteTorrent>;

    /// Choose which files of a remote torrent to fetch. An empty list means
    /// every file.
    fn select_files<'a>(&'a self, id: &'a str, file_ids: &'a [String]) -> Fut<'a, ()>;

    /// Whether the provider already holds these torrents, by info hash.
    /// Returns one answer per hash, in order. Providers whose
    /// [`Capabilities::cached_lookup`] is false return
    /// [`DebridError::Unsupported`].
    fn cached<'a>(&'a self, info_hashes: &'a [String]) -> Fut<'a, Vec<bool>>;

    /// Delete a remote task. Only ever called because the user asked for it.
    fn remove_torrent<'a>(&'a self, id: &'a str) -> Fut<'a, ()>;

    /// A task the account already holds for this info hash (lowercase hex)
    /// that has not failed, if there is one.
    ///
    /// This is what makes submitting safe to repeat. A submission whose answer
    /// was lost — a timeout, a dropped connection, VoltGet closing at the
    /// wrong moment — may or may not have created a task; asking first means
    /// the second attempt finds it instead of making another.
    fn find_torrent<'a>(&'a self, info_hash: &'a str) -> Fut<'a, Option<String>>;
}

/// Everything that can go wrong with a provider, in terms the Core can act on.
///
/// The distinction that matters is whether trying again could help:
/// [`DebridError::retryable`] answers it, and nothing else in VoltGet decides
/// that by reading a message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DebridError {
    /// No provider is configured, or it has no token.
    #[error("no debrid account is connected")]
    NotConfigured,
    /// The token is wrong, expired, or was revoked.
    #[error("the debrid account did not accept this token")]
    Unauthorized,
    /// Authenticated, but not allowed: usually an account without a
    /// subscription.
    #[error("this debrid account is not permitted to do that")]
    Forbidden,
    /// The provider does not serve this hoster at all.
    #[error("this debrid provider does not support that site")]
    UnsupportedHost,
    /// It serves the hoster, but not right now.
    #[error("the debrid provider cannot reach that site at the moment")]
    HostUnavailable,
    /// Too many requests. `retry_after` is the provider's own instruction,
    /// when it gave one.
    #[error("the debrid provider is asking us to slow down")]
    RateLimited { retry_after_secs: Option<u64> },
    /// The provider said no, in its own words. The message has been redacted.
    #[error("the debrid provider refused: {message}")]
    Remote { message: String },
    /// A network problem, or the provider having a bad moment.
    #[error("could not reach the debrid provider: {0}")]
    Temporary(String),
    /// The provider answered with something this code cannot read. Either it
    /// changed, or something in between is not the provider.
    #[error("the debrid provider's answer could not be read: {0}")]
    Malformed(String),
    /// The provider does not offer this operation.
    #[error("this debrid provider does not offer that")]
    Unsupported,
    /// The remote task failed on the provider's side.
    #[error("the debrid provider could not fetch that: {0}")]
    RemoteFailed(RemoteFailure),
    /// The account already has as many active downloads as it may. Waiting
    /// for one to finish fixes it.
    #[error("the debrid account has as many active downloads as it allows")]
    ActiveLimit,
    /// The provider's copy of a torrent does not match the one the user
    /// added: a file is missing, the sizes differ, or a link is for
    /// something else.
    #[error("the debrid provider's copy of this torrent does not match the one that was added")]
    FileListMismatch,
    /// The provider no longer has the remote task: it was deleted, or it
    /// expired. Submitting again can succeed.
    #[error("the debrid provider no longer has that task")]
    RemoteGone,
    /// The remote task has made no progress for longer than VoltGet waits.
    #[error("the debrid provider has made no progress with it for a long time")]
    Stalled,
    /// Stopped because VoltGet is stopping, or the user cancelled.
    #[error("cancelled")]
    Cancelled,
}

impl DebridError {
    /// Whether the same call, made again later, could succeed.
    ///
    /// A wrong token and an unsupported host will not fix themselves; a rate
    /// limit, a timeout and a 5xx will.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            DebridError::RateLimited { .. }
                | DebridError::Temporary(_)
                | DebridError::HostUnavailable
                | DebridError::RemoteGone
                | DebridError::ActiveLimit
        )
    }

    /// Whether this is the account's fault and the user has to do something.
    pub fn needs_attention(&self) -> bool {
        matches!(self, DebridError::Unauthorized | DebridError::Forbidden | DebridError::NotConfigured)
    }
}

/// Remove from a string anything that must never be stored, logged or shown.
///
/// Signed download links, API tokens and authorisation headers all reach this
/// crate as ordinary text — in an error body, in a message the provider
/// wrote. This is the one place that decides what survives. It is deliberately
/// blunt: a query string that might carry a token loses the value, whether or
/// not it really was one.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    // A URL is replaced by scheme://host/… — enough to say where it pointed,
    // never enough to use.
    while let Some(at) = rest.find("://") {
        let scheme_start = rest[..at]
            .char_indices()
            .rev()
            .find(|&(_, c)| !c.is_ascii_alphanumeric() && c != '+' && c != '-' && c != '.')
            // After the whole character: a server's message is not ASCII
            // ("错误：https://…" panicked at i + 1; audit run 3).
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        out.push_str(&rest[..scheme_start]);
        let after = &rest[at + 3..];
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '<' || c == ')')
            .unwrap_or(after.len());
        let (url, tail) = after.split_at(end);
        let host = url.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or(host);
        out.push_str(&rest[scheme_start..at + 3]);
        out.push_str(host);
        if url.len() > host.len() {
            out.push_str("/…");
        }
        rest = tail;
    }
    out.push_str(rest);
    redact_tokens(&out)
}

/// Long opaque runs that look like credentials, wherever they appear.
fn redact_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.len() >= 20 && run.chars().any(|c| c.is_ascii_digit()) && run.chars().any(|c| c.is_ascii_alphabetic()) {
            out.push_str("<redacted>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The host part of a URL, lower case, without credentials or a port.
///
/// Used to decide whether a provider serves a link, so it has to agree with
/// [`hosts`] about what a host is.
pub fn host_of(url: &str) -> Option<String> {
    let after = url.split("://").nth(1)?;
    let authority = after.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = authority.rsplit_once(':').map_or(authority, |(h, p)| {
        if p.chars().all(|c| c.is_ascii_digit()) { h } else { authority }
    });
    let host = host.trim_matches(['[', ']']).trim_end_matches('.');
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signed_link_never_survives_redaction() {
        let url = "https://sg1.real-debrid.com/d/ABCDEFGH12345678IJKLMNOP/big.file.mkv";
        let out = redact(&format!("could not fetch {url} (410)"));
        assert!(!out.contains("ABCDEFGH12345678IJKLMNOP"), "{out}");
        assert!(!out.contains("big.file.mkv"), "{out}");
        assert!(out.contains("sg1.real-debrid.com"), "the host is still useful: {out}");
        assert!(out.contains("(410)"), "{out}");
    }

    #[test]
    fn a_token_in_a_message_never_survives_redaction() {
        let token = "QJ7KMZ2X4YBVN6TR3WLPA5CDEFGH8SUK9";
        let out = redact(&format!("Authorization: Bearer {token} rejected"));
        assert!(!out.contains(token), "{out}");
        assert!(out.contains("rejected"), "{out}");
    }

    #[test]
    fn redaction_leaves_ordinary_prose_alone() {
        let text = "the account expired on 2026-01-02 and has no premium days left";
        assert_eq!(redact(text), text);
    }

    #[test]
    fn a_debug_line_for_a_direct_link_has_no_link_in_it() {
        let link = DirectLink {
            url: "https://sg1.example.com/d/SECRETSECRETSECRET/a.bin".into(),
            file_name: "a.bin".into(),
            size: Some(10),
            host: "example.com".into(),
        };
        let shown = format!("{link:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("a.bin"));
    }

    #[test]
    fn hosts_are_read_the_same_way_everywhere() {
        assert_eq!(host_of("https://Www.Example.COM/a/b?c=d").as_deref(), Some("www.example.com"));
        assert_eq!(host_of("http://user:pw@files.example.org:8080/x").as_deref(), Some("files.example.org"));
        assert_eq!(host_of("magnet:?xt=urn:btih:abc"), None);
        assert_eq!(host_of("https:///nohost").as_deref(), None);
    }

    #[test]
    fn what_can_be_tried_again_is_decided_by_kind_not_by_words() {
        assert!(DebridError::RateLimited { retry_after_secs: Some(3) }.retryable());
        assert!(DebridError::Temporary("502".into()).retryable());
        assert!(!DebridError::Unauthorized.retryable());
        assert!(!DebridError::UnsupportedHost.retryable());
        assert!(DebridError::Unauthorized.needs_attention());
        assert!(!DebridError::Temporary("x".into()).needs_attention());
    }

    // Audit run 3 (RC2 c374b0d0): code-quality: redact slices at i + 1 after a multi-byte character. Written to fail on RC2 and pass once fixed.
    #[test]
    fn redaction_survives_a_non_ascii_character_before_an_address() {
        let r = redact("خطأ:https://sg1.real-debrid.com/d/ABCDEFGH12345678IJKLMNOP/big.mkv");
        assert!(!r.contains("ABCDEFGH12345678IJKLMNOP") && r.contains("sg1.real-debrid.com"), "{r}");
        let r = redact("«https://sg1.real-debrid.com/d/ABCDEFGH12345678IJKLMNOP/big.mkv»");
        assert!(!r.contains("ABCDEFGH12345678IJKLMNOP"), "{r}");
    }
}
