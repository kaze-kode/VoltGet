// SPDX-License-Identifier: AGPL-3.0-only
//! Real-Debrid.
//!
//! The first provider, chosen because it is the one with a documented public
//! REST API that covers everything this phase needs — accounts, the hoster
//! list, link unrestriction, magnets, `.torrent` upload, remote file
//! selection — with a stable token scheme and no browser step. Every call
//! here is from that published API (`https://api.real-debrid.com/rest/1.0`).
//! Nothing scrapes a page, drives the site, reads a browser cookie or uses an
//! endpoint the service does not document.
//!
//! Everything Real-Debrid-shaped stops in this file: its JSON, its numeric
//! file ids, its `status` words, its error slugs. What leaves is the crate's
//! own vocabulary, so the second provider is a second file and not a second
//! pass through the Core.
//!
//! ## What it cannot do
//!
//! The service withdrew its instant-availability endpoint, so there is no
//! supported way to ask, before submitting, whether a torrent is already
//! held. [`Capabilities::cached_lookup`] is therefore false, and VoltGet
//! learns that a torrent was cached by watching it become ready at once. An
//! unsupported answer is better than an undocumented request.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::http::{self, HttpRequest, HttpResponse, HttpTransport, Method, RetryPolicy};
use crate::{
    redact, Account, AccountKind, Capabilities, DebridError, DebridProvider, DirectLink, Fut, ProviderId, RemoteFile,
    RemoteFailure, RemotePhase, RemoteTorrent,
};

/// The documented API root.
pub const API_BASE: &str = "https://api.real-debrid.com/rest/1.0";

/// The service publishes 250 requests a minute. Nothing here polls faster
/// than this, per operation, so a job cannot be the reason a limit is hit.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// A body larger than this is not one of these answers. Bounds what a
/// compromised or misdirected endpoint can make VoltGet hold.
const MAX_BODY: usize = 4 * 1024 * 1024;

/// A `.torrent` larger than this is refused before it is uploaded.
const MAX_TORRENT: usize = 32 * 1024 * 1024;

/// A Real-Debrid account, reached through the Core's transport.
///
/// `Debug` shows no token. Neither does anything else: the token is written
/// into one header, by one function, and is never formatted.
pub struct RealDebrid {
    transport: Arc<dyn HttpTransport>,
    token: String,
    base: String,
    policy: RetryPolicy,
}

impl std::fmt::Debug for RealDebrid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealDebrid").field("base", &self.base).field("token", &"<redacted>").finish()
    }
}

impl RealDebrid {
    /// `base` is the API root. Production passes [`API_BASE`]; a test points
    /// it at a local stand-in.
    pub fn new(transport: Arc<dyn HttpTransport>, token: impl Into<String>, base: impl Into<String>) -> Self {
        let base = base.into();
        Self {
            transport,
            token: token.into(),
            base: base.trim_end_matches('/').to_string(),
            policy: RetryPolicy::default(),
        }
    }

