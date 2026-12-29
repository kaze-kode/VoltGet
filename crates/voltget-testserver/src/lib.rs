// SPDX-License-Identifier: AGPL-3.0-only
//! A controllable HTTP origin for testing the VoltGet engine.
//!
//! Real origins misbehave in specific, reproducible ways, and the engine's
//! correctness rules exist to survive exactly those. Asserting against a well-
//! behaved server proves almost nothing, so this origin can be told to:
//!
//! * ignore `Range` and return the whole body with `200`
//! * return a `Content-Range` that does not match what was asked for
//! * change its `ETag` mid-download, as a republished file would
//! * cap range length, as many CDNs do
//! * throttle to a set speed, so link-speed differences can be simulated
//! * drop the connection after N bytes
//! * demand a cookie or `Authorization` header
//! * redirect, including cross-host
//! * answer `416`, `429` with `Retry-After`, or arbitrary status codes
//! * take in `PUT`/`POST` uploads, paced per client link, and record them
//!
//! Everything is settable at runtime so a test can change behaviour *during* a
//! download, which is how the resource-changed and link-failure paths get
//! exercised honestly.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame};
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;

pub mod ftp;
pub mod latency;
pub use latency::LatencyProxy;
pub mod login;
pub mod mmsh;
pub mod pki;
/// Process counters on Linux (the Windows tests call Win32 for the same).
pub mod proc_stats;

/// The byte at `offset` of a `virtual_len` resource.
pub fn virtual_byte(offset: u64) -> u8 {
    (offset.wrapping_mul(31) ^ (offset >> 13) ^ (offset >> 32)) as u8
}
pub mod proxy;

/// The bytes a resume compares before each boundary it goes on from (B-28: the
/// engine's `WITNESS_BYTES`), asked again over bytes it kept.
pub const RESUME_WITNESS: u64 = 16 * 1024;

/// Resume economy under the resume-integrity contract (round 107, B-28).
///
/// A resume may ask again for exactly one thing it kept: the
/// [`RESUME_WITNESS`] bytes before a boundary it resumes from (the end of a
/// kept range, short of `total`), as the start of a request (or as that window
/// alone, at publish), at most once per boundary. A kept range can be shorter
/// than the window (since B-42 a request stopped after its first block keeps
/// that block less its opening): the kept bytes of it are taken out, only of a
/// request that starts where the window does, and what the window holds before
/// them was missing and stays. `spans` are the `(start, end)` the origin sent; `kept` the
/// ranges the resume kept. Returns `spans` with those windows taken out, for
/// a test's own exact assertions about what else was asked, and how many
/// windows were asked; `Err` names a window asked twice, or a span that
/// reaches into one without starting at it.
pub fn without_resume_witnesses(spans: &[(u64, u64)], kept: &[(u64, u64)], total: u64) -> Result<(Vec<(u64, u64)>, usize), String> {
    let mut k: Vec<(u64, u64)> = kept.iter().copied().filter(|(a, b)| b > a).collect();
    k.sort();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (a, b) in k {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    let windows: Vec<(u64, u64)> =
        merged.iter().filter(|(a, b)| *b < total && b - a >= RESUME_WITNESS).map(|(_, b)| (b - RESUME_WITNESS, *b)).collect();
    let short: Vec<(u64, u64)> = merged.iter().copied().filter(|(a, b)| *b < total && b - a < RESUME_WITNESS && *b >= RESUME_WITNESS).collect();
    let mut asked = vec![0usize; windows.len()];
    let mut asked_short = vec![0usize; short.len()];
    let mut out = Vec::new();
    let mut parts = Vec::new();
    for &(s, e) in spans {
        match short.iter().position(|&(a, b)| s == b - RESUME_WITNESS && a < e) {
            Some(i) => {
                let (a, b) = short[i];
                asked_short[i] += 1;
                if asked_short[i] > 1 {
                    return Err(format!("the witness window before {b} was asked {} times", asked_short[i]));
                }
                parts.extend([(s, a), (b.min(e), e)]);
            }
            None => parts.push((s, e)),
        }
    }
    for (s, e) in parts {
        let mut rest = (s, e);
        for (i, &(ws, we)) in windows.iter().enumerate() {
            if rest.0 < we && ws < rest.1 {
                if rest.0 != ws {
                    return Err(format!("the span {s}..{e} reaches into the witness window {ws}..{we} without starting at it"));
                }
                asked[i] += 1;
                if asked[i] > 1 {
                    return Err(format!("the witness window {ws}..{we} was asked {} times", asked[i]));
                }
                rest.0 = we.min(rest.1);
            }
        }
        if rest.1 > rest.0 {
            out.push(rest);
        }
    }
    Ok((out, asked.iter().chain(&asked_short).filter(|n| **n > 0).count()))
}

#[cfg(test)]
mod resume_witness_tests {
    use super::*;

    #[test]
    fn only_a_window_before_a_kept_boundary_once_is_taken_out() {
        let kept = [(0, 100_000), (200_000, 300_000)];
        let w = 100_000 - RESUME_WITNESS;
        let (rest, n) = without_resume_witnesses(&[(w, 200_000), (300_000 - RESUME_WITNESS, 300_000)], &kept, 400_000).unwrap();
        assert_eq!((rest, n), (vec![(100_000, 200_000)], 2));
        assert!(without_resume_witnesses(&[(w, 150_000), (w, 160_000)], &kept, 400_000).is_err(), "twice");
        assert!(without_resume_witnesses(&[(w + 1, 150_000)], &kept, 400_000).is_err(), "not at its start");
        // Kept bytes outside a window stay in what is returned, for the test to refuse.
        let (rest, _) = without_resume_witnesses(&[(10, 20)], &kept, 400_000).unwrap();
        assert_eq!(rest, vec![(10, 20)]);
        // A kept range shorter than the window (B-47): its bytes once, and only
        // of a request that starts at the window. What was missing stays.
        let k = 1024;
        let short = [(35 * k, 48 * k)];
        let (rest, n) = without_resume_witnesses(&[(32 * k, 80 * k)], &short, 400 * k).unwrap();
        assert_eq!((rest, n), (vec![(32 * k, 35 * k), (48 * k, 80 * k)], 1));
        assert!(without_resume_witnesses(&[(32 * k, 80 * k), (32 * k, 48 * k)], &short, 400 * k).is_err(), "twice");
        for elsewhere in [(35 * k, 80 * k), (31 * k, 80 * k), (40 * k, 48 * k)] {
            let (rest, n) = without_resume_witnesses(&[elsewhere], &short, 400 * k).unwrap();
            assert_eq!((rest, n), (vec![elsewhere], 0), "kept bytes asked from elsewhere stay, for the test to refuse");
        }
        // The file's end is no boundary.
        let (rest, n) = without_resume_witnesses(&[(400_000 - RESUME_WITNESS, 400_000)], &[(0, 400_000)], 400_000).unwrap();
        assert_eq!((rest.len(), n), (1, 0));
    }
}
pub use login::{LoginScheme, TestLogin};
pub use proxy::{ProxyStats, TestProxy, TestProxyKind};
pub mod relay;
pub use relay::TcpRelay;
pub mod scratch;
pub mod windows_auth;
pub mod wire;

/// A new self-signed certificate for `localhost`, with its PKCS#8 key.
///
/// Each one has its own subject name. A test process trusts every origin it
/// starts, and certificate path building tries every trusted anchor whose
/// name matches the issuer: with one shared name, a process that had started
/// about a hundred origins hit the verifier's signature-check budget and every
/// later handshake failed. Distinct names keep it at one check, and every
/// origin still has its own key, so one a test did not trust stays untrusted.
pub fn localhost_certificate() -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let err = |e: rcgen::Error| std::io::Error::other(format!("test certificate: {e}"));
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).map_err(err)?;
    let name = format!("voltget test origin {}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, name);
    let key = rcgen::KeyPair::generate().map_err(err)?;
    let cert = params.self_signed(&key).map_err(err)?;
    Ok((cert.der().to_vec(), key.serialize_der()))
}
pub use windows_auth::{WindowsAuth, WindowsScheme};

/// How the origin should behave for the next requests.
#[derive(Clone)]
pub struct Behaviour {
    /// The file the origin serves.
    pub body: Bytes,
    /// `ETag` value, including quotes. `None` sends no ETag.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// When false, `Range` is ignored and the whole body is returned with 200.
    pub support_ranges: bool,
    /// Honour `If-Range` (RFC 9110 13.1.5): a range request whose `If-Range`
    /// does not match the current `ETag` (strongly) or `Last-Modified` date
    /// gets the whole body with 200. Off by default, as the origin has
    /// always behaved, so tests that change the version mid-download still
    /// see the 206 that contradicts it.
    pub honour_if_range: bool,
    /// Answer every range request that carries `If-Range` with the whole body
    /// and 200, whatever its value, and serve ranges only without one. What
    /// Wikimedia's media servers did on 2026-10-12 (`upload.wikimedia.org`:
    /// quoted ETag, unquoted ETag or a date, always 200), and what an origin
    /// behind an edge that cannot compare validators does.
    pub if_range_breaks_ranges: bool,
    /// Serve a resource this long whose bytes are [`virtual_byte`] of their
    /// offset, instead of `body`: files far larger than memory, of which a
    /// test only ever asks for ranges.
    pub virtual_len: Option<u64>,
    /// Demand a login, answering its absence with a Basic or Digest challenge.
    pub require_login: Option<TestLogin>,
    /// Demand Windows integrated authentication (`Negotiate`, `NTLM`),
    /// checked by Windows per connection. See [`windows_auth`].
    pub windows_auth: Option<WindowsAuth>,
    /// Extended Protection for `windows_auth`: the TLS channel's
    /// `tls-server-end-point` data, handed to Windows with every token, so a
    /// handshake bound to another channel is refused as IIS refuses it.
    pub windows_auth_binding: Option<Vec<u8>>,
    /// Refuse any request that carries `Authorization`: a host credentials
    /// must never reach, such as a redirect target on another origin.
    pub forbid_authorization: bool,
    /// When false, a whole-body `200` carries no `Content-Length`: HTTP/1.1
    /// then sends it chunked, and the length is only known at the end.
    pub send_length: bool,
    /// When false, the `Accept-Ranges` header is omitted even though ranges
    /// work — some origins support ranges without advertising them.
    pub advertise_accept_ranges: bool,
    /// Send this literal `Content-Range` instead of the correct one.
    pub content_range_override: Option<String>,
    /// Serve at most this many bytes per ranged request.
    pub max_range_len: Option<u64>,
    /// Throttle the response body to this many bytes/sec.
    pub throttle_bps: Option<u64>,
    /// Per-client-source throttling, so one origin can present different
    /// speeds to different local adapters. This is how a "Wi-Fi is faster than
    /// Ethernet" scenario is simulated without needing two real links.
    pub throttle_by_source: Vec<(std::net::IpAddr, u64)>,
    /// Close the connection abruptly after this many body bytes.
    pub fail_after_bytes: Option<u64>,
    /// `(at, after)`: the first range response (not a probe's) whose range holds file offset `at` leaves out that
    /// one byte, its `Content-Length` still counting it, and is cut `after` body bytes past it: a byte lost
    /// below HTTP, then the connection dropped (round 107: an emulator's forwarded connection torn down at a
    /// reboot). Once per origin.
    pub lose_byte_then_cut: Option<(u64, u64)>,
    /// As `lose_byte_then_cut`, the byte at `at` sent twice instead: every byte after it one place late.
    pub repeat_byte_then_cut: Option<(u64, u64)>,
    /// How many bytes from `at` `lose_byte_then_cut` leaves out (1 unless set): two make a difference no one-byte
    /// shift explains.
    pub lose_count: u64,
    /// `(n, by)`: the n-th range response that starts past the file's first byte (counted from 1, witness and check
    /// requests included) is sent the bytes `by` places further on, its `Content-Range` and length still naming the
    /// range asked: a part of the same version from the wrong offset (B-42). Once per origin; one whose moved bytes
    /// would leave the file is sent as asked and not counted.
    pub misplace_nth: Option<(u32, i64)>,
    /// `by`: as `misplace_nth`, for the first range response past the file's first byte that ends at the file's end
    /// (moved back: `by` < 0).
    pub misplace_last: Option<i64>,
    /// `(n, after)`: every n-th response (by request count) fails after
    /// `after` body bytes, the others are served whole. Over HTTP/2 the body
    /// error resets that one stream (`RST_STREAM`) and the connection's other
    /// streams go on; over HTTP/1.1 the connection closes. (74 HTTP/2
    /// fixture: stream resets.)
    pub reset_every: Option<(u64, u64)>,
    /// Over HTTP/3: the first QUIC connection to send this many body bytes
    /// (over all its streams) is closed there, at once, as a QUIC connection
    /// lost mid-transfer is; once per origin (`Stats::h3_lost_mid_body`).
    pub h3_lose_connection_after_bytes: Option<u64>,
    /// The origin as a whole serves this many body bytes, over all its
    /// responses together, and is then gone: every response still sending is
    /// cut, and every request after answers 404. Unlike `fail_after_bytes`
    /// (per response) or a `force_status` set from outside (which reaches only
    /// new requests), what a client gets before the site goes away does not
    /// depend on how many connections it had open.
    pub gone_after_bytes: Option<u64>,
    /// Require this exact `Cookie` header value.
    pub require_cookie: Option<String>,
    /// Refuse (403) any request whose `Cookie` header contains this text.
    /// Proves a cookie that must not travel somewhere did not.
    pub forbid_cookie_containing: Option<String>,
    /// Require this exact `Authorization` header value.
    pub require_auth: Option<String>,
    /// Require this exact `User-Agent` header value (403 otherwise).
    pub require_user_agent: Option<String>,
    /// Require each of these headers with exactly this value (403 otherwise):
    /// a `Referer` check, an API key header, anything a site gates on.
    pub require_headers: Vec<(String, String)>,
    /// Send `Accept-Ranges: bytes` while ignoring `Range` (answering 200 with
    /// the whole body): an origin that advertises what it does not do.
    pub claim_ranges_anyway: bool,
    /// Force this status for every request.
    pub force_status: Option<u16>,
    /// Value for a `Retry-After` header on 429/503.
    pub retry_after_secs: Option<u64>,
    /// Extra latency before the response starts.
    pub response_delay: Option<Duration>,
    /// Extra latency before the *first* response on each new TCP connection:
    /// the TCP and TLS handshake round trips a real path charges once per
    /// connection and never for a request on a warm one. With
    /// `response_delay` as the request round trip, this is what makes opening
    /// connections cost something that reusing them does not.
    pub connection_setup: Option<Duration>,
    /// TCP slow start, per connection: `(initial bytes/sec, doubling period)`.
    /// A connection's own rate starts at the first figure and doubles every
    /// period (a round trip) until nothing else caps it, and a connection
    /// that sat idle for longer than [`SLOW_START_RESTART`] starts over, as
    /// TCP does after idling (RFC 2861). A warm connection that keeps working
    /// keeps its speed; a fresh one earns it.
    pub slow_start: Option<(u64, Duration)>,
    /// Total bandwidth of the origin, shared by every response it is serving.
    ///
    /// Models an origin (or its uplink) that is the bottleneck: more
    /// connections split the same bytes/sec rather than adding to them.
    pub origin_capacity_bps: Option<u64>,
    /// Vary every paced rate by up to this fraction, drawn afresh each period:
    /// `(0.3, 250 ms)` moves a 1 MB/s response between 0.7 and 1.3 MB/s four
    /// times a second. Each response varies on its own and the shared origin
    /// capacity varies as a whole, the way flows on the Internet do. The draws
    /// are deterministic, so a run can be repeated.
    pub rate_jitter: Option<(f64, Duration)>,
    /// Vary each response's own pace, and only that, by up to this fraction,
    /// drawn afresh each period (c13): `(0.75, 2 s)` can hold one response at
    /// a quarter of its pace for two seconds while the shared capacity stays
    /// as it is. Flows sharing a full line are uneven for seconds at a time;
    /// `rate_jitter` moves every flow and the line together. Deterministic,
    /// on draws of its own.
    pub flow_jitter: Option<(f64, Duration)>,
    /// Bytes each response has sent past what has reached the client (c14):
    /// a CDN's socket buffer and the queue of the line in front of the
    /// client, which a client that stops reading mid-response does not get
    /// back. They are counted as sent (`Stats::body_bytes_sent`,
    /// `ServedSpan::sent_end`) this far ahead of what the body hands the
    /// connection, never past the response's end, and the client still
    /// reads at the paced rate: a response read to its end costs nothing
    /// more, one cut short costs up to this much. On a real line-bound path a
    /// cut threw away 0.4-0.95 MB (audit E4), where the engine priced it at
    /// 57-210 KB.
    pub send_ahead: Option<u64>,
    /// Bandwidth of each client *link*, shared by every response to that
    /// source address.
    ///
    /// This is how two simulated adapters get different capacities. Unlike
    /// `throttle_by_source`, which paces each response on its own and so lets
    /// a link go faster simply by opening more connections, a link capacity is
    /// a real ceiling: eight connections on a 10 MB/s link carry 10 MB/s.
    pub link_capacity_by_source: Vec<(IpAddr, u64)>,
    /// Changes to `link_capacity_by_source` made with [`TestOrigin::set`]
    /// reach responses already in flight, as a real link's would. Off (the
    /// default), each response keeps the capacity it started with.
    pub live_link_capacity: bool,
    /// Answer 429 (with `Retry-After: 1`, or `retry_after_secs`) once this
    /// many responses are already in flight. The shape of a per-client
    /// concurrency limit.
    pub max_concurrent: Option<usize>,
    /// The status `max_concurrent` answers with: 429 (the default) or 503,
    /// the other "too busy" an overloaded origin sends.
    pub busy_status: u16,
    /// With `max_concurrent`: a refusal closes the door for the `Retry-After`
    /// it names, every request inside that wait refused too (not extended by
    /// them); after it, the concurrency limit alone applies again. The shape
    /// of an edge that answers overload with a timed lockout
    /// (`diag_origin.py --cooldown`, the local cooldown10 scenario).
    pub busy_cooldown: bool,
    /// How much longer than the `Retry-After` it names `busy_cooldown`'s
    /// lockout lasts: an edge that counts the wait from its own clock (or
    /// still counts the responses it served before) shuts the door for a
    /// moment past what the client waits. In the c16 trace the first requests
    /// after an honoured 2 s wait were refused 6 ms past the client's end.
    pub busy_cooldown_overrun: Duration,
    /// A request-rate limit the way a CDN edge enforces one: see
    /// [`RateLimitRule`]. Counts requests, not connections or bytes.
    pub rate_limit: Option<RateLimitRule>,
    /// A request-rate limit the way a reverse proxy's leaky bucket enforces
    /// one: see [`LimitReqRule`]. Each request is judged on its own against
    /// the bucket, and the excess of a burst is refused at once while the
    /// responses already granted go on; nothing is blocked for a period.
    pub limit_req: Option<LimitReqRule>,
    /// A second leaky-bucket rule judged with `limit_req`, the way a reverse
    /// proxy applies two request rules to one location (commonly a short
    /// one and a slower, sustained one): a request is served only if every
    /// rule takes it, and only a served request counts in each.
    pub limit_req_sustained: Option<LimitReqRule>,
    /// How much longer a request the `limit_req` rules take waits for its
    /// answer than one they refuse: a refusal costs an origin nothing, a
    /// served request a look at its disk. Of two requests that arrive
    /// together the refusal then reaches the client first, always.
    pub limit_req_served_later: Duration,
    /// A worker-pool origin: at most this many responses are served at
    /// once, and a request beyond them waits — connection open, nothing
    /// sent, not even headers — until a response ends and frees a worker.
    /// Unlike `max_concurrent` nothing is refused: the client only sees
    /// requests that take long to answer. The shape of the busy origin of
    /// Program 06's D1 (a queue in front of a fixed number of workers).
    /// Read when the origin is first asked with it set; later changes to
    /// the number are not applied.
    pub hold_above: Option<usize>,
    /// Origin capacity that *falls* above a concurrency knee:
    /// `capacity / (1 + penalty × (active − knee))`. Models servers whose
    /// per-connection overhead makes more parallelism counter-productive.
    /// Only meaningful with `origin_capacity_bps`.
    pub contention: Option<(usize, f64)>,
    /// Reset every response to these source addresses. Changing it mid-flight
    /// simulates an adapter that stops working during a download.
    pub fail_sources: Vec<IpAddr>,
    /// Requests for the file from these source addresses are answered with
    /// this status and a small HTML page instead: a redirect (3xx, with a
    /// `Location` carrying a token-shaped query) or a refusal. The shape of a
    /// file host whose download links are issued for one address — MediaFire
    /// sends any other address to its landing page. Clearing it mid-flight
    /// lets the network back in.
    pub refuse_sources: Vec<(IpAddr, u16)>,
    /// A `Retry-After` (seconds) on a `refuse_sources` answer of 429 or 503:
    /// an origin telling one address how long to wait.
    pub refuse_retry_after_secs: Option<u64>,
    /// A refusal reaches the responses already open too: once
    /// `refuse_sources` names an address, its open responses are cut where
    /// they stand, as by an origin that turns a network away and drops its
    /// connections. Off (the default), they carry on, as a link issued for
    /// one address does, and only the next request meets the refusal.
    pub refuse_cuts_open: bool,
    /// A file host whose download links are issued per address (see
    /// [`BoundLinks`]): `/file/<key>` is the file's page, `/dl/<token>/<key>/<name>`
    /// its direct links. `None`: no such paths.
    pub bound_links: Option<BoundLinks>,
    /// Responses to these source addresses send this many body bytes and then
    /// go silent with the connection still open: no data, no FIN, no RST.
    /// The shape of a middlebox or overloaded mirror that stops forwarding a
    /// flow without closing it — the failure a request timeout never sees.
    pub stall_sources: Vec<(IpAddr, u64)>,
    /// Requests from these source addresses are never answered: the
    /// connection is accepted and then held silent. The shape of an adapter
    /// whose route to the origin goes nowhere, as seen by a client that
    /// only has a timeout to go on.
    pub hold_sources: Vec<IpAddr>,
    /// `fail_sources` and `hold_sources` reach the responses already open
    /// too: named after they started, an address's open responses are reset
    /// where they stand (`fail_sources`) or go silent (`hold_sources`), as
    /// the flows of a path that died do (81: an address moved by DHCP while
    /// the download ran, its old route gone). Off (the default), only the
    /// next request meets them.
    pub sources_die_open: bool,
    /// Apply `stall_sources` only to this many responses, then serve normally.
    /// `None` stalls every matching response.
    pub stall_limit: Option<u64>,
    /// Responses to these source addresses send this many body bytes, pause
    /// for the given time with the connection open, and then carry on. Once
    /// per response. The shape of jitter, a Wi-Fi roam, or a TCP retransmit.
    pub pause_sources: Vec<(IpAddr, u64, Duration)>,
    /// `(offset, bytes/sec)`: the first response to reach byte `offset`
    /// slows to this rate from that byte on, for the rest of it, while every
    /// other response carries on as before. Once per origin
    /// (`Stats::collapsed_responses`). The shape of one TCP flow on a
    /// high-RTT path collapsing to a few KB/s beside sibling flows at MB/s:
    /// RC2's tail stall, where that flow held the last few hundred KB.
    pub collapse_at: Option<(u64, u64)>,
    /// More collapses, `collapse_at`'s shape: the first response to reach
    /// each offset slows to its rate from there, once per offset, so several
    /// flows can collapse in one download. A response carrying more than one
    /// takes the first. `collapse_at` itself is unchanged (once per origin).
    pub more_collapses: Vec<(u64, u64)>,
    /// Status and `Location` returned for `/redirect-to`.
    ///
    /// Lets one test point a redirect anywhere — another origin, another
    /// scheme — which is how cross-origin credential stripping and scheme
    /// validation get exercised through the real download path.
    pub redirect_to: Option<(u16, String)>,
    /// Extra resources, served whole (200) at exact paths: playlists,
    /// manifests, segments and keys for the streaming tests. Each carries its
    /// own content type.
    pub routes: Vec<Route>,
    /// Literal `Content-Disposition` header value, sent verbatim.
    ///
    /// Verbatim matters: the point of these tests is what the engine does with
    /// a header a *hostile* origin wrote, so the test server must be able to
    /// send malformed and traversal-shaped values without cleaning them up.
    pub content_disposition: Option<String>,
    /// Literal `Content-Encoding` header value on the file's responses (200
    /// and 206), sent verbatim over the *uncompressed* body: the label a
    /// misconfigured origin puts on bytes it was asked to send as they are.
    pub content_encoding: Option<String>,
    /// Send `content_encoding` only from the origin's request number
    /// `n + 1` on (all requests counted): `1` leaves the probe plain and
    /// labels the ranges after it.
    pub content_encoding_after: u64,
    /// Headers sent verbatim on the file's responses (200 and 206): a
    /// digest a server states (ENG-035), or any header a test needs an
    /// origin to send as a hostile one would write it.
    pub extra_headers: Vec<(String, String)>,
    /// Answer the origin's requests numbered in this range (all requests
    /// counted from 1) with this status and an empty body, as `force_status`
    /// does (with `retry_after_secs` on it when set): a burst that meets
    /// exactly those requests, however long each one takes.
    pub status_for_requests: Option<(std::ops::Range<u64>, u16)>,
    /// Bandwidth of each client link *towards* the origin, shared by every
    /// upload from that source address: the sink reads request bodies from
    /// it no faster than this, which the client feels as backpressure.
    /// Separate from `link_capacity_by_source`, as a real link's up and down
    /// directions are.
    pub upload_capacity_by_source: Vec<(IpAddr, u64)>,
    /// Uploads are accepted for this long after the origin started, and then
    /// every one is answered 401 `invalid_token`: an upload session's access
    /// token running out during a long transfer.
    pub upload_token_ttl: Option<Duration>,
    /// The file as each client source address gets it, instead of `body`: an
    /// origin behind a CDN whose edges serve two versions of one file under
    /// one identity, each adapter reaching another edge. Each as long as
    /// `body`; a source not listed gets `body`.
    pub body_by_source: Vec<(IpAddr, Bytes)>,
    /// Requests numbered from `.0` on (every request counted from 1) get `.1`
    /// instead of `body` and of `body_by_source`: the file republished under
    /// the same identity between two requests a test names exactly.
    pub body_from_request: Option<(u64, Bytes)>,
    /// A range request for exactly `bytes=start-end` (`.0`, both inclusive)
    /// is answered `.1` with an empty body (and `retry_after_secs` on it when
    /// set) the first `.2` times it arrives, and served after: an origin busy
    /// exactly while a client asks again for a window it compares.
    pub status_for_exact_ranges: Vec<((u64, u64), u16, u32)>,
    /// Range responses other than a probe's (`bytes=0-0`, or since c12 one
    /// asked to the end of the file, `bytes=N-`) carry neither `ETag` nor
    /// `Last-Modified`: an origin that names its validators on the first
    /// answer only, so nothing holds the later parts of the file to them.
    pub omit_validators_on_ranges: bool,
}

