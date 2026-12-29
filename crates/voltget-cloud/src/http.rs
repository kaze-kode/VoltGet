// SPDX-License-Identifier: AGPL-3.0-only
//! The seam between a provider and the network, and the rules for using it.
//!
//! This crate opens no sockets. The Core supplies a [`CloudTransport`] built
//! on its own client (its proxy, TLS, adapter policy and timeouts); a test
//! supplies one that answers from memory (`testing`).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use crate::{redact, CloudError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    /// WebDAV (RFC 4918) and its discovery.
    Options,
    Propfind,
    Mkcol,
    Move,
    /// WebDAV SEARCH (RFC 5323), as Nextcloud offers it.
    Search,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
            Method::Options => "OPTIONS",
            Method::Propfind => "PROPFIND",
            Method::Mkcol => "MKCOL",
            Method::Move => "MOVE",
            Method::Search => "SEARCH",
        }
    }
}

/// One request. At most one chunk of a file is ever in `body`; a larger
/// part of a file is named in `file` and read by the transport as it sends.
///
/// `Debug` omits the headers, the body and everything in the URL after its
/// host: between them they hold tokens, signatures and session URLs.
#[derive(Clone)]
pub struct CloudRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// The body read from a file instead of `body`, which is then empty.
    pub file: Option<FilePart>,
    /// The network path to send on, one of [`CloudTransport::lanes`]; `None`
    /// lets the transport choose.
    pub lane: Option<Lane>,
    /// How long this one call may take, end to end.
    pub timeout: Duration,
    /// The most of the answer's body to read, when it may be larger than
    /// the transport's usual bound (a folder listing). The transport keeps
    /// its own ceiling above this. `None`: the usual bound.
    pub answer_limit: Option<u64>,
    /// Where the transport keeps, live, how many of the body's bytes it has
    /// handed to the connection for this request (set back to 0 once the
    /// answer is in). A speed reading only: what the server accepted is
    /// what its answer says.
    pub sent: Option<Arc<AtomicU64>>,
    /// Set, and the request stops at once, its body too (a cancel that
    /// must not wait for a large upload to end).
    pub abort: Option<Arc<AtomicBool>>,
}

/// Bytes of a file a request sends, read as they go out: memory holds a
/// chunk of them, not all. The transport opens the file for each request, so
/// a request sent again starts again from the file, at the offset its caller
/// names; the transport never decides what was delivered.
///
/// `prefix` and `suffix` go before and after the file's bytes: a multipart
/// form's headers and closing boundary (Box, pCloud), so a form upload of a
/// large file is read as it goes too. Small, and never secret.
#[derive(Clone, PartialEq, Eq)]
pub struct FilePart {
    pub path: std::path::PathBuf,
    pub offset: u64,
    pub len: u64,
    pub prefix: Bytes,
    pub suffix: Bytes,
}

impl FilePart {
    /// Every byte the body sends: the framing and the file's part.
    pub fn body_len(&self) -> u64 {
        self.prefix.len() as u64 + self.len + self.suffix.len() as u64
    }
}

/// One of the network paths a transport can send on. Opaque: a provider
/// spreads requests over lanes and learns nothing about adapters. A failure
/// of a request is its lane's, so a part can be sent again on another lane,
/// and a `Retry-After` kept to for that lane.
pub type Lane = u32;

