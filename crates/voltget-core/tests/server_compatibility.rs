// SPDX-License-Identifier: AGPL-3.0-only
//! Server compatibility through the real download path (V1 master P3):
//! a non-ASCII `Content-Disposition` sent as raw bytes (ENG-038), a body
//! compressed although the file's own bytes were asked for (ENG-036), a
//! `503` that names no wait (ENG-010), and a dual-stack host whose IPv6
//! path fails (ENG-048).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::RequestContext;
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(994),
        ipv6_if_index: 994,
        name: "OnlyLink".into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })]
}

struct Out(PathBuf);

impl Out {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("voltget-compat-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&p));
        Self(p)
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() }
}

async fn download(b: Behaviour, tag: &str) -> (Out, voltget_core::Result<voltget_core::session::DownloadSummary>) {
    let o = TestOrigin::start(b).await.unwrap();
    let out = Out::new(tag);
    let req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        match DownloadSession::prepare(req, cfg(), link()).await {
            Ok(s) => s.run(|_| {}).await,
            Err(e) => Err(e),
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{tag}: hung"));
    (out, result)
}

// ── ENG-038 ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_raw_utf8_content_disposition_name_reaches_the_probe() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(4096));
    b.content_disposition = Some("attachment; filename=\"تقرير 2026.pdf\"".into());
    let o = TestOrigin::start(b).await.unwrap();
    let transport = voltget_core::session::Transport::new(&link(), &Default::default()).unwrap();
    let (probed, _, _) = voltget_core::session::probe_http_at_once(transport.clients(), &o.file_url(), &RequestContext::default())
        .await
        .unwrap();
    assert_eq!(probed.suggested_file_name.as_deref(), Some("تقرير 2026.pdf"));

    o.set(|b| b.content_disposition = Some("attachment; filename=\"資料.zip\"".into()));
    let (probed, _, _) = voltget_core::session::probe_http_at_once(transport.clients(), &o.file_url(), &RequestContext::default())
        .await
        .unwrap();
    assert_eq!(probed.suggested_file_name.as_deref(), Some("資料.zip"));
}

// ── ENG-036 ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_compressed_body_is_never_written_as_the_file() {
    // Labelled from the probe on, ranged: refused before anything is written.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(3 * 1024 * 1024));
    b.content_encoding = Some("gzip".into());
    let (out, result) = download(b, "gzip-all").await;
    assert!(matches!(result, Err(Error::EncodedBody(ref c)) if c == "gzip"), "{result:?}");
    assert!(!out.0.exists(), "nothing took the file's name");

    // The probe plain, the ranges after it compressed: refused there too.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(3 * 1024 * 1024));
    b.content_encoding = Some("br".into());
    b.content_encoding_after = 1;
    let (out, result) = download(b, "br-ranges").await;
    assert!(matches!(result, Err(Error::EncodedBody(ref c)) if c == "br"), "{result:?}");
    assert!(!out.0.exists(), "nothing took the file's name");

    // One stream (no ranges), compressed after the probe.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
    b.support_ranges = false;
    b.content_encoding = Some("deflate".into());
    b.content_encoding_after = 1;
    let (out, result) = download(b, "deflate-stream").await;
    assert!(matches!(result, Err(Error::EncodedBody(ref c)) if c == "deflate"), "{result:?}");
    assert!(!out.0.exists(), "nothing took the file's name");

    // Refused, not retried: the server's configuration does not change.
    assert!(Error::EncodedBody("gzip".into()).is_fatal());
}

#[tokio::test]
async fn a_coding_that_names_the_files_own_format_or_no_transform_is_downloaded_exactly() {
    for (tag, coding, disposition) in [
        // Apache's `AddEncoding x-gzip .gz`: the bytes are the `.tar.gz`.
        ("tar-gz", "x-gzip", Some("attachment; filename=\"release.tar.gz\"")),
        ("zst", "zstd", Some("attachment; filename=\"image.zst\"")),
        // Labels that transform nothing.
        ("identity", "identity", None),
        ("junk", "binary", None),
    ] {
        let body = Behaviour::pseudo_random(2 * 1024 * 1024 + 7);
        let mut b = Behaviour::serving(body.clone());
        b.content_encoding = Some(coding.into());
        b.content_disposition = disposition.map(str::to_string);
        let (out, result) = download(b, tag).await;
        result.unwrap_or_else(|e| panic!("{tag}: {e}"));
        assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "{tag}: not the origin's bytes");
    }
}

