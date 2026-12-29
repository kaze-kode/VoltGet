// SPDX-License-Identifier: AGPL-3.0-only
//! Sources: the link each network downloads from, when one link does not
//! serve them all.
//!
//! Most servers answer the same URL on every adapter, and nothing here runs
//! for them: every link downloads from the URL the probe settled on.
//!
//! Some hand out links that work only from the address they were issued to,
//! or only for a while: signed CDN links, redirect-generated links, links
//! bound to the requester's public address, temporary authenticated links.
//! (The first one measured: a file host's direct link got `206` over one
//! network and a `302` to a repair page over another; the file's page,
//! fetched over the second network, gave it a link of its own that served it
//! the same bytes.) So a download can have **one logical file and a link per
//! adapter**, in terms that name no provider:
//!
//! * the **canonical source** is the download's own address, what it is
//!   known and resumed by;
//! * a **resolved source** is the link the probe settled on, and an
//!   **adapter source** is one a network got for itself, through itself;
//! * a [`SourceResolver`] turns the canonical source into a fresh link
//!   through a given adapter. The [`UniversalResolver`] does it for every
//!   download by behaviour alone; a source that needs more (an API to ask, a
//!   page nobody can locate from the address) supplies a resolver of its
//!   own, chosen outside the engine, tried last, and the engine never knows
//!   whose it is;
//! * [`verify_source`] decides whether what a fresh link serves is *the same
//!   file*: the same length, no contradicting validator, and byte windows at
//!   random offsets inside what is already on disk equal to the same ranges
//!   fetched through the new link. Nothing from a link that has not passed
//!   ever reaches the file;
//! * the session keeps each network's verified link, and a worker asks
//!   through its own network's. The ledger, the part file and the resume
//!   state stay one.
//!
//! Only strong evidence starts a refresh: the server *turned the adapter
//! away* (a refusal or a redirect, [`crate::LinkFailure::Refused`]) while
//! another adapter delivers the file (the link is bound to a network), or
//! after this adapter's own link had worked (it expired). A timeout or a
//! reset is a network problem, and no new link would help it.
//!
//! How a link is found is the **universal resolver**'s business
//! ([`universal`]): what the browser saw succeed, when it handed that over
//! ([`evidence`], memory only), the address followed again, the page it
//! lands on or the page the download came from read for the file
//! ([`page`]), and only then a resolver the caller supplied. What a source
//! can do is read from how it answered ([`classify`]), never from whose it
//! is. Why no link could be had is a [`ResolveError`], which names no
//! provider and carries no URL. When a link that says it expires should be
//! replaced ahead of a refusal is [`expiry`]'s decision. The whole contract
//! consumers rely on is frozen in [`contract`].

pub mod classify;
pub mod contract;
pub mod evidence;
pub mod expiry;
pub mod page;
pub mod universal;

pub use classify::{SourceKind, SourceProfile};
pub use evidence::{BrowserEvidence, EvidenceMethod, Relation};
pub use universal::{Confidence, Need, Resolved, UniversalResolver};

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use bytes::Bytes;
use http::{StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};

use crate::net::context::RequestContext;
use crate::net::InterfaceClient;
use crate::probe::identity::parse_content_range;
use crate::probe::{ProbeOutcome, ResourceIdentity, Validator};
use crate::scheduler::{ByteRange, RangeSet};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why no link could be had for a network, in terms that name no provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveError {
    /// The page or address did not answer as it should (its status, if any).
    PageUnavailable(Option<u16>),
    /// It answered, with no link that serves this file.
    NoLink,
    /// No connection through this adapter.
    Network,
    /// The address turned this network away too (403, 451).
    Refused(Option<u16>),
    /// It asks for a sign-in: a login challenge, or a page with a password
    /// field. Nothing is bypassed; the browser's own session is the way in.
    AuthRequired,
    /// A page offered files, but none stood out enough to be taken safely.
    LowConfidence,
    /// A redirect loop, or more hops than any download takes.
    TooManyRedirects,
    /// A link or redirect that may not be followed: another scheme, a step
    /// down to plain HTTP the download forbids, an address on this computer.
    Unsafe,
    /// The page puts its file there with a script: nothing on it links to
    /// the file until a browser runs it. VoltGet runs no script; what the
    /// browser saw doing it ([`evidence::BrowserEvidence`]) is the way in.
    ScriptRequired,
    /// The page asks for a human check (a challenge widget). Never answered,
    /// never bypassed: it is the browser's to pass.
    HumanCheck,
    /// The file is given only in answer to a form that posts (or a request
    /// that is not a `GET`): VoltGet does not submit one, or replay one, for
    /// anybody. The browser submits it; what it then fetches can be handed
    /// over.
    PostOnly,
    /// What the browser handed over has outlived its lifetime, or the link
    /// says it has expired.
    Expired,
}