    pub fn with_policy(mut self, policy: RetryPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn request(&self, method: Method, path: &str, body: Vec<u8>, content_type: Option<&str>) -> HttpRequest {
        let mut headers = vec![
            // The one place the token is used.
            ("authorization".to_string(), format!("Bearer {}", self.token)),
            ("accept".to_string(), "application/json".to_string()),
        ];
        if let Some(ct) = content_type {
            headers.push(("content-type".to_string(), ct.to_string()));
        }
        HttpRequest { method, url: self.url(path), headers, body, timeout: self.policy.timeout }
    }

    async fn call(&self, request: HttpRequest) -> Result<HttpResponse, DebridError> {
        self.call_with(request, self.policy).await
    }

    async fn call_with(&self, request: HttpRequest, policy: RetryPolicy) -> Result<HttpResponse, DebridError> {
        let response = http::send_with_retries(
            self.transport.as_ref(),
            request,
            policy,
            &http::never_cancelled(),
            &worth_retrying,
        )
        .await?;
        if response.body.len() > MAX_BODY {
            return Err(DebridError::Malformed("the answer was far larger than one of these can be".into()));
        }
        if (200..300).contains(&response.status) {
            return Ok(response);
        }
        Err(map_failure(&response))
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, DebridError> {
        let response = self.call(self.request(Method::Get, path, Vec::new(), None)).await?;
        parse(&response.body)
    }

    async fn post_form(&self, path: &str, fields: &[(&str, &str)]) -> Result<HttpResponse, DebridError> {
        let body = http::form(fields);
        self.call(self.request(Method::Post, path, body, Some("application/x-www-form-urlencoded"))).await
    }

    /// A call that creates something, made once.
    ///
    /// Retrying a submission whose answer was lost can create a second task:
    /// the service may have done the work and only the reply went missing. So
    /// it is not retried here at all; the job asks [`DebridProvider::find_torrent`]
    /// before it submits again, which is safe to repeat.
    async fn call_once(&self, request: HttpRequest) -> Result<HttpResponse, DebridError> {
        self.call_with(request, RetryPolicy { attempts: 1, ..self.policy }).await
    }
}

/// Read an answer, saying which call could not be read rather than passing
/// serde's message — which would quote the body, and the body may be a link.
fn parse<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, DebridError> {
    serde_json::from_slice(body).map_err(|e| DebridError::Malformed(format!("{} at byte {}", e.classify_str(), e.column())))
}

/// serde's classification without its text, which can quote the body.
trait Classify {
    fn classify_str(&self) -> &'static str;
}

impl Classify for serde_json::Error {
    fn classify_str(&self) -> &'static str {
        match self.classify() {
            serde_json::error::Category::Io => "could not be read",
            serde_json::error::Category::Syntax => "was not JSON",
            serde_json::error::Category::Data => "was not the expected shape",
            serde_json::error::Category::Eof => "ended early",
        }
    }
}

/// Whether an answer is the service being busy rather than refusing.
///
/// The service answers 503 for several settled facts — an unsupported
/// hoster, a file that is gone — as well as for being overloaded. Asking
/// three times for a settled fact wastes the user's time and the account's
/// rate limit, so a body that names one of its errors is taken at its word.
fn worth_retrying(response: &HttpResponse) -> bool {
    if !http::busy(response) {
        return false;
    }
    let named = serde_json::from_slice::<ApiError>(&response.body)
        .is_ok_and(|e| !e.error.is_empty() && e.error != "too_many_requests");
    !named
}

/// What the service says when it refuses.
#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_code: Option<i64>,
}

