// SPDX-License-Identifier: AGPL-3.0-only
//! Origin capability probing.
//!
//! Before any segmented download starts we have to answer one question
//! honestly: **will this origin actually serve byte ranges?**
//!
//! `Accept-Ranges: bytes` is not the answer. Plenty of origins support ranges
//! without advertising it, and some advertise it and then ignore `Range`. The
//! only trustworthy test is to ask for a range and inspect what comes back, so
//! that is what this does: a one-byte `Range: bytes=0-0` request, validated
//! against RFC 9110's rules for a `206`.
//!
//! Redirects are followed manually rather than by a client library, because the
//! credential-scoping decision at each hop is ours to make — see
//! [`RequestContext`](crate::net::context::RequestContext).

use http::{StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};

use crate::net::context::{InsecureRedirects, RequestContext};
use crate::net::InterfaceClient;
use crate::probe::content_disposition;
use crate::probe::identity::{parse_content_range, ResourceIdentity, Validator};
use crate::scheduler::ByteRange;
use crate::{Error, Result};

/// Why segmented downloading is or is not available for a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeSupport {
    /// The origin returned a valid `206` for a probe range.
    Supported,
    /// The origin answered `200` and sent the whole body: ranges are ignored.
    IgnoresRange,
    /// The resource has no length, so it cannot be divided.
    UnknownLength,
    /// A protocol that downloads over one connection by design (FTP).
    OneConnection,
}

impl RangeSupport {
    pub fn allows_segmentation(self) -> bool {
        matches!(self, RangeSupport::Supported)
    }

    /// Message suitable for showing the user.
    ///
    /// The UI must never claim links are bonded when they are not, so every
    /// fallback path has a reason string attached to it.
    pub fn user_reason(self) -> &'static str {
        match self {
            RangeSupport::Supported => "Server supports byte ranges",
            RangeSupport::IgnoresRange => {
                "Multi-Link unavailable: server does not support resumable byte-range requests"
            }
            RangeSupport::UnknownLength => {
                "Multi-Link unavailable: server did not report a content length"
            }
            RangeSupport::OneConnection => "FTP downloads use one connection",
        }
    }

    /// Why Volt Boost is unavailable, when it is: the one wording, for the
    /// first word on a download and for every reading after it (102).
    /// [`Self::user_reason`] speaks of Multi-Link, which is another feature.
    pub fn boost_reason(self) -> Option<&'static str> {
        match self {
            RangeSupport::Supported => None,
            RangeSupport::IgnoresRange | RangeSupport::UnknownLength => {
                Some("This server doesn't support segmented downloads.")
            }
            RangeSupport::OneConnection => Some("FTP downloads use one connection."),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub identity: ResourceIdentity,
    pub range_support: RangeSupport,
    /// Every URL visited, in order. Kept for diagnostics.
    pub redirect_chain: Vec<String>,
    /// The name the origin suggested via `Content-Disposition`, decoded but
    /// **not** sanitised for the filesystem.
    ///
    /// Left unsanitised on purpose: the caller owns the destination directory
    /// and the platform rules, and sanitising here would mean doing it twice
    /// with only one of the two passes tested against the real header input.
    /// It is a *suggestion* — the caller is free to prefer a user-chosen name.
    pub suggested_file_name: Option<String>,
    /// The `Last-Modified` the probe saw, kept even when an `ETag` became the
    /// validator: a response from this origin that drops the `ETag` is held
    /// to it instead (see `session::fetch_range`). Not persisted.
    pub last_modified: Option<String>,
    /// The whole file's digest, when the server states one that can be read
    /// (ENG-035, [`super::digest`]): checked on the finished file.
    pub server_digest: Option<super::ServerDigest>,
}

/// Maximum redirect hops before giving up.
pub const MAX_REDIRECTS: u32 = 10;

