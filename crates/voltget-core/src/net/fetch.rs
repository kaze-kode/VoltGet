// SPDX-License-Identifier: AGPL-3.0-only
//! Fetch one resource of a stream: a playlist, a manifest, a key, a segment.
//!
//! The segmented engine in `session` is built for one large file. Streams are
//! the opposite shape — hundreds of small resources, each fetched once — so
//! they use this instead. It keeps every rule a download has: requests carry
//! the context's headers (credentials only to their own origin, re-decided on
//! every redirect hop), the destination policy travels with each request so
//! the client refuses local addresses after resolution, an HTTPS → HTTP
//! redirect is refused when the context says so, and the body is capped.
//!
//! Two ways to receive the body:
//!
//! * [`fetch`] buffers it, for what must be held whole: text to parse, a key,
//!   a segment to decrypt. Its cap is a memory bound.
//! * [`fetch_to_file`] streams it to a file, for segments that need no
//!   processing. Its cap is a disk bound, so it can be far larger.
//! * [`fetch_to_file_resumable`] streams it to a file that an interrupted
//!   earlier attempt started, asking only for the rest when the server
//!   still has the same version (the application updater's package).

use std::path::Path;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::{StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use crate::net::quic::ResponseBody;
use tokio::io::AsyncWriteExt;

use crate::limiter::RateLimits;
use crate::net::context::RequestContext;
use crate::net::InterfaceClient;
use crate::probe::http::{check_downgrade, resolve_redirect};
use crate::{Error, Result};

const MAX_REDIRECTS: u32 = 10;

/// What came back.
#[derive(Debug)]
pub struct Fetched {
    pub body: Bytes,
    /// After redirects. Relative references in a playlist resolve against it.
    pub final_url: Uri,
    pub content_type: Option<String>,
}

/// What [`fetch_to_file`] wrote.
#[derive(Debug)]
pub struct Saved {
    pub bytes: u64,
    pub final_url: Uri,
}

/// How much to accept and how long to wait.
#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    /// Largest body accepted. A larger `Content-Length`, or more bytes than
    /// this arriving, fails the fetch without receiving the rest.
    pub max_bytes: u64,
    /// Longest gap between body bytes before the fetch counts as stalled.
    pub idle: Duration,
}

/// What [`fetch_to_file_resumable`] wrote.
#[derive(Debug)]
pub struct Resumed {
    /// The file's full length.
    pub bytes: u64,
    /// Where this attempt continued from; 0 when it wrote the file over.
    pub resumed_from: u64,
    /// The version tag the server sent (see [`Opened::validator`]).
    pub validator: Option<String>,
    pub final_url: Uri,
}

/// An open response, after redirects and status checks.
struct Opened {
    body: ResponseBody,
    /// Keeps the connection from being handed to another request while this
    /// body is read. See `BodyInFlight`.
    _busy: crate::net::client::BodyInFlight,
    final_url: Uri,
    content_type: Option<String>,
    host: String,
    /// The server honoured the range (206), so the body is exactly the range.
    ranged_reply: bool,
    /// What a later request can ask `If-Range` against: a strong `ETag`, or
    /// failing that the `Last-Modified` date. A weak `ETag` may not be used
    /// there (RFC 9110) and is not kept.
    validator: Option<String>,
    /// The `ETag` (weak too: `If-None-Match` takes either) and the
    /// `Last-Modified` date as sent, for a conditional GET next time.
    etag: Option<String>,
    last_modified: Option<String>,
    /// What a conditional GET was answered (`Body` for any other request).
    answer: Answer,
    /// The resource's length, from a `206`'s `Content-Range`.
    total: Option<u64>,
    /// A content coding that makes the body other than the file's bytes.
    encoded: Option<String>,
}

/// How a conditional GET was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Body,
    NotModified,
    Throttled(Option<Duration>),
}

/// What [`fetch_if_changed`] found.
#[derive(Debug)]
pub enum IfChanged {
    /// 304: the same as when its `ETag` / `Last-Modified` were sent.
    NotModified,
    /// 429 or 503: come back later (after `Retry-After`, when it said).
    Throttled(Option<Duration>),
    /// Sent whole, with what to send next time.
    Changed { fetched: Fetched, etag: Option<String>, last_modified: Option<String> },
}