impl Behaviour {
    /// A well-behaved origin serving `body`.
    pub fn serving(body: impl Into<Bytes>) -> Self {
        Self {
            body: body.into(),
            etag: Some("\"v1\"".to_string()),
            last_modified: Some("Wed, 21 Oct 2026 07:28:00 GMT".to_string()),
            support_ranges: true,
            honour_if_range: false,
            if_range_breaks_ranges: false,
            virtual_len: None,
            require_login: None,
            windows_auth: None,
            windows_auth_binding: None,
            forbid_authorization: false,
            send_length: true,
            advertise_accept_ranges: true,
            content_range_override: None,
            max_range_len: None,
            throttle_bps: None,
            throttle_by_source: Vec::new(),
            fail_after_bytes: None,
            lose_byte_then_cut: None,
            repeat_byte_then_cut: None,
            lose_count: 1,
            misplace_nth: None,
            misplace_last: None,
            reset_every: None,
            h3_lose_connection_after_bytes: None,
            gone_after_bytes: None,
            require_cookie: None,
            forbid_cookie_containing: None,
            require_auth: None,
            require_user_agent: None,
            require_headers: Vec::new(),
            claim_ranges_anyway: false,
            force_status: None,
            retry_after_secs: None,
            response_delay: None,
            connection_setup: None,
            slow_start: None,
            content_disposition: None,
            content_encoding: None,
            content_encoding_after: 0,
            extra_headers: Vec::new(),
            status_for_requests: None,
            redirect_to: None,
            routes: Vec::new(),
            origin_capacity_bps: None,
            rate_jitter: None,
            flow_jitter: None,
            send_ahead: None,
            link_capacity_by_source: Vec::new(),
            live_link_capacity: false,
            max_concurrent: None,
            busy_status: 429,
            busy_cooldown: false,
            busy_cooldown_overrun: Duration::ZERO,
            rate_limit: None,
            limit_req: None,
            limit_req_sustained: None,
            limit_req_served_later: Duration::ZERO,
            hold_above: None,
            contention: None,
            fail_sources: Vec::new(),
            refuse_sources: Vec::new(),
            refuse_retry_after_secs: None,
            refuse_cuts_open: false,
            bound_links: None,
            stall_sources: Vec::new(),
            hold_sources: Vec::new(),
            sources_die_open: false,
            stall_limit: None,
            pause_sources: Vec::new(),
            collapse_at: None,
            more_collapses: Vec::new(),
            upload_capacity_by_source: Vec::new(),
            upload_token_ttl: None,
            body_by_source: Vec::new(),
            body_from_request: None,
            status_for_exact_ranges: Vec::new(),
            omit_validators_on_ranges: false,
        }
    }

    /// Deterministic pseudo-random bytes.
    ///
    /// Incompressible and position-dependent, so a misplaced range shows up as
    /// a hash mismatch rather than accidentally matching.
    pub fn pseudo_random(len: usize) -> Bytes {
        let mut v = Vec::with_capacity(len);
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            v.push((state >> 33) as u8);
        }
        Bytes::from(v)
    }
}

/// A CDN edge's request-rate rule (the shape of the rate limit HEXAQA's
/// Cloudflare edge applied in the V2 campaign): a client whose requests for
/// the file exceed `requests` within any `window` is answered `429` with
/// `Retry-After` and refused every request for `block`, counting from the
/// request that went over. Requests answered while blocked are refused and
/// counted against nothing, so asking again early only meets another 429.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitRule {
    pub requests: u32,
    pub window: Duration,
    pub block: Duration,
    /// Count and block each client source address on its own, as an edge
    /// limiting per IP address does; otherwise every client together.
    pub per_source: bool,
}

/// A leaky-bucket request limit, the shape of a reverse proxy's rate rule.
/// Requests drain at `rate_per_sec`; the first request of an idle bucket
/// is free, and each later one adds one to the excess; a request arriving
/// with the excess above `burst` is answered `status` (with `Retry-After`
/// only if `retry_after_secs` is set) and does not count. The responses
/// already granted go on, and nothing is blocked for a period: a request
/// spaced by `1 / rate_per_sec` is always served.
#[derive(Debug, Clone, Copy)]
pub struct LimitReqRule {
    pub rate_per_sec: f64,
    pub burst: u32,
    pub status: u16,
    pub retry_after_secs: Option<u64>,
    /// Count each client source address on its own; otherwise all together.
    pub per_source: bool,
}

/// The bucket behind [`LimitReqRule`] for one client.
#[derive(Debug, Default)]
struct LeakyBucket {
    excess: f64,
    last: Option<Instant>,
}

/// The state behind [`RateLimitRule`] for one client: when each request of
/// the current window arrived, and how long it is blocked.
#[derive(Debug, Default)]
struct RateWindow {
    arrivals: std::collections::VecDeque<Instant>,
    /// When the block began and when it ends.
    blocked: Option<(Instant, Instant)>,
}

/// The key every client shares when a limit is not per source.
const ALL_SOURCES: IpAddr = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);

/// Where a `refuse_sources` redirect sends a refused address: the host's
/// landing page, with a token-shaped query a test can look for in logs.
pub const REFUSED_LOCATION: &str = "/landing?key=SECRET-TOKEN-7f3a";

/// Counters a test can assert on.
#[derive(Debug, Default)]
pub struct Stats {
    pub total_requests: AtomicU64,
    pub ranged_requests: AtomicU64,
    /// Body bytes promised, counted when each response starts.
    pub bytes_served: AtomicU64,
    /// Body bytes handed to connections, counted as they go out: the origin's
    /// side of a throughput timeline.
    pub body_bytes_sent: AtomicU64,
    /// Body bytes taken from `Behaviour::gone_after_bytes`, claimed before
    /// they go out so that concurrent responses never overspend it.
    pub gone_spent: AtomicU64,
    /// Responses whose bodies are still being sent.
    pub active_responses: AtomicUsize,
    /// Most responses in flight at once. Server-side evidence of how many
    /// connections a client really used, independent of its own telemetry.
    pub peak_active_responses: AtomicUsize,
    /// `Behaviour::hold_above`: responses holding a worker now, and the most
    /// at once (never above the pool's size).
    pub active_workers: AtomicUsize,
    pub peak_workers: AtomicUsize,
    pub throttled_responses: AtomicU64,
    /// Of `throttled_responses`, the ones `Behaviour::rate_limit` refused.
    pub rate_limited_responses: AtomicU64,
    /// Requests answered while `Behaviour::rate_limit` was blocking the
    /// client: asked again before its `Retry-After` had passed.
    pub requests_while_blocked: AtomicU64,
    /// How many times `Behaviour::rate_limit` started a block.
    pub rate_blocks: AtomicU64,
    /// `Behaviour::busy_cooldown`: lockouts started, and when the current
    /// one ends.
    pub busy_blocks: AtomicU64,
    busy_until: Mutex<Option<Instant>>,
    /// For each request answered while blocked: how long after the block
    /// began it arrived. A request that crossed the `429` on the wire arrives
    /// within a round trip; one sent after the client had read it arrives
    /// later, and is a client asking again before its `Retry-After`.
    blocked_arrivals: Mutex<Vec<(IpAddr, Duration)>>,
    rate_windows: Mutex<std::collections::BTreeMap<IpAddr, RateWindow>>,
    /// Requests `Behaviour::limit_req` (or `limit_req_sustained`) refused.
    pub limit_req_refused: AtomicU64,
    /// One bucket per rule (0 `limit_req`, 1 `limit_req_sustained`) and client.
    limit_req_buckets: Mutex<std::collections::BTreeMap<(u8, IpAddr), LeakyBucket>>,
    /// Every request the `limit_req` rules judged: when it arrived and
    /// whether it was refused.
    limit_req_log: Mutex<Vec<(Instant, bool)>>,
    /// Responses that were deliberately stalled by `stall_sources`.
    pub stalled_responses: AtomicU64,
    /// Responses slowed by `Behaviour::collapse_at` (at most one) and
    /// `Behaviour::more_collapses` (at most one per offset).
    pub collapsed_responses: AtomicU64,
    /// Which collapses were taken: an offset of `more_collapses`, or
    /// `u64::MAX` for `collapse_at`.
    claimed_collapses: Mutex<std::collections::BTreeSet<u64>>,
    /// Requests answered with `refuse_sources`' status instead of the file.
    pub refused_responses: AtomicU64,
    /// `BoundLinks` pages served, per asking address.
    pages_for: Mutex<std::collections::BTreeMap<std::net::IpAddr, u64>>,
    /// Every distinct client source address that connected, with a request
    /// count. This is server-side evidence of which local adapters were really
    /// used — independent of anything the client claims about itself.
    sources: Mutex<std::collections::BTreeMap<std::net::IpAddr, u64>>,
    /// Requests per route path.
    paths: Mutex<std::collections::BTreeMap<String, u64>>,
    /// Every response body, as the origin actually sent it: to which source
    /// address, which absolute file offsets, and when the first and last of
    /// those bytes left. Server-side evidence of multi-link aggregation that
    /// does not depend on anything the client reports about itself.
    spans: Mutex<Vec<ServedSpan>>,
    /// TCP connections accepted, per client source address. Unlike request
    /// counts this is not inflated by HTTP/2 streams or keep-alive reuse.
    connections: Mutex<std::collections::BTreeMap<IpAddr, u64>>,
    /// Connections on which ALPN agreed HTTP/2.
    pub h2_connections: AtomicU64,
    /// TCP connections accepted and not yet ended (TCP and TLS, any HTTP
    /// version): what a client still holds open.
    pub open_connections: AtomicU64,
    /// QUIC connections that spoke HTTP/3 ([`TestOrigin::start_tls_h3`]).
    pub h3_connections: AtomicU64,
    /// Requests answered over HTTP/3.
    pub h3_requests: AtomicU64,
    /// QUIC connections closed mid-body by
    /// [`Behaviour::h3_lose_connection_after_bytes`] (0 or 1).
    pub h3_lost_mid_body: AtomicU64,
    /// Every response body's life: when it was created and dropped, and how
    /// much of it was sent. See [`ResponseLife`].
    lives: Mutex<Vec<ResponseLife>>,
    /// What `windows_auth` saw.
    pub windows: windows_auth::WindowsAuthStats,
    /// What `require_login` saw.
    pub login: login::LoginStats,
    /// Requests refused by `forbid_authorization` because they carried one.
    pub leaked_authorization: AtomicU64,
    /// The last value of every request header seen, by lower-case name.
    headers: Mutex<std::collections::BTreeMap<String, String>>,
    /// Every upload the sink took in, recorded when its body ended or broke
    /// off. See [`Upload`].
    uploads: Mutex<Vec<Upload>>,
    /// Upload body bytes received per source address, counted as they
    /// arrive, so a transfer still going shows too.
    upload_bytes: Mutex<std::collections::BTreeMap<IpAddr, u64>>,
    /// Every request over TCP, in the order its head was answered. See
    /// [`RequestRecord`].
    requests: Mutex<Vec<RequestRecord>>,
}