/// The answer to a probe that asked from a byte to the end of the file
/// ([`probe_from`]), its body not yet read: the first worker's request
/// (perf/v2-speed-recovery, c12). The download's first request is then data,
/// as IDM's is, instead of a byte asked for apart; on an origin that paces
/// requests, a request the burst does not spend on a probe.
pub struct HeldResponse {
    /// The first byte the body carries: what was asked for.
    pub from: u64,
    /// One past the last byte asked for, when the probe asked for a part
    /// (`bytes=from-(to-1)`: a resume's first missing bytes); `None` to the
    /// end of the file.
    pub to: Option<u64>,
    /// The response, its body unread, and the connection it holds.
    pub bound: crate::net::BoundResponse,
    /// When the request went out, and when its head came back.
    pub sent_at: std::time::Instant,
    pub answered_at: std::time::Instant,
}

impl std::fmt::Debug for HeldResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldResponse").field("from", &self.from).field("connection", &self.bound.proof.connection_id).finish()
    }
}

/// Probe `url` over one adapter.
///
/// Uses a `Range: bytes=0-0` GET rather than `HEAD`: some origins answer `HEAD`
/// with headers that differ from what a `GET` would produce, and a one-byte GET
/// costs essentially nothing while testing the exact path a worker will use.
pub async fn probe(
    client: &InterfaceClient,
    url: &str,
    ctx: &RequestContext,
) -> Result<ProbeOutcome> {
    ask(client, url, ctx, None).await.map(|(outcome, _)| outcome)
}

/// [`probe`], asking from byte `from` to the end of the file
/// (`Range: bytes=from-`), the way IDM's first connection asks, or up to
/// `to` (`bytes=from-(to-1)`: the first bytes a resume is missing, so none it
/// has is sent again): the same checks on the answer, and a `206` from
/// `from` comes back with its body unread ([`HeldResponse`]), for the
/// download's first worker to carry on with. No byte is asked for twice and
/// no request is spent on the probe.
///
/// An origin that answers this with anything but a `206` (a `200` with the
/// whole body, which RFC 9110 allows for a range that covers it, or a `416`
/// past the end of a file that shrank) is asked again with the one-byte
/// probe, so it is classified exactly as before; the first answer's body is
/// not read.
pub async fn probe_from(
    client: &InterfaceClient,
    url: &str,
    ctx: &RequestContext,
    from: u64,
    to: Option<u64>,
) -> Result<(ProbeOutcome, Option<HeldResponse>)> {
    ask(client, url, ctx, Some((from, to.filter(|t| *t > from)))).await
}

