// SPDX-License-Identifier: AGPL-3.0-only
//! The universal source resolver, against a file host the engine has never
//! heard of: "Lumen Share", served by the test origin. Every behaviour a real
//! host shows is reproduced by shape alone — a direct file, a redirect to a
//! signed link, a share page with the file on it, a page with an advert
//! dressed as the download, a page with files nothing tells apart, a page in
//! place of a file, a sign-in page, a confirmation form, a redirect loop, a
//! page that now offers another version — and none of it names a site.
//!
//! Its own test binary: the log is captured process-wide and every test
//! checks it holds no link or token.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::RequestContext;
use voltget_core::net::InterfaceClient;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::source::{Need, ResolveError, SourceKind, UniversalResolver};
use voltget_core::Error;
use voltget_testserver::{Behaviour, Route, TestOrigin};

const MIB: usize = 1024 * 1024;
const ID: &str = "Ab12cd34";
const NAME: &str = "report-2026.zip";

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

/// No link, token, identifier or address anywhere in the log.
fn assert_log_is_clean(origin: &TestOrigin) {
    let log = log_text();
    let port = format!(":{}", origin.addr().port());
    for needle in ["http://", "127.0.0.1", port.as_str(), ID, "signature=", "SIGNED-SECRET", "/s/", "/dl/", "/cdn/", "/promo/"] {
        assert!(!log.contains(needle), "the log contains {needle:?}:\n{log}");
    }
}

// ── fixtures ───────────────────────────────────────────────────────────────

fn solo(if_index: u32) -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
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
    })]
}

