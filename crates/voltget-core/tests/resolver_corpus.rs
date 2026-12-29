// SPDX-License-Identifier: AGPL-3.0-only
//! Universal Resolver V3: the generic compatibility corpus, local only.
//!
//! Every hit class the resolver knows, reproduced by shape on the test
//! origin and in static pages (`tests/fixtures/resolver/`), none of them a
//! real site: a redirect chain to a signed link, an interstitial that
//! refreshes to an unnamed link, a file declared only in structured data, a
//! JavaScript-only page, a human check, a POST-only download form, a
//! sign-in challenge, a signed link that expires and is refreshed from its
//! page; and the browser-assisted stage, where what the browser saw succeed
//! is verified and used, in memory, for its own download only. Then the
//! variants: `Refresh`-header interstitials and their chains (served by a
//! small static origin, the test origin sets no such header), JSON-LD
//! `@graph`, video and dataset shapes, an application shell, a POST form
//! labelled by its button, a human check among links, a link that says when
//! it expires and its proactive-refresh plan. Last, `contract_v3`: every
//! public item of the V3 contract used the way its consumers use it.
//!
//! No live host, no CAPTCHA, DRM or sign-in is answered or bypassed. Its own
//! test binary: the log is captured process-wide and every test checks it
//! holds no link, token or cookie.

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::RequestContext;
use voltget_core::net::InterfaceClient;
use voltget_core::source::page;
use voltget_core::source::{contract, expiry};
use voltget_core::source::{BrowserEvidence, Confidence, EvidenceMethod, Need, Relation, ResolveError, UniversalResolver};
use voltget_testserver::{Behaviour, Route, TestOrigin};

const MIB: usize = 1024 * 1024;
const ID: &str = "Ab12cd34";
const NAME: &str = "report-2026.zip";
const CANONICAL: &str = "/s/Ab12cd34/report-2026.zip";

const INTERSTITIAL: &str = include_str!("fixtures/resolver/interstitial-refresh.html");
const STRUCTURED: &str = include_str!("fixtures/resolver/structured-data.html");
const SCRIPT_ONLY: &str = include_str!("fixtures/resolver/script-only.html");
const HUMAN_CHECK: &str = include_str!("fixtures/resolver/human-check.html");
const POST_ONLY: &str = include_str!("fixtures/resolver/post-only.html");
const EXPIRING: &str = include_str!("fixtures/resolver/expiring-link.html");

// ── the log, captured ──────────────────────────────────────────────────────

fn log_buffer() -> &'static Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || Capture(sink.clone()))
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one subscriber per test binary");
        buf
    })
}

struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn log_text() -> String {
    String::from_utf8_lossy(&log_buffer().lock().unwrap()).into_owned()
}

/// No link, token, identifier, cookie or address anywhere in the log.
fn assert_log_is_clean(origin: &TestOrigin) {
    let log = log_text();
    let port = format!(":{}", origin.addr().port());
    for needle in ["http://", "127.0.0.1", port.as_str(), ID, "signature=", "sig=", "SIGNED-SECRET", "BROWSER-COOKIE", "/s/", "/cdn/", "/go/", "/media/"] {
        assert!(!log.contains(needle), "the log contains {needle:?}:\n{log}");
    }
}

// ── fixtures ───────────────────────────────────────────────────────────────

fn client() -> InterfaceClient {
    let iface = Arc::new(NetInterface {
        id: InterfaceId::new(1),
        ipv6_if_index: 1,
        name: "Solo".to_string(),
        description: "synthetic test adapter".to_string(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    });
    let tls = voltget_core::net::tls::client_config().unwrap();
    InterfaceClient::new(iface, tls, Default::default(), Arc::new(AtomicU64::new(1)))
}

fn html(path: &str, body: &str) -> Route {
    Route::new(path, "text/html; charset=utf-8", Bytes::from(body.to_string()))
}

/// `r`, answering with `code`.
fn status(code: u16, mut r: Route) -> Route {
    r.status = code;
    r
}

/// The file at every unrouted path (ranges and all), and `routes`.
async fn origin(size: usize, routes: Vec<Route>, tweak: impl FnOnce(&mut Behaviour)) -> TestOrigin {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.routes = routes;
    tweak(&mut b);
    TestOrigin::start(b).await.unwrap()
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

async fn resolve(o: &TestOrigin, path: &str, need: Need) -> Result<voltget_core::source::Resolved, ResolveError> {
    UniversalResolver::new(o.url(path)).resolve_through(&client(), &RequestContext::default(), need, &[]).await
}

// ── the static corpus ──────────────────────────────────────────────────────

/// Every page of the corpus, read by the scanner alone: what it offers and
/// what stands in its way, as each page's own header comment states.
#[test]
fn the_static_corpus_reads_as_its_classes_say() {
    let base: http::Uri = format!("https://share.example{CANONICAL}").parse().unwrap();
    let interstitial = page::scan(INTERSTITIAL, &base);
    assert!(interstitial.candidates.iter().any(|c| c.found == page::Found::Refresh && c.url == "https://share.example/go/7"));
    let structured = page::scan(STRUCTURED, &base);
    let declared = structured.candidates.iter().find(|c| c.url == format!("https://share.example/media/{ID}/{NAME}")).expect("the declared file");
    assert!(declared.found == page::Found::Json && declared.download_attr);
    let script = page::scan(SCRIPT_ONLY, &base);
    assert!(script.noscript && script.candidates.is_empty());
    let check = page::scan(HUMAN_CHECK, &base);
    assert!(check.human_check && !check.post_download_form);
    let post = page::scan(POST_ONLY, &base);
    assert!(post.post_download_form && !post.password_field);
    assert!(post.candidates.iter().all(|c| !c.url.contains("/file/")), "a form that posts is never a candidate");
    let expiring = page::scan(&EXPIRING.replace("{SIG}", "g1"), &base);
    assert!(expiring.candidates.iter().any(|c| c.url.ends_with("expires=4000000000&sig=g1") && c.marked));
}

// ── redirect chains and interstitials ──────────────────────────────────────

/// A chain of three redirects (302, 307, 303) to a signed link that says it
/// expires in five minutes: the link is taken, with high confidence, and
/// its expiry is known so it can be refreshed ahead of a refusal.
#[tokio::test]
async fn a_redirect_chain_to_a_signed_link_resolves_and_says_when_it_expires() {
    log_buffer();
    let signed = format!("/cdn/{ID}/{NAME}?expires={}&signature=SIGNED-SECRET", now() + 300);
    let o = origin(
        2 * MIB,
        vec![
            Route::redirect(format!("/get/{ID}"), "/hop/1"),
            status(307, Route::redirect("/hop/1", "/hop/2")),
            status(303, Route::redirect("/hop/2", signed)),
        ],
        |_| {},
    )
    .await;
    let r = resolve(&o, &format!("/get/{ID}"), Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), ("redirect", Confidence::High));
    let left = r.expires_in.expect("the link says when it expires");
    assert!(left <= Duration::from_secs(300) && left >= Duration::from_secs(240), "{left:?}");
    assert!(!format!("{r:?}").contains("SIGNED-SECRET"), "Debug never shows the link");
    assert_log_is_clean(&o);
}

/// An interstitial: "your download starts in 3 seconds", a meta refresh to
/// a link that names nothing of the file, an advert dressed as the download
/// beside it. The page's own refresh is where a browser goes: it is taken
/// with high confidence for a new download (it was medium, and refused,
/// before V3), and the advert is never even probed.
#[tokio::test]
async fn an_interstitial_refresh_is_followed_as_the_page_navigating() {
    log_buffer();
    let o = origin(
        2 * MIB,
        vec![
            html(CANONICAL, INTERSTITIAL),
            Route::redirect("/go/7", "/blob/7"),
            Route::new("/promo/Setup.exe", "application/octet-stream", Behaviour::pseudo_random(300 * 1024).slice(3..)),
        ],
        |_| {},
    )
    .await;
    let r = resolve(&o, CANONICAL, Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), ("landing_page", Confidence::High));
    assert!(r.url.ends_with("/blob/7"));
    assert_eq!(o.stats().path_hits("/promo/Setup.exe"), 0, "the advert was never probed");
    assert_log_is_clean(&o);
}

