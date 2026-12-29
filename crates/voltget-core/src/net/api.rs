// SPDX-License-Identifier: AGPL-3.0-only
//! One request to a JSON API, answer and all.
//!
//! [`fetch`](crate::net::fetch) is for resources: it gives back a body and
//! treats anything that is not a 2xx as a failure. An API is the other shape
//! — the status *is* part of the answer, the request carries a body, and the
//! caller needs the headers — so it gets this instead of a third HTTP stack
//! somewhere further up.
//!
//! Everything a download's request obeys is obeyed here: the context's
//! headers travel only to their own origin, the destination policy is
//! enforced after resolution, an HTTPS → HTTP redirect is refused when the
//! context says so, and the body is capped.

use std::collections::BTreeMap;

use bytes::{Bytes, BytesMut};
use http::{Method, StatusCode, Uri};
use http_body_util::{BodyExt, Full};

use crate::net::context::RequestContext;
use crate::net::fetch::FetchLimits;
use crate::net::InterfaceClient;
use crate::probe::http::{check_downgrade, resolve_redirect};
use crate::{Error, Result};

const MAX_REDIRECTS: u32 = 5;

/// What an API answered.
#[derive(Debug, Clone)]
pub struct ApiResponse {
    pub status: u16,
    /// Header names lower-cased; repeated headers keep the first value.
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
}

/// Make one call and read the whole answer.
///
/// `headers` are added after the context's, so a caller's `authorization`
/// wins over anything the context carries — which is what an API token is.
/// They travel to the requested origin and, across a redirect, only to an
/// origin the context would share credentials with.
pub async fn call(
    client: &InterfaceClient,
    ctx: &RequestContext,
    method: Method,
    url: &Uri,
    headers: &[(String, String)],
    body: Bytes,
    limits: FetchLimits,
) -> Result<ApiResponse> {
    let start = url.clone();
    let mut current = url.clone();
    let mut method = method;
    let mut body = body;

    // At most one sign-in answer per address: a second 401 is the answer.
    let mut challenged = false;
    for _ in 0..=MAX_REDIRECTS {
        let mut builder = ctx.request_builder_for(method.clone(), &current)?;
        // Credentials the caller added are for the origin it named. A
        // redirect elsewhere gets the context's ordinary rules and none of
        // these.
        if same_origin(&start, &current)? {
            for (name, value) in headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
        }
        if !body.is_empty() {
            builder = builder.header(http::header::CONTENT_LENGTH, body.len());
        }
        let request = builder
            .body(Full::new(body.clone()))
            .map_err(|e| Error::Http(e.to_string()))?;

        let sent = client.send(request).await?;
        let (response, _busy) = (sent.response, sent.busy);
        let status = response.status();
        // A login this context has, asked for: the same call again, answered
        // for its own method (ENG-042).
        if status == StatusCode::UNAUTHORIZED && !challenged && ctx.answer_challenge(&current, response.headers()) {
            challenged = true;
            continue;
        }

        if status.is_redirection() {
            let location = response
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::Http(format!("{status} redirect without a Location header")))?;
            let next = resolve_redirect(&current, location)?;
            check_downgrade(ctx.insecure_redirects, &current, &next)?;
            // 303, and the two older statuses everyone treats as 303, turn
            // the call into a GET with nothing to send.
            if matches!(status, StatusCode::SEE_OTHER | StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND) {
                method = Method::GET;
                body = Bytes::new();
            }
            current = next;
            continue;
        }

        let mut headers_out = BTreeMap::new();
        for (name, value) in response.headers() {
            if let Ok(text) = value.to_str() {
                headers_out.entry(name.as_str().to_ascii_lowercase()).or_insert_with(|| text.to_string());
            }
        }
        let mut incoming = response.into_body();
        let mut buffer = BytesMut::new();
        loop {
            let frame = match tokio::time::timeout(limits.idle, incoming.frame()).await {
                Ok(Some(f)) => f.map_err(|e| Error::Http(e.to_string()))?,
                Ok(None) => break,
                Err(_) => return Err(Error::Timeout(limits.idle)),
            };
            if let Some(data) = frame.data_ref() {
                if buffer.len() as u64 + data.len() as u64 > limits.max_bytes {
                    return Err(Error::Http("the answer was larger than expected".into()));
                }
                buffer.extend_from_slice(data);
            }
        }
        return Ok(ApiResponse { status: status.as_u16(), headers: headers_out, body: buffer.freeze() });
    }
    Err(Error::Http("too many redirects".into()))
}

fn same_origin(a: &Uri, b: &Uri) -> Result<bool> {
    let (a, b) = (crate::net::Origin::from_uri(a)?, crate::net::Origin::from_uri(b)?);
    Ok(a == b)
}