impl ResolveError {
    /// For the log: a kind and a status, never a URL.
    pub fn as_str(self) -> &'static str {
        match self {
            ResolveError::PageUnavailable(_) => "page_unavailable",
            ResolveError::NoLink => "no_link",
            ResolveError::Network => "network",
            ResolveError::Refused(_) => "refused",
            ResolveError::AuthRequired => "sign_in_required",
            ResolveError::LowConfidence => "low_confidence",
            ResolveError::TooManyRedirects => "too_many_redirects",
            ResolveError::Unsafe => "unsafe_link",
            ResolveError::ScriptRequired => "script_required",
            ResolveError::HumanCheck => "human_check",
            ResolveError::PostOnly => "post_only",
            ResolveError::Expired => "expired",
        }
    }

    pub fn status(self) -> Option<u16> {
        match self {
            ResolveError::PageUnavailable(s) | ResolveError::Refused(s) => s,
            _ => None,
        }
    }

    /// Of several stages' failures, the one that says most about the
    /// source: a sign-in over a human check, a form that posts, a guess
    /// refused, a script-only page, over an unsafe or expired link, over no
    /// link, over a busy page, over no connection.
    pub fn weight(self) -> u8 {
        match self {
            ResolveError::AuthRequired => 11,
            ResolveError::HumanCheck => 10,
            ResolveError::PostOnly => 9,
            ResolveError::LowConfidence => 8,
            ResolveError::ScriptRequired => 7,
            ResolveError::Unsafe => 6,
            ResolveError::Expired => 5,
            ResolveError::NoLink => 4,
            ResolveError::TooManyRedirects => 3,
            ResolveError::Refused(_) | ResolveError::PageUnavailable(_) => 2,
            ResolveError::Network => 1,
        }
    }

    /// Whether asking again later might help.
    pub fn is_transient(self) -> bool {
        match self {
            ResolveError::Network => true,
            ResolveError::PageUnavailable(s) => s.is_none_or(|s| s == 408 || s == 429 || s >= 500),
            _ => false,
        }
    }

    /// Whether the browser can do what VoltGet will not: sign in, run the
    /// page's script, pass its human check, submit its form, or open the
    /// page again for a fresh link. The app may then ask the browser
    /// extension for what it sees (a browser-assisted refresh), and nothing
    /// else: no retry of its own would help.
    pub fn needs_browser(self) -> bool {
        matches!(
            self,
            ResolveError::AuthRequired | ResolveError::ScriptRequired | ResolveError::HumanCheck | ResolveError::PostOnly | ResolveError::Expired
        )
    }

    /// What a person reads.
    pub fn describe(self) -> &'static str {
        match self {
            ResolveError::PageUnavailable(_) => "the download page did not answer",
            ResolveError::NoLink => "no link on it serves the file",
            ResolveError::Network => "the server could not be reached",
            ResolveError::Refused(_) => "the server refused the request",
            ResolveError::AuthRequired => "it requires signing in through the browser",
            ResolveError::LowConfidence => "no link stood out as the file, so VoltGet did not guess",
            ResolveError::TooManyRedirects => "it redirected too many times",
            ResolveError::Unsafe => "it pointed somewhere VoltGet will not follow",
            ResolveError::ScriptRequired => "the page only shows its file to a browser running its scripts; start the download in the browser",
            ResolveError::HumanCheck => "the page asks for a human check, which only the browser can pass",
            ResolveError::PostOnly => "the page gives its file only after a form is submitted in the browser",
            ResolveError::Expired => "the link the browser had has expired; open the page in the browser again",
        }
    }
}

/// Asks for a fresh link to one file, through one adapter.
///
/// Deterministic and local: a resolver follows the provider's own public
/// flow through the adapter it is handed, and never invents, edits or moves a
/// token between adapters. It knows the file from the download's own address,
/// so a download remembers nothing new to be resolved again after a restart.
pub trait SourceResolver: Send + Sync + fmt::Debug {
    /// Who resolves, for the log: `universal`, or a fallback's name.
    fn provider(&self) -> &'static str;