/// A file declared only in structured data (`application/ld+json`
/// `contentUrl`, relative): found, and taken with high confidence. A plain
/// script reading (before V3) found no link on this page at all.
#[tokio::test]
async fn a_file_declared_in_structured_data_is_found() {
    log_buffer();
    let o = origin(2 * MIB, vec![html(CANONICAL, STRUCTURED)], |_| {}).await;
    let r = resolve(&o, CANONICAL, Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), ("landing_page", Confidence::High));
    assert!(r.url.ends_with(&format!("/media/{ID}/{NAME}")));
    assert_log_is_clean(&o);
}

// ── what only a browser does ───────────────────────────────────────────────

/// A JavaScript-only page, a human check, a POST-only download form and a
/// sign-in challenge: each is named for what it is (before V3 the first
/// three were "no link"), nothing is submitted, and nothing is guessed.
#[tokio::test]
async fn pages_only_a_browser_can_get_through_are_named_and_never_forced() {
    log_buffer();
    let o = origin(
        MIB,
        vec![
            html("/s/js/report-2026.zip", SCRIPT_ONLY),
            html("/s/check/report-2026.zip", HUMAN_CHECK),
            html("/s/post/report-2026.zip", POST_ONLY),
            status(401, html("/s/login/report-2026.zip", "<html>sign in</html>")),
        ],
        |_| {},
    )
    .await;
    for (path, want) in [
        ("/s/js/report-2026.zip", ResolveError::ScriptRequired),
        ("/s/check/report-2026.zip", ResolveError::HumanCheck),
        ("/s/post/report-2026.zip", ResolveError::PostOnly),
        ("/s/login/report-2026.zip", ResolveError::AuthRequired),
    ] {
        let got = resolve(&o, path, Need::Certain).await.unwrap_err();
        assert_eq!(got, want, "{path}");
        assert!(got.needs_browser() && !got.is_transient(), "{path}: {got:?}");
    }
    assert_eq!(o.stats().path_hits("/verify") + o.stats().path_hits(&format!("/file/{ID}")), 0, "nothing was submitted");
    assert_log_is_clean(&o);
}

// ── expiring links ─────────────────────────────────────────────────────────

/// A page handing out a signed link whose signature has since changed: the
/// old link is refused (403) and never taken; reading the page again gives
/// the current one, which is. (Each reading of a page is two requests: the
/// first byte, then the page.)
#[tokio::test]
async fn an_expired_link_is_never_taken_and_the_page_gives_a_fresh_one() {
    log_buffer();
    let page_with = |sig: &str| Bytes::from(EXPIRING.replace("{SIG}", sig));
    let file = Behaviour::pseudo_random(MIB);
    let o = origin(
        16 * 1024,
        vec![
            Route::sequence(CANONICAL, "text/html; charset=utf-8", vec![page_with("g1"), page_with("g1"), page_with("g2")]),
            Route::new(format!("/cdn/{ID}/{NAME}"), "application/zip", file).requiring_query("expires=4000000000&sig=g2"),
        ],
        |_| {},
    )
    .await;
    assert_eq!(resolve(&o, CANONICAL, Need::Certain).await.unwrap_err(), ResolveError::NoLink, "the expired link is not the file");
    let r = resolve(&o, CANONICAL, Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), ("landing_page", Confidence::High));
    assert!(r.url.ends_with("sig=g2"));
    assert!(r.expires_in.is_some(), "the link says when it expires");
    assert_log_is_clean(&o);
}

// ── browser-assisted resolution ────────────────────────────────────────────

/// The canonical page is JavaScript-only, and the file is served only with
/// the browser's session cookie.
async fn script_only_origin(size: usize) -> TestOrigin {
    origin(size, vec![html(CANONICAL, SCRIPT_ONLY), html("/promo/landing", "<html><body>offer</body></html>")], |b| {
        b.require_cookie = Some("vg_session=BROWSER-COOKIE".into());
    })
    .await
}

fn evidence(o: &TestOrigin, size: usize) -> BrowserEvidence {
    BrowserEvidence::observed(&o.url(&format!("/cdn/{ID}/{NAME}?expires=4000000000&signature=SIGNED-SECRET")), EvidenceMethod::Get, Relation::Download)
        .unwrap()
        .started_from(Some(o.url(CANONICAL).as_str()))
        .referrer(Some(o.url(CANONICAL).as_str()))
        .cookie(Some("vg_session=BROWSER-COOKIE"))
        .unwrap()
        .response(Some("application/zip"), Some(size as u64))
}

/// Without the browser, a JavaScript-only page is named and left alone.
/// With what the browser saw succeed (its download of this file: the link,
/// its cookie, its length), the link is verified through the network and
/// taken first, with high confidence; the page is not even read; the
/// browser's cookie goes to the link's origin with the transfer.
#[tokio::test]
async fn the_browsers_download_resolves_what_a_page_hides_behind_its_script() {
    log_buffer();
    let size = 2 * MIB;
    let o = script_only_origin(size).await;
    let c = client();
    let ctx = RequestContext::default();
    let alone = UniversalResolver::new(o.url(CANONICAL));
    assert_eq!(alone.resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::ScriptRequired);
    assert!(o.stats().header_seen("cookie").is_none());
    let hits_before = o.stats().path_hits(CANONICAL);

    let assisted = UniversalResolver::new(o.url(CANONICAL)).browser(Some(evidence(&o, size)));
    let r = assisted.resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap();
    assert_eq!((r.stage, r.confidence), ("browser", Confidence::High));
    assert_eq!(o.stats().path_hits(CANONICAL), hits_before, "the browser's link was enough: the page was not read again");
    assert_eq!(o.stats().header_seen("cookie").as_deref(), Some("vg_session=BROWSER-COOKIE"));
    let transfer = assisted.transfer_context(&r, &ctx);
    let h = transfer.headers_for(&r.url.parse::<http::Uri>().unwrap()).unwrap();
    assert_eq!(h.get("cookie").unwrap(), "vg_session=BROWSER-COOKIE", "the transfer carries the browser's cookie to its own origin");
    assert!(alone.transfer_context(&r, &ctx).cookie.is_none(), "and nothing else does");
    assert!(log_text().contains("the browser's link was verified for this network"));
    assert_log_is_clean(&o);
}