async fn ask(
    client: &InterfaceClient,
    url: &str,
    ctx: &RequestContext,
    mut from: Option<(u64, Option<u64>)>,
) -> Result<(ProbeOutcome, Option<HeldResponse>)> {
    let mut current: Uri = url
        .parse()
        .map_err(|_| Error::InvalidUrl(url.to_string()))?;
    let mut chain = vec![current.to_string()];

    for hop in 0..=MAX_REDIRECTS {
        // At most one login answer per hop: a second 401 is the answer.
        let mut challenged = false;
        let mut sent_at;
        let bound = loop {
        let mut builder = ctx.request_builder(&current)?;
        // One byte is enough to learn everything we need; from a byte to the
        // end, the same answer brings the file too.
        builder = match from {
            None => builder.header(http::header::RANGE, "bytes=0-0"),
            Some((n, None)) => builder.header(http::header::RANGE, format!("bytes={n}-")),
            Some((n, Some(to))) => builder.header(http::header::RANGE, format!("bytes={n}-{}", to - 1)),
        };

        let req = builder
            .body(Full::default())
            .map_err(|e| Error::Http(e.to_string()))?;

        // An origin that told this address to wait, and the wait is not
        // over (another session was told, and has since ended): nothing is
        // sent before it passes. A short wait is sat out here, as a session
        // sits one out; a longer one is answered with what is left of it,
        // for the retry layer to honour.
        let now = std::time::Instant::now();
        if let Some(until) = crate::net::deadlines::until(client.interface().id, &current, now) {
            if until.saturating_duration_since(now) > crate::net::deadlines::PROBE_SITS_OUT {
                return Err(Error::ThrottledTooLong { status: 429, retry_after: crate::net::deadlines::wait_until(until, now) });
            }
            tokio::time::sleep_until(until.into()).await;
        }

        sent_at = std::time::Instant::now();
        let bound = client.send(req).await?;
        if bound.response.status() == StatusCode::UNAUTHORIZED && !challenged && ctx.answer_challenge(&current, bound.response.headers()) {
            challenged = true;
            drain(bound.response).await;
            continue;
        }
        break bound;
        };
        let answered_at = std::time::Instant::now();
        // A part of the file from `from`: the same checks as the one-byte
        // answer, and its body kept for the download to read.
        if let (Some((n, to)), StatusCode::PARTIAL_CONTENT) = (from, bound.response.status()) {
            let headers = bound.response.headers().clone();
            ctx.take_cookies(&current, &headers);
            let outcome = interpret(&current, StatusCode::PARTIAL_CONTENT, &headers, chain, Some((n, to)))?;
            let held = (outcome.range_support == RangeSupport::Supported).then_some(HeldResponse { from: n, to, bound, sent_at, answered_at });
            return Ok((outcome, held));
        }
        // Anything but a part from `from`, and nothing the one-byte probe
        // would be told apart from (a redirect, a login, a refusal, an
        // error): asked again the way it always was, over the same
        // connection when this answer is short enough to read.
        if from.is_some() && matches!(bound.response.status(), StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE) {
            drain(bound.response).await;
            from = None;
            continue;
        }
        // The answer read to its end, so its connection is the download's.
        let (status, headers) = drain(bound.response).await;
        // What this hop sets is the download's from here on (ENG-039).
        ctx.take_cookies(&current, &headers);

        if status.is_redirection() {
            if hop == MAX_REDIRECTS {
                return Err(Error::TooManyRedirects(MAX_REDIRECTS));
            }
            let location = headers
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    Error::Http(format!("{status} redirect without a Location header"))
                })?;
            let next = resolve_redirect(&current, location)?;
            check_downgrade(ctx.insecure_redirects, &current, &next)?;
            current = next;
            chain.push(current.to_string());
            continue;
        }

        let outcome = interpret(&current, status, &headers, chain, None);
        if let Err(Error::ThrottledTooLong { retry_after, .. }) = &outcome {
            crate::net::deadlines::note(client.interface().id, &current, std::time::Instant::now() + *retry_after);
        }
        return outcome.map(|o| (o, None));
    }
    Err(Error::TooManyRedirects(MAX_REDIRECTS))
}

/// Content codings that change the bytes (RFC 9110 §8.4.1, IANA registry).
/// Any other value is ignored: `binary`, `utf-8` and the like are labels
/// servers send by mistake over plain bytes, and refusing them would refuse
/// files that arrive intact.
const TRANSFORMING_CODINGS: &[&str] = &["gzip", "x-gzip", "deflate", "br", "compress", "x-compress", "zstd", "aes128gcm"];

/// The content coding that makes this response's body something other than
/// the file's own bytes, if there is one (ENG-036).
///
/// Every request says `Accept-Encoding: identity`, so a compressed answer is
/// the server's mistake, and writing it would save the compressed form under
/// the file's name — or, for ranges, splice compressed slices at the file's
/// offsets. The one exception is a coding that names the file's own format:
/// Apache's stock `AddEncoding x-gzip .gz` labels every `.tar.gz` with
/// `Content-Encoding: gzip`, and there the bytes *are* the file (browsers keep
/// them as they are, too). `names` are what the file is called: the suggested
/// name and the URL path.
pub(crate) fn transformed_coding(headers: &http::HeaderMap, names: &[&str]) -> Option<String> {
    let codings: Vec<String> = headers
        .get_all(http::header::CONTENT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty() && c != "identity" && c != "none")
        .collect();
    let mut known = codings.iter().filter(|c| TRANSFORMING_CODINGS.contains(&c.as_str()));
    let first = known.next()?;
    let only = codings.len() == 1;
    if only && is_own_format(first, headers, names) {
        return None;
    }
    Some(first.clone())
}

/// Whether `coding` is the format the file itself is in: a `.tar.gz` sent
/// as `gzip`, a `.zst` as `zstd`.
fn is_own_format(coding: &str, headers: &http::HeaderMap, names: &[&str]) -> bool {
    let (extensions, types): (&[&str], &[&str]) = match coding {
        "gzip" | "x-gzip" => (
            &[".gz", ".tgz", ".svgz"],
            &["application/gzip", "application/x-gzip", "application/x-tgz", "application/x-gtar", "application/x-compressed-tar"],
        ),
        "compress" | "x-compress" => (&[".z", ".taz"], &["application/x-compress"]),
        "br" => (&[".br"], &["application/x-brotli", "application/brotli"]),
        "zstd" => (&[".zst", ".tzst"], &["application/zstd", "application/x-zstd"]),
        _ => return false,
    };
    let content_type = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    types.contains(&content_type.as_str())
        || names.iter().any(|n| {
            let n = n.to_ascii_lowercase();
            extensions.iter().any(|e| n.ends_with(e))
        })
}