// ── ENG-010 ────────────────────────────────────────────────────────────────

/// The download's first ranged requests (after the probe, request 1) are
/// answered `status`, with `Retry-After` when given; every later one is
/// served.
async fn through_a_burst(status: u16, retry_after: Option<u64>, tag: &str) -> voltget_core::session::DownloadSummary {
    let body = Behaviour::pseudo_random(8 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(20_000_000);
    b.status_for_requests = Some((2..5, status));
    b.retry_after_secs = retry_after;
    let (out, result) = download(b, tag).await;
    let summary = result.unwrap_or_else(|e| panic!("{tag}: {e}"));
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "{tag}: not the origin's bytes");
    summary
}

/// P0: the probe itself is told `Retry-After: 18446744073709551615`. Adding
/// that to an `Instant` panicked (the release build aborts on a panic). Now
/// the download ends at once with the longest wait the engine reads, and
/// the next download in the same process completes.
#[tokio::test]
async fn an_absurd_retry_after_on_the_probe_ends_the_download_and_nothing_else() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024 * 1024));
    b.status_for_requests = Some((1..2, 429));
    b.retry_after_secs = Some(u64::MAX);
    let (_, result) = download(b, "probe-absurd-retry-after").await;
    match result {
        Err(voltget_core::Error::ThrottledTooLong { status, retry_after }) => {
            assert_eq!(status, 429);
            assert_eq!(retry_after, Duration::from_secs(366 * 24 * 60 * 60), "read as the longest wait");
        }
        other => panic!("expected the wait, got {other:?}"),
    }
    let body = Behaviour::pseudo_random(1024 * 1024);
    let (out, result) = download(Behaviour::serving(body.clone()), "after-probe-absurd").await;
    result.expect("an unaffected download completes");
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref());
}

#[tokio::test]
async fn a_bare_503_burst_is_an_overload_not_a_refusal() {
    let summary = through_a_burst(503, None, "bare-503").await;
    assert!(summary.boost.errors > 0, "the burst was met: {:?}", summary.boost.errors);
    assert_eq!(summary.boost.throttle_events, 0, "a bare 503 is no refusal for Volt Boost");
}

/// One download long enough for Volt Boost to judge levels: 24 MiB at
/// 6 MB/s, its first ranged requests answered `burst` when given.
async fn judged_by_volt_boost(burst: Option<u16>, tag: &str) -> voltget_core::session::DownloadSummary {
    let body = Behaviour::pseudo_random(24 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(6_000_000);
    b.status_for_requests = burst.map(|status| (2..5, status));
    let (out, result) = download(b, tag).await;
    let summary = result.unwrap_or_else(|e| panic!("{tag}: {e}"));
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "{tag}: not the origin's bytes");
    summary
}

/// ENG-010: against a control (the same download, nothing refused), a bare
/// 503 burst leaves Volt Boost alone: no level is cut for errors, refusals or
/// unanswered requests on any link, no level is remembered as refused, and
/// the peak is not lower.
#[tokio::test]
async fn a_bare_503_burst_cuts_no_level_against_a_clean_control() {
    use voltget_core::scheduler::boost::Why;
    let cuts = |s: &voltget_core::session::DownloadSummary| {
        s.boost
            .decisions
            .iter()
            .filter(|d| d.to < d.from && matches!(d.why, Why::Throttled | Why::Errors | Why::Unanswered))
            .map(|d| format!("{:?} {}->{} at {:?}", d.why, d.from, d.to, d.at))
            .collect::<Vec<_>>()
    };
    let control = judged_by_volt_boost(None, "bare-503-control").await;
    let burst = judged_by_volt_boost(Some(503), "bare-503-burst").await;
    println!(
        "control: peak {} decisions {} | burst: peak {} decisions {} errors {}",
        control.boost.peak_connections,
        control.boost.decisions.len(),
        burst.boost.peak_connections,
        burst.boost.decisions.len(),
        burst.boost.errors
    );
    assert!(!control.boost.decisions.is_empty(), "the control was long enough for Volt Boost to judge");
    assert!(burst.boost.errors > 0, "the burst was met");
    assert_eq!(cuts(&control), Vec::<String>::new(), "the control itself was cut");
    assert_eq!(cuts(&burst), Vec::<String>::new(), "a bare 503 burst cut Volt Boost's level");
    assert!(burst.boost.learned.values().all(|l| l.refused_above.is_none()), "a bare 503 remembered as a refusal: {:?}", burst.boost.learned);
    assert_eq!(burst.boost.throttle_events, 0);
    assert!(
        burst.boost.peak_connections >= control.boost.peak_connections,
        "peak {} against the control's {}",
        burst.boost.peak_connections,
        control.boost.peak_connections
    );
}