    /// A fresh link for this file, fetched through `client` — the adapter
    /// that will download with it.
    fn resolve<'a>(&'a self, client: &'a InterfaceClient, ctx: &'a RequestContext) -> BoxFuture<'a, Result<String, ResolveError>>;

    /// Whether a probe's answer is the provider turning the link away (a
    /// page where the file should be) rather than the file.
    fn is_refusal(&self, outcome: &ProbeOutcome) -> bool {
        !outcome.range_support.allows_segmentation()
            && outcome.identity.content_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("text/html"))
    }
}

/// A page, fetched through `client`, following at most five redirects, each
/// one `hop_ok` accepts; at most `max_bytes` of it. For provider resolvers
/// that read a page for their link: the adapter binding, the timeouts, the
/// redirect handling and the size limit are the engine's, not theirs.
pub async fn fetch_page(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &str,
    hop_ok: &(dyn Fn(&Uri) -> bool + Sync),
    max_bytes: usize,
) -> Result<String, ResolveError> {
    let mut at: Uri = url.parse().map_err(|_| ResolveError::PageUnavailable(None))?;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..=5 {
        if !seen.insert(at.to_string()) {
            return Err(ResolveError::TooManyRedirects);
        }
        if !hop_ok(&at) {
            return Err(ResolveError::PageUnavailable(None));
        }
        let req = ctx
            .request_builder(&at)
            .map_err(|_| ResolveError::PageUnavailable(None))?
            .header(http::header::ACCEPT, "text/html")
            .body(Full::default())
            .map_err(|_| ResolveError::PageUnavailable(None))?;
        let resp = match tokio::time::timeout(REQUEST_TIMEOUT, client.send(req)).await {
            Ok(Ok(b)) => b.response,
            _ => return Err(ResolveError::Network),
        };
        let status = resp.status();
        if status.is_redirection() {
            let next = resp
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or(ResolveError::PageUnavailable(Some(status.as_u16())))?;
            let next = crate::probe::http::resolve_redirect(&at, next).map_err(|_| ResolveError::Unsafe)?;
            crate::probe::http::check_downgrade(ctx.insecure_redirects, &at, &next).map_err(|_| ResolveError::Unsafe)?;
            at = next;
            continue;
        }
        if status != StatusCode::OK {
            return Err(ResolveError::PageUnavailable(Some(status.as_u16())));
        }
        let body = match tokio::time::timeout(REQUEST_TIMEOUT, Limited::new(resp.into_body(), max_bytes).collect()).await {
            Ok(Ok(b)) => b.to_bytes(),
            _ => return Err(ResolveError::Network),
        };
        return Ok(String::from_utf8_lossy(&body).into_owned());
    }
    Err(ResolveError::TooManyRedirects)
}

/// How big each compared window is, and how many are compared: the same
/// fingerprint a resume on weak evidence and a mirror are judged by.
pub const SAMPLE_WINDOW: u64 = 64 * 1024;
pub const SAMPLES: usize = 4;