/// `end` of `u64::MAX` asks for everything from `start` (`bytes=start-`).
async fn open(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &Uri,
    range: Option<(u64, u64)>,
    if_range: Option<&str>,
    conditional: Option<(Option<&str>, Option<&str>)>,
    limits: FetchLimits,
) -> Result<Opened> {
    let mut current = url.clone();
    for _ in 0..=MAX_REDIRECTS {
        let mut builder = ctx.request_builder(&current)?;
        if let Some((start, end)) = range {
            let value = if end == u64::MAX { format!("bytes={start}-") } else { format!("bytes={start}-{end}") };
            builder = builder.header(http::header::RANGE, value);
            if let Some(v) = if_range {
                builder = builder.header(http::header::IF_RANGE, v);
            }
        }
        if let Some((etag, since)) = conditional {
            if let Some(e) = etag {
                builder = builder.header(http::header::IF_NONE_MATCH, e);
            }
            if let Some(d) = since {
                builder = builder.header(http::header::IF_MODIFIED_SINCE, d);
            }
        }
        let req = builder
            .body(Full::<Bytes>::default())
            .map_err(|e| Error::Http(e.to_string()))?;
        let sent = client.send(req).await?;
        let (resp, busy) = (sent.response, sent.busy);
        ctx.take_cookies(&current, resp.headers());
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED && ctx.answer_challenge(&current, resp.headers()) {
            // Asked for a login this download has: the same URL once more.
            continue;
        }

        // A conditional GET's answers that are not a body (304 is not a
        // redirect, though it is a 3xx).
        if conditional.is_some() {
            let answer = if status == StatusCode::NOT_MODIFIED {
                Some(Answer::NotModified)
            } else if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
                Some(Answer::Throttled(crate::session::parse_retry_after(resp.headers().get(http::header::RETRY_AFTER), std::time::SystemTime::now())))
            } else {
                None
            };
            if let Some(answer) = answer {
                return Ok(Opened {
                    body: resp.into_body(),
                    _busy: busy,
                    final_url: current.clone(),
                    content_type: None,
                    host: current.host().unwrap_or("").to_string(),
                    ranged_reply: false,
                    validator: None,
                    etag: None,
                    last_modified: None,
                    answer,
                    total: None,
                    encoded: None,
                });
            }
        }

        if status.is_redirection() {
            let location = resp
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::Http(format!("{status} redirect without a Location header")))?;
            let next = resolve_redirect(&current, location)?;
            check_downgrade(ctx.insecure_redirects, &current, &next)?;
            current = next;
            continue;
        }

        let host = current.host().unwrap_or("").to_string();
        let ranged_reply = status == StatusCode::PARTIAL_CONTENT;
        if !(status == StatusCode::OK || ranged_reply) {
            // Host only: the path and query of a stream URL often carry tokens.
            return Err(Error::Status {
                status: status.as_u16(),
                context: host,
            });
        }
        if ranged_reply {
            let Some((start, _)) = range else {
                return Err(Error::Http(format!("{host} sent a partial response to a whole request")));
            };
            let got = resp
                .headers()
                .get(http::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let starts_right = got
                .as_deref()
                .and_then(|v| v.strip_prefix("bytes "))
                .and_then(|v| v.split('-').next())
                .and_then(|v| v.parse::<u64>().ok())
                == Some(start);
            if !starts_right {
                return Err(Error::ContentRangeMismatch {
                    asked: format!("{start}-"),
                    got,
                });
            }
        }
        let content_length = resp
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        // A server ignoring a range sends the whole resource; only the part
        // that is wanted counts against the cap, and that is checked as the
        // bytes arrive.
        if let (Some(len), true) = (content_length, range.is_none() || ranged_reply) {
            if len > limits.max_bytes {
                return Err(too_big(&host, limits.max_bytes));
            }
        }
        let content_type = resp
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or("").trim().to_string())
            .filter(|v| !v.is_empty());
        let header = |name| resp.headers().get(name).and_then(|v: &http::HeaderValue| v.to_str().ok()).map(str::to_string);
        let validator = header(http::header::ETAG)
            .filter(|e| !e.starts_with("W/"))
            .or_else(|| header(http::header::LAST_MODIFIED));
        let (etag, last_modified) = (header(http::header::ETAG), header(http::header::LAST_MODIFIED));
        let total = header(http::header::CONTENT_RANGE).and_then(|v| crate::probe::parse_content_range(&v)).map(|c| c.total);
        let encoded = crate::probe::http::transformed_coding(resp.headers(), &[current.path()]);
        return Ok(Opened {
            body: resp.into_body(),
            _busy: busy,
            final_url: current,
            content_type,
            host,
            ranged_reply,
            validator,
            etag,
            last_modified,
            answer: Answer::Body,
            total,
            encoded,
        });
    }
    Err(Error::TooManyRedirects(MAX_REDIRECTS))
}