/// Turn a refusal into something the Core can act on.
///
/// The HTTP status decides first, because it is the part of the contract that
/// does not move. The service's own slug then narrows a 503 or a 400 into the
/// difference that matters to a user: "this site is not supported" and "this
/// site is having a bad day" both arrive as a failure otherwise.
fn map_failure(response: &HttpResponse) -> DebridError {
    let slug = serde_json::from_slice::<ApiError>(&response.body).ok();
    let code = slug.as_ref().and_then(|s| s.error_code);
    let name = slug.as_ref().map(|s| s.error.as_str()).unwrap_or("");

    match name {
        "bad_token" | "unauthorized" => return DebridError::Unauthorized,
        "permission_denied" | "account_locked" | "not_premium" | "hoster_not_free" => return DebridError::Forbidden,
        "unsupported_hoster" | "hoster_not_supported" | "unavailable_file" => return DebridError::UnsupportedHost,
        "hoster_unavailable" | "hoster_temporarily_unavailable" | "hoster_limit_reached" | "file_unavailable"
        | "traffic_exhausted" => return DebridError::HostUnavailable,
        "too_many_requests" => {
            return DebridError::RateLimited { retry_after_secs: http::retry_after_of(response).map(|d| d.as_secs()) }
        }
        "too_many_active_downloads" => return DebridError::ActiveLimit,
        _ => {}
    }

    // The service's documented error codes, for a name this code does not
    // know. The number is the stable part of its contract.
    match code {
        Some(8) => return DebridError::Unauthorized,
        // Permission denied, account locked, not activated, hoster not for
        // free accounts.
        Some(9 | 14 | 15 | 20) => return DebridError::Forbidden,
        Some(16) => return DebridError::UnsupportedHost,
        // Hoster in maintenance, at its limit, temporarily unavailable;
        // traffic exhausted; file unavailable; fair-usage limit.
        Some(17 | 18 | 19 | 23 | 24 | 36) => return DebridError::HostUnavailable,
        Some(21) => return DebridError::ActiveLimit,
        Some(5 | 34) => {
            return DebridError::RateLimited { retry_after_secs: http::retry_after_of(response).map(|d| d.as_secs()) }
        }
        Some(25) => return DebridError::Temporary("the provider's service is unavailable".into()),
        Some(30) => return DebridError::RemoteFailed(RemoteFailure::InvalidSource),
        Some(35) => return DebridError::RemoteFailed(RemoteFailure::Refused),
        _ => {}
    }

    match response.status {
        401 => DebridError::Unauthorized,
        403 => DebridError::Forbidden,
        // The service's own "unknown resource": the task id it was asked
        // about does not exist (any more).
        404 => DebridError::RemoteGone,
        429 => DebridError::RateLimited { retry_after_secs: http::retry_after_of(response).map(|d| d.as_secs()) },
        503 => DebridError::HostUnavailable,
        s if (500..600).contains(&s) => DebridError::Temporary(format!("the provider answered {s}")),
        s => {
            let detail = if name.is_empty() {
                format!("it answered {s}")
            } else {
                // The slug is the service's own vocabulary, so it is safe to
                // show; the code helps a support request.
                match code {
                    Some(c) => format!("{} ({c})", redact(name)),
                    None => redact(name),
                }
            };
            DebridError::Remote { message: detail }
        }
    }
}

// ── the service's own shapes, which do not leave this file ─────────────────

#[derive(Deserialize)]
struct UserJson {
    #[serde(default)]
    username: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    expiration: Option<String>,
}

#[derive(Deserialize)]
struct UnrestrictJson {
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    filesize: Option<u64>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    download: Option<String>,
}

#[derive(Deserialize)]
struct AddedJson {
    id: String,
}