/// Refuse an HTTPS → HTTP redirect when the download may not be downgraded.
pub(crate) fn check_downgrade(policy: InsecureRedirects, from: &Uri, to: &Uri) -> Result<()> {
    let downgrade = from.scheme_str() == Some("https") && to.scheme_str() == Some("http");
    if downgrade && policy == InsecureRedirects::Refuse {
        return Err(Error::InsecureRedirect(from.host().unwrap_or("").to_string()));
    }
    Ok(())
}

/// The probe's answer read to its end before it is let go: its status and
/// headers. Read, the connection is kept for the download the dialog's probe
/// may become (preflight, PB-8); dropped unread, it could not be reused and
/// the download opened another one. The one byte of a `bytes=0-0` answer,
/// or a redirect's note, often comes in a packet after the headers (W2, in
/// the real app on a Node origin; the in-process test origin sends both in
/// one packet, which hid it). An origin that sent the whole file instead, or
/// did not say how much, is not read: the connection closes with it, as
/// before.
async fn drain(resp: http::Response<crate::net::quic::ResponseBody>) -> (StatusCode, http::HeaderMap) {
    const MOST: u64 = 16 * 1024;
    let (parts, body) = resp.into_parts();
    let known = parts.headers.get(http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if known.is_some_and(|n| n <= MOST) {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), Limited::new(body, MOST as usize).collect()).await;
    }
    (parts.status, parts.headers)
}

