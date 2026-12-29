// SPDX-License-Identifier: AGPL-3.0-only
//! The seam between a provider and the network, and the rules for using it.
//!
//! This crate opens no sockets. The Core supplies a [`HttpTransport`], so a
//! provider's calls go through VoltGet's own client — its proxy, its TLS, its
//! adapter policy, its timeouts — without this crate importing any of that,
//! and a test supplies a transport that answers from a table.
//!
//! On top of it sits the only network policy a provider needs: how many times
//! to try, how long to wait, and when not to bother. It is bounded in every
//! direction — a fixed number of attempts, a capped delay, a ceiling on what
//! a provider's own `Retry-After` may ask for — because an unbounded retry
//! loop against a paid API is worse than a failure.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::{redact, DebridError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        }
    }
}

/// One request to a provider's API.
///
/// `Debug` omits the headers and the body: between them they hold the token
/// and everything else worth stealing.
#[derive(Clone)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// How long this one call may take, end to end.
    pub timeout: Duration,
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method.as_str())
            .field("url", &redact(&self.url))
            .field("headers", &self.headers.len())
            .field("body", &self.body.len())
            .finish()
    }
}

/// What came back. The body is bounded by the transport.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    /// Header names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// Why a request never produced a response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("timed out")]
    Timeout,
    #[error("{0}")]
    Network(String),
    /// The request was refused before it was sent — a bad URL, a destination
    /// policy, a proxy that could not be used.
    #[error("{0}")]
    Refused(String),
    #[error("cancelled")]
    Cancelled,
}

/// How a provider reaches the network.
pub trait HttpTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>>;
}

/// How hard to try.
///
/// The defaults are deliberately modest. A debrid API is a paid service with
/// a published rate limit; the right response to being told to slow down is
/// to slow down, not to spread the same work over more attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first.
    pub attempts: u32,
    /// Wait before the second attempt. Doubles each time, up to `max_delay`.
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// The longest a provider's own `Retry-After` is honoured. Beyond it the
    /// call fails and says so, rather than holding a job for an hour.
    pub max_retry_after: Duration,
    pub timeout: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            base_delay: Duration::from_millis(600),
            max_delay: Duration::from_secs(8),
            max_retry_after: Duration::from_secs(30),
            timeout: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// How long to wait before attempt number `attempt` (1-based, so the
    /// first retry is 2), given what the provider asked for.
    pub fn delay_before(&self, attempt: u32, retry_after: Option<Duration>) -> Option<Duration> {
        if attempt > self.attempts {
            return None;
        }
        if let Some(asked) = retry_after {
            return (asked <= self.max_retry_after).then_some(asked);
        }
        let doubled = self.base_delay.saturating_mul(1 << (attempt.saturating_sub(2)).min(10));
        Some(doubled.min(self.max_delay))
    }
}

/// `Retry-After`, in the two forms the header allows. Only the seconds form
/// is honoured: an HTTP date from a clock that disagrees with ours is worse
/// than no answer, and providers send seconds.
pub fn retry_after_of(response: &HttpResponse) -> Option<Duration> {
    let value = response.header("retry-after")?.trim();
    value.parse::<u64>().ok().map(Duration::from_secs)
}

/// Run one request with the policy's retries.
///
/// `cancelled` is checked before every attempt and every wait, so a job that
/// is being paused or an app that is shutting down does not have to wait out
/// a backoff.
///
/// `worth_retrying` decides whether an answer that arrived is worth asking
/// for again. It is the provider's, not this module's: a service that says
/// "this site is not supported" with a 503 would otherwise be asked three
/// times for the same refusal, and the user would wait for it.
pub async fn send_with_retries(
    transport: &dyn HttpTransport,
    request: HttpRequest,
    policy: RetryPolicy,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
    worth_retrying: &(dyn Fn(&HttpResponse) -> bool + Send + Sync),
) -> Result<HttpResponse, DebridError> {
    let mut attempt = 1;
    loop {
        if cancelled() {
            return Err(DebridError::Cancelled);
        }
        let outcome = transport.send(request.clone()).await;
        let (error, retry_after) = match outcome {
            Ok(response) if !worth_retrying(&response) => return Ok(response),
            Ok(response) => {
                let after = retry_after_of(&response);
                let e = if response.status == 429 {
                    DebridError::RateLimited { retry_after_secs: after.map(|d| d.as_secs()) }
                } else {
                    DebridError::Temporary(format!("the provider answered {}", response.status))
                };
                (e, after)
            }
            Err(TransportError::Cancelled) => return Err(DebridError::Cancelled),
            Err(TransportError::Timeout) => (DebridError::Temporary("the provider did not answer in time".into()), None),
            Err(TransportError::Network(m)) => (DebridError::Temporary(redact(&m)), None),
            // Refused before it was sent: trying again would be refused too.
            Err(TransportError::Refused(m)) => return Err(DebridError::Temporary(redact(&m))),
        };

        attempt += 1;
        let Some(delay) = policy.delay_before(attempt, retry_after) else {
            return Err(error);
        };
        // A wait the user cannot interrupt is a hang. Sleep in slices.
        let mut left = delay;
        let slice = Duration::from_millis(100);
        while !left.is_zero() {
            if cancelled() {
                return Err(DebridError::Cancelled);
            }
            let step = left.min(slice);
            tokio::time::sleep(step).await;
            left -= step;
        }
    }
}

/// The ordinary rule: a provider that is busy, not one that is refusing.
pub fn busy(response: &HttpResponse) -> bool {
    response.status == 429 || (500..600).contains(&response.status)
}