/// What [`verify_source`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The same file: the length matched, nothing contradicted the
    /// validator, and every sampled window was equal byte for byte.
    Same { windows: usize, bytes: u64 },
    /// Another file (or another version). Why, in a word: `size`,
    /// `validator`, `bytes`.
    Different(&'static str),
    /// Could not tell: the link did not serve ranges to this adapter, or
    /// there is not yet enough on disk to compare with. Never taken as the
    /// same file.
    Unverifiable(&'static str),
}

/// Is what `url` serves through `client` the file `identity` describes and
/// `committed` (ranges already on disk in `part`) holds?
///
/// A one-byte probe first: a `206` whose `Content-Range` gives the same
/// length, with no validator contradicting the recorded one. Then up to
/// [`SAMPLES`] windows of [`SAMPLE_WINDOW`] bytes at random offsets inside
/// `committed`, each fetched through the new link and compared with the
/// part file: at most a quarter of a megabyte of traffic.
pub async fn verify_source(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &str,
    identity: &ResourceIdentity,
    committed: &RangeSet,
    part: &Path,
    seed: u64,
) -> Verdict {
    let Ok(uri) = url.parse::<http::Uri>() else { return Verdict::Unverifiable("address") };
    let head = match ranged(client, ctx, &uri, ByteRange::new(0, 1)).await {
        Ok(r) => r,
        Err(why) => return Verdict::Unverifiable(why),
    };
    if head.total != identity.size {
        return Verdict::Different("size");
    }
    if identity.validator.contradicted_by(&head.validator).is_some() {
        return Verdict::Different("validator");
    }
    compare_windows(client, ctx, &uri, identity.size, committed, part, SAMPLES, seed).await
}

/// Windows a resume compares (ENG-062): two, the probe having checked the
/// length and the validator already.
pub const RESUME_SAMPLES: usize = 2;

/// Whether the part file still holds the file's bytes where its manifest
/// says (ENG-062): [`RESUME_SAMPLES`] windows inside `committed`, fetched
/// from `url` and compared. A strong validator proves the server's file is
/// the same; only this proves the bytes on disk are still that file's (a
/// sync tool, a restore or another program may have written over them).
pub async fn verify_on_disk(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &str,
    size: u64,
    committed: &RangeSet,
    part: &Path,
    seed: u64,
) -> Verdict {
    let Ok(uri) = url.parse::<http::Uri>() else { return Verdict::Unverifiable("address") };
    compare_windows(client, ctx, &uri, size, committed, part, RESUME_SAMPLES, seed).await
}

/// [`verify_source`] for a *mirror*: another server that publishes the same
/// file. Its `ETag` and date are its own, so they are not compared with the
/// download's; what is compared is what makes it the same file: the length,
/// and byte windows at random offsets inside what is already on disk. The
/// mirror's own validator comes back with a `Same` verdict: its responses are
/// held to it from then on, as the download's are to its own.
pub async fn verify_mirror(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &str,
    size: u64,
    committed: &RangeSet,
    part: &Path,
    seed: u64,
) -> (Verdict, Validator) {
    let Ok(uri) = url.parse::<http::Uri>() else { return (Verdict::Unverifiable("address"), Validator::None) };
    let head = match ranged(client, ctx, &uri, ByteRange::new(0, 1)).await {
        Ok(r) => r,
        Err(why) => return (Verdict::Unverifiable(why), Validator::None),
    };
    if head.total != size {
        return (Verdict::Different("size"), Validator::None);
    }
    (compare_windows(client, ctx, &uri, size, committed, part, SAMPLES, seed).await, head.validator)
}

/// Up to `n` windows inside `committed`, fetched from `uri` and compared
/// with the part file.
#[allow(clippy::too_many_arguments)]
async fn compare_windows(
    client: &InterfaceClient,
    ctx: &RequestContext,
    uri: &http::Uri,
    size: u64,
    committed: &RangeSet,
    part: &Path,
    n: usize,
    seed: u64,
) -> Verdict {
    let windows = sample_windows(committed, SAMPLE_WINDOW, n, seed);
    if windows.len() < 2 {
        return Verdict::Unverifiable("too_little_on_disk");
    }
    compare_at(client, ctx, uri, size, part, &windows).await
}

/// Windows a publish check compares (IDM-REA feature 1): the start of the
/// file and three more spread over it.
pub const SPREAD_SAMPLES: usize = 4;

/// Whether `url` still serves, at [`SPREAD_SAMPLES`] places spread over the
/// file — its first bytes, then a quarter, half and three quarters in — what
/// the finished part file holds there. For a download with nothing else to
/// tell one version of the file from another (no strong validator, no
/// digest) that took more than one request: a version that changed under
/// the same length after the start was fetched shows at the start, whichever
/// version the rest of the file is. At most a quarter of a megabyte.
pub async fn verify_spread(client: &InterfaceClient, ctx: &RequestContext, url: &str, size: u64, part: &Path) -> Verdict {
    verify_spread_across(&[(client, ctx, url)], &[], size, part).await
}

/// [`verify_spread`] over several links of the download's own address:
/// window `i` (of [`spread_windows`]) is asked over `links[pick[i]]`, and over
/// the first link when `pick` names none. A MultiWAN download asks each
/// window over an adapter that did not write it, so two paths serving two
/// versions are compared directly (Hybrid Integrity Guard).
pub async fn verify_spread_across(links: &[(&InterfaceClient, &RequestContext, &str)], pick: &[usize], size: u64, part: &Path) -> Verdict {
    let mut asks = Vec::with_capacity(links.len());
    for (client, ctx, url) in links {
        let Ok(uri) = url.parse::<http::Uri>() else { return Verdict::Unverifiable("address") };
        asks.push((*client, *ctx, uri));
    }
    if asks.is_empty() {
        return Verdict::Unverifiable("no_link");
    }
    let windows = spread_windows(size, SAMPLE_WINDOW);
    if windows.is_empty() {
        return Verdict::Unverifiable("too_little_on_disk");
    }
    compare_patiently(&asks, pick, size, part, &windows).await
}

/// Whether `url` serves exactly what the part file holds in `windows`
/// (`(start, len)` each), asked over the first link, with the end check's
/// patience for a busy origin (B-28: the bytes before a cut).
pub async fn verify_windows(links: &[(&InterfaceClient, &RequestContext, &str)], size: u64, part: &Path, windows: &[(u64, u64)]) -> Verdict {
    let mut asks = Vec::with_capacity(links.len());
    for (client, ctx, url) in links {
        let Ok(uri) = url.parse::<http::Uri>() else { return Verdict::Unverifiable("address") };
        asks.push((*client, *ctx, uri));
    }
    if asks.is_empty() {
        return Verdict::Unverifiable("no_link");
    }
    if windows.is_empty() {
        return Verdict::Unverifiable("too_little_on_disk");
    }
    compare_patiently(&asks, &[], size, part, windows).await
}

/// The origin's bytes of `range` and the validator that came with them, asked
/// over the first of `links` with the end check's patience (B-28: a seam
/// whose bytes differ is judged on the bytes themselves). `Err` says why the
/// origin could not be asked: `size` when it now serves another length.
pub async fn window_bytes(links: &[(&InterfaceClient, &RequestContext, &str)], size: u64, range: ByteRange) -> Result<(Bytes, Validator), &'static str> {
    let Some((client, ctx, url)) = links.first() else { return Err("no_link") };
    let Ok(uri) = url.parse::<http::Uri>() else { return Err("address") };
    let deadline = tokio::time::Instant::now() + SPREAD_PATIENCE;
    let mut tries = 0u32;
    loop {
        tries += 1;
        match ranged_answer(client, ctx, &uri, range).await {
            Ok(r) if r.total == size => return Ok((r.body, r.validator)),
            Ok(_) => return Err("size"),
            Err(Refused::Busy(asked)) if tries < SPREAD_TRIES => {
                let wait = asked.unwrap_or(SPREAD_BUSY_WAIT).max(std::time::Duration::from_millis(250));
                if wait > deadline.saturating_duration_since(tokio::time::Instant::now()) {
                    return Err("busy");
                }
                tokio::time::sleep(wait).await;
            }
            Err(Refused::Busy(_)) => return Err("busy"),
            Err(Refused::Other("connection")) if tries < 2 => {}
            Err(Refused::Other(why)) => return Err(why),
        }
    }
}