/// The part of each arriving chunk that belongs to the wanted range, when a
/// server ignored the range and sent everything from byte 0.
struct Window {
    /// Absolute offset of the next byte to arrive.
    at: u64,
    start: u64,
    /// Inclusive.
    end: u64,
}

impl Window {
    fn take(&mut self, data: &Bytes) -> Option<Bytes> {
        let len = data.len() as u64;
        let from = self.at;
        self.at += len;
        let lo = self.start.max(from);
        let hi = (self.end + 1).min(from + len);
        (lo < hi).then(|| data.slice((lo - from) as usize..(hi - from) as usize))
    }

    fn complete(&self) -> bool {
        self.at > self.end
    }
}

/// GET `url` (optionally a byte range, inclusive) and return the whole body.
pub async fn fetch(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &Uri,
    range: Option<(u64, u64)>,
    limits: FetchLimits,
) -> Result<Fetched> {
    let Opened {
        mut body,
        final_url,
        content_type,
        host,
        ranged_reply,
        // A named binding, not `_`: it must live until the body is read.
        _busy: _connection_busy,
        ..
    } = open(client, ctx, url, range, None, None, limits).await?;
    let mut window = match (range, ranged_reply) {
        (Some((start, end)), false) => Some(Window { at: 0, start, end }),
        _ => None,
    };
    let mut buf = BytesMut::new();
    while let Some(data) = next_data(&mut body, limits.idle).await? {
        let data = match &mut window {
            Some(w) => match w.take(&data) {
                Some(d) => d,
                None if w.complete() => break,
                None => continue,
            },
            None => data,
        };
        if buf.len() as u64 + data.len() as u64 > limits.max_bytes {
            return Err(too_big(&host, limits.max_bytes));
        }
        buf.extend_from_slice(&data);
    }
    if window.is_some_and(|w| !w.complete()) {
        return Err(Error::RangeIgnored);
    }
    Ok(Fetched {
        body: buf.freeze(),
        final_url,
        content_type,
    })
}

/// What [`fetch_prefix`]'s answer said about the resource, before its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixAnswer {
    /// The resource's length, from `Content-Range`.
    pub total: Option<u64>,
    /// `ETag` and `Last-Modified`, as sent.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Bytes `0..len` of `url` as one ranged request, each piece handed to
/// `sink` the moment it arrives (ENG-017: the Add dialog's prefetch, which
/// may be stopped at any point and keeps what came). Only a `206` from
/// byte 0, in the file's own coding, is read: a server that ignores the
/// range is not read past its headers (`RangeIgnored`). `accept` sees the
/// answer's headers before any byte and may refuse them (another version
/// of the file than the one probed): nothing is read then either. Returns
/// the bytes handed over.
pub async fn fetch_prefix(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &Uri,
    len: u64,
    idle: Duration,
    accept: impl FnOnce(&PrefixAnswer) -> bool,
    mut sink: impl FnMut(&[u8]),
) -> Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    let limits = FetchLimits { max_bytes: len, idle };
    let Opened { mut body, host, ranged_reply, etag, last_modified, total, encoded, _busy: _connection_busy, .. } =
        open(client, ctx, url, Some((0, len - 1)), None, None, limits).await?;
    if !ranged_reply {
        return Err(Error::RangeIgnored);
    }
    if let Some(coding) = encoded {
        return Err(Error::EncodedBody(coding));
    }
    if !accept(&PrefixAnswer { total, etag, last_modified }) {
        return Err(Error::ResourceChanged(format!("{host} answered the prefetch for another version of the file")));
    }
    let mut got = 0u64;
    while let Some(data) = next_data(&mut body, idle).await? {
        let take = (len - got).min(data.len() as u64) as usize;
        sink(&data[..take]);
        got += take as u64;
        if got >= len {
            break;
        }
    }
    Ok(got)
}