/// Evidence that cannot be used is not, and says why in the log (never
/// what it was): out of its lifetime, not a `GET`, another length, a page
/// where the file was, or refused without the cookie. The page's own
/// verdict stands, unless the browser's says more (a `POST`).
#[tokio::test]
async fn evidence_that_cannot_be_trusted_is_never_used() {
    log_buffer();
    let size = MIB;
    let o = script_only_origin(size).await;
    let c = client();
    let ctx = RequestContext::default();
    let with = |ev: BrowserEvidence| UniversalResolver::new(o.url(CANONICAL)).browser(Some(ev));

    // Outlived its lifetime: not even asked.
    let expired = evidence(&o, size).good_for(Duration::ZERO);
    assert_eq!(with(expired).resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::ScriptRequired);
    assert!(o.stats().header_seen("cookie").is_none(), "an expired observation sent nothing");
    assert!(log_text().contains("outlived its lifetime"));

    // A form's POST: never repeated, and it says the most about the source.
    let posted = BrowserEvidence::observed(&o.url(&format!("/file/{ID}")), EvidenceMethod::Post, Relation::Download).unwrap();
    assert_eq!(with(posted).resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::PostOnly);
    assert_eq!(o.stats().path_hits(&format!("/file/{ID}")), 0);

    // Another length than the browser saw: another file.
    let longer = evidence(&o, size + 1);
    assert_eq!(with(longer).resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::ScriptRequired);
    assert!(log_text().contains("serves another length"));

    // A page where the file should be.
    let landing = BrowserEvidence::observed(&o.url("/promo/landing"), EvidenceMethod::Get, Relation::Download).unwrap();
    assert_eq!(with(landing).resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::ScriptRequired);
    assert!(log_text().contains("served a page, not the file"));

    // No cookie: the file's origin refuses, and the page's verdict stands.
    let bare = BrowserEvidence::observed(&o.url(&format!("/cdn/{ID}/{NAME}?expires=4000000000&signature=SIGNED-SECRET")), EvidenceMethod::Get, Relation::Download)
        .unwrap()
        .response(None, Some(size as u64));
    assert_eq!(with(bare).resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::ScriptRequired);
    assert!(log_text().contains("did not answer this network"));
    assert_log_is_clean(&o);
}

/// A request a page made for itself (not the browser's own download), with
/// no length to compare: medium. Enough to try against bytes already on
/// disk (each window is compared before a byte is written); not enough for
/// a new download, which is refused rather than guessed.
#[tokio::test]
async fn a_pages_own_request_is_medium_confidence() {
    log_buffer();
    let o = origin(MIB, vec![html(CANONICAL, SCRIPT_ONLY)], |_| {}).await;
    let c = client();
    let ctx = RequestContext::default();
    let seen = BrowserEvidence::observed(&o.url(&format!("/media/{ID}/part")), EvidenceMethod::Get, Relation::Subresource).unwrap().referrer(Some(o.url(CANONICAL).as_str()));
    let resolver = UniversalResolver::new(o.url(CANONICAL)).browser(Some(seen));
    assert_eq!(resolver.resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::LowConfidence);
    let r = resolver.resolve_through(&c, &ctx, Need::Verifiable, &[]).await.unwrap();
    assert_eq!((r.stage, r.confidence), ("browser", Confidence::Medium));
    // The link just turned away is never offered again.
    let excluded = resolver.resolve_through(&c, &ctx, Need::Verifiable, std::slice::from_ref(&r.url)).await.unwrap_err();
    assert_eq!(excluded, ResolveError::ScriptRequired);
    assert!(resolver.can_refresh(&o.url(CANONICAL)), "live evidence is something to refresh from");
    assert_log_is_clean(&o);
}

// ── a static origin, for what the test origin cannot answer with ───────────

/// One answer of the static origin: a status, headers, a body, and whether
/// it serves byte ranges (a file) or not (a page).
struct Answer {
    path: &'static str,
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Bytes,
    ranged: bool,
}

fn page_answer(path: &'static str, headers: Vec<(&'static str, String)>, body: &str) -> Answer {
    Answer { path, status: 200, headers: [vec![("content-type", "text/html; charset=utf-8".to_string())], headers].concat(), body: Bytes::from(body.to_string()), ranged: false }
}

fn file_answer(path: &'static str, body: Bytes) -> Answer {
    Answer { path, status: 200, headers: vec![("content-type", "application/octet-stream".to_string())], body, ranged: true }
}

fn redirect_answer(path: &'static str, to: &str) -> Answer {
    Answer { path, status: 302, headers: vec![("location", to.to_string())], body: Bytes::new(), ranged: false }
}

/// A local HTTP/1.1 origin serving fixed answers with any headers (the
/// `Refresh` header among them): one request per connection, a request
/// count per path. Loopback only.
struct StaticOrigin {
    addr: std::net::SocketAddr,
    hits: Arc<Mutex<Vec<String>>>,
}