/// How many times the end check asks for one window an origin answered
/// "busy" (429 or 503), and how long it waits for that in all: then it is
/// `Unverifiable("busy")`, never a pass (Hybrid Integrity Guard, design §4 C).
const SPREAD_TRIES: u32 = 3;
const SPREAD_PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);
/// The wait after a "busy" answer that named none.
const SPREAD_BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// [`compare_at`] for the end check: a window answered 429/503 is asked again
/// after the origin's `Retry-After` (or [`SPREAD_BUSY_WAIT`]), at most
/// [`SPREAD_TRIES`] times and within [`SPREAD_PATIENCE`] in all; a dropped
/// connection is asked again once. Anything else ends the check as before.
/// Window `i` goes over `asks[pick[i]]` (the first when `pick` names none).
async fn compare_patiently(asks: &[(&InterfaceClient, &RequestContext, http::Uri)], pick: &[usize], size: u64, part: &Path, windows: &[(u64, u64)]) -> Verdict {
    let deadline = tokio::time::Instant::now() + SPREAD_PATIENCE;
    let mut compared = 0u64;
    for (i, (start, len)) in windows.iter().enumerate() {
        let (client, ctx, uri) = &asks[pick.get(i).copied().filter(|k| *k < asks.len()).unwrap_or(0)];
        let range = ByteRange::new(*start, start + len);
        let mut tries = 0u32;
        let remote = loop {
            tries += 1;
            match ranged_answer(client, ctx, uri, range).await {
                Ok(r) if r.total == size => break r.body,
                Ok(_) => return Verdict::Different("size"),
                Err(Refused::Busy(asked)) if tries < SPREAD_TRIES => {
                    let wait = asked.unwrap_or(SPREAD_BUSY_WAIT).max(std::time::Duration::from_millis(250));
                    // Compared, never added: no wait an origin names can
                    // overflow an instant here.
                    if wait > deadline.saturating_duration_since(tokio::time::Instant::now()) {
                        return Verdict::Unverifiable("busy");
                    }
                    tokio::time::sleep(wait).await;
                }
                Err(Refused::Busy(_)) => return Verdict::Unverifiable("busy"),
                Err(Refused::Other("connection")) if tries < 2 => {}
                Err(Refused::Other(why)) => return Verdict::Unverifiable(why),
            }
        };
        let local = {
            let part = part.to_path_buf();
            let (start, len) = (*start, *len);
            match tokio::task::spawn_blocking(move || read_at(&part, start, len)).await {
                Ok(Ok(b)) => b,
                _ => return Verdict::Unverifiable("part_file"),
            }
        };
        if remote.as_ref() != local.as_slice() {
            return Verdict::Different("bytes");
        }
        compared += len;
    }
    Verdict::Same { windows: windows.len(), bytes: compared }
}