/// One row of the account's torrent list.
#[derive(Deserialize)]
struct ListedJson {
    id: String,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct TorrentJson {
    id: String,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    bytes: Option<u64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    progress: Option<f64>,
    #[serde(default)]
    files: Vec<TorrentFileJson>,
    #[serde(default)]
    links: Vec<String>,
}

#[derive(Deserialize)]
struct TorrentFileJson {
    id: i64,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    bytes: Option<u64>,
    #[serde(default)]
    selected: Option<i64>,
}

/// The service's status words, mapped onto VoltGet's.
///
/// An unknown word is treated as remote work in progress rather than a
/// failure: a service that adds a state should not turn every download using
/// it into an error.
fn phase_of(status: &str) -> RemotePhase {
    match status {
        "magnet_conversion" => RemotePhase::FetchingMetadata,
        "waiting_files_selection" => RemotePhase::AwaitingFileSelection,
        "queued" => RemotePhase::QueuedRemotely,
        "downloading" | "compressing" | "uploading" => RemotePhase::DownloadingRemotely,
        "downloaded" => RemotePhase::Ready,
        "magnet_error" | "error" | "virus" | "dead" => RemotePhase::Failed,
        _ => RemotePhase::DownloadingRemotely,
    }
}

/// Why a failed task failed, in VoltGet's words.
fn failure_of(status: &str) -> Option<RemoteFailure> {
    match status {
        "magnet_error" => Some(RemoteFailure::InvalidSource),
        "dead" => Some(RemoteFailure::NoSources),
        "virus" => Some(RemoteFailure::Malware),
        "error" => Some(RemoteFailure::Other),
        _ => None,
    }
}

/// An ISO-8601 instant as Unix seconds. Only the shapes the service sends.
fn unix_of(iso: &str) -> Option<i64> {
    // `2026-01-02T03:04:05.000Z`, and the same without the fraction.
    let (date, time) = iso.split_once('T')?;
    let mut d = date.split('-');
    let (y, m, day) = (d.next()?.parse::<i64>().ok()?, d.next()?.parse::<i64>().ok()?, d.next()?.parse::<i64>().ok()?);
    let time = time.trim_end_matches('Z');
    let time = time.split('.').next()?;
    let mut t = time.split(':');
    let (hh, mm, ss) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?, t.next().unwrap_or("0").parse::<i64>().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from the civil epoch (Howard Hinnant's algorithm), which needs no
    // date library and no time zone: the service sends UTC.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

/// A path the service reports, as a relative path with `/` separators.
///
/// It sends `/folder/file.ext`. Only the shape is fixed here; whether the
/// path is safe to write is decided by the Core, which refuses the whole
/// torrent rather than trusting an authenticated stranger.
fn relative(path: &str) -> String {
    path.trim_start_matches('/').replace('\\', "/")
}

/// What Real-Debrid can do, known without an account.
pub const CAPABILITIES: Capabilities = Capabilities {
    unrestrict_links: true,
    torrents: true,
    // See the note at the top of this file.
    cached_lookup: false,
    file_selection: true,
    host_list: true,
};

/// [`CAPABILITIES`], for callers without a provider in hand.
pub fn capabilities() -> Capabilities {
    CAPABILITIES
}

impl DebridProvider for RealDebrid {
    fn id(&self) -> ProviderId {
        ProviderId::RealDebrid
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }

    fn account(&self) -> Fut<'_, Account> {
        Box::pin(async move {
            let user: UserJson = self.get_json("/user").await?;
            Ok(Account {
                username: user.username.filter(|u| !u.is_empty()),
                kind: match user.kind.as_deref() {
                    Some("premium") => AccountKind::Premium,
                    Some("free") => AccountKind::Free,
                    _ => AccountKind::Unknown,
                },
                expires_unix: user.expiration.as_deref().and_then(unix_of),
            })
        })
    }

    fn hosts(&self) -> Fut<'_, Vec<String>> {
        Box::pin(async move {
            let domains: Vec<String> = self.get_json("/hosts/domains").await?;
            Ok(domains)
        })
    }

    fn unrestrict<'a>(&'a self, link: &'a str) -> Fut<'a, DirectLink> {
        Box::pin(async move {
            let response = self.post_form("/unrestrict/link", &[("link", link)]).await?;
            let got: UnrestrictJson = parse(&response.body)?;
            let url = got.download.filter(|u| u.starts_with("http")).ok_or_else(|| {
                DebridError::Malformed("the provider accepted the link but returned nothing to download".into())
            })?;
            let file_name = got
                .filename
                .as_deref()
                .map(|n| n.rsplit(['/', '\\']).next().unwrap_or(n).to_string())
                .filter(|n| !n.is_empty() && n != "." && n != "..")
                .unwrap_or_default();
            Ok(DirectLink {
                url,
                file_name,
                size: got.filesize.filter(|s| *s > 0),
                host: got.host.unwrap_or_default(),
            })
        })
    }

    fn add_magnet<'a>(&'a self, magnet: &'a str) -> Fut<'a, String> {
        Box::pin(async move {
            let body = http::form(&[("magnet", magnet)]);
            let request = self.request(Method::Post, "/torrents/addMagnet", body, Some("application/x-www-form-urlencoded"));
            let response = self.call_once(request).await?;
            let added: AddedJson = parse(&response.body)?;
            Ok(added.id)
        })
    }

    fn add_torrent_file<'a>(&'a self, bytes: &'a [u8]) -> Fut<'a, String> {
        Box::pin(async move {
            if bytes.len() > MAX_TORRENT {
                return Err(DebridError::Remote { message: "that file is too large to be a torrent".into() });
            }
            let request =
                self.request(Method::Put, "/torrents/addTorrent", bytes.to_vec(), Some("application/octet-stream"));
            let response = self.call_once(request).await?;
            let added: AddedJson = parse(&response.body)?;
            Ok(added.id)
        })
    }

    fn torrent<'a>(&'a self, id: &'a str) -> Fut<'a, RemoteTorrent> {
        Box::pin(async move {
            let got: TorrentJson = self.get_json(&format!("/torrents/info/{}", urlencoding::encode(id))).await?;
            let status = got.status.unwrap_or_default();
            Ok(RemoteTorrent {
                id: got.id,
                name: got.filename.unwrap_or_default(),
                info_hash: got.hash.unwrap_or_default().to_ascii_lowercase(),
                bytes: got.bytes.unwrap_or(0),
                phase: phase_of(&status),
                progress_permille: got.progress.map(|p| (p * 10.0).clamp(0.0, 1000.0) as u16).unwrap_or(0),
                files: got
                    .files
                    .into_iter()
                    .map(|f| RemoteFile {
                        id: f.id.to_string(),
                        path: relative(f.path.as_deref().unwrap_or_default()),
                        bytes: f.bytes.unwrap_or(0),
                        selected: f.selected.unwrap_or(0) != 0,
                    })
                    .collect(),
                links: got.links,
                failure: failure_of(&status),
                raw_status: status,
            })
        })
    }

    fn select_files<'a>(&'a self, id: &'a str, file_ids: &'a [String]) -> Fut<'a, ()> {
        Box::pin(async move {
            let files = if file_ids.is_empty() { "all".to_string() } else { file_ids.join(",") };
            self.post_form(&format!("/torrents/selectFiles/{}", urlencoding::encode(id)), &[("files", &files)]).await?;
            Ok(())
        })
    }

    fn cached<'a>(&'a self, _info_hashes: &'a [String]) -> Fut<'a, Vec<bool>> {
        // The service withdrew the endpoint this needed. Saying so is better
        // than calling something undocumented or inventing an answer.
        Box::pin(async move { Err(DebridError::Unsupported) })
    }

    fn remove_torrent<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        Box::pin(async move {
            let request =
                self.request(Method::Delete, &format!("/torrents/delete/{}", urlencoding::encode(id)), Vec::new(), None);
            self.call(request).await?;
            Ok(())
        })
    }

    fn find_torrent<'a>(&'a self, info_hash: &'a str) -> Fut<'a, Option<String>> {
        Box::pin(async move {
            // The most recent tasks: a submission that went missing a moment
            // ago is near the top.
            let response = self.call(self.request(Method::Get, "/torrents?limit=100", Vec::new(), None)).await?;
            // An account with no torrents answers with no body at all.
            if response.body.iter().all(|b| b.is_ascii_whitespace()) {
                return Ok(None);
            }
            let listed: Vec<ListedJson> = parse(&response.body)?;
            Ok(listed
                .into_iter()
                .find(|t| {
                    t.hash.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(info_hash))
                        && phase_of(t.status.as_deref().unwrap_or_default()) != RemotePhase::Failed
                })
                .map(|t| t.id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::MockProvider;

    fn provider(mock: &Arc<MockProvider>) -> RealDebrid {
        RealDebrid::new(mock.clone(), "TESTTOKEN0123456789ABCDEF", MockProvider::BASE)
            .with_policy(RetryPolicy { base_delay: Duration::from_millis(1), ..Default::default() })
    }

    #[tokio::test]
    async fn a_submission_is_sent_once_and_found_again_by_its_hash() {
        let mock = MockProvider::new();
        mock.set_duplicates(true);
        let rd = provider(&mock);
        let hash = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(rd.find_torrent(hash).await.unwrap(), None, "an empty account");

        // Accepted, but the answer was lost: not sent a second time.
        mock.lose_next_add_reply();
        assert!(rd.add_magnet(&format!("magnet:?xt=urn:btih:{hash}")).await.is_err());
        assert_eq!(mock.torrents().len(), 1, "a lost answer was retried into a second task");

        let found = rd.find_torrent(hash).await.unwrap().expect("found by its hash");
        assert_eq!(found, mock.torrents()[0].id);
        assert_eq!(rd.find_torrent(&"f".repeat(40)).await.unwrap(), None);
        mock.set_torrent_status(&found, "dead");
        assert_eq!(rd.find_torrent(hash).await.unwrap(), None, "a failed task is not adopted");
    }

    #[tokio::test]
    async fn a_task_the_service_does_not_have_is_gone() {
        let mock = MockProvider::new();
        let rd = provider(&mock);
        assert_eq!(rd.torrent("T404").await.unwrap_err(), DebridError::RemoteGone);
        assert!(DebridError::RemoteGone.retryable(), "submitting again can work");
    }

    #[tokio::test]
    async fn a_valid_token_names_the_account() {
        let mock = MockProvider::new();
        let rd = provider(&mock);
        let account = rd.account().await.unwrap();
        assert_eq!(account.username.as_deref(), Some("tester"));
        assert_eq!(account.kind, AccountKind::Premium);
        assert_eq!(account.expires_unix, Some(1_767_236_645));
    }

    #[tokio::test]
    async fn an_invalid_token_is_told_apart_from_everything_else() {
        let mock = MockProvider::new();
        let rd = RealDebrid::new(mock.clone(), "WRONG", MockProvider::BASE);
        assert_eq!(rd.account().await.unwrap_err(), DebridError::Unauthorized);
    }

    #[tokio::test]
    async fn the_hoster_list_comes_back_as_domains() {
        let mock = MockProvider::new();
        let hosts = provider(&mock).hosts().await.unwrap();
        assert!(hosts.contains(&"hoster.example".to_string()), "{hosts:?}");
    }

    #[tokio::test]
    async fn a_supported_link_is_unrestricted() {
        let mock = MockProvider::new();
        let link = provider(&mock).unrestrict("https://hoster.example/f/abc").await.unwrap();
        assert_eq!(link.file_name, "payload.bin");
        assert_eq!(link.size, Some(4096));
        assert_eq!(link.host, "hoster.example");
        assert!(link.url.starts_with("http"));
    }

    #[tokio::test]
    async fn an_unsupported_link_says_that_and_not_something_vaguer() {
        let mock = MockProvider::new();
        let e = provider(&mock).unrestrict("https://nowhere.example/f/abc").await.unwrap_err();
        assert_eq!(e, DebridError::UnsupportedHost);
        assert!(!e.retryable());
    }

    #[tokio::test]
    async fn a_hoster_having_a_bad_day_is_not_an_unsupported_hoster() {
        let mock = MockProvider::new();
        mock.set_unrestrict_error("hoster_unavailable", 503);
        let e = provider(&mock).unrestrict("https://hoster.example/f/abc").await.unwrap_err();
        assert_eq!(e, DebridError::HostUnavailable);
        assert!(e.retryable(), "a bad day is worth trying again");
    }

    #[tokio::test]
    async fn a_rate_limit_is_honoured_and_then_reported() {
        let mock = MockProvider::new();
        mock.rate_limit_next(9);
        let rd = RealDebrid::new(mock.clone(), "TESTTOKEN0123456789ABCDEF", MockProvider::BASE)
            .with_policy(RetryPolicy { max_retry_after: Duration::from_secs(1), ..Default::default() });
        let e = rd.account().await.unwrap_err();
        assert_eq!(e, DebridError::RateLimited { retry_after_secs: Some(9) });
    }

    #[tokio::test]
    async fn an_answer_that_is_not_json_is_reported_without_quoting_it() {
        let mock = MockProvider::new();
        mock.set_garbage(true);
        let e = provider(&mock).account().await.unwrap_err();
        let DebridError::Malformed(message) = &e else { panic!("{e:?}") };
        assert!(!message.contains("secret"), "{message}");
    }

    #[tokio::test]
    async fn a_magnet_becomes_a_remote_task_that_can_be_followed() {
        let mock = MockProvider::new();
        let rd = provider(&mock);
        let id = rd.add_magnet("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567").await.unwrap();

        let t = rd.torrent(&id).await.unwrap();
        assert_eq!(t.phase, RemotePhase::AwaitingFileSelection);
        assert_eq!(t.files.len(), 2);
        assert_eq!(t.files[0].path, "show/one.bin", "the leading slash is not part of the path");
        assert!(t.links.is_empty(), "nothing is downloadable before files are chosen");

        rd.select_files(&id, &[t.files[0].id.clone()]).await.unwrap();
        let t = rd.torrent(&id).await.unwrap();
        assert_eq!(t.phase, RemotePhase::Ready, "the mock holds this one already");
        assert_eq!(t.links.len(), 1, "one link per chosen file");
    }

    #[tokio::test]
    async fn a_torrent_file_can_be_handed_over_whole() {
        let mock = MockProvider::new();
        let id = provider(&mock).add_torrent_file(b"d4:infod4:name1:aee").await.unwrap();
        assert!(!id.is_empty());
    }

    #[tokio::test]
    async fn a_remote_failure_is_reported_as_one() {
        let mock = MockProvider::new();
        let rd = provider(&mock);
        let id = rd.add_magnet("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567").await.unwrap();
        mock.set_torrent_status(&id, "magnet_error");
        assert_eq!(rd.torrent(&id).await.unwrap().phase, RemotePhase::Failed);
    }

    #[tokio::test]
    async fn cached_lookup_is_refused_rather_than_guessed() {
        let mock = MockProvider::new();
        assert_eq!(provider(&mock).cached(&["abc".into()]).await.unwrap_err(), DebridError::Unsupported);
        assert!(!provider(&mock).capabilities().cached_lookup);
    }

    #[tokio::test]
    async fn the_token_travels_only_in_the_authorization_header() {
        let mock = MockProvider::new();
        let _ = provider(&mock).account().await.unwrap();
        let seen = mock.requests();
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].url.contains("TESTTOKEN"), "never in a URL: {}", seen[0].url);
        assert_eq!(
            seen[0].headers.iter().filter(|(k, v)| k == "authorization" && v.contains("TESTTOKEN")).count(),
            1
        );
    }

    #[test]
    fn every_status_the_service_publishes_maps_to_a_phase_we_have() {
        for (status, phase) in [
            ("magnet_conversion", RemotePhase::FetchingMetadata),
            ("waiting_files_selection", RemotePhase::AwaitingFileSelection),
            ("queued", RemotePhase::QueuedRemotely),
            ("downloading", RemotePhase::DownloadingRemotely),
            ("compressing", RemotePhase::DownloadingRemotely),
            ("uploading", RemotePhase::DownloadingRemotely),
            ("downloaded", RemotePhase::Ready),
            ("magnet_error", RemotePhase::Failed),
            ("error", RemotePhase::Failed),
            ("virus", RemotePhase::Failed),
            ("dead", RemotePhase::Failed),
        ] {
            assert_eq!(phase_of(status), phase, "{status}");
        }
        assert_eq!(
            phase_of("something_new"),
            RemotePhase::DownloadingRemotely,
            "a state we have not seen is work in progress, not a failure"
        );
    }

    #[test]
    fn expiry_dates_are_read_without_a_date_library() {
        assert_eq!(unix_of("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(unix_of("2026-01-01T00:00:00.000Z"), Some(1_767_225_600));
        assert_eq!(unix_of("2026-01-01T03:04:05Z"), Some(1_767_236_645));
        assert_eq!(unix_of("not a date"), None);
        assert_eq!(unix_of("2026-13-01T00:00:00Z"), None);
    }
}