/// What a probe's answer says. `from`: the probe asked from that byte to the
/// end (`bytes=from-`), or up to the end given, not for the first byte alone.
fn interpret(
    final_uri: &Uri,
    status: StatusCode,
    headers: &http::HeaderMap,
    chain: Vec<String>,
    from: Option<(u64, Option<u64>)>,
) -> Result<ProbeOutcome> {
    let asked = || match from {
        None => "bytes=0-0".to_string(),
        Some((n, None)) => format!("bytes={n}-"),
        Some((n, Some(to))) => format!("bytes={n}-{}", to - 1),
    };
    // "Not now, and not before this": the wait goes with the error, so the
    // retry is not sooner than the origin asked.
    if let Some(e) = crate::session::throttled(status, headers) {
        return Err(e);
    }

    let header = |name: http::HeaderName| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };

    let etag = header(http::header::ETAG);
    let last_modified = header(http::header::LAST_MODIFIED);
    let content_type = header(http::header::CONTENT_TYPE)
        .map(|v| v.split(';').next().unwrap_or("").trim().to_string())
        .filter(|s| !s.is_empty());
    let validator = Validator::from_headers(etag.as_deref(), last_modified.as_deref());
    let last_modified = last_modified.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let server_digest = super::digest::stated(status, headers);
    let suggested_file_name =
        content_disposition::suggested_file_name(headers.get(http::header::CONTENT_DISPOSITION));
    // Every request asks for the identity coding; a body compressed anyway
    // is not the file's bytes, and its offsets are not the file's offsets.
    if status.is_success() {
        let names = [suggested_file_name.as_deref().unwrap_or(""), final_uri.path()];
        if let Some(coding) = transformed_coding(headers, &names) {
            return Err(Error::EncodedBody(coding));
        }
    }

    match status {
        // `bytes 0-0/*`: the first byte, of a resource whose complete length
        // the origin does not state (RFC 9110 §14.4). One stream from the
        // first byte to the last, as for a 200 without a length. Asked from
        // a byte to the end, the same answer starts at that byte.
        StatusCode::PARTIAL_CONTENT if header(http::header::CONTENT_RANGE).is_some_and(|v| unstated_length_from(&v, from.map(|(n, _)| n))) => {
            Ok(ProbeOutcome {
                identity: ResourceIdentity {
                    final_url: final_uri.to_string(),
                    size: 0,
                    validator,
                    content_type,
                    range_capable: false,
                },
                range_support: RangeSupport::UnknownLength,
                redirect_chain: chain,
                suggested_file_name,
                last_modified,
                server_digest: server_digest.clone(),
            })
        }
        StatusCode::PARTIAL_CONTENT => {
            // The origin claims a partial response; the total size lives in
            // Content-Range, not Content-Length (which is 1 here).
            let cr = header(http::header::CONTENT_RANGE)
                .and_then(|v| parse_content_range(&v))
                .ok_or_else(|| Error::ContentRangeMismatch {
                    asked: asked(),
                    got: header(http::header::CONTENT_RANGE),
                })?;
            // Exactly the byte asked for; asked for a part, a part that
            // starts there, ends within it (an origin may serve less of it)
            // and carries the length it says, as any range response is held
            // to (`validate_partial_response`).
            match from {
                None if cr.range != ByteRange::new(0, 1) => {
                    return Err(Error::ContentRangeMismatch {
                        asked: asked(),
                        got: Some(format!("{}", cr.range)),
                    });
                }
                None => {}
                Some((n, to)) => {
                    let length = header(http::header::CONTENT_LENGTH).and_then(|v| v.trim().parse::<u64>().ok());
                    let part = ByteRange::new(n, to.unwrap_or(cr.total).max(n));
                    crate::probe::identity::validate_partial_response(part, cr.total, header(http::header::CONTENT_RANGE).as_deref(), length)?;
                }
            }
            if cr.total == 0 {
                return Ok(ProbeOutcome {
                    identity: ResourceIdentity {
                        final_url: final_uri.to_string(),
                        size: 0,
                        validator,
                        content_type,
                        range_capable: false,
                    },
                    range_support: RangeSupport::UnknownLength,
                    redirect_chain: chain,
                    suggested_file_name,
                    last_modified,
                    server_digest: server_digest.clone(),
                });
            }
            Ok(ProbeOutcome {
                identity: ResourceIdentity {
                    final_url: final_uri.to_string(),
                    size: cr.total,
                    validator,
                    content_type,
                    range_capable: true,
                },
                range_support: RangeSupport::Supported,
                redirect_chain: chain,
                suggested_file_name,
                last_modified,
                server_digest: server_digest.clone(),
            })
        }
        StatusCode::OK => {
            // The origin ignored Range. Segmentation is off; a single stream is
            // the only correct answer. Pretending otherwise is how the old
            // engine wrote a playlist into a file named .mp4.
            let size = header(http::header::CONTENT_LENGTH)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let support = if size == 0 {
                RangeSupport::UnknownLength
            } else {
                RangeSupport::IgnoresRange
            };
            Ok(ProbeOutcome {
                identity: ResourceIdentity {
                    final_url: final_uri.to_string(),
                    size,
                    validator,
                    content_type,
                    range_capable: false,
                },
                range_support: support,
                redirect_chain: chain,
                suggested_file_name,
                last_modified,
                server_digest: server_digest.clone(),
            })
        }
        // `bytes */0`: the first byte of an empty resource is not
        // satisfiable, and that is the whole answer — it is empty. The
        // download is one stream, which the origin will answer with nothing.
        StatusCode::RANGE_NOT_SATISFIABLE
            if header(http::header::CONTENT_RANGE).is_some_and(|v| v.trim().eq_ignore_ascii_case("bytes */0")) =>
        {
            Ok(ProbeOutcome {
                identity: ResourceIdentity {
                    final_url: final_uri.to_string(),
                    size: 0,
                    validator,
                    content_type,
                    range_capable: false,
                },
                range_support: RangeSupport::UnknownLength,
                redirect_chain: chain,
                suggested_file_name,
                last_modified,
                server_digest: server_digest.clone(),
            })
        }
        StatusCode::RANGE_NOT_SATISFIABLE => Err(Error::RangeNotSatisfiable),
        s if s.is_client_error() || s.is_server_error() => Err(Error::Status {
            status: s.as_u16(),
            context: format!("probing {final_uri}"),
        }),
        s => Err(Error::Status {
            status: s.as_u16(),
            context: format!("unexpected probe response from {final_uri}"),
        }),
    }
}