/// [`SPREAD_SAMPLES`] windows of `window` bytes, aligned down to `window`,
/// at 0 and at each further quarter of `size`, without overlaps.
pub fn spread_windows(size: u64, window: u64) -> Vec<(u64, u64)> {
    let window = window.max(1);
    let mut out: Vec<(u64, u64)> = Vec::new();
    for q in 0..SPREAD_SAMPLES as u64 {
        let start = size / SPREAD_SAMPLES as u64 * q / window * window;
        let len = window.min(size.saturating_sub(start));
        if len > 0 && out.last().is_none_or(|(s, l)| start >= s + l) {
            out.push((start, len));
        }
    }
    out
}

/// Each of `windows` fetched from `uri` through `client` and compared with
/// the same bytes of `part`.
async fn compare_at(client: &InterfaceClient, ctx: &RequestContext, uri: &http::Uri, size: u64, part: &Path, windows: &[(u64, u64)]) -> Verdict {
    let mut compared = 0u64;
    for (start, len) in windows {
        let remote = match ranged(client, ctx, uri, ByteRange::new(*start, start + len)).await {
            Ok(r) if r.total == size => r.body,
            Ok(_) => return Verdict::Different("size"),
            Err(why) => return Verdict::Unverifiable(why),
        };
        let local = {
            let part = part.to_path_buf();
            let (start, len) = (*start, *len);
            match tokio::task::spawn_blocking(move || read_at(&part, start, len)).await {
                Ok(Ok(b)) => b,
                _ => return Verdict::Unverifiable("part_file"),
            }
        };
        if remote.as_ref() != local.as_slice() {
            return Verdict::Different("bytes");
        }
        compared += len;
    }
    Verdict::Same { windows: windows.len(), bytes: compared }
}

struct Ranged {
    total: u64,
    validator: Validator,
    body: Bytes,
}

/// Why a window was not served.
enum Refused {
    /// 429 or 503, with the wait the origin named (`Retry-After`), if any.
    Busy(Option<std::time::Duration>),
    Other(&'static str),
}

/// Exactly `range` of `uri`, through `client`, or why not. No redirect is
/// followed: a link that sends this adapter elsewhere is not its link.
async fn ranged(client: &InterfaceClient, ctx: &RequestContext, uri: &http::Uri, range: ByteRange) -> Result<Ranged, &'static str> {
    ranged_answer(client, ctx, uri, range).await.map_err(|r| match r {
        Refused::Busy(_) => "not_ranged",
        Refused::Other(why) => why,
    })
}