/// One request and the head it was answered with: when it arrived (before
/// any configured delay) and when the answer left, which path and query it
/// asked for, the status and any `Retry-After`. Server-side evidence of when
/// a client asked again after being told to wait.
#[derive(Debug, Clone)]
pub struct RequestRecord {
    pub source: IpAddr,
    pub path_and_query: String,
    pub arrived: Instant,
    pub answered: Instant,
    pub status: u16,
    pub retry_after: Option<String>,
    /// The request's `Range` header, as sent: what a client asked each
    /// request for (`bytes=0-0`, `bytes=0-`, `bytes=a-b`).
    pub range: Option<String>,
    /// The TCP connection that carried it ([`ServedSpan::conn`]).
    pub conn: u64,
}

/// One request body the upload sink took in.
///
/// The sink is every `PUT` or `POST` that no [`Route`] claims and that passes
/// the gates every request passes (`force_status`, the credential checks and
/// the rest), so those answer before a byte of the body is read. It answers
/// `201 Created` with the body's SHA-256 as a quoted `ETag`. Over HTTP/3 it
/// answers 501: that side hands the handler no body to read.
#[derive(Debug, Clone)]
pub struct Upload {
    pub method: String,
    pub path: String,
    pub source: IpAddr,
    /// The request's `Content-Length`, if it sent one.
    pub declared_len: Option<u64>,
    /// Body bytes actually received.
    pub received: u64,
    /// SHA-256 of the bytes received, in lower-case hex.
    pub sha256: String,
    /// The body ended as the request framed it. False when the client broke
    /// the request off part-way.
    pub complete: bool,
    /// Sent with `Transfer-Encoding: chunked`.
    pub chunked: bool,
}

/// One response body's life on the server.
///
/// A body lives from the moment the server starts answering until the server
/// drops it. A body the client read to the end is dropped as soon as its last
/// byte is written. A body the client *abandoned* — it closed the connection
/// part-way — is dropped only when the server next fails to write to that
/// socket, which can be well after the client let go. `sent < requested`
/// marks such a body.
#[derive(Debug, Clone, Copy)]
pub struct ResponseLife {
    pub created: Instant,
    /// When the body last handed bytes to the connection.
    pub last_write: Option<Instant>,
    pub dropped: Instant,
    /// Body bytes the response promised.
    pub requested: u64,
    /// Body bytes actually handed to the connection.
    pub sent: u64,
}

impl ResponseLife {
    /// The client stopped reading before the end.
    pub fn abandoned(&self) -> bool {
        self.sent < self.requested
    }
}

/// One response body as it was actually sent. See [`Stats::spans`].
#[derive(Debug, Clone, Copy)]
pub struct ServedSpan {
    pub source: IpAddr,
    /// First file offset sent.
    pub start: u64,
    /// One past the last file offset sent. Equal to `start` when nothing was.
    pub end: u64,
    /// One past the last file offset the origin counts as sent, what was
    /// still on its way to the client included ([`Behaviour::send_ahead`]).
    /// Equal to `end` without it.
    pub sent_end: u64,
    pub first_byte: Option<Instant>,
    pub last_byte: Option<Instant>,
    /// The TCP connection that carried it (unique within a process): spans
    /// sharing it were served over one reused transport.
    pub conn: u64,
    /// When the request for it arrived, before any configured delay.
    pub requested: Option<Instant>,
}

/// Counts a served connection out of [`Stats::open_connections`] when its
/// task ends, however it ends.
struct OpenGuard(Arc<Stats>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.open_connections.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Stats {
    /// See `blocked_arrivals`.
    pub fn blocked_arrivals(&self) -> Vec<Duration> {
        self.blocked_arrivals.lock().unwrap().iter().map(|(_, d)| *d).collect()
    }

    /// `blocked_arrivals`, with the source each request came from.
    pub fn blocked_arrivals_by_source(&self) -> Vec<(IpAddr, Duration)> {
        self.blocked_arrivals.lock().unwrap().clone()
    }

    /// Every request `Behaviour::limit_req` judged, in arrival order: when,
    /// and whether it was refused.
    pub fn limit_req_log(&self) -> Vec<(Instant, bool)> {
        self.limit_req_log.lock().unwrap().clone()
    }

    /// The last value a request carried for `name` (any case), if any did.
    pub fn header_seen(&self, name: &str) -> Option<String> {
        self.headers.lock().unwrap().get(&name.to_ascii_lowercase()).cloned()
    }

    fn record_source(&self, ip: std::net::IpAddr) {
        *self.sources.lock().unwrap().entry(ip).or_insert(0) += 1;
    }

    fn record_path(&self, path: &str) {
        *self.paths.lock().unwrap().entry(path.to_string()).or_insert(0) += 1;
    }

    fn record_page_for(&self, ip: std::net::IpAddr) {
        *self.pages_for.lock().unwrap().entry(ip).or_insert(0) += 1;
    }

    /// `BoundLinks` pages served to one address.
    pub fn pages_for(&self, ip: std::net::IpAddr) -> u64 {
        self.pages_for.lock().unwrap().get(&ip).copied().unwrap_or(0)
    }

    /// Requests seen for one route path.
    pub fn path_hits(&self, path: &str) -> u64 {
        self.paths.lock().unwrap().get(path).copied().unwrap_or(0)
    }

    /// Every request over TCP so far. See [`RequestRecord`].
    pub fn requests(&self) -> Vec<RequestRecord> {
        self.requests.lock().unwrap().clone()
    }

    /// Requests seen per client source address.
    pub fn sources(&self) -> std::collections::BTreeMap<std::net::IpAddr, u64> {
        self.sources.lock().unwrap().clone()
    }

    /// Drop the per-request records kept so far (request heads, served
    /// spans, response lives, uploads); the counters stay. An origin kept for
    /// hours otherwise grows by a record or more per request, and an
    /// endurance test in the same process would count that against the
    /// client it measures.
    pub fn forget_records(&self) {
        self.requests.lock().unwrap().clear();
        self.spans.lock().unwrap().clear();
        self.lives.lock().unwrap().clear();
        self.uploads.lock().unwrap().clear();
    }

    pub fn peak_concurrency(&self) -> usize {
        self.peak_active_responses.load(Ordering::Relaxed)
    }

    /// Most responses served at once by a worker-pool origin
    /// (`Behaviour::hold_above`): the pool's own count.
    pub fn peak_workers(&self) -> usize {
        self.peak_workers.load(Ordering::Relaxed)
    }

    /// How many distinct local addresses reached this origin.
    pub fn distinct_sources(&self) -> usize {
        self.sources.lock().unwrap().len()
    }

    /// TCP connections accepted per source address.
    pub fn connections_by_source(&self) -> std::collections::BTreeMap<IpAddr, u64> {
        self.connections.lock().unwrap().clone()
    }

    /// TCP connections accepted from every source.
    pub fn connections_total(&self) -> u64 {
        self.connections.lock().unwrap().values().sum()
    }

    /// Every response body's life so far. Bodies still alive are not
    /// included.
    pub fn lives(&self) -> Vec<ResponseLife> {
        self.lives.lock().unwrap().clone()
    }

    /// The most response bodies ever *flowing* at once: a body counts from
    /// its creation to its drop, except that one the client abandoned stops
    /// counting at its last write, not when the server finally noticed.
    ///
    /// This is the concurrency a client caused. [`Self::peak_concurrency`]
    /// also counts the moment between a client closing a connection it gave
    /// up on (a range it cancelled or had stolen) and the server's next failed
    /// write — sub-millisecond, but long enough for the client's replacement
    /// request to arrive in it, which read as one connection too many.
    /// Call after the transfers end: bodies still alive are not included.
    pub fn peak_flowing(&self) -> usize {
        let lives = self.lives();
        let mut edges: Vec<(Instant, i32)> = Vec::with_capacity(lives.len() * 2);
        for l in &lives {
            let end = if l.abandoned() { l.last_write.unwrap_or(l.created) } else { l.dropped };
            edges.push((l.created, 1));
            edges.push((end.max(l.created), -1));
        }
        // At the same instant an end comes before a start.
        edges.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let (mut now, mut peak) = (0i32, 0i32);
        for (_, d) in edges {
            now += d;
            peak = peak.max(now);
        }
        peak.max(0) as usize
    }

    /// Every response body sent so far. Bodies still being sent are not
    /// included until they end or are dropped.
    pub fn spans(&self) -> Vec<ServedSpan> {
        self.spans.lock().unwrap().clone()
    }

    /// Every upload taken in so far. One still being received is not
    /// included until it ends.
    pub fn uploads(&self) -> Vec<Upload> {
        self.uploads.lock().unwrap().clone()
    }

    /// Upload body bytes received from each source address, including
    /// uploads still going.
    pub fn upload_bytes_by_source(&self) -> std::collections::BTreeMap<IpAddr, u64> {
        self.upload_bytes.lock().unwrap().clone()
    }

    /// Body bytes actually sent to each source address.
    pub fn bytes_by_source(&self) -> std::collections::BTreeMap<IpAddr, u64> {
        let mut m = std::collections::BTreeMap::new();
        for s in self.spans.lock().unwrap().iter() {
            *m.entry(s.source).or_insert(0) += s.end - s.start;
        }
        m
    }
}

/// Shared bandwidth, refilled continuously.
///
/// Callers reserve bytes and are told how long to wait for them. Reservations
/// may take the balance negative, which queues later callers behind earlier
/// ones instead of letting them all burst at once — the fairness a real
/// bottleneck link has.
struct TokenBucket {
    state: Mutex<(f64, Instant)>,
}

impl TokenBucket {
    fn new() -> Self {
        Self {
            state: Mutex::new((0.0, Instant::now())),
        }
    }

    fn reserve(&self, bytes: usize, rate_bps: f64) -> Duration {
        let rate = rate_bps.max(1.0);
        // 50 ms of burst: smooth enough for a timer that may fire late on
        // Windows, tight enough that the long-run rate is honest.
        let burst = (rate * 0.05).max(16.0 * 1024.0);
        let mut g = self.state.lock().unwrap();
        let now = Instant::now();
        let refill = now.saturating_duration_since(g.1).as_secs_f64() * rate;
        g.0 = (g.0 + refill).min(burst) - bytes as f64;
        g.1 = now;
        if g.0 >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-g.0 / rate)
        }
    }
}

/// A connection idle for longer than this restarts slow start.
///
/// Real TCP restarts after an idle retransmission timeout, 200 ms to a few
/// seconds; one second is the middle of that range.
pub const SLOW_START_RESTART: Duration = Duration::from_secs(1);

/// One TCP connection's history, for `connection_setup` and `slow_start`.
struct ConnLife {
    /// This connection, for [`ServedSpan::conn`].
    id: u64,
    /// When its latest request arrived.
    requested: Mutex<Option<Instant>>,
    /// Whether a response has been started on this connection yet.
    used: std::sync::atomic::AtomicBool,
    /// When the current slow-start ramp began, and when a body last ended
    /// (`None` while one is being sent).
    ramp: Mutex<(Option<Instant>, Option<Instant>)>,
}

impl ConnLife {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            requested: Mutex::new(None),
            used: std::sync::atomic::AtomicBool::new(false),
            ramp: Mutex::new((None, None)),
        }
    }

    /// Whether this is the connection's first response (and mark it used).
    fn first_use(&self) -> bool {
        !self.used.swap(true, Ordering::Relaxed)
    }

    /// Start of the ramp a body starting now runs on: the same one while the
    /// connection keeps working, a new one after it idled.
    fn body_starts(&self) -> Instant {
        let mut g = self.ramp.lock().unwrap();
        let now = Instant::now();
        let restart = match (g.0, g.1) {
            (None, _) => true,
            (Some(_), Some(ended)) => now.saturating_duration_since(ended) > SLOW_START_RESTART,
            (Some(_), None) => false,
        };
        if restart {
            g.0 = Some(now);
        }
        g.1 = None;
        g.0.unwrap_or(now)
    }

    fn body_ends(&self) {
        self.ramp.lock().unwrap().1 = Some(Instant::now());
    }
}

struct Capacity {
    /// When the origin started: `Behaviour::upload_token_ttl` counts from it.
    started: Instant,
    origin: Mutex<Option<Arc<TokenBucket>>>,
    links: Mutex<HashMap<IpAddr, Arc<TokenBucket>>>,
    /// `Behaviour::upload_capacity_by_source`, apart from the download links.
    upload_links: Mutex<HashMap<IpAddr, Arc<TokenBucket>>>,
    /// `Behaviour::hold_above`: one permit per worker, made on first use.
    workers: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
}

impl Capacity {
    fn worker_pool(&self, workers: usize) -> Arc<tokio::sync::Semaphore> {
        self.workers
            .lock()
            .unwrap()
            .get_or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(workers.max(1))))
            .clone()
    }

    fn origin_bucket(&self) -> Arc<TokenBucket> {
        self.origin
            .lock()
            .unwrap()
            .get_or_insert_with(|| Arc::new(TokenBucket::new()))
            .clone()
    }

    fn link_bucket(&self, ip: IpAddr) -> Arc<TokenBucket> {
        Self::bucket(&self.links, ip)
    }

    fn upload_bucket(&self, ip: IpAddr) -> Arc<TokenBucket> {
        Self::bucket(&self.upload_links, ip)
    }

    fn bucket(map: &Mutex<HashMap<IpAddr, Arc<TokenBucket>>>, ip: IpAddr) -> Arc<TokenBucket> {
        map.lock()
            .unwrap()
            .entry(ip)
            .or_insert_with(|| Arc::new(TokenBucket::new()))
            .clone()
    }
}

/// A running test origin. Dropping it shuts the server down.
/// Links issued per address, as MediaFire and signed CDNs hand them out: a
/// file's page at `/file/<key>` (a download button, MediaFire's shape), a
/// canonical address `/get/<key>` that redirects, and an API
/// `/api/link/<key>` answering in JSON, each give the asker a direct link
/// `/dl/<token>/<key>/<name>` whose token is issued for its address. The link serves the file (ranges and all) only to that
/// address; any other gets `302` to `/download_repair.php?…&qkey=<key>&ip=<addr>`,
/// an HTML page. What a real one did, measured: Ethernet's link, 206; the
/// same link over Wi-Fi, 302 to the repair page.
#[derive(Clone, Debug, Default)]
pub struct BoundLinks {
    /// The file's key, in its page's and its links' paths.
    pub key: String,
    /// Bumping an address's generation expires the links issued to it before.
    pub generation: Vec<(IpAddr, u32)>,
    /// Addresses whose link serves these bytes instead of the file's: the same
    /// length, other content. What must never be spliced in.
    pub other_file_for: Vec<(IpAddr, Bytes)>,
    /// Addresses the page answers with `500` and no link.
    pub page_fails_for: Vec<IpAddr>,
    /// What a link that was not issued to the asker, or has expired, is
    /// answered with: `None`, the usual `302` to the repair page; `Some`, that
    /// status with a small page (hosts answer an expired link with 403, 404,
    /// 410 or a 200 page). A 3xx still carries the repair page's location.
    pub expired_status: Option<u16>,
    /// Links issued from now on say when they expire
    /// (`?Expires=<unix seconds>&Signature=<token>`, the shape of a signed
    /// CDN link) this long after they were issued, and are answered as an
    /// expired link (`expired_status`) once that time has passed. `None`:
    /// links last until `expire`.
    pub lifetime: Option<Duration>,
}