impl CloudRequest {
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self { method, url: url.into(), headers: Vec::new(), body: Bytes::new(), file: None, lane: None, timeout: Duration::from_secs(60), answer_limit: None, sent: None, abort: None }
    }

    /// Read up to `bytes` of the answer (see [`CloudRequest::answer_limit`]).
    pub fn answer_limit(mut self, bytes: u64) -> Self {
        self.answer_limit = Some(bytes);
        self
    }

    /// Send `len` bytes of the file at `path`, from `offset`, as the body.
    pub fn file_part(mut self, path: impl Into<std::path::PathBuf>, offset: u64, len: u64) -> Self {
        self.body = Bytes::new();
        self.file = Some(FilePart { path: path.into(), offset, len, prefix: Bytes::new(), suffix: Bytes::new() });
        self
    }

    /// The whole file as one field of a `multipart/form-data` body: `fields`
    /// first (as pCloud requires), then the file under `file_name`.
    pub fn multipart_file(self, fields: &[(&str, &str)], file_name: &str, path: impl Into<std::path::PathBuf>, len: u64) -> Self {
        let boundary = format!("voltget-{:016x}{:016x}", rand::random::<u64>(), rand::random::<u64>());
        let mut prefix = String::new();
        for (k, v) in fields {
            prefix.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{v}\r\n", form_quoted(k)));
        }
        prefix.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"; filename*=UTF-8''{}\r\nContent-Type: application/octet-stream\r\n\r\n",
            form_quoted(file_name),
            urlencoding::encode(file_name)
        ));
        let suffix = format!("\r\n--{boundary}--\r\n");
        let mut me = self.header("Content-Type", format!("multipart/form-data; boundary={boundary}"));
        me.body = Bytes::new();
        me.file = Some(FilePart { path: path.into(), offset: 0, len, prefix: Bytes::from(prefix), suffix: Bytes::from(suffix) });
        me
    }

    pub fn lane(mut self, lane: Lane) -> Self {
        self.lane = Some(lane);
        self
    }

    /// Bytes the body will send.
    pub fn body_len(&self) -> u64 {
        self.file.as_ref().map_or(self.body.len() as u64, FilePart::body_len)
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    pub fn bearer(self, token: &str) -> Self {
        self.header("Authorization", format!("Bearer {token}"))
    }

    /// HTTP Basic (RFC 7617), UTF-8.
    pub fn basic(self, user: &str, password: &str) -> Self {
        use base64::Engine as _;
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        self.header("Authorization", format!("Basic {token}"))
    }

    pub fn json(self, value: &serde_json::Value) -> Self {
        let body = Bytes::from(serde_json::to_vec(value).unwrap_or_default());
        self.header("Content-Type", "application/json").body(body)
    }

    pub fn form(self, pairs: &[(&str, &str)]) -> Self {
        let body = pairs.iter().map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v))).collect::<Vec<_>>().join("&");
        self.header("Content-Type", "application/x-www-form-urlencoded").body(Bytes::from(body))
    }

    pub fn body(mut self, body: Bytes) -> Self {
        self.body = body;
        self
    }

    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }
}

impl std::fmt::Debug for CloudRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudRequest")
            .field("method", &self.method.as_str())
            .field("url", &redact(&self.url))
            .field("headers", &self.headers.len())
            .field("body", &self.body_len())
            .field("lane", &self.lane)
            .finish()
    }
}

/// A form field's name or file name inside a quoted `Content-Disposition`
/// parameter: quotes, backslashes and line breaks cannot end it early.
fn form_quoted(s: &str) -> String {
    s.chars().map(|c| if matches!(c, '"' | '\\' | '\r' | '\n') { '_' } else { c }).collect()
}

/// What came back. The body is bounded by the transport.
#[derive(Debug, Clone, Default)]
pub struct CloudResponse {
    pub status: u16,
    /// Header names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
}

impl CloudResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The body as JSON, or a permanent error saying the provider answered
    /// something else.
    pub fn json<T: serde::de::DeserializeOwned>(&self, what: &str) -> Result<T, CloudError> {
        serde_json::from_slice(&self.body).map_err(|_| CloudError::Permanent(format!("the provider's answer to {what} was not understood")))
    }

    /// The body as text, bounded and redacted, for an error message.
    pub fn text(&self) -> String {
        let t = String::from_utf8_lossy(&self.body[..self.body.len().min(512)]).into_owned();
        redact(t.trim())
    }

    /// `Retry-After` in seconds from now: the seconds form, or an HTTP date
    /// (RFC 9110 §10.2.3; a date already past is `0`).
    pub fn retry_after(&self) -> Option<u64> {
        self.retry_after_at(crate::unix_now())
    }

    /// [`Self::retry_after`] as seen at `now` (Unix seconds).
    pub fn retry_after_at(&self, now: u64) -> Option<u64> {
        let v = self.header("retry-after")?.trim();
        v.parse::<u64>().ok().or_else(|| http_date(v).map(|at| at.saturating_sub(now))).map(cap_retry_after)
    }
}

/// The longest wait a service's `Retry-After` is read as (seconds): far past
/// every limit that decides anything, and small enough that adding it to the
/// clock never overflows (`Retry-After: 18446744073709551615` did).
pub const MAX_RETRY_AFTER_SECS: u64 = 366 * 24 * 60 * 60;

/// A wait a service named, at most [`MAX_RETRY_AFTER_SECS`].
pub fn cap_retry_after(secs: u64) -> u64 {
    secs.min(MAX_RETRY_AFTER_SECS)
}