/// [`ranged`], telling a "busy" answer (429/503) and its `Retry-After` apart,
/// which is also noted for the process (`net::deadlines`): no download asks
/// that origin over this adapter before the wait is over.
async fn ranged_answer(client: &InterfaceClient, ctx: &RequestContext, uri: &http::Uri, range: ByteRange) -> Result<Ranged, Refused> {
    let header = range.to_http_range().ok_or(Refused::Other("range"))?;
    let req = ctx
        .request_builder(uri)
        .map_err(|_| Refused::Other("request"))?
        .header(http::header::RANGE, header)
        .body(Full::default())
        .map_err(|_| Refused::Other("request"))?;
    // A window is a request to the origin like any other: it passes the
    // origin's gate (`net::pacing`), so a resume's checks do not spend a
    // paced origin's burst before the download's own requests.
    let ticket = crate::net::pacing::admit_waiting(client.interface().id, uri).await;
    let resp = match tokio::time::timeout(REQUEST_TIMEOUT, client.send(req)).await {
        Ok(Ok(bound)) => bound.response,
        _ => return Err(Refused::Other("connection")),
    };
    if matches!(resp.status(), StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE) {
        let asked = crate::session::parse_retry_after(resp.headers().get(http::header::RETRY_AFTER), std::time::SystemTime::now());
        if let Some(wait) = asked {
            crate::net::deadlines::note(client.interface().id, uri, std::time::Instant::now() + wait);
        }
        if let Some(t) = ticket {
            t.refused(std::time::Instant::now(), asked);
        }
        return Err(Refused::Busy(asked));
    }
    if resp.status() == StatusCode::PARTIAL_CONTENT {
        if let Some(t) = ticket {
            t.granted(std::time::Instant::now());
        }
    }
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Err(Refused::Other(if resp.status().is_redirection() || resp.status() == StatusCode::FORBIDDEN { "refused" } else { "not_ranged" }));
    }
    let cr = resp
        .headers()
        .get(http::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range)
        .ok_or(Refused::Other("content_range"))?;
    if cr.range != range {
        return Err(Refused::Other("content_range"));
    }
    let header = |n: http::HeaderName| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
    let validator = Validator::from_headers(header(http::header::ETAG).as_deref(), header(http::header::LAST_MODIFIED).as_deref());
    let limit = range.len() as usize + 1;
    let body = match tokio::time::timeout(REQUEST_TIMEOUT, Limited::new(resp.into_body(), limit).collect()).await {
        Ok(Ok(b)) => b.to_bytes(),
        _ => return Err(Refused::Other("connection")),
    };
    if body.len() as u64 != range.len() {
        return Err(Refused::Other("short_body"));
    }
    Ok(Ranged { total: cr.total, validator, body })
}

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

pub(crate) fn read_at(part: &Path, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek};
    let mut f = std::fs::File::open(part)?;
    f.seek(std::io::SeekFrom::Start(start))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Up to `n` windows of `window` bytes lying wholly inside `committed`,
/// spread evenly over it, each moved by an amount taken from `seed`. Fewer
/// when less is on disk; none when not one window fits.
pub fn sample_windows(committed: &RangeSet, window: u64, n: usize, seed: u64) -> Vec<(u64, u64)> {
    // Where a window may start, as one line: each range contributes its
    // length less one window.
    let spans: Vec<(u64, u64)> = committed.iter().filter(|r| r.len() >= window).map(|r| (r.start, r.len() - window + 1)).collect();
    let room: u64 = spans.iter().map(|(_, len)| *len).sum();
    if room == 0 || n == 0 {
        return Vec::new();
    }
    let n = (n as u64).min((room / window).max(1)) as usize;
    let slot = room / n as u64;
    let mut out = Vec::with_capacity(n);
    let mut state = seed | 1;
    for i in 0..n as u64 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let mut at = i * slot + state % slot.max(1);
        for (start, len) in &spans {
            if at < *len {
                out.push((start + at, window));
                break;
            }
            at -= len;
        }
    }
    out
}

#[cfg(test)]
mod spread_tests {
    use super::*;

    #[test]
    fn spread_windows_start_at_the_beginning_and_cover_each_quarter() {
        let w = SAMPLE_WINDOW;
        assert_eq!(spread_windows(64 * 1024 * 1024, w), vec![(0, w), (16 << 20, w), (32 << 20, w), (48 << 20, w)]);
        // Aligned down to the window.
        let size = 10 * w + 5;
        let got = spread_windows(size, w);
        assert_eq!(got.first(), Some(&(0, w)), "the start, fetched first, is always compared");
        assert!(got.iter().all(|(s, _)| s % w == 0));
        // A small file gives fewer windows, never overlapping, never past its end.
        assert_eq!(spread_windows(w / 2, w), vec![(0, w / 2)]);
        let small = spread_windows(3 * w, w);
        assert!(small.windows(2).all(|p| p[0].0 + p[0].1 <= p[1].0), "{small:?}");
        assert!(small.iter().all(|(s, l)| s + l <= 3 * w));
        assert!(spread_windows(0, w).is_empty());
    }
}