/// Seconds since the Unix epoch, as signed links count them.
fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl BoundLinks {
    pub fn new(key: &str) -> Self {
        Self { key: key.to_string(), ..Self::default() }
    }

    /// The token a link issued to `ip` carries now.
    pub fn token_for(&self, ip: IpAddr) -> String {
        let generation = self.generation.iter().find(|(a, _)| *a == ip).map(|(_, g)| *g).unwrap_or(0);
        let tag: String = ip.to_string().chars().filter(char::is_ascii_digit).collect();
        format!("SECRET-TOKEN-{tag}-g{generation}")
    }

    /// Expire every link issued to `ip` so far.
    pub fn expire(&mut self, ip: IpAddr) {
        match self.generation.iter_mut().find(|(a, _)| *a == ip) {
            Some((_, g)) => *g += 1,
            None => self.generation.push((ip, 1)),
        }
    }

    /// The direct link issued to `ip`, as an absolute URL on `origin`.
    pub fn link_for(&self, origin: &str, ip: IpAddr) -> String {
        let link = format!("{origin}/dl/{}/{}/file.bin", self.token_for(ip), self.key);
        match self.lifetime {
            Some(life) => format!("{link}?Expires={}&Signature=sig-{}", unix_now() + life.as_secs(), self.token_for(ip)),
            None => link,
        }
    }

    /// Whether a link's query says it has expired (`lifetime` links only).
    fn expired(&self, query: Option<&str>) -> bool {
        if self.lifetime.is_none() {
            return false;
        }
        let at = query
            .unwrap_or("")
            .split('&')
            .find_map(|kv| kv.strip_prefix("Expires="))
            .and_then(|v| v.parse::<u64>().ok());
        at.is_none_or(|at| unix_now() >= at)
    }
}

/// One extra resource the origin serves. See [`Behaviour::routes`].
#[derive(Clone, Debug)]
pub struct Route {
    pub path: String,
    pub body: Bytes,
    pub content_type: String,
    pub status: u16,
    pub location: Option<String>,
    /// Wait this long before answering (a slow segment, for cancellation).
    pub delay: Option<std::time::Duration>,
    /// Answer 503 to this many requests first (a flaky segment, for retry).
    /// Shared by clones, so the count is per route, not per request.
    pub fail_first: Arc<std::sync::atomic::AtomicU32>,
    /// Answer with these bodies in turn, one per request, the last one
    /// repeating (a manifest whose signed links change). Empty: `body`.
    pub sequence: Vec<Bytes>,
    sequence_at: Arc<AtomicUsize>,
    /// Answer 403 unless the query string is exactly this (a signed link).
    pub require_query: Option<String>,
    /// More response headers, in order (a `Refresh` header, a
    /// `WWW-Authenticate` on a 403, ...).
    pub headers: Vec<(String, String)>,
}

impl Route {
    pub fn new(path: impl Into<String>, content_type: impl Into<String>, body: impl Into<Bytes>) -> Self {
        Self {
            path: path.into(),
            body: body.into(),
            content_type: content_type.into(),
            status: 200,
            location: None,
            delay: None,
            fail_first: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            sequence: Vec::new(),
            sequence_at: Arc::new(AtomicUsize::new(0)),
            require_query: None,
            headers: Vec::new(),
        }
    }

    /// Serve `bodies` in turn, the last one repeating.
    pub fn sequence(path: impl Into<String>, content_type: impl Into<String>, bodies: Vec<Bytes>) -> Self {
        let mut r = Self::new(path, content_type, Bytes::new());
        r.sequence = bodies;
        r
    }

    /// Refuse (403) any request whose query is not exactly `query`.
    pub fn requiring_query(mut self, query: impl Into<String>) -> Self {
        self.require_query = Some(query.into());
        self
    }

    /// Add a response header.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn delayed(mut self, d: std::time::Duration) -> Self {
        self.delay = Some(d);
        self
    }

    pub fn failing_first(self, n: u32) -> Self {
        self.fail_first.store(n, Ordering::Relaxed);
        self
    }

    pub fn redirect(path: impl Into<String>, location: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            body: Bytes::new(),
            content_type: "text/plain".into(),
            status: 302,
            location: Some(location.into()),
            delay: None,
            fail_first: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            sequence: Vec::new(),
            sequence_at: Arc::new(AtomicUsize::new(0)),
            require_query: None,
            headers: Vec::new(),
        }
    }
}

/// `bytes=a-b` or `bytes=a-`; anything else is ignored.
fn parse_simple_range(v: &str) -> Option<(u64, u64)> {
    let spec = v.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let start = a.trim().parse().ok()?;
    let end = if b.trim().is_empty() { u64::MAX } else { b.trim().parse().ok()? };
    (start <= end).then_some((start, end))
}

pub struct TestOrigin {
    addr: SocketAddr,
    behaviour: Arc<Mutex<Behaviour>>,
    stats: Arc<Stats>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    /// `http://127.0.0.1:port`, or `https://localhost:port` for a TLS origin,
    /// whose certificate names `localhost`.
    base: String,
    /// The HTTP/3 listener, on the same port over UDP, when there is one.
    h3: Option<quinn::Endpoint>,
    /// The `Alt-Svc` value TCP responses carry, if any.
    alt_svc: Arc<Mutex<Option<String>>>,
}

impl TestOrigin {
    /// Bind to an ephemeral loopback port and start serving.
    pub async fn start(behaviour: Behaviour) -> std::io::Result<Self> {
        Self::start_on("127.0.0.1:0".parse().unwrap(), behaviour).await
    }

    /// Serve over TLS, with a certificate generated for this origin alone.
    ///
    /// Returns the origin and the DER certificate to trust. Nothing trusts it
    /// by default: the test hands it to the client it is testing, so a
    /// certificate no test asked for is still rejected.
    pub async fn start_tls(behaviour: Behaviour) -> std::io::Result<(Self, Vec<u8>)> {
        // The engine offers both; the origin must be able to speak both.
        Self::start_tls_offering(behaviour, vec![b"h2".to_vec(), b"http/1.1".to_vec()]).await
    }