/// An IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`), the form RFC 9110
/// requires senders to use, as Unix seconds.
pub fn http_date(v: &str) -> Option<u64> {
    let mut it = v.split_whitespace();
    let _weekday = it.next()?.strip_suffix(',')?;
    let day: u32 = it.next()?.parse().ok()?;
    let name = it.next()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| *m == name)? as u32 + 1;
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|x| x.parse::<u64>().ok());
    let (h, m, s) = (hms.next()??, hms.next()??, hms.next()??);
    if it.next()? != "GMT" || !(1..=31).contains(&day) || h > 23 || m > 59 || s > 60 || year < 1970 {
        return None;
    }
    // Days from the civil date (H. Hinnant), the inverse of `sigv4::amz_date`.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from(if month > 2 { month - 3 } else { month + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days).ok().map(|d| d * 86_400 + h * 3600 + m * 60 + s)
}

/// Why a request never produced a response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("timed out")]
    Timeout,
    #[error("{0}")]
    Network(String),
    /// Refused before it was sent: a bad URL, a destination policy, a proxy
    /// that could not be used. Trying again would be refused again.
    #[error("{0}")]
    Refused(String),
    #[error("cancelled")]
    Cancelled,
    /// The lane the request named is not one the transport can use now (its
    /// adapter went away): send it on another of [`CloudTransport::lanes`].
    #[error("that network path is not available now")]
    LaneGone,
    /// The server's certificate was refused (expired, for another name, not
    /// from an authority this computer trusts). Not passing, and never
    /// worked around.
    #[error("{0}")]
    Untrusted(String),
    /// The answer was larger than the request allowed
    /// ([`CloudRequest::answer_limit`], or the transport's own bound).
    #[error("the answer is larger than VoltGet reads")]
    AnswerTooLarge,
}

impl From<TransportError> for CloudError {
    fn from(e: TransportError) -> Self {
        match e {
            TransportError::Timeout => CloudError::Temporary("the provider did not answer in time".into()),
            TransportError::Network(m) => CloudError::Temporary(redact(&m)),
            TransportError::Refused(m) => CloudError::Permanent(redact(&m)),
            TransportError::Cancelled => CloudError::Cancelled,
            TransportError::LaneGone => CloudError::Temporary("that network path is not available now".into()),
            TransportError::Untrusted(m) => CloudError::Untrusted(redact(&m)),
            TransportError::AnswerTooLarge => CloudError::Permanent("the provider's answer was larger than VoltGet reads".into()),
        }
    }
}

/// How a provider reaches the network.
pub trait CloudTransport: Send + Sync {
    fn send<'a>(&'a self, request: CloudRequest) -> Pin<Box<dyn Future<Output = Result<CloudResponse, TransportError>> + Send + 'a>>;

    /// The lanes a request may name now, in a stable order. Empty: one path,
    /// the transport's choice.
    fn lanes<'a>(&'a self) -> Pin<Box<dyn Future<Output = Vec<Lane>> + Send + 'a>> {
        Box::pin(async { Vec::new() })
    }
}

/// The common meaning of a status a provider answered with, where the
/// provider has nothing more specific to say. `None` for a success.
pub fn status_error(what: &str, r: &CloudResponse) -> Option<CloudError> {
    Some(match r.status {
        200..=299 => return None,
        401 => CloudError::AuthRequired,
        404 => CloudError::InvalidDestination(format!("{what}: not found")),
        409 | 412 => CloudError::AlreadyExists,
        413 => CloudError::Permanent(format!("{what}: the provider refused the size")),
        429 => CloudError::RateLimited { retry_after_secs: r.retry_after() },
        // "Unavailable, come back after this": a request to slow down, and
        // the wait it names is kept to, not guessed at.
        503 if r.retry_after().is_some() => CloudError::RateLimited { retry_after_secs: r.retry_after() },
        507 => CloudError::QuotaExceeded,
        500..=599 => CloudError::Temporary(format!("{what}: the provider answered {}", r.status)),
        s => CloudError::Permanent(format!("{what}: the provider answered {s}: {}", r.text())),
    })
}

/// How hard to try one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first.
    pub attempts: u32,
    /// Wait before the second attempt; doubles, up to `max_delay`.
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// The longest a provider's `Retry-After` is waited out. Beyond it the
    /// export stops and is retried later, rather than hold a slot for an hour.
    pub max_retry_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { attempts: 5, base_delay: Duration::from_millis(500), max_delay: Duration::from_secs(16), max_retry_after: Duration::from_secs(120) }
    }
}