impl StaticOrigin {
    async fn start(answers: Vec<Answer>) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let answers = Arc::new(answers);
        let hits = Arc::new(Mutex::new(Vec::new()));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let answers = answers.clone();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16 * 1024 {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let path = target.split('?').next().unwrap_or("/").to_string();
                    seen.lock().unwrap().push(path.clone());
                    let range = head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        let (a, b) = k.trim().eq_ignore_ascii_case("range").then_some(v.trim())?.strip_prefix("bytes=")?.split_once('-')?;
                        Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()))
                    });
                    let mut out = Vec::new();
                    match answers.iter().find(|a| a.path == path) {
                        None => out.extend_from_slice(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"),
                        Some(a) => {
                            let len = a.body.len();
                            let (status, body, range_header) = match range {
                                Some((start, end)) if a.ranged && a.status == 200 && start < len => {
                                    let end = end.unwrap_or(len - 1).min(len - 1);
                                    (206, a.body.slice(start..=end), Some(format!("bytes {start}-{end}/{len}")))
                                }
                                _ => (a.status, a.body.clone(), None),
                            };
                            out.extend_from_slice(format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n", body.len()).as_bytes());
                            if a.ranged {
                                out.extend_from_slice(b"accept-ranges: bytes\r\n");
                            }
                            if let Some(cr) = range_header {
                                out.extend_from_slice(format!("content-range: {cr}\r\n").as_bytes());
                            }
                            for (k, v) in &a.headers {
                                out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
                            }
                            out.extend_from_slice(b"\r\n");
                            out.extend_from_slice(&body);
                        }
                    }
                    let _ = sock.write_all(&out).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Self { addr, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn hits(&self, path: &str) -> usize {
        self.hits.lock().unwrap().iter().filter(|p| *p == path).count()
    }

    fn total(&self) -> usize {
        self.hits.lock().unwrap().len()
    }
}

async fn resolve_at(url: &str, need: Need) -> Result<voltget_core::source::Resolved, ResolveError> {
    UniversalResolver::new(url).resolve_through(&client(), &RequestContext::default(), need, &[]).await
}

/// No link, token, identifier or address in the log, for a static origin.
fn assert_log_is_clean_of(port: u16) {
    let log = log_text();
    let port = format!(":{port}");
    for needle in ["http://", "127.0.0.1", port.as_str(), ID, "Vd77xy01", "Signature=", "/s/", "/blob/", "/wait/", "/files/"] {
        assert!(!log.contains(needle), "the log contains {needle:?}:\n{log}");
    }
}

// ── Refresh-header interstitials and their chains ──────────────────────────

/// An interstitial with no markup to read at all, only a `Refresh` header to
/// a link that names nothing of the file: the header is the page navigating,
/// as a redirect does. High, for a new download.
#[tokio::test]
async fn a_refresh_header_interstitial_leads_to_the_file() {
    log_buffer();
    let o = StaticOrigin::start(vec![
        page_answer(CANONICAL, vec![("refresh", "2; url=/go/9".into())], "<html><body><p>Preparing your file</p></body></html>"),
        redirect_answer("/go/9", "/blob/9"),
        file_answer("/blob/9", Behaviour::pseudo_random(MIB)),
    ])
    .await;
    let r = resolve_at(&o.url(CANONICAL), Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), (contract::STAGE_LANDING_PAGE, Confidence::High));
    assert!(r.url.ends_with("/blob/9"));
    assert_log_is_clean_of(o.addr.port());
}

/// A chain of interstitials: a `Refresh` header to a page whose meta refresh
/// leads to a page whose `Refresh` header leads to the file. Each page of
/// the chain is probed and read once, and the file is taken with high
/// confidence.
#[tokio::test]
async fn a_chain_of_interstitials_is_followed_to_the_file() {
    log_buffer();
    let o = StaticOrigin::start(vec![
        page_answer(CANONICAL, vec![("refresh", "1; url=/wait/2".into())], "<html><body>Step 1</body></html>"),
        page_answer("/wait/2", vec![], r#"<html><head><meta http-equiv="refresh" content="1; url=/wait/3"></head><body>Step 2</body></html>"#),
        page_answer("/wait/3", vec![("refresh", "0; url=/blob/9".into())], "<html><body>Step 3</body></html>"),
        file_answer("/blob/9", Behaviour::pseudo_random(MIB)),
    ])
    .await;
    let r = resolve_at(&o.url(CANONICAL), Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), (contract::STAGE_LANDING_PAGE, Confidence::High));
    assert!(r.url.ends_with("/blob/9"));
    assert!(log_text().contains("the page refreshes to another page; reading it"));
    for step in ["/wait/2", "/wait/3"] {
        assert!(o.hits(step) <= 2, "{step}: probed, then read, no more ({} requests)", o.hits(step));
    }
    assert_log_is_clean_of(o.addr.port());
}

/// Interstitials that refresh to each other forever end on their own
/// budget, with no link and few requests; a refresh to another scheme is no
/// link at all.
#[tokio::test]
async fn interstitials_that_loop_or_point_nowhere_end_safely() {
    log_buffer();
    let o = StaticOrigin::start(vec![
        page_answer(CANONICAL, vec![("refresh", "0; url=/wait/b".into())], "<html><body>A</body></html>"),
        page_answer("/wait/b", vec![("refresh", format!("0; url={CANONICAL}"))], "<html><body>B</body></html>"),
        page_answer("/s/js/report-2026.zip", vec![("refresh", "0; url=javascript:alert(1)".into())], "<html><body>x</body></html>"),
    ])
    .await;
    let started = std::time::Instant::now();
    assert_eq!(resolve_at(&o.url(CANONICAL), Need::Certain).await.unwrap_err(), ResolveError::NoLink);
    assert!(o.total() <= 16, "bounded: {} requests", o.total());
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(resolve_at(&o.url("/s/js/report-2026.zip"), Need::Certain).await.unwrap_err(), ResolveError::NoLink);
    assert_log_is_clean_of(o.addr.port());
}

// ── structured-data variants ───────────────────────────────────────────────

const JSONLD_GRAPH: &str = include_str!("fixtures/resolver/jsonld-graph.html");
const JSONLD_VIDEO: &str = include_str!("fixtures/resolver/jsonld-video.html");
const JSONLD_DATASET: &str = include_str!("fixtures/resolver/jsonld-dataset.html");
const JSONLD_MALFORMED: &str = include_str!("fixtures/resolver/jsonld-malformed.html");

/// JSON-LD as pages write it: a node of an `@graph`, a video's `contentUrl`
/// beside its player page's `embedUrl`, one distribution of a dataset among
/// others; each resolves to the file. Malformed JSON-LD is no link, never a
/// guess.
#[tokio::test]
async fn structured_data_variants_resolve_to_the_declared_file() {
    log_buffer();
    let o = origin(
        MIB,
        vec![
            html(CANONICAL, JSONLD_GRAPH),
            html("/v/Vd77xy01/clip.mp4", JSONLD_VIDEO),
            html("/embed/Vd77xy01", "<html><body><video></video></body></html>"),
            html("/d/Ab12cd34/report-2026.zip", JSONLD_DATASET),
            html("/m/Ab12cd34/report-2026.zip", JSONLD_MALFORMED),
        ],
        |_| {},
    )
    .await;
    let graph = resolve(&o, CANONICAL, Need::Certain).await.unwrap();
    assert_eq!((graph.stage, graph.confidence), (contract::STAGE_LANDING_PAGE, Confidence::High));
    assert!(graph.url.ends_with(&format!("/files/{ID}/{NAME}")));
    let video = resolve(&o, "/v/Vd77xy01/clip.mp4", Need::Certain).await.unwrap();
    assert_eq!(video.confidence, Confidence::High);
    assert!(video.url.ends_with("/media/Vd77xy01/clip.mp4"), "the media file, not the player page");
    let dataset = resolve(&o, "/d/Ab12cd34/report-2026.zip", Need::Certain).await.unwrap();
    assert_eq!(dataset.confidence, Confidence::High);
    assert!(dataset.url.ends_with("/files/Ab12cd34/report-2026.zip"), "the distribution named as the download, not the CSV");
    assert_eq!(resolve(&o, "/m/Ab12cd34/report-2026.zip", Need::Certain).await.unwrap_err(), ResolveError::NoLink);
    assert_log_is_clean(&o);
    assert!(!log_text().contains("Vd77xy01"));
}

// ── more of what only a browser does ───────────────────────────────────────

const APP_SHELL: &str = include_str!("fixtures/resolver/app-shell.html");
const POST_SUBMIT: &str = include_str!("fixtures/resolver/post-only-submit.html");
const CHECK_WITH_LINKS: &str = include_str!("fixtures/resolver/human-check-with-links.html");

/// An application shell with no `<noscript>`, a POST form labelled only by
/// its submit button, and a human check among navigation and an advert:
/// each named, nothing submitted, the advert never probed.
#[tokio::test]
async fn variants_only_a_browser_can_get_through_are_named_too() {
    log_buffer();
    let o = origin(
        MIB,
        vec![
            html("/s/shell/report-2026.zip", APP_SHELL),
            html("/s/submit/report-2026.zip", POST_SUBMIT),
            html("/s/busy/report-2026.zip", CHECK_WITH_LINKS),
            Route::new("/promo/Setup.exe", "application/octet-stream", Behaviour::pseudo_random(64 * 1024)),
        ],
        |_| {},
    )
    .await;
    for (path, want) in [
        ("/s/shell/report-2026.zip", ResolveError::ScriptRequired),
        ("/s/submit/report-2026.zip", ResolveError::PostOnly),
        ("/s/busy/report-2026.zip", ResolveError::HumanCheck),
    ] {
        assert_eq!(resolve(&o, path, Need::Certain).await.unwrap_err(), want, "{path}");
        assert_eq!(contract::suggested_error_code(want), "source_needs_browser");
    }
    for never in ["/fetch", "/verify", "/promo/Setup.exe"] {
        assert_eq!(o.stats().path_hits(never), 0, "{never}");
    }
    assert_log_is_clean(&o);
}

// ── links that say when they expire: the proactive refresh ─────────────────

const EXPIRING_SOON: &str = include_str!("fixtures/resolver/expiring-soon.html");

/// A page hands out a signed link that says it expires in two minutes. The
/// link is taken with its `expires_in`; the refresh plan falls inside the
/// lead before expiry, not now; reading the page again with the old link
/// excluded gives the renewed one. A link with no expiry is never planned,
/// and one that says it is already all but gone is not planned on either.
#[tokio::test]
async fn a_link_that_says_it_expires_is_planned_for_and_renewed() {
    log_buffer();
    let expires = now() + 120;
    let with = |sig: &str, at: u64| Bytes::from(EXPIRING_SOON.replace("{EXPIRES}", &at.to_string()).replace("{SIG}", sig));
    let o = origin(
        16 * 1024,
        vec![
            Route::sequence(CANONICAL, "text/html; charset=utf-8", vec![with("g1", expires), with("g1", expires), with("g2", expires + 120)]),
            Route::new(format!("/cdn/{ID}/{NAME}"), "application/zip", Behaviour::pseudo_random(MIB)),
            Route::sequence("/s/gone/report-2026.zip", "text/html; charset=utf-8", vec![with("g9", now() + 2)]),
            Route::redirect(format!("/get/{ID}"), format!("/plain/{ID}/{NAME}")),
        ],
        |_| {},
    )
    .await;
    let resolver = UniversalResolver::new(o.url(CANONICAL));
    let (c, ctx) = (client(), RequestContext::default());
    let first = resolver.resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap();
    let life = first.expires_in.expect("the link says when it expires");
    assert!(life <= Duration::from_secs(120) && life >= Duration::from_secs(110), "{life:?}");
    let plan = expiry::refresh_after(first.expires_in, 7).expect("planned");
    assert!(plan >= Duration::from_secs(70) && plan <= life - expiry::MIN_LEAD, "{plan:?} of {life:?}");
    assert!(!expiry::refresh_due(first.expires_in, Duration::ZERO, 7) && expiry::refresh_due(first.expires_in, plan, 7));
    let renewed = resolver.resolve_through(&c, &ctx, Need::Certain, std::slice::from_ref(&first.url)).await.unwrap();
    assert!(first.url.contains("Signature=g1") && renewed.url.contains("Signature=g2"), "the renewed link, never the old one");
    assert!(renewed.expires_in.unwrap() > life);
    // No expiry: never planned. All but gone: not planned on.
    let plain = resolve(&o, &format!("/get/{ID}"), Need::Certain).await.unwrap();
    assert_eq!((plain.expires_in, expiry::refresh_after(plain.expires_in, 7)), (None, None));
    let gone = resolve(&o, "/s/gone/report-2026.zip", Need::Certain).await.unwrap();
    assert!(gone.expires_in.unwrap() < expiry::UNTRUSTED_BELOW);
    assert_eq!(expiry::refresh_after(gone.expires_in, 7), None);
    assert_log_is_clean(&o);
    assert!(!log_text().contains("Signature="));
}

// ── what the server names, and what the page declares ──────────────────────

const INSTALLER_DECOY: &str = include_str!("fixtures/resolver/installer-decoy.html");
const INSTALLER_ONLY: &str = include_str!("fixtures/resolver/installer-only.html");
const NAMED_ANOTHER_KIND: &str = include_str!("fixtures/resolver/named-another-kind.html");

/// A file of the static origin, served under the name `name`
/// (`Content-Disposition`).
fn named_file(path: &'static str, name: &str, body: Bytes) -> Answer {
    let mut a = file_answer(path, body);
    a.headers.push(("content-disposition", format!("attachment; filename=\"{name}\"")));
    a
}

/// A decoy dressed as the download (the `download` attribute with the
/// file's name, the page's big button) whose link is served as `Setup.exe`:
/// never taken. Beside it, the mirror served under the file's own name is
/// taken with high confidence; alone, the decoy leaves no link at all, even
/// for a download with bytes on disk.
#[tokio::test]
async fn an_installer_dressed_as_the_download_is_never_taken() {
    log_buffer();
    let file = Behaviour::pseudo_random(MIB);
    let o = StaticOrigin::start(vec![
        page_answer(CANONICAL, vec![], INSTALLER_DECOY),
        page_answer("/s/only/report-2026.zip", vec![], INSTALLER_ONLY),
        redirect_answer("/get/fast", "/blob/setup"),
        named_file("/blob/setup", "Setup.exe", Behaviour::pseudo_random(300 * 1024)),
        named_file("/files/Ab12cd34/get", NAME, file),
    ])
    .await;
    let r = resolve_at(&o.url(CANONICAL), Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), (contract::STAGE_LANDING_PAGE, Confidence::High));
    assert!(r.url.ends_with(&format!("/files/{ID}/get")), "the mirror, not the installer");
    for need in [Need::Certain, Need::Verifiable] {
        assert_eq!(resolve_at(&o.url("/s/only/report-2026.zip"), need).await.unwrap_err(), ResolveError::NoLink, "{need:?}");
    }
    assert!(log_text().contains("a link served an installer under another name; not the file"));
    assert_log_is_clean_of(o.addr.port());
    assert!(!log_text().contains("Setup.exe"));
}