    /// An HTTPS origin presenting `cert` (its chain as given): a certificate
    /// from [`pki::TestPki`], good or failing in a chosen way (ENG-051).
    pub async fn start_tls_with(behaviour: Behaviour, cert: &pki::ServerCert) -> std::io::Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                cert.chain.iter().map(|c| rustls::pki_types::CertificateDer::from(c.clone())).collect(),
                rustls::pki_types::PrivateKeyDer::Pkcs8(cert.key_der.clone().into()),
            )
            .map_err(|e| std::io::Error::other(format!("test TLS config: {e}")))?;
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Self::serve("127.0.0.1:0".parse().unwrap(), behaviour, Some(tokio_rustls::TlsAcceptor::from(Arc::new(cfg))), None).await
    }

    /// [`Self::start_tls`], agreeing through ALPN only to `protocols`: an
    /// origin that speaks HTTP/1.1 alone, as many do.
    pub async fn start_tls_offering(behaviour: Behaviour, protocols: Vec<Vec<u8>>) -> std::io::Result<(Self, Vec<u8>)> {
        let (cert_der, key_der) = localhost_certificate()?;

        // The same choice the product makes (`voltget_core::net::tls`): with
        // two rustls providers in the build, rustls will not guess which to
        // use, and a test origin must not be the thing that finds out.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert_der.clone())],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into()),
            )
            .map_err(|e| std::io::Error::other(format!("test TLS config: {e}")))?;
        cfg.alpn_protocols = protocols;

        let origin = Self::serve(
            "127.0.0.1:0".parse().unwrap(),
            behaviour,
            Some(tokio_rustls::TlsAcceptor::from(Arc::new(cfg))),
            None,
        )
        .await?;
        Ok((origin, cert_der))
    }

    /// [`Self::start_tls`], also answering HTTP/3 over QUIC on the same port
    /// (UDP), and saying so on every TCP response (`Alt-Svc: h3=":port"`),
    /// as a real origin does. The same behaviour serves both.
    pub async fn start_tls_h3(behaviour: Behaviour) -> std::io::Result<(Self, Vec<u8>)> {
        let (cert_der, key_der) = localhost_certificate()?;
        let origin = Self::start_h3_presenting(behaviour, vec![cert_der.clone()], key_der).await?;
        Ok((origin, cert_der))
    }

    /// [`Self::start_tls_h3`] presenting `cert` (a [`pki::TestPki`] chain) on
    /// TCP and QUIC alike (ENG-051).
    pub async fn start_tls_h3_with(behaviour: Behaviour, cert: &pki::ServerCert) -> std::io::Result<Self> {
        Self::start_h3_presenting(behaviour, cert.chain.clone(), cert.key_der.clone()).await
    }

    /// [`Self::start_tls_h3`] whose QUIC side offers `offer`: another
    /// application protocol, or only another QUIC version, as an origin that
    /// advertises HTTP/3 and then cannot agree on it (ENG-047).
    pub async fn start_tls_h3_offering(behaviour: Behaviour, offer: QuicOffer) -> std::io::Result<(Self, Vec<u8>)> {
        let (cert_der, key_der) = localhost_certificate()?;
        let origin = Self::start_h3_offering(behaviour, vec![cert_der.clone()], key_der, offer).await?;
        Ok((origin, cert_der))
    }

    async fn start_h3_presenting(behaviour: Behaviour, chain: Vec<Vec<u8>>, key_der: Vec<u8>) -> std::io::Result<Self> {
        Self::start_h3_offering(behaviour, chain, key_der, QuicOffer::default()).await
    }

    async fn start_h3_offering(behaviour: Behaviour, chain: Vec<Vec<u8>>, key_der: Vec<u8>, offer: QuicOffer) -> std::io::Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tls_for = |alpn: Vec<Vec<u8>>| {
            let mut cfg = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    chain.iter().map(|c| rustls::pki_types::CertificateDer::from(c.clone())).collect(),
                    rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.clone().into()),
                )
                .map_err(|e| std::io::Error::other(format!("test TLS config: {e}")))?;
            cfg.alpn_protocols = alpn;
            Ok::<_, std::io::Error>(cfg)
        };
        let tcp = tls_for(vec![b"h2".to_vec(), b"http/1.1".to_vec()])?;
        let mut quic_tls = tls_for(offer.alpn)?;
        quic_tls.max_early_data_size = 0;
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(quic_tls)
            .map_err(|e| std::io::Error::other(format!("test QUIC config: {e}")))?;
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(256));
        transport.send_window(32 * 1024 * 1024);
        server.transport_config(Arc::new(transport));
        let mut endpoint = quinn::EndpointConfig::default();
        if let Some(versions) = offer.versions {
            endpoint.supported_versions(versions);
        }
        Self::serve(
            "127.0.0.1:0".parse().unwrap(),
            behaviour,
            Some(tokio_rustls::TlsAcceptor::from(Arc::new(tcp))),
            Some((server, endpoint)),
        )
        .await
    }

    /// Advertise HTTP/3 at another UDP port (a relay in front of this
    /// origin), or not at all.
    pub fn advertise_h3_port(&self, port: Option<u16>) {
        *self.alt_svc.lock().unwrap() = port.map(h3_alt_svc);
    }

    /// Refuse every client from now for `d`, as a rate limit that has just
    /// tripped does: `429` with the time left as `Retry-After`, recorded as
    /// `Behaviour::rate_limit`'s blocks are.
    pub fn block_now(&self, d: Duration) {
        let now = Instant::now();
        self.stats.rate_windows.lock().unwrap().entry(ALL_SOURCES).or_default().blocked = Some((now, now + d));
        self.stats.rate_blocks.fetch_add(1, Ordering::Relaxed);
    }

    /// Send this `Alt-Svc` value as it is (`clear`, a short `ma`), or none.
    pub fn advertise_alt_svc(&self, value: Option<&str>) {
        *self.alt_svc.lock().unwrap() = value.map(str::to_string);
    }

    /// The UDP port this origin answers HTTP/3 on.
    pub fn h3_port(&self) -> Option<u16> {
        self.h3.as_ref().and_then(|e| e.local_addr().ok()).map(|a| a.port())
    }

    /// Stop answering HTTP/3 (UDP unreachable from now on); TCP goes on,
    /// still advertising it, as an origin behind a firewall that drops UDP
    /// would.
    pub fn stop_h3(&mut self) {
        if let Some(e) = self.h3.take() {
            e.close(quinn::VarInt::from_u32(0), b"stopped");
        }
    }

    /// Bind to a specific address.
    ///
    /// Used by the multi-interface tests, which bind one origin per loopback
    /// alias so each client interface has a distinct destination.
    pub async fn start_on(addr: SocketAddr, behaviour: Behaviour) -> std::io::Result<Self> {
        Self::serve(addr, behaviour, None, None).await
    }

    async fn serve(
        addr: SocketAddr,
        behaviour: Behaviour,
        tls: Option<tokio_rustls::TlsAcceptor>,
        h3: Option<(quinn::ServerConfig, quinn::EndpointConfig)>,
    ) -> std::io::Result<Self> {
        let tls_base = tls.is_some();
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let behaviour = Arc::new(Mutex::new(behaviour));
        let stats = Arc::new(Stats::default());
        let capacity = Arc::new(Capacity {
            started: Instant::now(),
            origin: Mutex::default(),
            links: Mutex::default(),
            upload_links: Mutex::default(),
            workers: Mutex::default(),
        });
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let h3_endpoint = match h3 {
            Some((cfg, endpoint)) => Some(h3_server::listen(addr, cfg, endpoint, behaviour.clone(), stats.clone(), capacity.clone())?),
            None => None,
        };
        let alt_svc = Arc::new(Mutex::new(h3_endpoint.as_ref().map(|_| h3_alt_svc(addr.port()))));

        tokio::spawn({
            let behaviour = behaviour.clone();
            let stats = stats.clone();
            let capacity = capacity.clone();
            let alt_svc = alt_svc.clone();
            async move {
                loop {
                    let accepted = tokio::select! {
                        _ = &mut rx => break,
                        a = listener.accept() => a,
                    };
                    let Ok((stream, peer)) = accepted else { continue };
                    *stats.connections.lock().unwrap().entry(peer.ip()).or_insert(0) += 1;
                    let behaviour = behaviour.clone();
                    let stats = stats.clone();
                    let capacity = capacity.clone();
                    let tls = tls.clone();
                    let conn_stats = stats.clone();
                    let alt_svc = alt_svc.clone();
                    conn_stats.open_connections.fetch_add(1, Ordering::Relaxed);
                    tokio::spawn(async move {
                        let _open = OpenGuard(conn_stats.clone());
                        // Windows sign-in is per connection, as the protocol is.
                        let conn_auth = Arc::new(Mutex::new(windows_auth::ConnState::default()));
                        let svc_auth = conn_auth.clone();
                        let life = Arc::new(ConnLife::new());
                        let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                            let arrived = Instant::now();
                            let path_and_query = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
                            let range = req.headers().get(http::header::RANGE).and_then(|v| v.to_str().ok()).map(str::to_string);
                            let conn = life.id;
                            let log = stats.clone();
                            let answer = handle(req, behaviour.clone(), stats.clone(), capacity.clone(), peer, svc_auth.clone(), life.clone());
                            let alt_svc = alt_svc.clone();
                            async move {
                                let mut r = answer.await?;
                                log.requests.lock().unwrap().push(RequestRecord {
                                    source: peer.ip(),
                                    path_and_query,
                                    arrived,
                                    answered: Instant::now(),
                                    status: r.status().as_u16(),
                                    retry_after: r.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string),
                                    range,
                                    conn,
                                });
                                let advertised = alt_svc.lock().unwrap().clone();
                                if let Some(value) = advertised {
                                    r.headers_mut().insert("alt-svc", http::HeaderValue::from_str(&value).unwrap());
                                }
                                Ok::<_, Infallible>(r)
                            }
                        });
                        let mut http = hyper::server::conn::http1::Builder::new();
                        match tls {
                            None => {
                                let _ = http.timer(TokioTimer::new()).serve_connection(TokioIo::new(stream), svc).await;
                            }
                            Some(acceptor) => {
                                // The handshake happens here, so a client that
                                // does not trust this certificate never reaches
                                // `handle` and the origin records no request.
                                let Ok(tls_stream) = acceptor.accept(stream).await else { return };
                                // Honour what ALPN agreed on. The engine offers
                                // h2 first, so an origin that only spoke HTTP/1
                                // would fail every TLS download.
                                let h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
                                let io = TokioIo::new(tls_stream);
                                if h2 {
                                    conn_stats.h2_connections.fetch_add(1, Ordering::Relaxed);
                                    conn_auth.lock().unwrap().set_http2();
                                    let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                                        .timer(TokioTimer::new())
                                        .serve_connection(io, svc)
                                        .await;
                                } else {
                                    let _ = http.timer(TokioTimer::new()).serve_connection(io, svc).await;
                                }
                            }
                        }
                    });
                }
            }
        });

        let base = match tls_base {
            true => format!("https://localhost:{}", addr.port()),
            false => format!("http://{addr}"),
        };
        Ok(Self {
            addr,
            behaviour,
            stats,
            shutdown: Some(tx),
            base,
            h3: h3_endpoint,
            alt_svc,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Base URL for the served file.
    pub fn file_url(&self) -> String {
        format!("{}/file", self.base)
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// The host:port a proxy is asked to reach for this origin.
    pub fn authority(&self) -> String {
        self.base.split("//").nth(1).unwrap_or_default().to_string()
    }

    /// Change behaviour mid-flight.
    pub fn set(&self, f: impl FnOnce(&mut Behaviour)) {
        let mut b = self.behaviour.lock().unwrap();
        f(&mut b);
    }

    /// The behaviour itself, for a task that changes it later on its own
    /// (once something has been served, say) without holding the origin.
    pub fn behaviour_handle(&self) -> Arc<Mutex<Behaviour>> {
        self.behaviour.clone()
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The same counters, shared: for a progress callback that must own
    /// what it reads.
    pub fn shared_stats(&self) -> Arc<Stats> {
        self.stats.clone()
    }

    pub fn body(&self) -> Bytes {
        self.behaviour.lock().unwrap().body.clone()
    }

    /// The behaviour as it is now.
    pub fn behaviour_snapshot(&self) -> Behaviour {
        self.behaviour.lock().unwrap().clone()
    }
}

impl Drop for TestOrigin {
    fn drop(&mut self) {
        self.stop_h3();
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

type BoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

fn full(b: Bytes) -> BoxBody {
    http_body_util::Full::new(b)
        .map_err(|never: Infallible| match never {})
        .boxed()
}

async fn handle<B: Body<Data = Bytes>>(
    req: Request<B>,
    behaviour: Arc<Mutex<Behaviour>>,
    stats: Arc<Stats>,
    capacity: Arc<Capacity>,
    peer: SocketAddr,
    conn_auth: Arc<Mutex<windows_auth::ConnState>>,
    life: Arc<ConnLife>,
) -> Result<Response<BoxBody>, Infallible> {
    let request_number = stats.total_requests.fetch_add(1, Ordering::Relaxed) + 1;
    *life.requested.lock().unwrap() = Some(Instant::now());
    {
        let mut seen = stats.headers.lock().unwrap();
        for (k, v) in req.headers() {
            if let Ok(v) = v.to_str() {
                seen.insert(k.as_str().to_string(), v.to_string());
            }
        }
    }
    let mut b = behaviour.lock().unwrap().clone();
    // A per-source override beats the global throttle, so each adapter can be
    // given its own speed.
    if let Some((_, bps)) = b.throttle_by_source.iter().find(|(ip, _)| *ip == peer.ip()) {
        b.throttle_bps = Some(*bps);
    }
    // Another edge's version for this source, or the file republished from a
    // request on.
    if let Some(body) = b.body_by_source.iter().find(|(ip, _)| *ip == peer.ip()).map(|(_, body)| body.clone()) {
        b.body = body;
    }
    if let Some(body) = b.body_from_request.as_ref().filter(|(from, _)| request_number >= *from).map(|(_, body)| body.clone()) {
        b.body = body;
    }
    stats.record_source(peer.ip());

    if b.hold_sources.contains(&peer.ip()) {
        std::future::pending::<()>().await;
    }
    if let Some(d) = b.connection_setup.filter(|_| life.first_use()) {
        tokio::time::sleep(d).await;
    }
    if let Some(d) = b.response_delay {
        tokio::time::sleep(d).await;
    }
    // A worker-pool origin (`hold_above`): the headers go out at once, and
    // the body waits for a worker (`PacedBody::pool`), as a front end in
    // front of a fixed pool answers. The worker is busy until the body ends.
    let pool = b.hold_above.map(|n| capacity.worker_pool(n));

    let path = req.uri().path().to_string();

    if let Some(route) = b.routes.iter().find(|r| r.path == path) {
        stats.record_path(&path);
        // In flight while it is being answered, so a client's concurrency
        // on routes shows in `peak_concurrency`.
        let _active = ActiveGuard::new(stats.clone());
        if let Some(d) = route.delay {
            tokio::time::sleep(d).await;
        }
        if route
            .fail_first
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(full(Bytes::from_static(b"try again")))
                .unwrap());
        }
        if let Some(want) = &route.require_query {
            if req.uri().query().unwrap_or("") != want {
                return Ok(Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body(full(Bytes::from_static(b"link expired")))
                    .unwrap());
            }
        }
        let body = match route.sequence.len() {
            0 => route.body.clone(),
            n => route.sequence[route.sequence_at.fetch_add(1, Ordering::Relaxed).min(n - 1)].clone(),
        };
        let route = &Route { body, ..route.clone() };
        let mut r = Response::builder()
            .status(route.status)
            .header("content-type", route.content_type.clone());
        if let Some(loc) = &route.location {
            r = r.header("location", loc.clone());
        }
        for (name, value) in &route.headers {
            r = r.header(name.as_str(), value.as_str());
        }
        // Byte ranges on routes, for HLS EXT-X-BYTERANGE and DASH ranges.
        if let Some((start, end)) = req
            .headers()
            .get("range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_simple_range)
        {
            let len = route.body.len() as u64;
            if route.status == 200 && start < len {
                let end = end.min(len - 1);
                return Ok(r
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header("content-range", format!("bytes {start}-{end}/{len}"))
                    .body(full(route.body.slice(start as usize..=end as usize)))
                    .unwrap());
            }
        }
        return Ok(r.body(full(route.body.clone())).unwrap());
    }

    // Redirect routes, exercised by the redirect tests.

    // A redirect that never terminates. The engine must stop on its own hop
    // budget rather than following it forever.
    if path == "/redirect-loop" {
        return Ok(Response::builder()
            .status(StatusCode::FOUND)
            .header("location", "/redirect-loop")
            .body(full(Bytes::new()))
            .unwrap());
    }

    // `/redirect-status/<code>` exercises each redirect status separately;
    // 303 and 307/308 differ in method semantics and are worth proving.
    if let Some(code) = path.strip_prefix("/redirect-status/") {
        let code: u16 = code.parse().unwrap_or(302);
        return Ok(Response::builder()
            .status(StatusCode::from_u16(code).unwrap_or(StatusCode::FOUND))
            .header("location", "/file")
            .body(full(Bytes::new()))
            .unwrap());
    }

    // Anywhere the test asks for, including another origin or another scheme.
    if path == "/redirect-to" {
        if let Some((code, location)) = &b.redirect_to {
            return Ok(Response::builder()
                .status(StatusCode::from_u16(*code).unwrap_or(StatusCode::FOUND))
                .header("location", location.clone())
                .body(full(Bytes::new()))
                .unwrap());
        }
    }

    if let Some(rest) = path.strip_prefix("/redirect/") {
        let hops: u32 = rest.parse().unwrap_or(1);
        let location = if hops <= 1 {
            "/file".to_string()
        } else {
            format!("/redirect/{}", hops - 1)
        };
        return Ok(Response::builder()
            .status(StatusCode::FOUND)
            .header("location", location)
            .body(full(Bytes::new()))
            .unwrap());
    }

    // A block in force (`Behaviour::rate_limit`, or `TestOrigin::block_now`)
    // refuses whatever the rule; otherwise the rule counts this request.
    let refused_for = {
        let now = Instant::now();
        let key = if b.rate_limit.is_some_and(|r| r.per_source) { peer.ip() } else { ALL_SOURCES };
        let mut windows = stats.rate_windows.lock().unwrap();
        let blocked = [key, ALL_SOURCES]
            .into_iter()
            .find_map(|k| windows.get(&k).and_then(|w| w.blocked).filter(|(_, until)| *until > now));
        match (blocked, b.rate_limit) {
            (Some((since, until)), _) => {
                stats.requests_while_blocked.fetch_add(1, Ordering::Relaxed);
                stats.blocked_arrivals.lock().unwrap().push((peer.ip(), now - since));
                Some(until - now)
            }
            (None, Some(rule)) => {
                let w = windows.entry(key).or_default();
                w.blocked = None;
                while w.arrivals.front().is_some_and(|t| now.saturating_duration_since(*t) >= rule.window) {
                    w.arrivals.pop_front();
                }
                w.arrivals.push_back(now);
                if w.arrivals.len() > rule.requests as usize {
                    w.arrivals.clear();
                    w.blocked = Some((now, now + rule.block));
                    stats.rate_blocks.fetch_add(1, Ordering::Relaxed);
                    Some(rule.block)
                } else {
                    None
                }
            }
            (None, None) => None,
        }
    };
    if let Some(wait) = refused_for {
        stats.throttled_responses.fetch_add(1, Ordering::Relaxed);
        stats.rate_limited_responses.fetch_add(1, Ordering::Relaxed);
        let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        return Ok(Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header("retry-after", secs.max(1).to_string())
            .body(full(Bytes::new()))
            .unwrap());
    }

    let limit_rules = [b.limit_req, b.limit_req_sustained];
    if limit_rules.iter().any(Option::is_some) {
        let now = Instant::now();
        // The first rule that refuses answers; a request every rule takes
        // counts in each (a proxy accounts a request only once it passes).
        let refused_by = {
            let mut buckets = stats.limit_req_buckets.lock().unwrap();
            let mut taken = Vec::new();
            let mut refused_by = None;
            for (i, rule) in limit_rules.iter().enumerate() {
                let Some(rule) = rule else { continue };
                let key = (i as u8, if rule.per_source { peer.ip() } else { ALL_SOURCES });
                let bk = buckets.entry(key).or_default();
                let excess = match bk.last {
                    None => 0.0,
                    Some(l) => (bk.excess - now.saturating_duration_since(l).as_secs_f64() * rule.rate_per_sec).max(0.0) + 1.0,
                };
                if excess > f64::from(rule.burst) {
                    refused_by = Some(*rule);
                    break;
                }
                taken.push((key, excess));
            }
            if refused_by.is_none() {
                for (key, excess) in taken {
                    let bk = buckets.entry(key).or_default();
                    bk.excess = excess;
                    bk.last = Some(now);
                }
            }
            refused_by
        };
        stats.limit_req_log.lock().unwrap().push((now, refused_by.is_some()));
        if let Some(rule) = refused_by {
            stats.throttled_responses.fetch_add(1, Ordering::Relaxed);
            stats.limit_req_refused.fetch_add(1, Ordering::Relaxed);
            let mut r = Response::builder().status(StatusCode::from_u16(rule.status).unwrap_or(StatusCode::TOO_MANY_REQUESTS));
            if let Some(s) = rule.retry_after_secs {
                r = r.header("retry-after", s.to_string());
            }
            return Ok(r.body(full(Bytes::new())).unwrap());
        }
        if !b.limit_req_served_later.is_zero() {
            tokio::time::sleep(b.limit_req_served_later).await;
        }
    }

    // A response admitted under `max_concurrent` holds its place from the
    // check on: checked and counted in one step. Checked here and counted
    // only when its body was made, two requests arriving together both
    // passed a limit of three with two in flight, and an origin that takes
    // three served four (81).
    let mut admitted = None;
    if let Some(limit) = b.max_concurrent {
        let slot = ActiveGuard::claim(&stats, limit);
        let locked = b.busy_cooldown && {
            let now = Instant::now();
            let mut until = stats.busy_until.lock().unwrap();
            let inside = until.is_some_and(|u| now < u);
            if !inside && slot.is_none() {
                *until = Some(now + Duration::from_secs(b.retry_after_secs.unwrap_or(1)) + b.busy_cooldown_overrun);
                stats.busy_blocks.fetch_add(1, Ordering::Relaxed);
            }
            inside
        };
        admitted = slot.filter(|_| !locked);
        if admitted.is_none() {
            stats.throttled_responses.fetch_add(1, Ordering::Relaxed);
            return Ok(Response::builder()
                .status(StatusCode::from_u16(b.busy_status).unwrap_or(StatusCode::TOO_MANY_REQUESTS))
                .header("retry-after", b.retry_after_secs.unwrap_or(1).to_string())
                .body(full(Bytes::new()))
                .unwrap());
        }
    }

    if let Some(bl) = b.bound_links.clone() {
        let host = req.headers().get("host").and_then(|v| v.to_str().ok()).unwrap_or("127.0.0.1").to_string();
        let origin = format!("http://{host}");
        if path == format!("/file/{}", bl.key) || path.starts_with(&format!("/file/{}/", bl.key)) {
            stats.record_path(&format!("/file/{}", bl.key));
            stats.record_page_for(peer.ip());
            if bl.page_fails_for.contains(&peer.ip()) {
                return Ok(Response::builder().status(StatusCode::INTERNAL_SERVER_ERROR).body(full(Bytes::from_static(b"<html>busy</html>"))).unwrap());
            }
            // A page the way the host writes it: other links first, then the
            // download button with the link issued to whoever asked.
            let page = format!(
                "<html><head><link href=\"{origin}/static/site.css\" rel=\"stylesheet\"></head><body>                 <a href=\"{origin}/help\">Help</a>                 <a class=\"input popsok\" aria-label=\"Download file\" href=\"{}\" id=\"downloadButton\">Download</a>                 </body></html>",
                bl.link_for(&origin, peer.ip()).replace('&', "&amp;")
            );
            return Ok(Response::builder().status(StatusCode::OK).header("content-type", "text/html; charset=utf-8").body(full(Bytes::from(page))).unwrap());
        }
        // The same links handed out generically: a canonical address that
        // redirects each asker to the link issued for it, and an API that
        // answers with it in JSON.
        if path == format!("/get/{}", bl.key) || path == format!("/api/link/{}", bl.key) {
            stats.record_path(&path);
            stats.record_page_for(peer.ip());
            if bl.page_fails_for.contains(&peer.ip()) {
                return Ok(Response::builder().status(StatusCode::INTERNAL_SERVER_ERROR).body(full(Bytes::from_static(b"busy"))).unwrap());
            }
            let link = bl.link_for(&origin, peer.ip());
            if path.starts_with("/get/") {
                return Ok(Response::builder().status(StatusCode::FOUND).header("location", link).body(full(Bytes::new())).unwrap());
            }
            let json = format!("{{\"file\":\"{}\",\"url\":\"{link}\"}}", bl.key);
            return Ok(Response::builder().status(StatusCode::OK).header("content-type", "application/json").body(full(Bytes::from(json))).unwrap());
        }
        if path == "/download_repair.php" {
            stats.record_path(&path);
            return Ok(Response::builder().status(StatusCode::OK).header("content-type", "text/html").body(full(Bytes::from_static(b"<html>repair this link</html>"))).unwrap());
        }
        if let Some(rest) = path.strip_prefix("/dl/") {
            let token = rest.split('/').next().unwrap_or("");
            if token != bl.token_for(peer.ip()) || bl.expired(req.uri().query()) {
                stats.refused_responses.fetch_add(1, Ordering::Relaxed);
                let status = bl.expired_status.and_then(|s| StatusCode::from_u16(s).ok()).unwrap_or(StatusCode::FOUND);
                let mut r = Response::builder().status(status).header("content-type", "text/html");
                if status.is_redirection() {
                    r = r.header("location", format!("{origin}/download_repair.php?flag=4&dkey=x&qkey={}&ip={}", bl.key, peer.ip()));
                }
                return Ok(r.body(full(Bytes::from_static(b"<html>moved</html>"))).unwrap());
            }
            if let Some((_, other)) = bl.other_file_for.iter().find(|(a, _)| *a == peer.ip()) {
                b.body = other.clone();
            }
            // Falls through to the file, served with ranges as always.
        }
    }

    if let Some((_, code)) = b.refuse_sources.iter().find(|(ip, _)| *ip == peer.ip()) {
        stats.refused_responses.fetch_add(1, Ordering::Relaxed);
        let mut r = Response::builder()
            .status(StatusCode::from_u16(*code).unwrap_or(StatusCode::FORBIDDEN))
            .header("content-type", "text/html");
        if (300..400).contains(code) {
            r = r.header("location", REFUSED_LOCATION);
        }
        if matches!(code, 429 | 503) {
            if let Some(secs) = b.refuse_retry_after_secs {
                r = r.header("retry-after", secs.to_string());
            }
        }
        return Ok(r.body(full(Bytes::from_static(b"<html>landing page</html>"))).unwrap());
    }

    if b.gone_after_bytes.is_some_and(|n| stats.gone_spent.load(Ordering::Relaxed) >= n) {
        return Ok(Response::builder().status(StatusCode::NOT_FOUND).body(full(Bytes::new())).unwrap());
    }

    let burst = b.status_for_requests.as_ref().filter(|(n, _)| n.contains(&request_number)).map(|(_, code)| *code);
    if let Some(code) = b.force_status.or(burst) {
        let mut r = Response::builder().status(code);
        if let Some(ra) = b.retry_after_secs {
            r = r.header("retry-after", ra.to_string());
        }
        return Ok(r.body(full(Bytes::new())).unwrap());
    }

    // Credential gates. A ranged request that loses its cookie must fail
    // loudly rather than quietly downloading a login page into the output.
    if let Some(want) = &b.require_cookie {
        let got = req
            .headers()
            .get("cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if got != want {
            return Ok(Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(full(Bytes::from_static(b"<html>login required</html>")))
                .unwrap());
        }
    }
    if let Some(want) = &b.require_user_agent {
        let got = req.headers().get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
        if got != want {
            return Ok(Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(full(Bytes::from_static(b"<html>unsupported browser</html>")))
                .unwrap());
        }
    }
    for (name, want) in &b.require_headers {
        let got = req.headers().get(name.as_str()).and_then(|v| v.to_str().ok()).unwrap_or("");
        if got != want {
            return Ok(Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(full(Bytes::from_static(b"<html>hotlinking not allowed</html>")))
                .unwrap());
        }
    }
    if let Some(forbidden) = &b.forbid_cookie_containing {
        let got = req.headers().get("cookie").and_then(|v| v.to_str().ok()).unwrap_or("");
        if got.contains(forbidden.as_str()) {
            return Ok(Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(full(Bytes::from_static(b"<html>cookie leaked</html>")))
                .unwrap());
        }
    }
    if b.forbid_authorization && req.headers().contains_key("authorization") {
        stats.leaked_authorization.fetch_add(1, Ordering::Relaxed);
        return Ok(Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(full(Bytes::from_static(b"<html>credentials sent to the wrong host</html>")))
            .unwrap());
    }
    if let Some(wa) = &b.windows_auth {
        let presented = req.headers().get("authorization").and_then(|v| v.to_str().ok());
        if let windows_auth::Verdict::Challenge(values) =
            windows_auth::check_bound(wa, b.windows_auth_binding.as_deref(), &conn_auth, &stats.windows, presented)
        {
            let mut r = Response::builder().status(StatusCode::UNAUTHORIZED);
            for v in values {
                r = r.header("www-authenticate", v);
            }
            return Ok(r.body(full(Bytes::from_static(b"<html>401 - Windows sign-in required</html>"))).unwrap());
        }
    }
    if let Some(login) = &b.require_login {
        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok());
        let path = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/");
        if let login::Verdict::Challenge(value) = login::check(login, &stats.login, auth, req.method().as_str(), path) {
            return Ok(Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header("www-authenticate", value)
                .body(full(Bytes::new()))
                .unwrap());
        }
    }
    if let Some(want) = &b.require_auth {
        let got = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if got != want {
            return Ok(Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body(full(Bytes::new()))
                .unwrap());
        }
    }

    if req.method() == http::Method::PUT || req.method() == http::Method::POST {
        return Ok(upload(req, &b, &stats, &capacity, peer.ip()).await);
    }

    let total = b.virtual_len.unwrap_or(b.body.len() as u64);
    let range_header = req
        .headers()
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let mut builder = Response::builder()
        .header("content-type", "application/octet-stream");
    let unnamed = b.omit_validators_on_ranges && range_header.as_deref().is_some_and(|r| !is_probe_range(r));
    if let Some(e) = b.etag.as_ref().filter(|_| !unnamed) {
        builder = builder.header("etag", e.clone());
    }
    if let Some(lm) = b.last_modified.as_ref().filter(|_| !unnamed) {
        builder = builder.header("last-modified", lm.clone());
    }
    if let Some(cd) = &b.content_disposition {
        builder = builder.header("content-disposition", cd.clone());
    }
    if let Some(ce) = b.content_encoding.as_ref().filter(|_| request_number > b.content_encoding_after) {
        builder = builder.header("content-encoding", ce.clone());
    }
    if (b.advertise_accept_ranges && b.support_ranges) || b.claim_ranges_anyway {
        builder = builder.header("accept-ranges", "bytes");
    }
    for (name, value) in &b.extra_headers {
        builder = builder.header(name.as_str(), value.as_str());
    }

    // No range, or ranges disabled: send the whole body with 200. This is the
    // "origin ignored Range" case the engine must detect and fall back from.
    let if_range = req.headers().get("if-range").and_then(|v| v.to_str().ok()).map(str::to_string);
    let current_version = match if_range.as_deref() {
        None => true,
        Some(v) if v.starts_with('"') => b.etag.as_deref() == Some(v),
        Some(v) => b.last_modified.as_deref() == Some(v),
    };
    let range_header = range_header.filter(|_| !b.honour_if_range || current_version);
    let range_header = range_header.filter(|_| !(b.if_range_breaks_ranges && if_range.is_some()));
    let Some(raw_range) = range_header.filter(|_| b.support_ranges) else {
        stats.bytes_served.fetch_add(total, Ordering::Relaxed);
        // A virtual resource is made a piece at a time as it is sent.
        let whole = if b.virtual_len.is_some() { Bytes::new() } else { b.body.clone() };
        let body = make_body(whole, 0, b.virtual_len, &b, &behaviour, &stats, &capacity, peer.ip(), &life, pool.clone(), admitted);
        if b.send_length {
            builder = builder.header("content-length", total.to_string());
        }
        return Ok(builder.status(StatusCode::OK).body(body).unwrap());
    };

    stats.ranged_requests.fetch_add(1, Ordering::Relaxed);

    let Some((start, end_inclusive)) = parse_range(&raw_range, total) else {
        return Ok(Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header("content-range", format!("bytes */{total}"))
            .body(full(Bytes::new()))
            .unwrap());
    };
    if start >= total {
        return Ok(Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header("content-range", format!("bytes */{total}"))
            .body(full(Bytes::new()))
            .unwrap());
    }

    // A window a client compares, met with "busy" the first times it is
    // asked (`status_for_exact_ranges`).
    let busy = {
        let mut live = behaviour.lock().unwrap();
        live.status_for_exact_ranges.iter_mut().find(|(span, _, left)| *span == (start, end_inclusive) && *left > 0).map(|(_, code, left)| {
            *left -= 1;
            *code
        })
    };
    if let Some(code) = busy {
        let mut r = Response::builder().status(code);
        if let Some(ra) = b.retry_after_secs {
            r = r.header("retry-after", ra.to_string());
        }
        return Ok(r.body(full(Bytes::new())).unwrap());
    }

    // Origins commonly cap how much of a range they will serve at once.
    let mut end_inclusive = end_inclusive.min(total - 1);
    if let Some(cap) = b.max_range_len {
        end_inclusive = end_inclusive.min(start + cap.saturating_sub(1));
    }

    // A virtual resource is made a piece at a time as it is sent, never held
    // whole: a probe asking to the end of a 5 GiB one asks for all of it.
    let (slice, virtual_part) = match b.virtual_len {
        Some(_) => (Bytes::new(), Some(end_inclusive - start + 1)),
        None => (b.body.slice(start as usize..=(end_inclusive as usize)), None),
    };
    let len = virtual_part.unwrap_or(slice.len() as u64);
    stats.bytes_served.fetch_add(len, Ordering::Relaxed);
    // `lose_byte_then_cut`: taken once, by the first range response past a probe's that holds the offset.
    let slice = match b.lose_byte_then_cut.map(|d| (d, false)).or(b.repeat_byte_then_cut.map(|d| (d, true))) {
        Some(((at, after), repeat)) if virtual_part.is_none() && at > start && at <= end_inclusive && end_inclusive > 0 => {
            let taken = {
                let mut live = behaviour.lock().unwrap();
                if repeat { live.repeat_byte_then_cut.take() } else { live.lose_byte_then_cut.take() }
            };
            if taken.is_some() {
                let k = (at - start) as usize;
                let mut v = Vec::with_capacity(slice.len() + 1);
                v.extend_from_slice(&slice[..k]);
                if repeat {
                    v.push(slice[k]);
                    v.extend_from_slice(&slice[k..slice.len() - 1]);
                } else {
                    v.extend_from_slice(&slice[(k + b.lose_count.max(1) as usize).min(slice.len())..]);
                }
                b.fail_after_bytes = Some((k as u64 + after).min(v.len() as u64));
                Bytes::from(v)
            } else {
                slice
            }
        }
        _ => slice,
    };

    // `misplace_nth`, `misplace_last` (B-42): the right range named, another offset's bytes sent.
    let slice = match virtual_part {
        Some(_) => slice,
        None if start > 0 => {
            let moved = |by: i64| {
                let from = start as i64 + by;
                (from >= 0 && from as u64 + len <= total).then(|| b.body.slice(from as usize..from as usize + len as usize))
            };
            let mut live = behaviour.lock().unwrap();
            let last = live.misplace_last.filter(|_| end_inclusive + 1 == total).and_then(&moved);
            if let Some(v) = last {
                live.misplace_last = None;
                v
            } else if let Some((n, by)) = live.misplace_nth {
                match moved(by) {
                    Some(v) if n <= 1 => {
                        live.misplace_nth = None;
                        v
                    }
                    Some(_) => {
                        live.misplace_nth = Some((n - 1, by));
                        slice
                    }
                    None => slice,
                }
            } else {
                slice
            }
        }
        None => slice,
    };

    let content_range = b
        .content_range_override
        .clone()
        .unwrap_or_else(|| format!("bytes {start}-{end_inclusive}/{total}"));

    Ok(builder
        .status(StatusCode::PARTIAL_CONTENT)
        .header("content-range", content_range)
        .header("content-length", len.to_string())
        .body(make_body(slice, start, virtual_part, &b, &behaviour, &stats, &capacity, peer.ip(), &life, pool, admitted))
        .unwrap())
}

/// The upload sink (see [`Upload`]): read the body frame by frame, hashing
/// and counting as it comes and pacing the reads to the source's upload
/// capacity, so the whole body is never held at once.
async fn upload<B: Body<Data = Bytes>>(
    req: Request<B>,
    b: &Behaviour,
    stats: &Arc<Stats>,
    capacity: &Capacity,
    source: IpAddr,
) -> Response<BoxBody> {
    if req.version() == http::Version::HTTP_3 {
        return Response::builder().status(StatusCode::NOT_IMPLEMENTED).body(full(Bytes::new())).unwrap();
    }
    if b.upload_token_ttl.is_some_and(|ttl| capacity.started.elapsed() >= ttl) {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("www-authenticate", "Bearer error=\"invalid_token\"")
            .body(full(Bytes::new()))
            .unwrap();
    }
    let header = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok());
    let mut taking = UploadTaking {
        stats: stats.clone(),
        hasher: Sha256::new(),
        upload: Upload {
            method: req.method().to_string(),
            path: req.uri().path().to_string(),
            source,
            declared_len: header("content-length").and_then(|v| v.trim().parse().ok()),
            received: 0,
            sha256: String::new(),
            complete: false,
            chunked: header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")),
        },
    };
    let pace = b
        .upload_capacity_by_source
        .iter()
        .find(|(ip, _)| *ip == source)
        .map(|(_, bps)| (capacity.upload_bucket(source), *bps as f64));
    let mut body = std::pin::pin!(req.into_body());
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            // The client broke the request off; `taking` records it so.
            return Response::builder().status(StatusCode::BAD_REQUEST).body(full(Bytes::new())).unwrap();
        };
        let Ok(data) = frame.into_data() else { continue };
        taking.hasher.update(&data);
        taking.upload.received += data.len() as u64;
        *stats.upload_bytes.lock().unwrap().entry(source).or_insert(0) += data.len() as u64;
        // Not asking for the next frame until the link has carried this one
        // is what stops the connection reading, and so the client sending.
        if let Some((bucket, rate)) = &pace {
            let wait = bucket.reserve(data.len(), *rate);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }
    taking.upload.complete = true;
    let etag = format!("\"{}\"", hex::encode(taking.hasher.clone().finalize()));
    Response::builder()
        .status(StatusCode::CREATED)
        .header("etag", etag)
        .body(full(Bytes::new()))
        .unwrap()
}

/// An upload being received, recorded into the stats when it is dropped:
/// when it ends, and also when the connection under it goes away and takes
/// the handler with it.
struct UploadTaking {
    stats: Arc<Stats>,
    hasher: Sha256,
    upload: Upload,
}

impl Drop for UploadTaking {
    fn drop(&mut self) {
        self.upload.sha256 = hex::encode(std::mem::take(&mut self.hasher).finalize());
        self.stats.uploads.lock().unwrap().push(self.upload.clone());
    }
}

#[allow(clippy::too_many_arguments)]
fn make_body(
    data: Bytes,
    start: u64,
    virtual_part: Option<u64>,
    b: &Behaviour,
    behaviour: &Arc<Mutex<Behaviour>>,
    stats: &Arc<Stats>,
    capacity: &Arc<Capacity>,
    peer: IpAddr,
    life: &Arc<ConnLife>,
    pool: Option<Arc<tokio::sync::Semaphore>>,
    admitted: Option<ActiveGuard>,
) -> BoxBody {
    let mut pacers: Vec<Pacer> = Vec::new();
    let jitter = b.rate_jitter;
    if let Some(bps) = b.origin_capacity_bps {
        pacers.push(Pacer {
            bucket: capacity.origin_bucket(),
            base_bps: bps as f64,
            contention: b.contention,
            live: None,
        });
    }
    if let Some((_, bps)) = b.link_capacity_by_source.iter().find(|(ip, _)| *ip == peer) {
        pacers.push(Pacer {
            bucket: capacity.link_bucket(peer),
            base_bps: *bps as f64,
            contention: None,
            live: b.live_link_capacity.then(|| (behaviour.clone(), peer)),
        });
    }
    let stall_after = b
        .stall_sources
        .iter()
        .find(|(ip, _)| *ip == peer)
        .map(|(_, n)| *n as usize)
        .filter(|_| {
            // Claim a stall slot atomically, so concurrent responses cannot
            // both take the last one.
            let limit = b.stall_limit.unwrap_or(u64::MAX);
            stats
                .stalled_responses
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < limit).then_some(n + 1)
                })
                .is_ok()
        });
    let pause = b
        .pause_sources
        .iter()
        .find(|(ip, _, _)| *ip == peer)
        .map(|(_, n, d)| (*n as usize, *d));
    // Claimed when the body reaches the offset (`PacedBody::poll_frame`),
    // not here: a response the client cuts short before it, at a split's
    // seam, must not spend the one collapse.
    let collapse = b
        .collapse_at
        .map(|c| (c, u64::MAX))
        .into_iter()
        .chain(b.more_collapses.iter().map(|&(at, bps)| ((at, bps), at)))
        .filter(|((at, _), _)| *at >= start && *at < start + virtual_part.unwrap_or(data.len() as u64))
        .min_by_key(|((at, _), _)| *at)
        .map(|((at, bps), key)| ((at - start) as usize, bps.max(1) as f64, key));
    let fail_after = if b.fail_sources.contains(&peer) {
        Some(0)
    } else if let Some((n, after)) = b.reset_every.filter(|(n, _)| *n > 0 && stats.total_requests.load(Ordering::Relaxed) % *n == 0) {
        let _ = n;
        Some(after)
    } else {
        b.fail_after_bytes
    };

    // Every response is counted, paced or not, so concurrency limits and the
    // peak-concurrency statistic see all of them; one `max_concurrent`
    // admitted is counted since its admission.
    let mut body = PacedBody::new(
        data,
        b.throttle_bps,
        fail_after,
        pacers,
        admitted.unwrap_or_else(|| ActiveGuard::new(stats.clone())),
    );
    body.virtual_part = virtual_part.map(|n| (start, n as usize));
    body.stall_after = stall_after;
    body.pause = pause;
    body.collapse = collapse.map(|(at, bps, _)| (at, bps));
    body.collapse_key = collapse.map_or(u64::MAX, |(_, _, key)| key);
    body.pool = pool;
    body.refused_live = b.refuse_cuts_open.then(|| (behaviour.clone(), peer));
    body.died_live = b.sources_die_open.then(|| (behaviour.clone(), peer));
    body.gone_after = b.gone_after_bytes;
    body.slow_start = b.slow_start.map(|(initial, doubling)| SlowStart {
        began: life.body_starts(),
        initial: initial.max(1) as f64,
        doubling,
        bucket: TokenBucket::new(),
        life: life.clone(),
    });
    body.jitter = jitter;
    body.flow_jitter = b.flow_jitter;
    body.send_ahead = b.send_ahead.map(|n| n as usize);
    body.stream = stats.total_requests.load(Ordering::Relaxed);
    body.span = Some(ServedSpan {
        source: peer,
        start,
        end: start,
        sent_end: start,
        first_byte: None,
        last_byte: None,
        conn: life.id,
        requested: *life.requested.lock().unwrap(),
    });
    BodyExt::boxed(body)
}