impl RetryPolicy {
    /// How long to wait before attempt `attempt` (2 is the first retry)
    /// after `error`; `None` when it is not worth another attempt.
    pub fn delay_before(&self, attempt: u32, error: &CloudError) -> Option<Duration> {
        if attempt > self.attempts || !error.is_transient() {
            return None;
        }
        if let CloudError::RateLimited { retry_after_secs: Some(s) } = error {
            let asked = Duration::from_secs(*s);
            return (asked <= self.max_retry_after).then_some(asked);
        }
        let doubled = self.base_delay.saturating_mul(1 << attempt.saturating_sub(2).min(10));
        Some(doubled.min(self.max_delay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_are_bounded_and_only_for_what_may_pass() {
        let p = RetryPolicy::default();
        assert_eq!(p.delay_before(2, &CloudError::Temporary("x".into())), Some(Duration::from_millis(500)));
        assert_eq!(p.delay_before(3, &CloudError::Temporary("x".into())), Some(Duration::from_secs(1)));
        assert_eq!(p.delay_before(6, &CloudError::Temporary("x".into())), None, "five attempts in all");
        assert_eq!(p.delay_before(2, &CloudError::AuthRequired), None);
        assert_eq!(p.delay_before(2, &CloudError::QuotaExceeded), None);
        assert_eq!(p.delay_before(2, &CloudError::RateLimited { retry_after_secs: Some(7) }), Some(Duration::from_secs(7)));
        assert_eq!(p.delay_before(2, &CloudError::RateLimited { retry_after_secs: Some(3600) }), None, "an hour is not waited out holding a slot");
    }

    #[test]
    fn retry_after_is_read_in_both_forms() {
        let r = |v: &str| CloudResponse { status: 503, headers: [("retry-after".to_string(), v.to_string())].into_iter().collect(), body: Bytes::new() };
        assert_eq!(http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777), "RFC 9110's own example");
        assert_eq!(http_date("Thu, 29 Feb 2024 23:59:59 GMT"), Some(1_709_251_199), "a leap day");
        assert_eq!(http_date("Sunday, 06-Nov-94 08:49:37 GMT"), None, "the obsolete forms are not guessed at");
        assert_eq!(http_date("Sun, 06 Nov 1994 08:49:37 PST"), None);
        assert_eq!(r("120").retry_after_at(0), Some(120));
        assert_eq!(r("Sun, 06 Nov 1994 08:50:07 GMT").retry_after_at(784_111_777), Some(30));
        assert_eq!(r("Sun, 06 Nov 1994 08:49:37 GMT").retry_after_at(784_111_800), Some(0), "already past: go now");
        assert_eq!(r("soon").retry_after_at(0), None);
        assert_eq!(status_error("x", &r("7")), Some(CloudError::RateLimited { retry_after_secs: Some(7) }), "503 with a wait is a request to slow down");
        let plain = CloudResponse { status: 503, ..Default::default() };
        assert!(matches!(status_error("x", &plain), Some(CloudError::Temporary(_))));
    }

    /// A service's absurd `Retry-After` is read as the longest wait, which
    /// the clock can carry: `unix_now() + wait` overflowed with it.
    #[test]
    fn an_absurd_retry_after_is_capped_and_never_overflows_the_clock() {
        let r = |v: &str| CloudResponse { status: 429, headers: [("retry-after".to_string(), v.to_string())].into_iter().collect(), body: Bytes::new() };
        assert_eq!(r("18446744073709551615").retry_after_at(0), Some(MAX_RETRY_AFTER_SECS));
        assert_eq!(r("Fri, 31 Dec 9999 23:59:59 GMT").retry_after_at(1_792_600_000), Some(MAX_RETRY_AFTER_SECS), "a date centuries away");
        assert_eq!(r("86400").retry_after_at(0), Some(86_400), "an ordinary long wait is kept in full");
        assert!(crate::unix_now().checked_add(MAX_RETRY_AFTER_SECS).is_some());
        let tg = crate::telegram::tests_status_for_retry_after(u64::MAX);
        assert_eq!(tg, Some(MAX_RETRY_AFTER_SECS), "Telegram's own retry_after too");
    }

    #[test]
    fn a_request_never_shows_its_secrets() {
        let r = CloudRequest::new(Method::Put, "https://up.example/session?tempauth=SECRET").bearer("SECRET").body(Bytes::from_static(b"SECRET"));
        assert!(!format!("{r:?}").contains("SECRET"));
    }
}