/// `bytes 0-0/*`: exactly the probe's byte, with the complete length not
/// stated; asked from byte `n` to the end, a part that starts at `n`. Any
/// other range with `*` is still a mismatch.
fn unstated_length_from(content_range: &str, from: Option<u64>) -> bool {
    let Some(rest) = content_range.trim().strip_prefix("bytes") else { return false };
    let Some((span, total)) = rest.trim_start().split_once('/') else { return false };
    let Some((a, b)) = span.split_once('-') else { return false };
    let starts = match from {
        None => a.trim() == "0" && b.trim() == "0",
        Some(n) => a.trim().parse::<u64>() == Ok(n) && b.trim().parse::<u64>().is_ok(),
    };
    total.trim() == "*" && starts
}

/// The scheme a URI reference names, if it names one.
///
/// RFC 3986: a relative reference cannot contain a colon before its first
/// slash, so a leading `scheme:` is unambiguous. Matching on the syntax rather
/// than on whether `Uri` happens to parse the value is what keeps schemes with
/// no authority (`file:`, `data:`, `mailto:`) from being mistaken for a
/// relative path.
fn scheme_prefix(loc: &str) -> Option<&str> {
    let colon = loc.find(':')?;
    if colon == 0 {
        return None;
    }
    let candidate = &loc[..colon];
    // A slash, question mark or hash before the colon means it was a path all
    // along: `a/b:c` is relative, not a scheme.
    if candidate.contains(['/', '?', '#']) {
        return None;
    }
    let mut chars = candidate.chars();
    if !chars.next()?.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    Some(candidate)
}

/// Resolve a `Location` value against the URI it came from.
///
/// Handles absolute URLs, absolute paths and relative paths, because all three
/// appear in the wild and getting it wrong sends workers to a 404.
pub fn resolve_redirect(base: &Uri, location: &str) -> Result<Uri> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(Error::Http("empty Location header".into()));
    }

    // Absolute URL.
    //
    // A `Location` that names a scheme is answered here and nowhere else. The
    // check used to be `scheme.is_some() && authority.is_some()`, which let
    // `file:///C:/Windows/...` — scheme `file`, *no* authority — fall past it
    // into relative-path resolution below, where it was quietly rewritten to
    // `http://<current-origin>/file:///C:/Windows/...`. That is not a traversal
    // (it stays on the origin we were already talking to) but it turns an
    // attacker's clearly-invalid redirect into a plausible-looking request, and
    // the error the user sees would be a 404 rather than the truth.
    //
    // So: anything with a scheme is judged on its scheme, and only `http` and
    // `https` continue. Nothing else can be downloaded over, and `file:` in
    // particular would turn a download into a local file read.
    if let Some(scheme) = scheme_prefix(loc) {
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(Error::UnsupportedScheme(scheme.to_ascii_lowercase()));
        }
        let uri: Uri = loc
            .parse()
            .map_err(|_| Error::InvalidUrl(loc.to_string()))?;
        let Some(authority) = uri.authority() else {
            return Err(Error::InvalidUrl(loc.to_string()));
        };
        return target(scheme, authority.as_str(), &remove_dot_segments(uri.path()), uri.query(), loc);
    }

    // The rest is RFC 3986 §5.2.2 reference resolution (ENG-037). The
    // fragment never goes on the wire, so it is dropped first.
    let scheme = base.scheme_str().unwrap_or("https");
    let authority = base
        .authority()
        .map(|a| a.as_str().to_string())
        .ok_or_else(|| Error::InvalidUrl(base.to_string()))?;
    let reference = loc.split('#').next().unwrap_or("");
    let (ref_path, ref_query) = match reference.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (reference, None),
    };

    // Network-path reference: //host/path. Its own authority, the base's scheme.
    if let Some(rest) = ref_path.strip_prefix("//") {
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        return target(scheme, host, &remove_dot_segments(path), ref_query, loc);
    }
    let path = if ref_path.is_empty() {
        // `?y` keeps the base's path; `#s` alone is the base itself.
        return target(scheme, &authority, base.path(), ref_query.or(base.query()), loc);
    } else if ref_path.starts_with('/') {
        remove_dot_segments(ref_path)
    } else {
        // Merge (§5.2.3): the base's path up to its last `/`, then this.
        let base_path = base.path();
        let dir = base_path.rfind('/').map_or("/", |i| &base_path[..=i]);
        remove_dot_segments(&format!("{dir}{ref_path}"))
    };
    target(scheme, &authority, &path, ref_query, loc)
}