/// Never retried, so a cancellation flag is not needed.
pub fn never_cancelled() -> impl Fn() -> bool + Send + Sync {
    || false
}

/// Form-encode a body, the way every debrid API takes its parameters.
pub fn form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = String::new();
    for (k, v) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&urlencoding::encode(k));
        out.push('=');
        out.push_str(&urlencoding::encode(v));
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    struct Scripted {
        answers: Vec<Result<HttpResponse, TransportError>>,
        seen: AtomicU32,
    }

    impl Scripted {
        fn new(answers: Vec<Result<HttpResponse, TransportError>>) -> Arc<Self> {
            Arc::new(Self { answers, seen: AtomicU32::new(0) })
        }
    }

    impl HttpTransport for Scripted {
        fn send<'a>(
            &'a self,
            _request: HttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>> {
            let i = self.seen.fetch_add(1, Ordering::SeqCst) as usize;
            let answer = self.answers.get(i).cloned().unwrap_or(Err(TransportError::Network("out of answers".into())));
            Box::pin(async move { answer })
        }
    }

    fn reply(status: u16, headers: &[(&str, &str)]) -> Result<HttpResponse, TransportError> {
        Ok(HttpResponse {
            status,
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: Vec::new(),
        })
    }

    fn request() -> HttpRequest {
        HttpRequest {
            method: Method::Get,
            url: "https://api.example/x".into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout: Duration::from_secs(5),
        }
    }

    fn quick() -> RetryPolicy {
        RetryPolicy { base_delay: Duration::from_millis(1), max_delay: Duration::from_millis(2), ..Default::default() }
    }

    #[tokio::test]
    async fn a_server_error_is_tried_again_and_can_succeed() {
        let t = Scripted::new(vec![reply(503, &[]), reply(200, &[])]);
        let r = send_with_retries(t.as_ref(), request(), quick(), &never_cancelled(), &busy).await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(t.seen.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retrying_stops_after_the_allowed_number_of_attempts() {
        let t = Scripted::new(vec![reply(503, &[]), reply(503, &[]), reply(503, &[]), reply(200, &[])]);
        let e = send_with_retries(t.as_ref(), request(), quick(), &never_cancelled(), &busy).await.unwrap_err();
        assert!(matches!(e, DebridError::Temporary(_)), "{e:?}");
        assert_eq!(t.seen.load(Ordering::SeqCst), 3, "three attempts, not four");
    }

    #[tokio::test]
    async fn a_rate_limit_that_is_over_before_we_give_up_is_waited_out() {
        let t = Scripted::new(vec![reply(429, &[("retry-after", "0")]), reply(200, &[])]);
        let r = send_with_retries(t.as_ref(), request(), quick(), &never_cancelled(), &busy).await.unwrap();
        assert_eq!(r.status, 200);
    }

    #[tokio::test]
    async fn a_rate_limit_asking_for_longer_than_we_will_wait_fails_and_says_so() {
        let policy = RetryPolicy { max_retry_after: Duration::from_secs(5), ..quick() };
        let t = Scripted::new(vec![reply(429, &[("retry-after", "600")]), reply(200, &[])]);
        let e = send_with_retries(t.as_ref(), request(), policy, &never_cancelled(), &busy).await.unwrap_err();
        assert_eq!(e, DebridError::RateLimited { retry_after_secs: Some(600) });
        assert_eq!(t.seen.load(Ordering::SeqCst), 1, "the second attempt was never made");
    }

    #[tokio::test]
    async fn a_wrong_answer_is_not_retried() {
        let t = Scripted::new(vec![reply(401, &[]), reply(200, &[])]);
        let r = send_with_retries(t.as_ref(), request(), quick(), &never_cancelled(), &busy).await.unwrap();
        assert_eq!(r.status, 401, "the caller decides what 401 means");
        assert_eq!(t.seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelling_stops_before_the_next_attempt() {
        let t = Scripted::new(vec![reply(503, &[]), reply(200, &[])]);
        let e = send_with_retries(t.as_ref(), request(), quick(), &|| true, &busy).await.unwrap_err();
        assert_eq!(e, DebridError::Cancelled);
        assert_eq!(t.seen.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn backoff_doubles_and_stops_at_the_ceiling() {
        let p = RetryPolicy {
            attempts: 6,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(400),
            ..Default::default()
        };
        assert_eq!(p.delay_before(2, None), Some(Duration::from_millis(100)));
        assert_eq!(p.delay_before(3, None), Some(Duration::from_millis(200)));
        assert_eq!(p.delay_before(4, None), Some(Duration::from_millis(400)));
        assert_eq!(p.delay_before(5, None), Some(Duration::from_millis(400)));
        assert_eq!(p.delay_before(7, None), None, "past the attempt limit");
    }

    #[test]
    fn a_request_debug_line_carries_no_token() {
        let r = HttpRequest {
            method: Method::Post,
            url: "https://api.example/unrestrict/link".into(),
            headers: vec![("authorization".into(), "Bearer QJ7KMZ2X4YBVN6TR3WLPA5".into())],
            body: b"link=https://host.example/f/abc".to_vec(),
            timeout: Duration::from_secs(1),
        };
        let shown = format!("{r:?}");
        assert!(!shown.contains("QJ7KMZ"), "{shown}");
        assert!(!shown.contains("host.example/f/abc"), "{shown}");
    }

    #[test]
    fn form_encoding_escapes_what_a_link_contains() {
        let body = form(&[("link", "https://a.example/f?x=1&y=2"), ("password", "p w")]);
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "link=https%3A%2F%2Fa.example%2Ff%3Fx%3D1%26y%3D2&password=p%20w"
        );
    }
}