fn client() -> InterfaceClient {
    let tls = voltget_core::net::tls::client_config().unwrap();
    InterfaceClient::new(solo(1)[0].clone(), tls, Default::default(), Arc::new(AtomicU64::new(1)))
}

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(100), checkpoint_interval: Duration::from_millis(200), ..SessionConfig::default() }
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-universal-{tag}-{}.bin", std::process::id())))
    }
    fn part_exists(&self) -> bool {
        voltget_core::storage::Staging::Beside.part_path(&self.0).exists()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::storage::Staging::Beside.part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// A Lumen Share page at `path`.
fn page(path: &str, body: &str) -> Route {
    Route::new(path, "text/html; charset=utf-8", Bytes::from(format!("<!doctype html><html><head><title>Lumen Share</title><link rel=\"stylesheet\" href=\"/static/site.css\"></head><body>{body}</body></html>")))
}

/// Lumen Share: its file (any unrouted path serves it, with ranges), and the
/// pages given.
async fn lumen(size: usize, pages: Vec<Route>) -> TestOrigin {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.routes = pages;
    TestOrigin::start(b).await.unwrap()
}

/// Prepare and run; the profile the session saw, and the bytes written.
async fn download(req: DownloadRequest) -> Result<(voltget_core::source::SourceProfile, Vec<u8>), Error> {
    let session = DownloadSession::prepare(req, cfg(), solo(9)).await?;
    let profile = session.source_profile();
    let written = session.destination().to_path_buf();
    session.run(|_| {}).await?;
    Ok((profile, std::fs::read(&written).unwrap()))
}

fn unresolved(e: Result<(voltget_core::source::SourceProfile, Vec<u8>), Error>) -> ResolveError {
    match e {
        Err(Error::Unresolved(why)) => why,
        Err(other) => panic!("expected an unresolved source, got {other}"),
        Ok(_) => panic!("expected an unresolved source, got a download"),
    }
}

// ── a direct file, and a redirect to a signed link ─────────────────────────

/// A file served directly is downloaded as it always was: no page read, no
/// source resolved, a direct profile.
#[tokio::test]
async fn a_a_direct_file_is_downloaded_as_it_always_was() {
    log_buffer();
    let o = lumen(2 * MIB, vec![]).await;
    let out = TempFile::new("a");
    let (profile, bytes) = download(DownloadRequest::new(o.url(&format!("/files/{ID}/{NAME}")), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, o.body().as_ref());
    assert_eq!(profile.kind, SourceKind::Direct);
    assert!(profile.supports_ranges && profile.stable_validator && !profile.temporary);
    assert_log_is_clean(&o);
}

/// A stable address redirecting to a signed, expiring link: the download is
/// the address, the signed link is known to be temporary, and it never
/// reaches the log.
#[tokio::test]
async fn b_a_redirect_to_a_signed_link_keeps_the_address_as_the_identity() {
    log_buffer();
    let signed = format!("/cdn/{ID}/{NAME}?expires=1900000000&signature=SIGNED-SECRET");
    let o = lumen(2 * MIB, vec![Route::redirect(format!("/get/{ID}"), signed)]).await;
    let out = TempFile::new("b");
    let (profile, bytes) = download(DownloadRequest::new(o.url(&format!("/get/{ID}")), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, o.body().as_ref());
    assert_eq!(profile.kind, SourceKind::Redirected);
    assert!(profile.temporary, "a signed link is temporary: {profile:?}");
    assert!(profile.can_refresh);
    assert_log_is_clean(&o);
}

// ── share pages ────────────────────────────────────────────────────────────

/// The address is a share page; the file is the one link on it with the
/// file's name, its identifier and a `download` attribute. It is probed (a
/// file, not a page), taken with high confidence, and downloaded; the
/// download is named by the link.
#[tokio::test]
async fn c_a_share_page_with_one_obvious_file_resolves_to_it() {
    log_buffer();
    let share = format!("/s/{ID}/{NAME}");
    let o = lumen(
        3 * MIB,
        vec![page(
            &share,
            &format!(r#"<nav><a href="/help">Help</a> <a href="/pricing">Premium</a></nav><img src="/static/logo.png"><a class="btn" href="/dl/{ID}/{NAME}" download>{NAME}</a>"#),
        )],
    )
    .await;
    let out = TempFile::new("c");
    let mut req = DownloadRequest::new(o.url(&share), out.0.with_file_name(format!("voltget-universal-c-{}-file", std::process::id()))).unwrap();
    req.allow_origin_file_name = true;
    let session = DownloadSession::prepare(req, cfg(), solo(9)).await.unwrap();
    let profile = session.source_profile();
    let written = session.destination().to_path_buf();
    let _cleanup = TempFile(written.clone());
    assert_eq!(written.file_name().unwrap().to_str().unwrap(), NAME, "named by the link it found");
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&written).unwrap(), o.body().as_ref());
    assert_eq!(profile.kind, SourceKind::Resolved);
    assert!(profile.temporary, "a link found on a page is never the identity");
    let log = log_text();
    assert!(log.contains("resolved a fresh link for this download") && log.contains("stage=\"landing_page\"") && log.contains("confidence=\"high\""), "{log}");
    assert_log_is_clean(&o);
}

/// An advert dressed as the download — a big "Download Now" button to a
/// program on another path — beside the real file. The file wins: the
/// advert's extension is not the file's and it carries nothing of the file.
#[tokio::test]
async fn d_an_advert_dressed_as_the_download_is_never_taken() {
    log_buffer();
    let share = format!("/s/{ID}/{NAME}");
    let promo = Route::new("/promo/Setup.exe", "application/octet-stream", Behaviour::pseudo_random(300 * 1024).slice(7..));
    let o = lumen(
        2 * MIB,
        vec![
            page(
                &share,
                &format!(r#"<a class="download-button huge" id="download" href="/promo/Setup.exe">Download Now</a><p>{NAME}</p><a href="/dl/{ID}/{NAME}">{NAME}</a>"#),
            ),
            promo,
        ],
    )
    .await;
    let out = TempFile::new("d");
    let (_, bytes) = download(DownloadRequest::new(o.url(&share), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, o.body().as_ref(), "the real file, not the advert");
    assert_eq!(o.stats().path_hits("/promo/Setup.exe"), 0, "the advert was never even probed");
    assert_log_is_clean(&o);
}

/// Two files with nothing to tell them apart: VoltGet refuses to guess, and
/// nothing is written.
#[tokio::test]
async fn e_competing_files_that_nothing_tells_apart_are_refused() {
    log_buffer();
    let o = lumen(MIB, vec![page("/s/list", r#"<a href="/f/part-one.bin" download>one</a> <a href="/f/part-two.bin" download>two</a>"#)]).await;
    let out = TempFile::new("e");
    let why = unresolved(download(DownloadRequest::new(o.url("/s/list?dl=1"), &out.0).unwrap()).await);
    assert_eq!(why, ResolveError::LowConfidence);
    assert!(!out.0.exists() && !out.part_exists(), "nothing written");
    assert!(log_text().contains("page resolution confidence too low; not guessing"));
    assert_log_is_clean(&o);
}

/// The address names a zip; a page comes back with no file on it. The page
/// is never written as the zip.
#[tokio::test]
async fn f_a_page_where_a_file_was_expected_is_never_written_as_the_file() {
    log_buffer();
    let o = lumen(MIB, vec![page(&format!("/s/{ID}/{NAME}"), r#"<p>This file was removed.</p><a href="/">Home</a> <a href="/help">Help</a>"#)]).await;
    let out = TempFile::new("f");
    let why = unresolved(download(DownloadRequest::new(o.url(&format!("/s/{ID}/{NAME}")), &out.0).unwrap()).await);
    assert_eq!(why, ResolveError::NoLink);
    assert!(!out.0.exists() && !out.part_exists(), "no HTML written as the file");
    assert_log_is_clean(&o);
}

/// A sign-in page: reported as needing the browser's sign-in. The form is
/// never submitted (it posts, and asks for a password).
#[tokio::test]
async fn g_a_sign_in_page_is_reported_and_never_submitted() {
    log_buffer();
    let o = lumen(
        MIB,
        vec![page(
            &format!("/s/{ID}/{NAME}"),
            r#"<form action="/session" method="post"><input name="user"><input type="password" name="pass"><button>Sign in</button></form>"#,
        )],
    )
    .await;
    let out = TempFile::new("g");
    let why = unresolved(download(DownloadRequest::new(o.url(&format!("/s/{ID}/{NAME}")), &out.0).unwrap()).await);
    assert_eq!(why, ResolveError::AuthRequired);
    assert_eq!(o.stats().path_hits("/session"), 0, "nothing was submitted");
    assert!(!out.0.exists() && !out.part_exists());
    assert_log_is_clean(&o);
}

/// A confirmation step: the page holds a `GET` form with hidden fields (the
/// file's id, a confirmation token), as a large-file warning does. It is
/// followed as submitting it would, and the file downloads.
#[tokio::test]
async fn h_a_confirmation_form_is_followed_as_a_browser_would() {
    log_buffer();
    let o = lumen(
        2 * MIB,
        vec![page(
            "/uc",
            &format!(r#"<p>This file is too large to scan.</p><form id="download-form" action="/usercontent/download" method="get"><input type="hidden" name="id" value="{ID}"><input type="hidden" name="export" value="download"><input type="hidden" name="confirm" value="t"><input type="submit" value="Download anyway"></form>"#),
        )],
    )
    .await;
    let out = TempFile::new("h");
    let (profile, bytes) = download(DownloadRequest::new(o.url(&format!("/uc?export=download&id={ID}")), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, o.body().as_ref());
    assert_eq!(profile.kind, SourceKind::Resolved);
    assert_log_is_clean(&o);
}

/// A redirect loop ends on its own, whether it is the address or a link on a
/// page.
#[tokio::test]
async fn i_a_redirect_loop_ends_safely() {
    log_buffer();
    let o = lumen(MIB, vec![page(&format!("/s/{ID}/{NAME}"), &format!(r#"<a href="/redirect-loop/{ID}/{NAME}" download>{NAME}</a>"#)), Route::redirect(format!("/redirect-loop/{ID}/{NAME}"), format!("/redirect-loop/{ID}/{NAME}"))]).await;
    let c = client();
    let ctx = RequestContext::default();
    let looped = UniversalResolver::new(o.url(&format!("/redirect-loop/{ID}/{NAME}")));
    let started = std::time::Instant::now();
    assert_eq!(looped.resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::TooManyRedirects);
    let on_page = UniversalResolver::new(o.url(&format!("/s/{ID}/{NAME}")));
    assert_eq!(on_page.resolve_through(&c, &ctx, Need::Certain, &[]).await.unwrap_err(), ResolveError::NoLink, "the looping link serves no file");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_log_is_clean(&o);
}

/// Resumed from its page after the page began offering another version of
/// the same length: the bytes on disk are compared with the new link, they
/// differ, and the download starts over on the new version — never a file
/// that is half one version and half the other.
#[tokio::test]
async fn j_a_page_that_now_offers_another_version_never_mixes_it_in() {
    log_buffer();
    let share = format!("/s/{ID}/{NAME}");
    let size = 6 * MIB;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    // Slow enough that the first attempt is still running when it is stopped,
    // however many connections it starts with (one per MiB, up to eight).
    b.throttle_bps = Some(MIB as u64 / 2);
    b.routes = vec![page(&share, &format!(r#"<a href="/v1/{ID}/{NAME}" download>{NAME}</a>"#))];
    let o = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("j");
    let req = DownloadRequest::new(o.url(&share), &out.0).unwrap();

    // The first attempt, stopped part way.
    {
        let session = DownloadSession::prepare(req.clone(), cfg(), solo(9)).await.unwrap();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let run = tokio::spawn(async move { session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)).await });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(Ordering::Relaxed) < 2 * MIB as u64 {
            assert!(std::time::Instant::now() < deadline, "the first run never got far");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        run.abort();
        let _ = run.await;
    }
    assert!(out.part_exists());

    // The page now offers version 2: the same length, other bytes.
    let mut v2 = Behaviour::pseudo_random(size).to_vec();
    for x in v2.iter_mut().step_by(1000) {
        *x ^= 0x5a;
    }
    let v2 = Bytes::from(v2);
    o.set(|b| {
        b.throttle_bps = None;
        b.routes = vec![page(&share, &format!(r#"<a href="/v2/{ID}/{NAME}" download>{NAME}</a>"#)), Route::new(format!("/v2/{ID}/{NAME}"), "application/octet-stream", v2.clone())];
    });
    let (_, bytes) = download(req).await.unwrap();
    assert!(bytes == v2.as_ref(), "exactly version 2, not a mix");
    let log = log_text();
    assert!(log.contains("starting over"), "{log}");
    assert_log_is_clean(&o);
}

/// A stable address that says nothing about a download (`/uc?id=…`)
/// redirects to one that does (`…/download?id=…&export=download`), which
/// answers with a confirmation page. The redirect target counts: the page is
/// read for its file. (Without the file naming itself, the same link would
/// only be medium confidence, and a new download would refuse it.)
#[tokio::test]
async fn k_the_address_a_server_redirects_to_can_say_a_file_is_wanted() {
    log_buffer();
    let o = lumen(
        MIB,
        vec![
            Route::redirect("/uc", format!("/usercontent/download?id={ID}&export=download")),
            page(
                "/usercontent/download",
                &format!(r#"<form action="/usercontent/download/confirmed" method="get"><input type="hidden" name="id" value="{ID}"><input type="hidden" name="confirm" value="t"><input type="submit" value="OK"></form>"#),
            ),
        ],
    )
    .await;
    // As the real one does: the file names itself.
    o.set(|b| b.content_disposition = Some(format!("attachment; filename=\"{NAME}\"")));
    let out = TempFile::new("k");
    let (profile, bytes) = download(DownloadRequest::new(o.url(&format!("/uc?id={ID}")), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, o.body().as_ref());
    assert_eq!(profile.kind, SourceKind::Resolved);
    assert_log_is_clean(&o);
}

/// A page whose address says nothing about a file, and that nothing
/// redirected to one that does, is saved as the page it is, as before.
#[tokio::test]
async fn l_an_ordinary_page_is_still_saved_as_a_page() {
    log_buffer();
    let article = format!(r#"<h1>Release notes</h1><a href="/dl/{ID}/{NAME}" download>{NAME}</a>"#);
    let o = lumen(MIB, vec![page("/notes", &article)]).await;
    let out = TempFile::new("l");
    let (profile, bytes) = download(DownloadRequest::new(o.url("/notes"), &out.0).unwrap()).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("Release notes"), "the page itself was saved");
    assert_eq!(profile.kind, SourceKind::Direct);
    assert_eq!(o.stats().path_hits(&format!("/dl/{ID}/{NAME}")), 0, "and no link on it was followed");
    assert_log_is_clean(&o);
}

/// A download whose link an account generated (no page reading) is resumed
/// after its link began answering with a landing page. Starting over would
/// write the page as the file: the bytes on disk are kept instead, and the
/// download says why.
#[tokio::test]
async fn m_a_resume_whose_link_now_answers_with_a_page_keeps_its_bytes() {
    log_buffer();
    let path = format!("/files/{ID}/{NAME}");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(6 * MIB));
    // Slow enough that the first attempt is still running when it is stopped,
    // however many connections it starts with (one per MiB, up to eight).
    b.throttle_bps = Some(MIB as u64 / 2);
    let o = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("m");
    let mut req = DownloadRequest::new(o.url(&path), &out.0).unwrap();
    req.page_resolution = false;
    {
        let session = DownloadSession::prepare(req.clone(), cfg(), solo(9)).await.unwrap();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let run = tokio::spawn(async move { session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)).await });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(Ordering::Relaxed) < 2 * MIB as u64 {
            assert!(std::time::Instant::now() < deadline, "the first run never got far");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        run.abort();
        let _ = run.await;
    }
    let part = voltget_core::storage::Staging::Beside.part_path(&out.0);
    let before = std::fs::read(&part).unwrap();
    o.set(|b| b.routes = vec![page(&path, "<p>This link has expired.</p>")]);
    let why = unresolved(download(req).await);
    assert_eq!(why, ResolveError::NoLink);
    assert_eq!(std::fs::read(&part).unwrap(), before, "the bytes on disk are untouched");
    assert!(!out.0.exists());
    assert!(log_text().contains("now answers with a page where the file was; keeping the bytes on disk"));
    assert_log_is_clean(&o);
}

/// A page being saved on purpose (an address that names no file, served as
/// HTML) is resumed as the page it is: bytes of it on disk are HTML, which
/// says a page is what is wanted, and no link on it is followed.
#[tokio::test]
async fn n_resuming_a_page_saved_on_purpose_reads_no_links_on_it() {
    log_buffer();
    let mut body = format!(r#"<!doctype html><html><body><a href="/dl/{ID}/{NAME}" download>{NAME}</a>"#).into_bytes();
    body.resize(3 * MIB, b' ');
    body.extend_from_slice(b"</body></html>");
    let mut b = Behaviour::serving(Bytes::new());
    b.routes = vec![Route::new("/saved/notes", "text/html", Bytes::from(body.clone()))];
    let o = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("n");
    // What an interrupted save of it left: its first bytes.
    std::fs::write(voltget_core::storage::Staging::Beside.part_path(&out.0), &body[..4096]).unwrap();
    let got = download(DownloadRequest::new(o.url("/saved/notes"), &out.0).unwrap()).await;
    let (_, bytes) = got.expect("the page is saved");
    assert_eq!(bytes, body, "the page itself");
    assert_eq!(o.stats().path_hits(&format!("/dl/{ID}/{NAME}")), 0, "no link on it was followed");
    assert_log_is_clean(&o);
}

// ── API answers and media pages (MASTER PROMPT 2, B4/B5) ───────────────────

/// An API that answers the file's address with JSON saying where the file
/// is: the field named for the download, carrying the file's name and
/// identifier, is probed, taken with high confidence, and downloaded. The
/// JSON is never written as the file, and no link reaches the log.
#[tokio::test]
async fn o_an_api_answering_with_json_leads_to_the_file() {
    log_buffer();
    let api = format!("/api/v1/files/{ID}/{NAME}");
    let json = format!(
        r#"{{"status":"ok","file":{{"name":"{NAME}","size":1,"download_url":"/dl/{ID}/{NAME}?expires=1900000000&signature=SIGNED-SECRET"}},"links":{{"self":"{api}","help":"https://help.example/faq"}}}}"#
    );
    let o = lumen(2 * MIB, vec![Route::new(&api, "application/json; charset=utf-8", Bytes::from(json))]).await;
    let out = TempFile::new("o");
    let (profile, bytes) = download(DownloadRequest::new(o.url(&api), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, o.body().as_ref(), "the file, not the JSON");
    assert_eq!(profile.kind, SourceKind::Resolved);
    assert!(profile.temporary);
    assert!(log_text().contains("stage=\"landing_page\""));
    assert_log_is_clean(&o);
}

/// JSON offering two files that nothing tells apart: refused, nothing
/// written. An API reply is read like a page, never guessed from.
#[tokio::test]
async fn p_a_json_answer_with_files_nothing_tells_apart_is_refused() {
    log_buffer();
    let o = lumen(
        MIB,
        vec![Route::new("/api/list", "application/json", Bytes::from_static(br#"{"files":[{"url":"/f/part-one.bin"},{"url":"/f/part-two.bin"}]}"#))],
    )
    .await;
    let out = TempFile::new("p");
    let why = unresolved(download(DownloadRequest::new(o.url("/api/list?dl=1"), &out.0).unwrap()).await);
    assert!(matches!(why, ResolveError::LowConfidence | ResolveError::NoLink), "{why:?}");
    assert!(!out.0.exists() && !out.part_exists(), "nothing written");
    assert_log_is_clean(&o);
}

/// An address that names a JSON file gets the JSON: it is the file, not an
/// API's reply about one, and nothing in it is followed.
#[tokio::test]
async fn q_a_json_file_asked_for_by_name_is_the_file() {
    log_buffer();
    let body = Bytes::from(format!(r#"{{"download_url":"/dl/{ID}/{NAME}","rows":[1,2,3]}}"#));
    let o = lumen(MIB, vec![Route::new("/data/export.json", "application/json", body.clone())]).await;
    let out = TempFile::new("q");
    let (profile, bytes) = download(DownloadRequest::new(o.url("/data/export.json"), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, body.as_ref());
    assert_ne!(profile.kind, SourceKind::Resolved);
    assert_eq!(o.stats().path_hits(&format!("/dl/{ID}/{NAME}")), 0, "a JSON file's contents are never followed");
    assert_log_is_clean(&o);
}

/// A page that plays the file in a `<video>` element, where the address
/// names the file: the element's source is the file.
#[tokio::test]
async fn r_a_page_playing_the_file_leads_to_it() {
    log_buffer();
    let watch = format!("/watch/{ID}/clip.mp4");
    let o = lumen(
        2 * MIB,
        vec![page(&watch, &format!(r#"<video controls poster="/static/poster.jpg"><source src="/media/{ID}/clip.mp4" type="video/mp4"></video><a href="/help">Help</a>"#))],
    )
    .await;
    let out = TempFile::new("r");
    let (profile, bytes) = download(DownloadRequest::new(o.url(&watch), &out.0).unwrap()).await.unwrap();
    assert_eq!(bytes, o.body().as_ref());
    assert_eq!(profile.kind, SourceKind::Resolved);
    assert_log_is_clean(&o);
}