/// `scheme://authority/path?query` as a [`Uri`]; `loc` names the `Location`
/// it came from in the error.
fn target(scheme: &str, authority: &str, path: &str, query: Option<&str>, loc: &str) -> Result<Uri> {
    let query = query.map(|q| format!("?{q}")).unwrap_or_default();
    format!("{scheme}://{authority}{path}{query}")
        .parse()
        .map_err(|_| Error::InvalidUrl(loc.to_string()))
}

/// RFC 3986 §5.2.4: resolve the `.` and `..` segments of a path. A `..`
/// above the root stays at the root, so no reference climbs out of it.
fn remove_dot_segments(path: &str) -> String {
    let pop = |out: &mut String| match out.rfind('/') {
        Some(i) => out.truncate(i),
        None => out.clear(),
    };
    let mut out = String::with_capacity(path.len());
    let mut input = path;
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("../").or_else(|| input.strip_prefix("./")) {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            input = "/";
        } else if input.starts_with("/../") {
            input = &input[3..];
            pop(&mut out);
        } else if input == "/.." {
            input = "/";
            pop(&mut out);
        } else if input == "." || input == ".." {
            input = "";
        } else {
            // The first segment, with its leading `/`, up to the next `/`.
            let from = usize::from(input.starts_with('/'));
            let end = input[from..].find('/').map_or(input.len(), |i| i + from);
            out.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    #[test]
    fn a_downgrade_redirect_is_refused_only_when_the_policy_says_so() {
        let https = uri("https://files.example/a");
        let http = uri("http://files.example/a");
        let err = check_downgrade(InsecureRedirects::Refuse, &https, &http).unwrap_err();
        assert!(matches!(err, Error::InsecureRedirect(ref h) if h == "files.example"));
        assert!(!err.to_string().contains("/a"), "the error names the host only");
        assert!(check_downgrade(InsecureRedirects::Follow, &https, &http).is_ok());
        assert!(check_downgrade(InsecureRedirects::Refuse, &https, &uri("https://cdn.example/b")).is_ok());
        assert!(check_downgrade(InsecureRedirects::Refuse, &http, &uri("http://cdn.example/b")).is_ok());
        assert!(check_downgrade(InsecureRedirects::Refuse, &http, &https).is_ok());
    }

    #[test]
    fn absolute_redirect_is_taken_as_is() {
        let out = resolve_redirect(&uri("https://a.example/dir/f.bin"), "https://b.example/x").unwrap();
        assert_eq!(out.to_string(), "https://b.example/x");
    }

    #[test]
    fn absolute_path_redirect_keeps_the_host() {
        let out = resolve_redirect(&uri("https://a.example/dir/f.bin"), "/other/g.bin").unwrap();
        assert_eq!(out.to_string(), "https://a.example/other/g.bin");
    }

    #[test]
    fn a_location_naming_an_unsupported_scheme_is_refused() {
        // Not "ignored", not "reinterpreted" — refused. `file:` has no
        // authority, and the previous check (`scheme.is_some() &&
        // authority.is_some()`) let it slip through to relative resolution,
        // where it became a path on the origin we were already talking to.
        let base = uri("https://a.example/dir/f.bin");
        for bad in [
            "file:///C:/Windows/System32/config/SAM",
            "ftp://b.example/x",
            "data:text/html,<script>",
            "mailto:someone@example.com",
            "javascript:alert(1)",
        ] {
            match resolve_redirect(&base, bad) {
                Err(Error::UnsupportedScheme(_)) | Err(Error::InvalidUrl(_)) => {}
                other => panic!("{bad} should be refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_colon_later_in_a_relative_path_is_not_a_scheme() {
        // `a/b:c` is a relative reference: the colon comes after a slash, so
        // RFC 3986 says it cannot be a scheme. Treating it as one would reject
        // paths that are unusual but perfectly legal.
        let base = uri("https://a.example/dir/f.bin");
        let out = resolve_redirect(&base, "next/a:b.bin").unwrap();
        assert_eq!(out.to_string(), "https://a.example/dir/next/a:b.bin");
    }

    #[test]
    fn relative_redirect_resolves_against_the_directory() {
        let out = resolve_redirect(&uri("https://a.example/dir/f.bin"), "g.bin").unwrap();
        assert_eq!(out.to_string(), "https://a.example/dir/g.bin");
    }

    #[test]
    fn relative_redirects_resolve_as_rfc_3986_says() {
        // ENG-037: RFC 3986 §5.4.1 and §5.4.2, against its own base. The
        // fragment is never sent, so `#s` resolves to the base itself.
        let base = uri("http://a/b/c/d;p?q");
        for (reference, expected) in [
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g/"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q"),
            ("g#s", "http://a/b/c/g"),
            ("g?y#s", "http://a/b/c/g?y"),
            (";x", "http://a/b/c/;x"),
            ("g;x", "http://a/b/c/g;x"),
            ("g;x?y#s", "http://a/b/c/g;x?y"),
            (".", "http://a/b/c/"),
            ("./", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../", "http://a/"),
            ("../../g", "http://a/g"),
            // Abnormal examples (§5.4.2).
            ("../../../g", "http://a/g"),
            ("../../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            (".g", "http://a/b/c/.g"),
            ("g..", "http://a/b/c/g.."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g?y/../x", "http://a/b/c/g?y/../x"),
            ("g#s/./x", "http://a/b/c/g"),
            ("g#s/../x", "http://a/b/c/g"),
            // An absolute URL's dot segments are removed too (§5.2.2).
            ("http://b/x/../y", "http://b/y"),
            ("//g/x/./y?z", "http://g/x/y?z"),
        ] {
            let out = resolve_redirect(&base, reference).unwrap_or_else(|e| panic!("{reference}: {e}"));
            assert_eq!(out.to_string(), expected, "reference {reference:?}");
        }
    }

    #[test]
    fn a_query_only_redirect_keeps_the_path_and_the_signed_query_changes() {
        // The shape of a signed-link refresh: same object, new query.
        let out = resolve_redirect(&uri("https://cdn.example/v/f.bin?sig=old"), "?sig=new&exp=9").unwrap();
        assert_eq!(out.to_string(), "https://cdn.example/v/f.bin?sig=new&exp=9");
        let out = resolve_redirect(&uri("https://cdn.example:8443/v/f.bin"), "../w/g.bin?x").unwrap();
        assert_eq!(out.to_string(), "https://cdn.example:8443/w/g.bin?x");
    }

    #[test]
    fn protocol_relative_redirect_inherits_the_scheme() {
        let out = resolve_redirect(&uri("https://a.example/f"), "//cdn.example/g").unwrap();
        assert_eq!(out.to_string(), "https://cdn.example/g");
    }

    #[test]
    fn redirect_preserves_the_port() {
        let out = resolve_redirect(&uri("http://a.example:8080/dir/f"), "/g").unwrap();
        assert_eq!(out.to_string(), "http://a.example:8080/g");
    }

    #[test]
    fn empty_location_is_an_error() {
        assert!(resolve_redirect(&uri("https://a.example/f"), "  ").is_err());
    }

    #[test]
    fn range_support_carries_an_honest_user_message() {
        assert!(RangeSupport::Supported.allows_segmentation());
        assert!(!RangeSupport::IgnoresRange.allows_segmentation());
        assert!(!RangeSupport::UnknownLength.allows_segmentation());
        // The UI string must say why, not just that it failed.
        assert!(RangeSupport::IgnoresRange
            .user_reason()
            .contains("does not support resumable byte-range"));
        assert!(RangeSupport::UnknownLength
            .user_reason()
            .contains("content length"));
        // Volt Boost gives a reason exactly when it is unavailable, and never
        // speaks for Multi-Link.
        for s in [RangeSupport::Supported, RangeSupport::IgnoresRange, RangeSupport::UnknownLength, RangeSupport::OneConnection] {
            assert_eq!(s.boost_reason().is_none(), s.allows_segmentation(), "{s:?}");
            assert!(!s.boost_reason().unwrap_or_default().contains("Multi-Link"), "{s:?}");
        }
    }
}