/// A link carrying the file's identifier but served under another kind of
/// name (`.pdf` where a `.zip` is expected): no longer a strong sign, so a
/// new download refuses it rather than guess; a download with bytes on
/// disk may still try it, because those bytes are compared first.
#[tokio::test]
async fn a_link_served_as_another_kind_of_file_is_not_certain() {
    log_buffer();
    let o = StaticOrigin::start(vec![page_answer(CANONICAL, vec![], NAMED_ANOTHER_KIND), named_file("/files/Ab12cd34/pdf", "report-2026.pdf", Behaviour::pseudo_random(MIB))]).await;
    assert_eq!(resolve_at(&o.url(CANONICAL), Need::Certain).await.unwrap_err(), ResolveError::LowConfidence);
    let r = resolve_at(&o.url(CANONICAL), Need::Verifiable).await.unwrap();
    assert_eq!((r.stage, r.confidence), (contract::STAGE_LANDING_PAGE, Confidence::Medium));
    assert_log_is_clean_of(o.addr.port());
}

const JSON_LISTING: &str = include_str!("fixtures/resolver/json-listing.json");

/// An API's JSON reply listing a folder: two links that name nothing of the
/// file and carry the same folder identifier, each beside a name and a
/// length. The link whose declared length the probe confirms is the file:
/// high (it was medium, and refused for a new download, before). With the
/// lengths in another unit nothing is confirmed, and nothing is held
/// against the links either: medium, as before.
#[tokio::test]
async fn a_length_the_api_declares_and_the_link_serves_makes_it_certain() {
    log_buffer();
    let listing = |size: usize, other: usize| Bytes::from(JSON_LISTING.replace("{SIZE}", &size.to_string()).replace("{OTHER}", &other.to_string()));
    let o = origin(
        MIB,
        vec![
            Route::new(CANONICAL, "application/json", listing(MIB, 4 * 1024)),
            Route::new("/s/kib/report-2026.zip", "application/json", listing(MIB / 1024, 4)),
        ],
        |_| {},
    )
    .await;
    let r = resolve(&o, CANONICAL, Need::Certain).await.unwrap();
    assert_eq!((r.stage, r.confidence), (contract::STAGE_LANDING_PAGE, Confidence::High));
    assert!(r.url.ends_with(&format!("/files/{ID}/1")), "the declared report, not the notes");
    assert_eq!(resolve(&o, "/s/kib/report-2026.zip", Need::Certain).await.unwrap_err(), ResolveError::LowConfidence);
    let kib = resolve(&o, "/s/kib/report-2026.zip", Need::Verifiable).await.unwrap();
    assert_eq!(kib.confidence, Confidence::Medium);
    assert!(kib.url.ends_with(&format!("/files/{ID}/1")), "a length in other units is ignored, not held against the link");
    assert_log_is_clean(&o);
}