/// GET `url` whole, as [`fetch`] does, unless it has not changed since an
/// earlier fetch's `ETag` / `Last-Modified` (sent as `If-None-Match` and
/// `If-Modified-Since`): a document looked at on a schedule, such as a feed.
pub async fn fetch_if_changed(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &Uri,
    sent_etag: Option<&str>,
    sent_last_modified: Option<&str>,
    limits: FetchLimits,
) -> Result<IfChanged> {
    let Opened {
        mut body,
        final_url,
        content_type,
        host,
        etag,
        last_modified,
        answer,
        // A named binding, not `_`: it must live until the body is read.
        _busy: _connection_busy,
        ..
    } = open(client, ctx, url, None, None, Some((sent_etag, sent_last_modified)), limits).await?;
    match answer {
        Answer::NotModified => return Ok(IfChanged::NotModified),
        Answer::Throttled(after) => return Ok(IfChanged::Throttled(after)),
        Answer::Body => {}
    }
    let mut buf = BytesMut::new();
    while let Some(data) = next_data(&mut body, limits.idle).await? {
        if buf.len() as u64 + data.len() as u64 > limits.max_bytes {
            return Err(too_big(&host, limits.max_bytes));
        }
        buf.extend_from_slice(&data);
    }
    Ok(IfChanged::Changed { fetched: Fetched { body: buf.freeze(), final_url, content_type }, etag, last_modified })
}

/// GET `url` into the file at `path`, created or truncated, without holding
/// the body in memory. `limiter` paces the bytes when a speed limit applies.
/// A partial file is left for the caller to remove on error.
pub async fn fetch_to_file(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &Uri,
    range: Option<(u64, u64)>,
    limits: FetchLimits,
    path: &Path,
    limiter: &RateLimits,
) -> Result<Saved> {
    fetch_to_file_observed(client, ctx, url, range, limits, path, limiter, &|_| {}).await
}

/// [`fetch_to_file`], telling `observe` the running total after each chunk
/// is written. For a transfer that shows its own progress (the application
/// updater) without being a download.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_to_file_observed(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &Uri,
    range: Option<(u64, u64)>,
    limits: FetchLimits,
    path: &Path,
    limiter: &RateLimits,
    observe: &(dyn Fn(u64) + Send + Sync),
) -> Result<Saved> {
    let Opened {
        mut body,
        final_url,
        host,
        ranged_reply,
        _busy: _connection_busy,
        ..
    } = open(client, ctx, url, range, None, None, limits).await?;
    let mut window = match (range, ranged_reply) {
        (Some((start, end)), false) => Some(Window { at: 0, start, end }),
        _ => None,
    };
    let mut file = tokio::fs::File::create(path).await?;
    let mut written = 0u64;
    let streamed: Result<()> = async {
        while let Some(data) = next_data(&mut body, limits.idle).await? {
            let data = match &mut window {
                Some(w) => match w.take(&data) {
                    Some(d) => d,
                    None if w.complete() => break,
                    None => continue,
                },
                None => data,
            };
            if written + data.len() as u64 > limits.max_bytes {
                return Err(too_big(&host, limits.max_bytes));
            }
            limiter.acquire(data.len() as u64).await;
            file.write_all(&data).await?;
            written += data.len() as u64;
            observe(written);
        }
        if window.is_some_and(|w| !w.complete()) {
            return Err(Error::RangeIgnored);
        }
        Ok(())
    }
    .await;
    // See `written_before_it_returns`.
    written_before_it_returns(&mut file, streamed).await?;
    file.sync_all().await?;
    Ok(Saved {
        bytes: written,
        final_url,
    })
}