struct Pacer {
    bucket: Arc<TokenBucket>,
    base_bps: f64,
    contention: Option<(usize, f64)>,
    /// A link capacity that follows [`Behaviour::live_link_capacity`]
    /// changes: where to read the current one, and for which source.
    live: Option<(Arc<Mutex<Behaviour>>, IpAddr)>,
}

/// A rate multiplier in `1 ± fraction`, fixed for one period of the run and
/// one `stream` (0 for shared capacity, a response's number for its own pace).
fn jitter_factor(jitter: Option<(f64, Duration)>, stream: u64) -> f64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let Some((fraction, period)) = jitter else { return 1.0 };
    let epoch = *EPOCH.get_or_init(Instant::now);
    let slot = (epoch.elapsed().as_nanos() / period.as_nanos().max(1)) as u64;
    // SplitMix64 of (slot, stream): cheap, well mixed, reproducible.
    let mut z = slot.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ stream.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let u = (z >> 11) as f64 / (1u64 << 53) as f64;
    (1.0 + fraction * (2.0 * u - 1.0)).max(0.05)
}

/// Counts a response as in flight for as long as its body exists.
struct ActiveGuard(Arc<Stats>);

impl ActiveGuard {
    fn new(stats: Arc<Stats>) -> Self {
        let now = stats.active_responses.fetch_add(1, Ordering::Relaxed) + 1;
        stats.peak_active_responses.fetch_max(now, Ordering::Relaxed);
        Self(stats)
    }

    /// Counted only if fewer than `limit` are in flight, in one step.
    fn claim(stats: &Arc<Stats>, limit: usize) -> Option<Self> {
        let was = stats.active_responses.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < limit).then_some(n + 1)).ok()?;
        stats.peak_active_responses.fetch_max(was + 1, Ordering::Relaxed);
        Some(Self(stats.clone()))
    }

    fn active(&self) -> usize {
        self.0.active_responses.load(Ordering::Relaxed)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active_responses.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A probe's request: the one byte `bytes=0-0`, or a part asked for to the
/// end of the file (`bytes=N-`), which only a probe asks for.
fn is_probe_range(raw: &str) -> bool {
    let spec = raw.trim().strip_prefix("bytes=").unwrap_or("");
    spec == "0-0" || spec.split_once('-').is_some_and(|(a, b)| !a.is_empty() && b.is_empty() && a.trim().parse::<u64>().is_ok())
}

/// Parse `bytes=START-END`, `bytes=START-`, and `bytes=-SUFFIX`.
fn parse_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    let spec = raw.trim().strip_prefix("bytes=")?.trim();
    // Multi-range is not supported by this origin (nor requested by the engine).
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    match (a.trim(), b.trim()) {
        ("", suffix) => {
            let n: u64 = suffix.parse().ok()?;
            if n == 0 || n > total {
                return Some((0, total.saturating_sub(1)));
            }
            Some((total - n, total - 1))
        }
        (start, "") => {
            let s: u64 = start.parse().ok()?;
            Some((s, total.saturating_sub(1)))
        }
        (start, end) => {
            let s: u64 = start.parse().ok()?;
            let e: u64 = end.parse().ok()?;
            if e < s {
                return None;
            }
            Some((s, e))
        }
    }
}