// ── a download behind the site's sign-in ───────────────────────────────────

const SIGN_IN_GATED: &str = include_str!("fixtures/resolver/sign-in-gated.html");
const SIGN_IN_RIVAL: &str = include_str!("fixtures/resolver/sign-in-rival.html");

/// A download page with no password field whose download link answers 401,
/// or redirects to a sign-in page: the download is behind the site's
/// sign-in, which is the browser's to do (it was "no link" before). The
/// sign-in form is never submitted. A weaker rival link
/// that asks for a sign-in says nothing about the file.
#[tokio::test]
async fn a_download_link_behind_a_sign_in_is_named_as_such() {
    log_buffer();
    let o = origin(
        MIB,
        vec![
            html("/s/gated/report-2026.zip", &SIGN_IN_GATED.replace("{GATE}", "dl")),
            Route::redirect(format!("/dl/{ID}/{NAME}"), "/login?next=%2Fdl"),
            html("/login", r#"<html><body><form action="/session" method="post"><input name="user"><input type="password" name="pass"></form></body></html>"#),
            html("/s/locked/report-2026.zip", &SIGN_IN_GATED.replace("{GATE}", "locked")),
            status(401, html(&format!("/locked/{ID}/{NAME}"), "<html>sign in</html>")),
            html("/s/rival/report-2026.zip", SIGN_IN_RIVAL),
            html(&format!("/gone/{ID}/{NAME}"), "<html><body><p>This file is no longer available.</p></body></html>"),
            status(401, html("/members/bonus.zip", "<html>members only</html>")),
        ],
        |_| {},
    )
    .await;
    for path in ["/s/gated/report-2026.zip", "/s/locked/report-2026.zip"] {
        let got = resolve(&o, path, Need::Certain).await.unwrap_err();
        assert_eq!(got, ResolveError::AuthRequired, "{path}");
        assert!(got.needs_browser(), "{path}");
        assert_eq!(resolve(&o, path, Need::Verifiable).await.unwrap_err(), ResolveError::AuthRequired, "{path}");
    }
    assert_eq!(o.stats().path_hits("/session"), 0, "nothing was submitted");
    let rival = resolve(&o, "/s/rival/report-2026.zip", Need::Certain).await.unwrap_err();
    assert_eq!(rival, ResolveError::NoLink, "a rival's sign-in says nothing about the file");
    assert!(o.stats().path_hits("/members/bonus.zip") > 0, "the rival was probed, and its answer weighed");
    assert_log_is_clean(&o);
}

// ── the V3 contract, used the way its consumers use it ─────────────────────

mod contract_v3 {
    //! Compile-time and run-time freeze of `voltget_core::source::contract`:
    //! every public item, used as the session, the app, the bridge and the
    //! media resolver use it. A change that breaks a consumer breaks this.
    // The types are spelled out on purpose: they are the contract.
    #![allow(clippy::type_complexity)]

    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use voltget_core::net::context::RequestContext;
    use voltget_core::net::InterfaceClient;
    use voltget_core::probe::{ProbeOutcome, ResourceIdentity};
    use voltget_core::scheduler::RangeSet;
    use voltget_core::source::evidence::{self, Rejected};
    use voltget_core::source::page::{self, Candidate, Found, Hints, PageFacts};
    use voltget_core::source::{
        classify, contract, expiry, fetch_page, sample_windows, verify_source, BoxFuture, BrowserEvidence, Confidence, EvidenceMethod, Need, Relation, ResolveError, Resolved,
        SourceKind, SourceProfile, SourceResolver, UniversalResolver, Verdict, SAMPLES, SAMPLE_WINDOW,
    };

    fn traits<T: Clone + std::fmt::Debug + Send + Sync + 'static>() {}
    fn copy_eq<T: Copy + Eq + std::fmt::Debug + Send + Sync + 'static>() {}
    fn send<T: Send>(_: T) {}

    #[test]
    fn contract_version_stages_and_traits_are_frozen() {
        assert_eq!(contract::CONTRACT_VERSION, 3);
        assert_eq!(
            [contract::STAGE_BROWSER, contract::STAGE_REDIRECT, contract::STAGE_LANDING_PAGE, contract::STAGE_ORIGIN_PAGE],
            ["browser", "redirect", "landing_page", "origin_page"]
        );
        copy_eq::<ResolveError>();
        copy_eq::<Confidence>();
        copy_eq::<Need>();
        copy_eq::<Relation>();
        copy_eq::<EvidenceMethod>();
        copy_eq::<Rejected>();
        copy_eq::<SourceKind>();
        copy_eq::<SourceProfile>();
        copy_eq::<Found>();
        traits::<Resolved>();
        traits::<BrowserEvidence>();
        traits::<UniversalResolver>();
        traits::<Verdict>();
        traits::<PageFacts>();
        traits::<Candidate>();
        traits::<Hints>();
        traits::<page::Declared>();
        assert!(Confidence::Low < Confidence::Medium && Confidence::Medium < Confidence::High);
    }

    /// Exhaustive on purpose: a new variant fails to compile here until it
    /// is given its row (and the app its mapping, R4).
    fn row(e: ResolveError) -> (&'static str, bool, bool, &'static str) {
        match e {
            ResolveError::AuthRequired
            | ResolveError::HumanCheck
            | ResolveError::PostOnly
            | ResolveError::ScriptRequired
            | ResolveError::Expired
            | ResolveError::LowConfidence
            | ResolveError::NoLink
            | ResolveError::Refused(_)
            | ResolveError::PageUnavailable(_)
            | ResolveError::Unsafe
            | ResolveError::TooManyRedirects
            | ResolveError::Network => {}
        }
        (e.as_str(), e.is_transient(), e.needs_browser(), contract::suggested_error_code(e))
    }

    #[test]
    fn contract_error_taxonomy_is_the_documented_table() {
        let table = [
            (ResolveError::AuthRequired, ("sign_in_required", false, true, "source_sign_in_required")),
            (ResolveError::HumanCheck, ("human_check", false, true, "source_needs_browser")),
            (ResolveError::PostOnly, ("post_only", false, true, "source_needs_browser")),
            (ResolveError::ScriptRequired, ("script_required", false, true, "source_needs_browser")),
            (ResolveError::Expired, ("expired", false, true, "source_needs_browser")),
            (ResolveError::LowConfidence, ("low_confidence", false, false, "source_unresolved")),
            (ResolveError::NoLink, ("no_link", false, false, "source_unresolved")),
            (ResolveError::Refused(Some(403)), ("refused", false, false, "source_unresolved")),
            (ResolveError::PageUnavailable(Some(404)), ("page_unavailable", false, false, "source_unresolved")),
            (ResolveError::PageUnavailable(Some(503)), ("page_unavailable", true, false, "source_unresolved")),
            (ResolveError::PageUnavailable(None), ("page_unavailable", true, false, "source_unresolved")),
            (ResolveError::Unsafe, ("unsafe_link", false, false, "blocked_destination")),
            (ResolveError::TooManyRedirects, ("too_many_redirects", false, false, "http_protocol")),
            (ResolveError::Network, ("network", true, false, "connection_failed")),
        ];
        for (e, want) in table {
            assert_eq!(row(e), want, "{e:?}");
            assert!(!e.describe().is_empty());
        }
        assert_eq!(ResolveError::Refused(Some(451)).status(), Some(451));
        let order = [
            ResolveError::AuthRequired,
            ResolveError::HumanCheck,
            ResolveError::PostOnly,
            ResolveError::LowConfidence,
            ResolveError::ScriptRequired,
            ResolveError::Unsafe,
            ResolveError::Expired,
            ResolveError::NoLink,
            ResolveError::TooManyRedirects,
            ResolveError::Refused(None),
            ResolveError::Network,
        ];
        assert!(order.windows(2).all(|w| w[0].weight() > w[1].weight()), "the documented precedence");
        assert_eq!(ResolveError::Refused(None).weight(), ResolveError::PageUnavailable(None).weight());
    }

    #[test]
    fn contract_sync_signatures_are_frozen() {
        let _: fn(&str) -> Option<u64> = classify::expires_at;
        let _: fn(&str, u64) -> Option<u64> = classify::expires_in;
        let _: fn(&str) -> bool = classify::looks_temporary;
        let _: fn(&str) -> bool = classify::is_signature_key;
        let _: fn(&str) -> bool = classify::file_expected;
        let _: fn(&str) -> bool = classify::expects_json;
        let _: fn(&str) -> bool = classify::is_json_type;
        let _: fn(&ProbeOutcome) -> bool = classify::is_page;
        let _: fn(&ProbeOutcome) -> bool = classify::is_json_answer;
        let _: fn(&ProbeOutcome, &str) -> bool = classify::leads_to_file;
        let _: fn(&str, &ProbeOutcome, bool, bool, bool, bool) -> SourceProfile = classify::profile;
        let _: fn(Option<Duration>, u64) -> Option<Duration> = expiry::refresh_after;
        let _: fn(Option<Duration>, Duration, u64) -> bool = expiry::refresh_due;
        let _: (Duration, Duration, Duration) = (expiry::MIN_LEAD, expiry::MAX_LEAD, expiry::UNTRUSTED_BELOW);
        let _: fn(ResolveError) -> &'static str = contract::suggested_error_code;
        let _: fn(&str, &http::Uri) -> PageFacts = page::scan;
        let _: fn(&str, &http::Uri) -> PageFacts = page::scan_json;
        let _: fn(&str, &http::Uri, bool) -> (PageFacts, page::Declared) = page::read;
        let _: fn(&page::Declared, &str) -> Option<u64> = page::Declared::size_of;
        let _: fn(&mut PageFacts, &http::Uri, &str) = page::add_refresh_header;
        let _: fn(&Candidate, &Hints, &http::Uri) -> (i32, page::Reasons) = page::score;
        let _: fn(&http::Uri, &str) -> Option<String> = page::absolute;
        let _: fn(&str) -> Vec<String> = page::identifiers;
        let _: fn(&str) -> Option<String> = page::file_name_in;
        let _: fn(&str) -> Option<String> = page::extension;
        let _: fn(&str) -> bool = page::is_page_ext;
        let _: fn(&str) -> String = page::site_of;
        let _: fn(&PageFacts) -> bool = PageFacts::script_shell;
        let _: usize = page::MAX_PAGE;
        let _: fn(&RangeSet, u64, usize, u64) -> Vec<(u64, u64)> = sample_windows;
        let _: (u64, usize) = (SAMPLE_WINDOW, SAMPLES);
        let _: (Duration, &[&str]) = (evidence::MAX_LIFETIME, evidence::ALLOWED_HEADERS);
        let _: fn(&str) -> EvidenceMethod = EvidenceMethod::parse;
        let _: fn(Relation) -> &'static str = Relation::as_str;
        let _: fn(Confidence) -> &'static str = Confidence::as_str;
        let _: fn(SourceKind) -> &'static str = SourceKind::as_str;
    }

    #[test]
    fn contract_shapes_are_frozen() {
        // Every field, no `..`: a field added or removed breaks this.
        let r = Resolved { url: String::new(), stage: contract::STAGE_REDIRECT, confidence: Confidence::High, expires_in: None };
        let Resolved { url, stage, confidence, expires_in } = r.clone();
        let _: (String, &'static str, Confidence, Option<Duration>) = (url, stage, confidence, expires_in);
        assert!(!format!("{r:?}").contains("url:"), "Debug never shows the link");
        let PageFacts { candidates, password_field, truncated, human_check, post_download_form, noscript, scripts, text_len } = PageFacts::default();
        let _: (Vec<Candidate>, bool, bool, bool, bool, bool, usize, usize) = (candidates, password_field, truncated, human_check, post_download_form, noscript, scripts, text_len);
        let c = Candidate { url: String::new(), found: Found::Anchor, download_attr: false, label: String::new(), marked: false };
        let Candidate { url, found, download_attr, label, marked } = c;
        let _: (String, Found, bool, String, bool) = (url, found, download_attr, label, marked);
        let Hints { file_name, size, identifiers, sites, exclude } = Hints::default();
        let _: (Option<String>, Option<u64>, Vec<String>, Vec<String>, Vec<String>) = (file_name, size, identifiers, sites, exclude);
        let p = SourceProfile { kind: SourceKind::Direct, supports_ranges: true, supports_resume: true, stable_validator: true, temporary: false, can_refresh: false, page_resolution: true, browser_context: false };
        let SourceProfile { kind, supports_ranges, supports_resume, stable_validator, temporary, can_refresh, page_resolution, browser_context } = p;
        let _ = (kind, supports_ranges, supports_resume, stable_validator, temporary, can_refresh, page_resolution, browser_context);
        for v in [Verdict::Same { windows: 2, bytes: 1 }, Verdict::Different("bytes"), Verdict::Unverifiable("ranges")] {
            match v {
                Verdict::Same { windows, bytes } => {
                    let _: (usize, u64) = (windows, bytes);
                }
                Verdict::Different(why) | Verdict::Unverifiable(why) => {
                    let _: &'static str = why;
                }
            }
        }
        for f in [Found::Anchor, Found::Form, Found::Refresh, Found::Attribute, Found::Frame, Found::Script, Found::Media, Found::Json] {
            match f {
                Found::Anchor | Found::Form | Found::Refresh | Found::Attribute | Found::Frame | Found::Script | Found::Media | Found::Json => {}
            }
        }
        for n in [Need::Certain, Need::Verifiable] {
            match n {
                Need::Certain | Need::Verifiable => {}
            }
        }
        for k in [SourceKind::Direct, SourceKind::Redirected, SourceKind::Resolved] {
            match k {
                SourceKind::Direct | SourceKind::Redirected | SourceKind::Resolved => {}
            }
        }
        for rel in [Relation::Download, Relation::Navigation, Relation::Subresource, Relation::Manifest] {
            match rel {
                Relation::Download | Relation::Navigation | Relation::Subresource | Relation::Manifest => {}
            }
        }
        for m in [EvidenceMethod::Get, EvidenceMethod::Post, EvidenceMethod::Other] {
            match m {
                EvidenceMethod::Get | EvidenceMethod::Post | EvidenceMethod::Other => {}
            }
        }
        for why in [Rejected::Address, Rejected::Login, Rejected::TooLong, Rejected::Malformed] {
            match why {
                Rejected::Address | Rejected::Login | Rejected::TooLong | Rejected::Malformed => {}
            }
        }
    }

    /// The bridge's use: built from what the extension observed, then given
    /// to a resolver.
    #[test]
    fn contract_browser_evidence_is_built_as_the_bridge_will() {
        let ev: Result<BrowserEvidence, Rejected> = BrowserEvidence::observed("https://cdn.example/t/f.zip?Signature=x", EvidenceMethod::parse("GET"), Relation::Download);
        let ev = ev
            .unwrap()
            .started_from(Some("https://share.example/s/f.zip"))
            .referrer(Some("https://share.example/s"))
            .cookie(Some("sid=1"))
            .unwrap()
            .header("accept", "*/*")
            .response(Some("application/zip"), Some(10))
            .good_for(Duration::from_secs(60));
        let _: (&str, EvidenceMethod, Relation, Option<&str>, Option<u64>, bool, Duration) =
            (ev.url(), ev.method(), ev.relation(), ev.content_type(), ev.content_length(), ev.is_live(), ev.remaining());
        assert!(ev.in_scope("https://share.example/s/f.zip", None));
        let ctx: RequestContext = ev.context(&RequestContext::default());
        assert_eq!(ctx.cookie.as_deref(), Some("sid=1"));
        let resolver = UniversalResolver::new("https://share.example/s/f.zip").browser(Some(ev));
        assert!(resolver.can_refresh("https://share.example/s/f.zip"));
    }

    /// A specialised fallback, as app-api `resolvers` writes one.
    #[derive(Debug)]
    struct Fallback;

    impl SourceResolver for Fallback {
        fn provider(&self) -> &'static str {
            "contract-fallback"
        }
        fn resolve<'a>(&'a self, client: &'a InterfaceClient, ctx: &'a RequestContext) -> BoxFuture<'a, Result<String, ResolveError>> {
            Box::pin(async move { fetch_page(client, ctx, "https://x.example/p", &|_u: &http::Uri| true, page::MAX_PAGE).await })
        }
    }

    /// The session's and the app's use, compiled, never run: every async
    /// entry point with the argument types its callers pass, and the futures
    /// a session spawns are `Send`.
    #[allow(dead_code)]
    async fn contract_async_signatures(client: &InterfaceClient, ctx: &RequestContext, identity: &ResourceIdentity, committed: &RangeSet, part: &Path, ev: BrowserEvidence) {
        let fallback: Option<Arc<dyn SourceResolver>> = Some(Arc::new(Fallback));
        let resolver: UniversalResolver = UniversalResolver::new("https://x.example/f.zip")
            .origin_page(Some("https://x.example/p"))
            .file(Some("f.zip"), Some(1), &["https://x.example/a"])
            .fallback(fallback)
            .pages(true)
            .browser(Some(ev));
        let _: bool = resolver.reads_pages();
        let _: bool = resolver.can_refresh("https://x.example/f.zip");
        let _: &Hints = resolver.hints();
        send(resolver.resolve_through(client, ctx, Need::Verifiable, &[]));
        let found: Result<Resolved, ResolveError> = resolver.resolve_through(client, ctx, Need::Certain, &[String::new()]).await;
        if let Ok(found) = found {
            let _: RequestContext = resolver.transfer_context(&found, ctx);
        }
        send(verify_source(client, ctx, "https://x.example/f.zip", identity, committed, part, 0));
        let _: Verdict = verify_source(client, ctx, "https://x.example/f.zip", identity, committed, part, 0).await;
        let as_trait: &dyn SourceResolver = &resolver;
        let _: &'static str = as_trait.provider();
        let _: Result<String, ResolveError> = as_trait.resolve(client, ctx).await;
        let _: bool = as_trait.is_refusal(&ProbeOutcome {
            identity: identity.clone(),
            range_support: voltget_core::probe::RangeSupport::Supported,
            redirect_chain: Vec::new(),
            suggested_file_name: None,
            last_modified: None,
            server_digest: None,
        });
    }
}