/// GET `url` into the file at `path`, continuing an interrupted attempt.
///
/// With `resume` (`offset` bytes already in the file, and the version tag
/// they were sent under), the rest is asked for with `Range: bytes=offset-`
/// and `If-Range`: a server that still has that version answers `206` and
/// the file continues at `offset`; one that does not (or ignores ranges)
/// answers `200` with everything, and the file is written over from its
/// first byte. A `206` that names a different version is refused
/// ([`Error::ResourceChanged`]) rather than joined to the old bytes.
///
/// `started` is told the server's version tag and where the file continues
/// from, once the server has answered and before any byte is written, so a
/// caller can record them for the next attempt; `observe` gets the file's
/// running length. `limits.max_bytes` caps the whole file. A partial file
/// is left for the caller to keep or remove.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_to_file_resumable(
    client: &InterfaceClient,
    ctx: &RequestContext,
    url: &Uri,
    resume: Option<(u64, &str)>,
    limits: FetchLimits,
    path: &Path,
    limiter: &RateLimits,
    started: &(dyn Fn(Option<&str>, u64) + Send + Sync),
    observe: &(dyn Fn(u64) + Send + Sync),
) -> Result<Resumed> {
    use tokio::io::AsyncSeekExt;
    let (range, if_range, offset) = match resume {
        Some((offset, validator)) if offset > 0 && offset < limits.max_bytes => (Some((offset, u64::MAX)), Some(validator), offset),
        _ => (None, None, 0),
    };
    // A 206's length is what remains of the file.
    let open_limits = FetchLimits { max_bytes: limits.max_bytes.saturating_sub(offset), idle: limits.idle };
    let Opened {
        mut body,
        final_url,
        host,
        ranged_reply,
        validator,
        _busy: _connection_busy,
        ..
    } = open(client, ctx, url, range, if_range, None, open_limits).await?;
    let from = if ranged_reply { offset } else { 0 };
    if from > 0 {
        if let (Some(seen), Some(asked)) = (validator.as_deref(), if_range) {
            if seen != asked {
                return Err(Error::ResourceChanged(format!("{host} sent the rest of another version")));
            }
        }
    }
    started(validator.as_deref(), from);
    let mut file = if from > 0 {
        let mut f = tokio::fs::OpenOptions::new().write(true).open(path).await?;
        f.set_len(from).await?;
        f.seek(std::io::SeekFrom::Start(from)).await?;
        f
    } else {
        tokio::fs::File::create(path).await?
    };
    let mut written = from;
    let streamed: Result<()> = async {
        while let Some(data) = next_data(&mut body, limits.idle).await? {
            if written + data.len() as u64 > limits.max_bytes {
                return Err(too_big(&host, limits.max_bytes));
            }
            limiter.acquire(data.len() as u64).await;
            file.write_all(&data).await?;
            written += data.len() as u64;
            observe(written);
        }
        Ok(())
    }
    .await;
    written_before_it_returns(&mut file, streamed).await?;
    file.sync_all().await?;
    Ok(Resumed { bytes: written, resumed_from: from, validator, final_url })
}

async fn next_data(body: &mut ResponseBody, idle: Duration) -> Result<Option<Bytes>> {
    loop {
        let frame = match tokio::time::timeout(idle, body.frame()).await {
            Err(_) => return Err(Error::Stalled(idle)),
            Ok(None) => return Ok(None),
            Ok(Some(f)) => f.map_err(|e| Error::Http(e.to_string()))?,
        };
        if let Ok(data) = frame.into_data() {
            if !data.is_empty() {
                return Ok(Some(data));
            }
        }
    }
}

/// Whatever ended the body, the bytes handed to the file are in it before
/// the caller hears of it. A `tokio::fs::File` finishes a write on a thread of
/// its own: dropped on an error with one under way, the file went on growing
/// after the error had been returned, and whoever looked at its length then
/// (the updater, which resumes from it) saw less than would be there. The
/// error of the body comes first; then one of the file.
async fn written_before_it_returns(file: &mut tokio::fs::File, streamed: Result<()>) -> Result<()> {
    let flushed = file.flush().await;
    streamed?;
    Ok(flushed?)
}

fn too_big(host: &str, max: u64) -> Error {
    Error::Http(format!("{host} sent more than the {max} bytes allowed for this resource"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(w: &mut Window, chunks: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for c in chunks {
            if let Some(d) = w.take(&Bytes::copy_from_slice(c)) {
                out.extend_from_slice(&d);
            }
        }
        out
    }

    #[test]
    fn a_window_keeps_exactly_the_wanted_range_across_chunk_boundaries() {
        let mut w = Window { at: 0, start: 3, end: 7 };
        assert_eq!(collect(&mut w, &[b"012", b"3456", b"789"]), b"34567");
        assert!(w.complete());

        let mut w = Window { at: 0, start: 0, end: 0 };
        assert_eq!(collect(&mut w, &[b"abc"]), b"a");

        let mut w = Window { at: 0, start: 5, end: 9 };
        assert_eq!(collect(&mut w, &[b"0123", b"45"]), b"5");
        assert!(!w.complete(), "a short body leaves the range unfinished");
    }
}