/// A body that emits its data in chunks, optionally rate-limited, optionally
/// cut short to simulate a dropped connection.
struct PacedBody {
    data: Bytes,
    /// `Behaviour::virtual_len`: the body is [`virtual_byte`] of the offsets
    /// from `.0`, `.1` long, made a piece at a time as it is sent (`data` is
    /// empty).
    virtual_part: Option<(u64, usize)>,
    pos: usize,
    chunk: usize,
    /// This response's own pace, as a token bucket rather than a fixed sleep
    /// per chunk. A fixed sleep is rounded up to the OS timer resolution —
    /// 15.6 ms on Windows — so a "4 MB/s" connection really delivered about
    /// 1 MB/s, and how badly depended on how busy the runtime was. A bucket
    /// credits oversleep back, so the long-run rate is the configured one.
    own_pace: Option<(TokenBucket, f64)>,
    fail_after: Option<usize>,
    /// `Behaviour::refuse_cuts_open`: where to read the current refusals, and
    /// for which source. Refused, the body is cut where it stands, as by
    /// `fail_after`.
    refused_live: Option<(Arc<Mutex<Behaviour>>, IpAddr)>,
    /// `Behaviour::sources_die_open`: the live behaviour and this response's
    /// source, looked at each frame.
    died_live: Option<(Arc<Mutex<Behaviour>>, IpAddr)>,
    /// `Behaviour::gone_after_bytes`: the origin-wide budget this body draws
    /// from (in `Stats::gone_spent`). When it is spent the body is cut where
    /// it stands, as by `fail_after`.
    gone_after: Option<u64>,
    /// The moment before the cut: the bytes already produced are given time
    /// to reach the wire, as they would on a real connection that resets
    /// after sending them. Erroring at once let hyper drop its unflushed
    /// buffer, so the client saw far less than was "sent".
    cut: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Stop producing frames, without ending the body, once `pos` reaches this.
    stall_after: Option<usize>,
    /// `Behaviour::hold_above`: the pool a worker is taken from before the
    /// first body byte, the wait for one, and the worker this response
    /// then occupies until the body ends.
    pool: Option<Arc<tokio::sync::Semaphore>>,
    wait_for_worker: Option<Pin<Box<tokio::time::Sleep>>>,
    worker: Option<tokio::sync::OwnedSemaphorePermit>,
    /// Pause once, for this long, when `pos` reaches the offset.
    pause: Option<(usize, Duration)>,
    /// `Behaviour::collapse_at`: from this offset on, at this rate, paced by
    /// a bucket of its own started at the collapse.
    collapse: Option<(usize, f64)>,
    /// Which collapse it is, to claim it once (`Stats::claimed_collapses`).
    collapse_key: u64,
    collapsed: Option<TokenBucket>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    pacers: Vec<Pacer>,
    guard: ActiveGuard,
    /// What this body has sent, recorded into the stats when it is dropped.
    span: Option<ServedSpan>,
    created: Instant,
    last_write: Option<Instant>,
    /// `Behaviour::rate_jitter`, and this response's own stream of draws.
    jitter: Option<(f64, Duration)>,
    /// `Behaviour::flow_jitter`, on this response's own stream.
    flow_jitter: Option<(f64, Duration)>,
    stream: u64,
    /// `Behaviour::slow_start` on this response's connection.
    slow_start: Option<SlowStart>,
    /// `Behaviour::send_ahead`.
    send_ahead: Option<usize>,
    /// Body bytes counted as sent: `pos`, and with `send_ahead` what is on
    /// its way past it.
    counted: usize,
}

/// The slow-start cap on one response, from its connection's ramp.
struct SlowStart {
    began: Instant,
    initial: f64,
    doubling: Duration,
    bucket: TokenBucket,
    life: Arc<ConnLife>,
}

impl SlowStart {
    /// The connection's own rate now: doubling every period since the ramp
    /// began, up to a point no path reaches (so it stops mattering).
    fn rate(&self) -> f64 {
        let periods = self.began.elapsed().as_secs_f64() / self.doubling.as_secs_f64().max(1e-3);
        self.initial * 2f64.powf(periods.min(40.0))
    }
}

impl Drop for PacedBody {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.guard.0.active_workers.fetch_sub(1, Ordering::Relaxed);
        }
        if let Some(ss) = &self.slow_start {
            ss.life.body_ends();
        }
        // Cut short with bytes on their way (`Behaviour::send_ahead`): they
        // still cross the shared line, and take its time from every other
        // response, as the bytes a real cut throws away do.
        let thrown = self.counted.saturating_sub(self.pos);
        if thrown > 0 {
            for p in &self.pacers {
                let _ = p.bucket.reserve(thrown, p.base_bps);
            }
        }
        if let Some(span) = self.span.take() {
            self.guard.0.spans.lock().unwrap().push(span);
        }
        self.guard.0.lives.lock().unwrap().push(ResponseLife {
            created: self.created,
            last_write: self.last_write,
            dropped: Instant::now(),
            requested: self.body_len() as u64,
            sent: self.pos as u64,
        });
    }
}

impl PacedBody {
    fn new(
        data: Bytes,
        throttle_bps: Option<u64>,
        fail_after: Option<u64>,
        pacers: Vec<Pacer>,
        guard: ActiveGuard,
    ) -> Self {
        // 16 KiB chunks give fine-grained pacing without excessive wakeups.
        const CHUNK: usize = 16 * 1024;
        let own_pace = throttle_bps.map(|bps| (TokenBucket::new(), bps.max(1) as f64));
        Self {
            data,
            virtual_part: None,
            pos: 0,
            chunk: CHUNK,
            own_pace,
            fail_after: fail_after.map(|n| n as usize),
            refused_live: None,
            died_live: None,
            gone_after: None,
            cut: None,
            stall_after: None,
            pause: None,
            collapse: None,
            collapse_key: u64::MAX,
            collapsed: None,
            sleep: None,
            pacers,
            guard,
            pool: None,
            wait_for_worker: None,
            worker: None,
            span: None,
            created: Instant::now(),
            last_write: None,
            jitter: None,
            flow_jitter: None,
            stream: 0,
            slow_start: None,
            send_ahead: None,
            counted: 0,
        }
    }

    /// How long the body is.
    fn body_len(&self) -> usize {
        self.virtual_part.map_or(self.data.len(), |(_, n)| n)
    }

    /// Its bytes from `a` to `b`.
    fn piece(&self, a: usize, b: usize) -> Bytes {
        match self.virtual_part {
            Some((from, _)) => Bytes::from((from + a as u64..from + b as u64).map(virtual_byte).collect::<Vec<u8>>()),
            None => self.data.slice(a..b),
        }
    }
}