#[tokio::test]
async fn a_503_with_retry_after_is_still_a_refusal() {
    let summary = through_a_burst(503, Some(1), "503-retry-after").await;
    assert!(summary.boost.throttle_events > 0, "a 503 with Retry-After is the origin's answer");
}

// ── ENG-048 ────────────────────────────────────────────────────────────────

/// A dual-stack adapter: loopback in both families.
fn dual_stack() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(995),
        ipv6_if_index: 1,
        name: "DualStack".into(),
        description: "synthetic dual-stack test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec!["::1".parse().unwrap()],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

async fn get(client: &voltget_core::net::InterfaceClient, url: &str) -> voltget_core::Result<()> {
    use http_body_util::BodyExt;
    let mut req = http::Request::get(url).body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    req.extensions_mut().insert(voltget_core::net::context::LocalDestinations::Allow);
    let r = client.send(req).await?;
    let _ = r.response.into_body().collect().await;
    Ok(())
}

/// `localhost` names `::1` and `127.0.0.1`; the origin listens on IPv4 only.
/// The first connection gets through on IPv4 however the IPv6 attempt ends,
/// and remembers it: the next one on this adapter goes there first, with one
/// connection (the sequential loop tried `::1` first every time).
#[tokio::test]
async fn the_family_that_connected_is_tried_first_next_time() {
    // A test name where the resolver can be told its answer, so that the
    // machine's own hosts file does not decide whether this is measured.
    #[cfg(feature = "test-dns-faults")]
    let host = {
        let host = "both-families.voltget.test";
        voltget_core::net::client::test_dns::answer_for(host, vec!["::1".parse().unwrap(), "127.0.0.1".parse().unwrap()], Duration::from_secs(60));
        host
    };
    #[cfg(not(feature = "test-dns-faults"))]
    let host = "localhost";
    #[cfg(not(feature = "test-dns-faults"))]
    let resolved: Vec<std::net::SocketAddr> = std::net::ToSocketAddrs::to_socket_addrs(&(host, 80)).map(|a| a.collect()).unwrap_or_default();
    // Not a skip (ENG-048): a machine where this cannot be measured fails and
    // says why, rather than passing having measured nothing.
    #[cfg(not(feature = "test-dns-faults"))]
    assert!(
        resolved.iter().any(|a| a.is_ipv6()) && resolved.iter().any(|a| a.is_ipv4()),
        "localhost must resolve to both families for this test; here: {resolved:?}"
    );
    let o = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(4096))).await.unwrap();
    let url = format!("http://{host}:{}/file", o.addr().port());
    let client = || {
        let tls = voltget_core::net::tls::client_config().unwrap();
        voltget_core::net::InterfaceClient::new(dual_stack(), tls, Default::default(), Arc::new(std::sync::atomic::AtomicU64::new(0)))
    };

    let first = client();
    let t0 = std::time::Instant::now();
    get(&first, &url).await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(1), "IPv4 waited for IPv6 to give up: {:?}", t0.elapsed());
    assert!(first.connections_opened() <= 2, "{}", first.connections_opened());

    let second = client();
    get(&second, &url).await.unwrap();
    assert_eq!(second.connections_opened(), 1, "the address that connected is tried first");
}