impl Body for PacedBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        // Refused since it started (`Behaviour::refuse_cuts_open`): cut here.
        let refused = self.fail_after.is_none()
            && self.refused_live.as_ref().is_some_and(|(behaviour, ip)| behaviour.lock().unwrap().refuse_sources.iter().any(|(source, _)| source == ip));
        if refused {
            self.fail_after = Some(self.pos);
        }
        // Its path died since it started (`Behaviour::sources_die_open`):
        // reset, or silent for good (no waker: nothing more is sent).
        let died = self.died_live.as_ref().map(|(behaviour, ip)| {
            let b = behaviour.lock().unwrap();
            (b.fail_sources.contains(ip), b.hold_sources.contains(ip))
        });
        if let Some((reset, silent)) = died {
            if silent {
                return Poll::Pending;
            }
            if reset && self.fail_after.is_none() {
                self.fail_after = Some(self.pos);
            }
        }
        if let Some(limit) = self.fail_after {
            if self.pos >= limit {
                // Nothing produced (`fail_sources`): reset at once, before
                // even the headers are out — an adapter that does not work.
                if self.pos > 0 {
                    let cut = self.cut.get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(30))));
                    if cut.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                }
                return Poll::Ready(Some(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "test origin dropped the connection",
                ))));
            }
        }
        if self.pos >= self.body_len() {
            return Poll::Ready(None);
        }
        // A worker-pool origin: the first body byte waits for a worker. The
        // headers are already out, so the client sees a response that has
        // started and delivers nothing yet.
        if let Some(pool) = self.pool.clone() {
            match pool.try_acquire_owned() {
                Ok(permit) => {
                    self.pool = None;
                    self.wait_for_worker = None;
                    let busy = self.guard.0.active_workers.fetch_add(1, Ordering::Relaxed) + 1;
                    self.guard.0.peak_workers.fetch_max(busy, Ordering::Relaxed);
                    self.worker = Some(permit);
                }
                Err(_) => {
                    // Every worker is busy: asked again in a moment. (Not a
                    // fair queue; the width is what an origin of this shape
                    // shows a client, and what a test asserts.)
                    let wait = self.wait_for_worker.get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(5))));
                    match wait.as_mut().poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(()) => {
                            self.wait_for_worker = None;
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                    }
                }
            }
        }
        if let Some(limit) = self.stall_after {
            if self.pos >= limit {
                // Deliberately never wakes: the connection stays open and idle.
                return Poll::Pending;
            }
        }
        if let Some((at, d)) = self.pause {
            if self.pos >= at {
                self.pause = None;
                self.sleep = Some(Box::pin(tokio::time::sleep(d)));
            }
        }
        if let Some(s) = self.sleep.as_mut() {
            match s.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => self.sleep = None,
            }
        }

        let mut end = (self.pos + self.chunk).min(self.body_len());
        if let Some(limit) = self.fail_after {
            end = end.min(limit);
        }
        if let Some(limit) = self.stall_after {
            end = end.min(limit.max(self.pos + 1));
        }
        if let Some((at, _)) = self.pause {
            if at > self.pos {
                end = end.min(at);
            }
        }
        if let Some((at, bps)) = self.collapse {
            if at > self.pos {
                end = end.min(at);
            } else if self.collapsed.is_some() || {
                let stats = &self.guard.0;
                let taken = stats.claimed_collapses.lock().unwrap().insert(self.collapse_key);
                if taken {
                    stats.collapsed_responses.fetch_add(1, Ordering::Relaxed);
                }
                taken
            } {
                // Claimed under a lock, so two responses reaching the offset
                // cannot both take the one collapse. Small pieces from here
                // on: a slow flow trickles, it does not arrive in 16 KiB
                // bursts seconds apart.
                if self.collapsed.is_none() {
                    self.collapsed = Some(TokenBucket::new());
                }
                end = end.min(self.pos + (bps / 20.0).clamp(512.0, self.chunk as f64) as usize);
            } else {
                self.collapse = None;
            }
        }
        if let Some(budget) = self.gone_after {
            // Claim this piece from the origin's budget before it goes out,
            // so responses sending at once can never overspend it together.
            let want = (end - self.pos) as u64;
            let granted = match self.guard.0.gone_spent.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |s| {
                (s < budget).then(|| (s + want).min(budget))
            }) {
                Ok(before) => (before + want).min(budget) - before,
                Err(_) => 0,
            };
            if granted == 0 {
                // The origin is gone: cut this response where it stands.
                self.fail_after = Some(self.pos);
                return self.poll_frame(cx);
            }
            end = self.pos + granted as usize;
        }
        let piece = self.piece(self.pos, end);
        self.pos = end;
        self.last_write = Some(Instant::now());
        // What is on its way past this piece is sent already (c14), up to
        // the response's end.
        let sent = match self.send_ahead {
            Some(ahead) => end.saturating_add(ahead).min(self.body_len()),
            None => end,
        }
        .max(self.counted);
        self.guard.0.body_bytes_sent.fetch_add((sent - self.counted) as u64, Ordering::Relaxed);
        self.counted = sent;
        if let Some(span) = self.span.as_mut() {
            let now = Instant::now();
            span.first_byte.get_or_insert(now);
            span.last_byte = Some(now);
            span.end = span.start + end as u64;
            span.sent_end = span.start + sent as u64;
        }

        // Wait for the slowest constraint: this response's own pace, the
        // origin's shared capacity, and the client link's shared capacity.
        let own = jitter_factor(self.jitter, self.stream.wrapping_add(1))
            * jitter_factor(self.flow_jitter, self.stream.wrapping_add(1).wrapping_mul(0x2545_F491_4F6C_DD1D));
        let shared = jitter_factor(self.jitter, 0);
        let mut wait = match &self.own_pace {
            Some((bucket, rate)) => bucket.reserve(piece.len(), *rate * own),
            None => Duration::ZERO,
        };
        if let Some(ss) = &self.slow_start {
            wait = wait.max(ss.bucket.reserve(piece.len(), ss.rate()));
        }
        if let (Some(bucket), Some((_, bps))) = (&self.collapsed, self.collapse) {
            wait = wait.max(bucket.reserve(piece.len(), bps));
        }
        let active = self.guard.active();
        for p in &self.pacers {
            let base = match &p.live {
                Some((behaviour, ip)) => behaviour
                    .lock()
                    .unwrap()
                    .link_capacity_by_source
                    .iter()
                    .find(|(source, _)| source == ip)
                    .map_or(p.base_bps, |(_, bps)| *bps as f64),
                None => p.base_bps,
            };
            let rate = match p.contention {
                Some((knee, penalty)) if active > knee => base / (1.0 + penalty * (active - knee) as f64),
                _ => base,
            };
            wait = wait.max(p.bucket.reserve(piece.len(), rate * shared));
        }
        if !wait.is_zero() {
            self.sleep = Some(Box::pin(tokio::time::sleep(wait)));
        }
        Poll::Ready(Some(Ok(Frame::data(piece))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_route_answers_with_the_headers_it_was_given() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut b = Behaviour::serving(Bytes::from_static(b"file"));
        let mut denied = Route::new("/denied", "text/html", "no").with_header("WWW-Authenticate", "Basic realm=\"files\"");
        denied.status = 403;
        b.routes = vec![Route::new("/page", "text/html", "<p>wait</p>").with_header("Refresh", "5; url=/file"), denied];
        let origin = TestOrigin::start(b).await.unwrap();
        for (path, status, header) in [("/page", "200", "refresh: 5; url=/file"), ("/denied", "403", "www-authenticate: Basic realm=\"files\"")] {
            let mut s = tokio::net::TcpStream::connect(origin.addr()).await.unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            let lower = out.to_ascii_lowercase();
            assert!(out.starts_with(&format!("HTTP/1.1 {status}")), "{out}");
            assert!(lower.contains(&header.to_ascii_lowercase()), "{path}: {out}");
        }
    }

    /// `max_concurrent` is checked and counted in one step (81): requests
    /// arriving together are each served or refused, and never more than the
    /// limit are served at once. Checked first and counted only once the body
    /// was made, two arriving together both passed one below the limit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn max_concurrent_holds_for_requests_arriving_together() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const LIMIT: usize = 2;
        const AT_ONCE: usize = 24;
        let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
        // A served range lasts about a tenth of a second.
        b.throttle_bps = Some(256 * 1024);
        b.max_concurrent = Some(LIMIT);
        let origin = TestOrigin::start(b).await.unwrap();
        let (mut served, mut refused) = (0, 0);
        for _ in 0..8 {
            // Every connection made first, then every request sent together.
            let gate = Arc::new(tokio::sync::Barrier::new(AT_ONCE));
            let mut asks = Vec::new();
            for _ in 0..AT_ONCE {
                let mut s = tokio::net::TcpStream::connect(origin.addr()).await.unwrap();
                let gate = gate.clone();
                asks.push(tokio::spawn(async move {
                    gate.wait().await;
                    s.write_all(b"GET /file HTTP/1.1\r\nHost: x\r\nRange: bytes=0-24575\r\nConnection: close\r\n\r\n").await.unwrap();
                    let mut out = Vec::new();
                    let _ = s.read_to_end(&mut out).await;
                    out.starts_with(b"HTTP/1.1 206")
                }));
            }
            for a in asks {
                if a.await.unwrap() {
                    served += 1;
                } else {
                    refused += 1;
                }
            }
        }
        assert!(served >= 8 && refused > 0, "served {served}, refused {refused}");
        let peak = origin.stats().peak_concurrency();
        assert!(peak <= LIMIT, "{peak} responses at once under max_concurrent {LIMIT}");
    }

    /// `collapse_at`: the one response carrying the offset runs at full speed
    /// up to it and trickles after it; a second response carrying it is not
    /// slowed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn collapse_at_slows_one_response_from_its_offset_on() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
        b.collapse_at = Some((100 * 1024, 20_000));
        let origin = TestOrigin::start(b).await.unwrap();
        let fetch = |range: &'static str| {
            let addr = origin.addr();
            async move {
                let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                let asked = Instant::now();
                s.write_all(format!("GET /file HTTP/1.1\r\nHost: x\r\nRange: bytes={range}\r\nConnection: close\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut out = Vec::new();
                s.read_to_end(&mut out).await.unwrap();
                (asked.elapsed(), out.len())
            }
        };
        // 30 KiB past the offset at 20 kB/s: about 1.5 s.
        let (slow, got) = fetch("90112-133119").await;
        assert!(got > 42 * 1024, "the whole 42 KiB range and its head arrived: {got}");
        assert!(slow >= Duration::from_millis(1200), "the collapsed part trickled: {slow:?}");
        assert_eq!(origin.stats().collapsed_responses.load(Ordering::Relaxed), 1);
        let (fast, _) = fetch("90112-133119").await;
        assert!(fast < Duration::from_millis(500), "only one response collapses: {fast:?}");
        assert_eq!(origin.stats().collapsed_responses.load(Ordering::Relaxed), 1);
    }

    /// `more_collapses`: each offset slows the first response to reach it,
    /// so two flows of one download can both collapse; a second response
    /// over an offset already taken is not slowed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn more_collapses_slow_one_response_per_offset() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
        b.more_collapses = vec![(40 * 1024, 20_000), (180 * 1024, 20_000)];
        let origin = TestOrigin::start(b).await.unwrap();
        let fetch = |range: &'static str| {
            let addr = origin.addr();
            async move {
                let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                let asked = Instant::now();
                s.write_all(format!("GET /file HTTP/1.1\r\nHost: x\r\nRange: bytes={range}\r\nConnection: close\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                let mut out = Vec::new();
                s.read_to_end(&mut out).await.unwrap();
                (asked.elapsed(), out.len())
            }
        };
        // Both at once, each over its own offset, 30 KiB past it: both trickle.
        let ((first, _), (second, _)) = tokio::join!(fetch("30720-71679"), fetch("174080-215039"));
        assert!(first >= Duration::from_millis(1200) && second >= Duration::from_millis(1200), "{first:?} {second:?}");
        assert_eq!(origin.stats().collapsed_responses.load(Ordering::Relaxed), 2);
        let (again, _) = fetch("30720-71679").await;
        assert!(again < Duration::from_millis(500), "an offset collapses once: {again:?}");
        assert_eq!(origin.stats().collapsed_responses.load(Ordering::Relaxed), 2);
    }

    /// `gone_after_bytes` is one budget for the whole origin: two responses
    /// sending at once share it, both are cut when it is spent, and the next
    /// request is told the file is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_origin_that_goes_away_serves_its_budget_over_all_responses_then_404() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const BUDGET: u64 = 64 * 1024;
        let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
        // Slow enough that one response's burst (one 16 KiB chunk) cannot
        // take the whole budget before the other starts.
        b.throttle_bps = Some(256 * 1024);
        b.gone_after_bytes = Some(BUDGET);
        let origin = TestOrigin::start(b).await.unwrap();
        async fn get(addr: std::net::SocketAddr) -> (String, usize) {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(b"GET /file HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 16 * 1024];
            // A cut connection ends in a reset or an early close; either way
            // what arrived before it is what was served.
            while let Ok(n) = s.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            let head_end = got.windows(4).position(|w| w == b"\r\n\r\n").map_or(got.len(), |p| p + 4);
            (String::from_utf8_lossy(&got[..head_end]).into_owned(), got.len() - head_end)
        }
        let (a, b) = tokio::join!(get(origin.addr()), get(origin.addr()));
        assert!(a.0.starts_with("HTTP/1.1 200") && b.0.starts_with("HTTP/1.1 200"), "{} / {}", a.0, b.0);
        assert!(a.1 > 0 && b.1 > 0, "both responses sent part of the file: {} and {}", a.1, b.1);
        assert!((a.1 + b.1) as u64 <= BUDGET, "together no more than the budget: {} + {}", a.1, b.1);
        assert_eq!(origin.stats().gone_spent.load(Ordering::Relaxed), BUDGET);
        // A body's life is recorded when the server drops it, just after the cut.
        let deadline = Instant::now() + Duration::from_secs(5);
        while origin.stats().lives().len() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(origin.stats().lives().iter().map(|l| l.sent).sum::<u64>(), BUDGET, "the origin sent exactly its budget");
        let (after, body) = get(origin.addr()).await;
        assert!(after.starts_with("HTTP/1.1 404") && body == 0, "gone afterwards: {after}");
    }

    /// Send `head`, then `body`, from `from` (127.0.0.1 if `None`), and read
    /// the answer's head: what the origin said without waiting for the rest.
    async fn send_from(addr: SocketAddr, from: Option<IpAddr>, head: &str, body: &[u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        if let Some(ip) = from {
            socket.bind(SocketAddr::new(ip, 0)).unwrap();
        }
        let mut s = socket.connect(addr).await.unwrap();
        s.write_all(head.as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        // Bounded, so an origin waiting for a body that never comes (one that
        // should have refused it first) fails the test instead of hanging it.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tokio::time::timeout_at(deadline.into(), s.read(&mut buf))
                .await
                .expect("no answer within 30 s")
                .unwrap();
            assert!(n > 0, "closed before an answer: {}", String::from_utf8_lossy(&got));
            got.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&got).to_ascii_lowercase()
    }

    async fn send(addr: SocketAddr, head: &str, body: &[u8]) -> String {
        send_from(addr, None, head, body).await
    }

    fn put_head(path: &str, len: usize) -> String {
        format!("PUT {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
    }

    fn sha256_hex(b: &[u8]) -> String {
        hex::encode(Sha256::digest(b))
    }

    const LOCAL: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upload_is_recorded_and_answered_with_the_hash_of_what_arrived() {
        let origin = TestOrigin::start(Behaviour::serving(Bytes::new())).await.unwrap();
        let body = Behaviour::pseudo_random(300 * 1024);
        let answer = send(origin.addr(), &put_head("/up/a.bin", body.len()), &body).await;
        assert!(answer.starts_with("http/1.1 201"), "{answer}");
        assert!(answer.contains(&format!("etag: \"{}\"", sha256_hex(&body))), "{answer}");
        let ups = origin.stats().uploads();
        assert_eq!(ups.len(), 1);
        let u = &ups[0];
        assert_eq!((u.method.as_str(), u.path.as_str(), u.source), ("PUT", "/up/a.bin", LOCAL));
        assert_eq!(u.declared_len, Some(body.len() as u64));
        assert_eq!(u.received, body.len() as u64);
        assert_eq!(u.sha256, sha256_hex(&body));
        assert!(u.complete && !u.chunked, "{u:?}");
        // A GET is still the file, as it always was.
        let get = send(origin.addr(), "GET /file HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", b"").await;
        assert!(get.starts_with("http/1.1 200"), "{get}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chunked_upload_is_recorded_as_chunked() {
        let origin = TestOrigin::start(Behaviour::serving(Bytes::new())).await.unwrap();
        let body = Behaviour::pseudo_random(100_000);
        let mut wire = Vec::new();
        for piece in body.chunks(7_000) {
            wire.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
            wire.extend_from_slice(piece);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\n\r\n");
        let head = "POST /up/b HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let answer = send(origin.addr(), head, &wire).await;
        assert!(answer.starts_with("http/1.1 201"), "{answer}");
        let u = origin.stats().uploads().pop().unwrap();
        assert_eq!(u.method, "POST");
        assert!(u.chunked && u.complete, "{u:?}");
        assert_eq!((u.declared_len, u.received), (None, body.len() as u64));
        assert_eq!(u.sha256, sha256_hex(&body));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upload_broken_off_is_recorded_with_what_arrived() {
        use tokio::io::AsyncWriteExt;
        let origin = TestOrigin::start(Behaviour::serving(Bytes::new())).await.unwrap();
        let body = Behaviour::pseudo_random(100_000);
        let mut s = tokio::net::TcpStream::connect(origin.addr()).await.unwrap();
        s.write_all(put_head("/up/c", body.len()).as_bytes()).await.unwrap();
        s.write_all(&body[..30_000]).await.unwrap();
        s.shutdown().await.unwrap();
        drop(s);
        let deadline = Instant::now() + Duration::from_secs(5);
        while origin.stats().uploads().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let u = origin.stats().uploads().pop().expect("the broken upload is recorded");
        assert!(!u.complete, "{u:?}");
        assert_eq!((u.declared_len, u.received), (Some(100_000), 30_000));
        assert_eq!(u.sha256, sha256_hex(&body[..30_000]));
        assert_eq!(origin.stats().upload_bytes_by_source()[&LOCAL], 30_000);
    }

    /// An upload link paces what the sink reads: N bytes at C bytes/s take at
    /// least about N/C, and two uploads from the one source share C.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upload_link_paces_the_bodies_it_reads() {
        const CAP: u64 = 1024 * 1024;
        const N: usize = 1024 * 1024;
        let mut b = Behaviour::serving(Bytes::new());
        b.upload_capacity_by_source = vec![(LOCAL, CAP)];
        let origin = TestOrigin::start(b).await.unwrap();
        let body = Behaviour::pseudo_random(N);
        let nominal = N as f64 / CAP as f64;

        let t = Instant::now();
        let answer = send(origin.addr(), &put_head("/up/one", N), &body).await;
        let one = t.elapsed().as_secs_f64();
        assert!(answer.starts_with("http/1.1 201"), "{answer}");
        assert!(one >= 0.7 * nominal, "one upload of N at C took {one:.3}s, nominal {nominal:.3}s");

        let (head_a, head_b) = (put_head("/up/two-a", N), put_head("/up/two-b", N));
        let t = Instant::now();
        let (x, y) = tokio::join!(send(origin.addr(), &head_a, &body), send(origin.addr(), &head_b, &body));
        let two = t.elapsed().as_secs_f64();
        assert!(x.starts_with("http/1.1 201") && y.starts_with("http/1.1 201"), "{x} / {y}");
        assert!(two >= 0.7 * 2.0 * nominal, "two uploads sharing C took {two:.3}s, nominal {:.3}s", 2.0 * nominal);
        assert_eq!(origin.stats().upload_bytes_by_source()[&LOCAL], 3 * N as u64);
        assert!(origin.stats().uploads().iter().all(|u| u.complete && u.sha256 == sha256_hex(&body)));
    }

    /// `force_status` with `retry_after_secs` answers an upload before
    /// reading its body: the body here is never sent at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_busy_origin_answers_an_upload_with_retry_after_before_its_body() {
        for code in [429u16, 503] {
            let mut b = Behaviour::serving(Bytes::new());
            b.force_status = Some(code);
            b.retry_after_secs = Some(7);
            let origin = TestOrigin::start(b).await.unwrap();
            let answer = send(origin.addr(), &put_head("/up/busy", 10_000_000), b"").await;
            assert!(answer.starts_with(&format!("http/1.1 {code}")), "{answer}");
            assert!(answer.contains("retry-after: 7"), "{answer}");
            assert!(origin.stats().uploads().is_empty());
            assert!(origin.stats().upload_bytes_by_source().is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upload_token_expires_after_its_ttl() {
        const TTL: Duration = Duration::from_secs(1);
        let mut b = Behaviour::serving(Bytes::new());
        b.upload_token_ttl = Some(TTL);
        let origin = TestOrigin::start(b).await.unwrap();
        let started = Instant::now();
        let before = send(origin.addr(), &put_head("/up/early", 4), b"abcd").await;
        assert!(started.elapsed() < TTL, "the first upload must land inside the TTL");
        assert!(before.starts_with("http/1.1 201"), "{before}");
        tokio::time::sleep(TTL + Duration::from_millis(200)).await;
        // Answered from the headers alone, like any refusal.
        let after = send(origin.addr(), &put_head("/up/late", 10_000_000), b"").await;
        assert!(after.starts_with("http/1.1 401"), "{after}");
        assert!(after.contains("www-authenticate: bearer error=\"invalid_token\""), "{after}");
        assert_eq!(origin.stats().uploads().len(), 1, "the refused upload read nothing");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn upload_bytes_are_counted_per_source_address() {
        let origin = TestOrigin::start(Behaviour::serving(Bytes::new())).await.unwrap();
        let other: IpAddr = "127.0.0.2".parse().unwrap();
        for (from, len) in [(LOCAL, 1_000), (other, 2_000), (other, 1_000)] {
            let body = Behaviour::pseudo_random(len);
            let answer = send_from(origin.addr(), Some(from), &put_head("/up/s", len), &body).await;
            assert!(answer.starts_with("http/1.1 201"), "{answer}");
        }
        let by_source = origin.stats().upload_bytes_by_source();
        assert_eq!(by_source, [(LOCAL, 1_000), (other, 3_000)].into_iter().collect());
        let sources: Vec<IpAddr> = origin.stats().uploads().iter().map(|u| u.source).collect();
        assert_eq!(sources, vec![LOCAL, other, other]);
    }

    #[test]
    fn range_parsing_covers_the_forms_clients_send() {
        assert_eq!(parse_range("bytes=0-1023", 4096), Some((0, 1023)));
        assert_eq!(parse_range("bytes=1024-", 4096), Some((1024, 4095)));
        assert_eq!(parse_range("bytes=-512", 4096), Some((3584, 4095)));
        assert_eq!(parse_range("bytes=0-0", 4096), Some((0, 0)));
        // Inverted and multi-range are refused.
        assert_eq!(parse_range("bytes=500-100", 4096), None);
        assert_eq!(parse_range("bytes=0-10,20-30", 4096), None);
        assert_eq!(parse_range("items=0-10", 4096), None);
    }

    #[test]
    fn pseudo_random_is_deterministic_and_incompressible_enough() {
        let a = Behaviour::pseudo_random(4096);
        let b = Behaviour::pseudo_random(4096);
        assert_eq!(a, b, "must be reproducible across runs");
        // A constant-byte buffer would make misplaced ranges invisible.
        let distinct: std::collections::HashSet<u8> = a.iter().copied().collect();
        assert!(distinct.len() > 200, "only {} distinct bytes", distinct.len());
    }
}

/// The HTTP/3 side of a [`TestOrigin`]: QUIC on the TCP listener's port,
/// every request answered by the same [`handle`] as TCP.
mod h3_server {
    use super::*;

    pub(super) fn listen(
        addr: SocketAddr,
        cfg: quinn::ServerConfig,
        endpoint_cfg: quinn::EndpointConfig,
        behaviour: Arc<Mutex<Behaviour>>,
        stats: Arc<Stats>,
        capacity: Arc<Capacity>,
    ) -> std::io::Result<quinn::Endpoint> {
        let socket = std::net::UdpSocket::bind(addr)?;
        if let Ok(state) = quinn::udp::UdpSocketState::new((&socket).into()) {
            let _ = state.set_recv_buffer_size((&socket).into(), 4 << 20);
            let _ = state.set_send_buffer_size((&socket).into(), 4 << 20);
        }
        let endpoint = quinn::Endpoint::new(endpoint_cfg, Some(cfg), socket, Arc::new(quinn::TokioRuntime))?;
        let accepting = endpoint.clone();
        tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                let (behaviour, stats, capacity) = (behaviour.clone(), stats.clone(), capacity.clone());
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    let peer = conn.remote_address();
                    *stats.connections.lock().unwrap().entry(peer.ip()).or_insert(0) += 1;
                    stats.h3_connections.fetch_add(1, Ordering::Relaxed);
                    let quic = conn.clone();
                    let sent = Arc::new(AtomicU64::new(0));
                    let Ok(mut h3c) = h3::server::Connection::<_, Bytes>::new(h3_quinn::Connection::new(conn)).await else { return };
                    let life = Arc::new(ConnLife::new());
                    let conn_auth = Arc::new(Mutex::new(windows_auth::ConnState::default()));
                    while let Ok(Some(resolver)) = h3c.accept().await {
                        let (behaviour, stats, capacity, life, conn_auth) = (behaviour.clone(), stats.clone(), capacity.clone(), life.clone(), conn_auth.clone());
                        let (quic, sent) = (quic.clone(), sent.clone());
                        tokio::spawn(async move {
                            let Ok((req, mut stream)) = resolver.resolve_request().await else { return };
                            stats.h3_requests.fetch_add(1, Ordering::Relaxed);
                            // The request body stays on `stream`, unread.
                            let req = req.map(|()| http_body_util::Empty::<Bytes>::new());
                            let lose_at = behaviour.lock().unwrap().h3_lose_connection_after_bytes;
                            let Ok(resp) = handle(req, behaviour, stats.clone(), capacity, peer, conn_auth, life).await;
                            let (mut parts, mut body) = resp.into_parts();
                            for name in ["connection", "keep-alive", "transfer-encoding", "upgrade"] {
                                parts.headers.remove(name);
                            }
                            if stream.send_response(Response::from_parts(parts, ())).await.is_err() {
                                return;
                            }
                            while let Some(frame) = body.frame().await {
                                match frame {
                                    Ok(f) => {
                                        if let Ok(d) = f.into_data() {
                                            let len = d.len() as u64;
                                            if stream.send_data(d).await.is_err() {
                                                return;
                                            }
                                            let so_far = sent.fetch_add(len, Ordering::Relaxed) + len;
                                            if lose_at.is_some_and(|n| so_far >= n) && stats.h3_lost_mid_body.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                                                quic.close(0u32.into(), b"lost mid-body (test)");
                                                return;
                                            }
                                        }
                                    }
                                    // A body the behaviour breaks off: the stream is reset.
                                    Err(_) => {
                                        stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
                                        return;
                                    }
                                }
                            }
                            let _ = stream.finish().await;
                        });
                    }
                });
            }
        });
        Ok(endpoint)
    }
}

/// What an origin answering HTTP/3 on `port` says on its TCP responses.
/// What an HTTP/3 origin's QUIC side offers ([`TestOrigin::start_tls_h3_offering`]).
/// The default is a real HTTP/3 origin's: `h3`, over the QUIC versions quinn
/// speaks.
#[derive(Debug, Clone)]
pub struct QuicOffer {
    /// The TLS application protocols the QUIC side agrees to.
    pub alpn: Vec<Vec<u8>>,
    /// The only QUIC versions it speaks (`None`: quinn's own list).
    pub versions: Option<Vec<u32>>,
}

impl Default for QuicOffer {
    fn default() -> Self {
        Self { alpn: vec![b"h3".to_vec()], versions: None }
    }
}

fn h3_alt_svc(port: u16) -> String {
    format!("h3=\":{port}\"; ma=3600")
}
