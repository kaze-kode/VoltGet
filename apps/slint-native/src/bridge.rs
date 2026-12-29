// SPDX-License-Identifier: AGPL-3.0-only
//! Browser integration in the native app: the WebView2 shell's `browser.rs`
//! (`start`, `serve`, `forward_events`) and `main/BrowserPrompts.tsx`.
//!
//! ```text
//!   voltget-nm-host ──pipe──► server ──► BridgeService ──events──► consume ─┬─► questions in the main window
//!   (beside VoltGet.exe)               (one Arc for the app,                ├─► Add Download, Add Batch, quick download
//!                                       Options' policy included)            ├─► Refresh Download Address
//!                                                                            ├─► Progress
//!                                                                            └─► Browser Integration, status bar
//! ```
//!
//! What keeps it safe is unchanged from the WebView2 shell:
//! * a development build serves no browser pipe at all (ENG-081), and a
//!   release build accepts only `voltget-nm-host.exe` beside this app: the
//!   server checks every client's executable (server.rs), and the host
//!   itself admits only VoltGet's pinned extension ids;
//! * pairing, plain-HTTP downloads and video choices are asked here, in the
//!   main window; no browser request answers them;
//! * links carrying a site's cookie go to this app's own windows only, are
//!   never logged (`ReviewLink`'s `Debug` redacts them), and a cookie stays
//!   with the origin it came for (add.rs `scoped`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use voltget_app_api::{CreateDownloadRequest, DownloadId, ProbeContext};
use voltget_browser_bridge::{BridgeEvent, BridgeService, ConfirmView, HeldDownload, InsecureDecision, PendingPairing, ReviewLink};

use crate::app;
use crate::error::UiError;

/// The Native Messaging host shipped beside the app.
pub const HOST_EXE: &str = if cfg!(windows) { "voltget-nm-host.exe" } else { "voltget-nm-host" };

static SERVICE: OnceLock<Arc<BridgeService>> = OnceLock::new();
static SERVING: AtomicBool = AtomicBool::new(false);

/// The one bridge service: what the pipe serves, what Options' policy rows
/// read and write, and what Browser Integration lists. `None` when it could
/// not start (the reason is in the log).
pub fn service() -> Option<Arc<BridgeService>> {
    SERVICE.get().cloned()
}

/// The service, or the refusal a window shows.
pub fn require() -> Result<Arc<BridgeService>, UiError> {
    service().ok_or_else(|| UiError { kind: "io", message: "browser integration did not start".into() })
}

/// Whether this copy listens for browsers now: never in a development build,
/// and not once the pipe failed (another VoltGet owns it, say).
pub fn serving() -> bool {
    SERVING.load(Ordering::Acquire)
}

/// Start browser integration (lib.rs setup): the service over the same store
/// the WebView2 build keeps (`<data>\browser`), its events to this app's
/// windows, and the pipe. An addition, never a precondition: if it cannot
/// start, the app runs without it and the reason is logged.
pub fn start() {
    let s = app::shared();
    let dir = s.data_dir.join("browser");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::error!(error = %e, "browser integration could not start: no folder for its state");
        return;
    }
    let service = match BridgeService::new(s.core.clone(), &dir, s.version.clone()) {
        Ok(b) => Arc::new(b),
        Err(e) => {
            tracing::error!(error = %e, "browser integration could not start");
            return;
        }
    };
    if SERVICE.set(service.clone()).is_err() {
        return;
    }
    forward(&service);
    serve(service);
}

// ── the pipe ────────────────────────────────────────────────────────────────

/// Who may connect to the pipe (browser.rs `PipeClients`).
#[derive(Debug, PartialEq, Eq)]
pub enum PipeClients {
    /// Only this executable: the host beside the app.
    Only(PathBuf),
    /// No one: an app that cannot tell where it is cannot name the host it
    /// would accept (O3-7).
    Nobody,
    /// No pipe at all: a development build never serves the browser's pipe,
    /// not even to the host beside it (ENG-081).
    Off,
}

/// The only executable allowed to connect: the host beside the app, in a
/// release build. A missing or moved host means no browser can connect (fail
/// closed), and so does not knowing where the app is.
pub fn pipe_clients(debug_build: bool, exe: Option<&Path>) -> PipeClients {
    if debug_build {
        return PipeClients::Off;
    }
    match exe.and_then(Path::parent) {
        Some(dir) => PipeClients::Only(dir.join(HOST_EXE)),
        None => PipeClients::Nobody,
    }
}

/// The host beside `dir`, if it is there.
pub fn host_in(dir: &Path) -> Option<PathBuf> {
    let host = dir.join(HOST_EXE);
    host.is_file().then_some(host)
}

/// The host beside this executable, if it is installed there.
pub fn shipped_host() -> Option<PathBuf> {
    host_in(std::env::current_exe().ok()?.parent()?)
}

fn serve(service: Arc<BridgeService>) {
    let expected_host = match pipe_clients(cfg!(debug_assertions), std::env::current_exe().ok().as_deref()) {
        PipeClients::Only(host) => {
            if !host.is_file() {
                tracing::warn!("no {HOST_EXE} beside the app; no browser can connect until it is there");
            }
            host
        }
        PipeClients::Nobody => {
            tracing::error!("browser integration disabled: this app's own location is unknown, so no browser host can be verified");
            return;
        }
        PipeClients::Off => {
            tracing::warn!("browser integration disabled: a development build serves no browser pipe");
            return;
        }
    };
    let pipe_name = match voltget_browser::pipe::pipe_name() {
        Ok(n) => n,
        Err(e) => {
            tracing::error!(error = %e, "browser integration disabled: no pipe name");
            return;
        }
    };
    let cfg = voltget_browser_bridge::ServerConfig { pipe_name, expected_host, allowlist: voltget_browser::origin::Allowlist::builtin() };
    SERVING.store(true, Ordering::Release);
    app::shared().rt.spawn(async move {
        if let Err(e) = voltget_browser_bridge::server::serve(service, cfg).await {
            // most likely another VoltGet already owns the pipe
            tracing::error!(error = %e, "browser bridge stopped");
        }
        SERVING.store(false, Ordering::Release);
        let _ = slint::invoke_from_event_loop(crate::browser::changed);
    });
}

// ── events ──────────────────────────────────────────────────────────────────

fn forward(service: &Arc<BridgeService>) {
    let mut rx = service.subscribe();
    app::shared().rt.spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let _ = slint::invoke_from_event_loop(move || consume(ev));
                }
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "browser events lagged; what waits for the user is read again");
                    let _ = slint::invoke_from_event_loop(resync);
                }
                Err(RecvError::Closed) => return,
            }
        }
    });
}

/// A question only the user at this computer may answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Prompt {
    /// A browser's extension asks to connect (pairing).
    Pairing(PendingPairing),
    /// A plain-HTTP browser download waits for "Download anyway" or "Cancel".
    Insecure(HeldDownload),
    /// A browser request VoltGet confirms first (a video choice, the context menu).
    Confirm(ConfirmView),
}

impl Prompt {
    /// One question per pairing, held download or confirmation.
    pub fn key(&self) -> String {
        match self {
            Prompt::Pairing(p) => pairing_key(&p.pairing_id),
            Prompt::Insecure(h) => held_key(h.download_id),
            Prompt::Confirm(v) => confirm_key(&v.confirm_id),
        }
    }
}

fn pairing_key(id: &str) -> String {
    format!("p:{id}")
}
fn held_key(id: u64) -> String {
    format!("h:{id}")
}
fn confirm_key(id: &str) -> String {
    format!("c:{id}")
}

/// What the app does with a bridge event.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    /// Ask it in the main window (brought forward).
    Ask(Prompt),
    /// The question with this key was answered or expired: it goes.
    Settle(String),
    /// The browsers' state changed: Browser Integration and the status bar read it again.
    Facts,
    /// "Download with VoltGet": Add Download (one link; quick download from a
    /// site the user chose), Add Batch (several).
    Review(Vec<ReviewLink>),
    /// The link the browser sent for this download's Refresh Download Address.
    Refresh(u64, ReviewLink),
    /// A download the browser handed over started: its Progress window, when that is on.
    Progress(u64),
}

/// Every event's consumer. Exhaustive, without a wildcard: an event added to
/// the bridge does not compile here until it has one.
pub fn plan(ev: BridgeEvent) -> Vec<Act> {
    match ev {
        BridgeEvent::PairingRequested(p) => vec![Act::Ask(Prompt::Pairing(p)), Act::Facts],
        BridgeEvent::PairingResolved { pairing_id, approved: _ } => vec![Act::Settle(pairing_key(&pairing_id)), Act::Facts],
        BridgeEvent::ClientsChanged => vec![Act::Facts],
        BridgeEvent::InsecureDownloadHeld(h) => vec![Act::Ask(Prompt::Insecure(h))],
        BridgeEvent::InsecureDownloadResolved { download_id } => vec![Act::Settle(held_key(download_id))],
        BridgeEvent::DownloadStarted { download_id } => vec![Act::Progress(download_id)],
        BridgeEvent::ConfirmDownload(view) => vec![Act::Ask(Prompt::Confirm(view))],
        BridgeEvent::ConfirmResolved { confirm_id } => vec![Act::Settle(confirm_key(&confirm_id))],
        BridgeEvent::RefreshCaptured { download_id, link } => vec![Act::Refresh(download_id, link)],
        BridgeEvent::ReviewRequested(links) => vec![Act::Review(links)],
    }
}

fn consume(ev: BridgeEvent) {
    for a in plan(ev) {
        match a {
            Act::Ask(p) => ask(p),
            Act::Settle(k) => settle(&k),
            Act::Facts => crate::browser::changed(),
            Act::Review(links) => review(links),
            Act::Refresh(id, link) => crate::refresh::captured(id, link),
            Act::Progress(id) => watch_progress(id),
        }
    }
}

// ── a browser download's Progress window ───────────────────────────────────

/// `DownloadStarted`: a download the browser handed over, or a video started
/// from the browser, gets its Progress window at once (round 93, owner
/// requirement 1), by the one rule for all of them (`crate::present`): above
/// the browser, without taking the keyboard from it and without bringing the
/// main window forward. A download the queue holds shows Queued there; one
/// that fails shows why.
fn watch_progress(id: u64) {
    crate::present::started(id);
}

/// Events were missed: what still waits for the user is asked again, and the
/// browsers' state is read again. (A missed `ConfirmDownload` is not: the
/// bridge lists no pending confirmations, and one unanswered expires on its
/// own, as the extension is told; batch 3 review, accepted.)
fn resync() {
    let Some(b) = service() else { return };
    for p in b.pending_pairings() {
        ask(Prompt::Pairing(p));
    }
    app::spawn(async move { b.held_downloads().await }, |held| {
        for h in held {
            ask(Prompt::Insecure(h));
        }
    });
    crate::browser::changed();
}

/// After the main window exists: anything that waited while the app started
/// (a pairing from a browser that launched it) is asked.
pub fn ready() {
    if service().is_some() {
        resync();
    }
}

// ── "Download with VoltGet" ────────────────────────────────────────────────

/// The site a link is from when quick download could apply to it
/// (quickDownload.ts `quickSite`): an https host named by name. An address
/// (IPv4 or IPv6) is no site to trust, and a link with a user name or
/// password is always asked about.
pub fn quick_site(link: &str) -> Option<String> {
    let u = url::Url::parse(link).ok()?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    match u.host()? {
        url::Host::Domain(d) if !d.is_empty() => Some(d.to_ascii_lowercase()),
        _ => None,
    }
}

/// A page, not a file: never started without asking (`isWebPage`).
pub fn is_web_page(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|c| {
        let c = c.trim_start().to_ascii_lowercase();
        ["text/html", "application/xhtml+xml"].iter().any(|p| c.strip_prefix(p).is_some_and(|rest| !rest.starts_with(|ch: char| ch.is_ascii_alphanumeric())))
    })
}

/// The sites the user chose for quick download (Add Download's "Always
/// download from {site} without asking"; revoked in Options › Browser & Clipboard).
pub(crate) fn quick_sites() -> Vec<String> {
    app::prefs().get("quickDownloadSites").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// What the browser sent with a link, for the probe and the download.
pub fn context_of(l: &ReviewLink) -> ProbeContext {
    ProbeContext { referrer: l.referrer.clone(), cookie: l.cookie.clone(), user_agent: l.user_agent.clone() }
}

fn review(links: Vec<ReviewLink>) {
    match links.len() {
        0 => {}
        1 => {
            let l = links.into_iter().next().expect("one link");
            let sites = quick_sites();
            if quick_site(&l.url).is_some_and(|h| sites.iter().any(|s| *s == h)) {
                quick(l);
            } else {
                crate::windows::show_main();
                crate::add::open_from_browser(l);
            }
        }
        _ => {
            crate::windows::show_main();
            crate::batch::open_from_browser(links);
        }
    }
}

enum Quick {
    Started { id: DownloadId, name: String, site: String },
    /// Not for quick download after all (a page, plain HTTP, no answer): asked as any other.
    Ask(ReviewLink),
    Failed(UiError),
}

/// A browser download from a site the user trusts for it (GUI-019): it starts
/// now, with the current defaults, and an Undo. A web page, a plain-HTTP file
/// or a link that cannot be checked opens Add Download instead.
fn quick(l: ReviewLink) {
    let core = app::core();
    app::spawn(
        async move {
            let ctx = context_of(&l);
            let info = match core.probe_url_in(&l.url, &ctx).await {
                Ok(i) => i,
                Err(_) => return Quick::Ask(l),
            };
            // the file itself must be https too: a redirect to plain http is asked
            let Some(site) = quick_site(&l.url).filter(|_| !is_web_page(info.content_type.as_deref()) && quick_site(&info.final_url).is_some()) else {
                core.release_probe(&l.url);
                return Quick::Ask(l);
            };
            let mut req = CreateDownloadRequest::new(l.url.clone(), String::new());
            req.referer = l.referrer.clone();
            req.cookie = l.cookie.clone();
            req.user_agent = l.user_agent.clone();
            // a page chose the address; the user chose this site for quick download
            req.source = Some(l.source());
            req.started_by_user = true;
            req.file_name = l.file_name.clone().filter(|n| !n.trim().is_empty());
            req.size_hint = info.size;
            req.mime_hint = info.content_type.clone();
            req.start_immediately = true;
            let out = match core.create_download(req).await {
                Ok(id) => Quick::Started { id, name: info.file_name, site },
                Err(e) => Quick::Failed(e.into()),
            };
            // the download took the probe's connections, or they go after a while (add.rs)
            let url = l.url.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                core.release_probe(&url);
            });
            out
        },
        |q| match q {
            Quick::Started { id, name, site } => {
                let t = app::lang();
                crate::windows::in_app_toast(
                    t.t("quick.started", &[("name", name.into()), ("site", site.into())]),
                    String::new(),
                    crate::notice::NoticeKind::Success,
                    Some(("undo".into(), t.s("common.undo"))),
                    move |_| app::run("undo a quick download", async move { app::core().remove(id, true).await }),
                );
                // a browser download: its Progress window, quietly (round 93)
                watch_progress(id.0);
            }
            Quick::Ask(l) => {
                crate::windows::show_main();
                crate::add::open_from_browser(l);
            }
            Quick::Failed(e) => crate::tools::command_failed(&e),
        },
    );
}

// ── the questions, one at a time in the main window ────────────────────────

struct Waiting {
    key: String,
    prompt: Prompt,
    /// A pairing's: when the extension stops waiting for the answer.
    deadline: Option<Instant>,
}

thread_local! {
    static QUEUE: RefCell<Vec<Waiting>> = const { RefCell::new(Vec::new()) };
    /// The question on screen: its key and the dialog's generation.
    static SHOWN: RefCell<Option<(String, u64)>> = const { RefCell::new(None) };
    static PUMP: slint::Timer = slint::Timer::default();
}

/// Ask `p` in the main window, after what is already waiting; VoltGet comes
/// forward, as this is input only the user can give.
pub fn ask(p: Prompt) {
    let key = p.key();
    let deadline = match &p {
        Prompt::Pairing(x) => Some(Instant::now() + Duration::from_secs(x.expires_in_secs)),
        _ => None,
    };
    let added = QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        if q.iter().any(|w| w.key == key) {
            false
        } else {
            q.push(Waiting { key, prompt: p, deadline });
            true
        }
    });
    if added {
        crate::windows::show_main();
    }
    pump();
}

/// The question with this key was answered elsewhere or expired.
pub fn settle(key: &str) {
    QUEUE.with(|q| q.borrow_mut().retain(|w| w.key != key));
    let shown = SHOWN.with(|s| s.borrow().clone());
    if let Some((k, gen)) = shown {
        if k == key {
            crate::windows::dialog_withdraw(gen);
            SHOWN.with(|s| *s.borrow_mut() = None);
        }
    }
    pump();
}

/// Show the oldest question when the main window's dialog is free; keep a
/// pairing's countdown; ask again a question another dialog took the place of.
fn pump() {
    let Some(m) = crate::windows::main() else { return };
    let now = Instant::now();
    let expired: Vec<String> = QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        let gone = q.iter().filter(|w| w.deadline.is_some_and(|d| d <= now)).map(|w| w.key.clone()).collect();
        q.retain(|w| !w.deadline.is_some_and(|d| d <= now));
        gone
    });
    if let Some((k, gen)) = SHOWN.with(|s| s.borrow().clone()) {
        let ours = crate::windows::dialog_gen() == gen && m.win.get_dialog().shown;
        if ours && expired.contains(&k) {
            crate::windows::dialog_withdraw(gen);
        } else if ours {
            // still on screen: a pairing's seconds left
            let view = QUEUE.with(|q| q.borrow().iter().find(|w| w.key == k).filter(|w| w.deadline.is_some()).map(|w| view(w, now).0));
            if let Some(d) = view {
                m.win.set_dialog(d);
            }
            schedule();
            return;
        }
        SHOWN.with(|s| *s.borrow_mut() = None);
    }
    if m.win.get_dialog().shown {
        // another question or dialog of this layer is open: the question waits
        // for it. Refresh, Tags, the speed limit… do not hold it: the layer is
        // drawn over them (main.slint, as BrowserPrompts in MainWindow.tsx), so a
        // pairing asked while Refresh waits for that browser shows at once and
        // its countdown never runs out unseen (batch 3 review)
        schedule();
        return;
    }
    let head = QUEUE.with(|q| q.borrow().first().map(|w| (w.key.clone(), view(w, now))));
    let Some((key, (d, check))) = head else {
        PUMP.with(|t| t.stop());
        return;
    };
    let k = key.clone();
    let gen = crate::windows::dialog_with(d, &check, move |a| answered(&k, a));
    // a click meant for what was there a moment ago (another question, just
    // withdrawn, had its approve button in the same place) never approves this one
    crate::windows::dialog_hold_ok(gen, OK_HOLD);
    SHOWN.with(|s| *s.borrow_mut() = Some((key, gen)));
    schedule();
}

/// How long a question's approving button (Allow, Download Anyway, Download
/// Now) stays disabled after it appears (batch 3 review). Deny and Cancel
/// work at once.
pub const OK_HOLD: Duration = Duration::from_millis(700);

fn schedule() {
    PUMP.with(|t| {
        if !t.running() {
            t.start(slint::TimerMode::Repeated, Duration::from_secs(1), pump);
        }
    });
}

fn answered(key: &str, a: &str) {
    let checked = crate::windows::dialog_checked();
    let w = QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        q.iter().position(|w| w.key == key).map(|i| q.remove(i))
    });
    SHOWN.with(|s| *s.borrow_mut() = None);
    if let (Some(w), Some(b)) = (w, service()) {
        decide(&b, w.prompt, a, checked);
    }
    pump();
}

/// The user's answer, to the bridge. Only this window answers: no browser request reaches here.
fn decide(b: &Arc<BridgeService>, p: Prompt, a: &str, checked: bool) {
    match p {
        // Deny is the cancel: Escape or a stray click never approves a connection
        Prompt::Pairing(x) => {
            let approve = a == "ok";
            // an Allow the bridge no longer waits for (expired) is said, not silently dropped
            if !b.resolve_pairing(&x.pairing_id, approve) && approve {
                crate::windows::in_app_toast(app::lang().s("add.media.expired"), String::new(), crate::notice::NoticeKind::Warn, None, |_| {});
            }
            crate::browser::changed();
        }
        Prompt::Insecure(h) => {
            let decision = if a == "ok" { InsecureDecision::Download { trust_site: checked && !h.host.is_empty() } } else { InsecureDecision::Cancel };
            let b = b.clone();
            app::run("a plain-HTTP browser download's answer", async move { b.decide_insecure(h.download_id, decision).await });
        }
        Prompt::Confirm(v) => match a {
            "ok" | "extra" => {
                if b.pending_confirmation(&v.confirm_id).is_none() {
                    crate::windows::in_app_toast(app::lang().s("add.media.expired"), String::new(), crate::notice::NoticeKind::Warn, None, |_| {});
                    return;
                }
                let start = a == "ok";
                let b = b.clone();
                app::spawn(async move { b.confirm_pending(&v.confirm_id, None, None, start).await }, |r| {
                    if let Err(message) = r {
                        crate::tools::command_failed(&UiError { kind: "invalid_request", message });
                    }
                });
            }
            _ => b.dismiss_pending(&v.confirm_id),
        },
    }
}

/// `browserName`: a browser's name as the reference shows it.
pub fn browser_name(id: &str) -> &str {
    match id {
        "chrome" => "Google Chrome",
        "edge" => "Microsoft Edge",
        "brave" => "Brave",
        "firefox" => "Firefox",
        "opera" => "Opera",
        "vivaldi" => "Vivaldi",
        "chromium" => "Chromium",
        "other_chromium" => "Chromium browser",
        other => other,
    }
}

/// Text a page chose (a file name, a title, a video choice), as a security
/// question shows it: without the characters that reorder what follows them
/// (U+200E/F, U+061C, U+202A to U+202E, U+2066 to U+2069). The browser
/// validator rejects control characters (Cc) only, and these are format
/// characters (Cf): `invoice\u{202E}fdp.exe` would read "invoiceexe.pdf"
/// (batch 3 review). What the download is saved as is the Core's business;
/// this is what the user is asked about.
pub fn display_safe(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')).collect()
}

/// The hosts a confirmation names, each once, in the order first seen.
fn hosts_of(v: &ConfirmView) -> Vec<&str> {
    let mut seen = HashSet::new();
    v.items.iter().map(|i| i.host.as_str()).filter(|h| !h.is_empty() && seen.insert(*h)).collect()
}

/// A browser kind's id (`chrome`, `other_chromium`…), as its serde name.
pub fn kind_id<T: serde::Serialize>(k: &T) -> String {
    serde_json::to_value(k).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// The dialog for a question, and its check box's label (empty for none).
fn view(w: &Waiting, now: Instant) -> (crate::Dialog, String) {
    let t = app::lang();
    match &w.prompt {
        Prompt::Pairing(p) => {
            let id = kind_id(&p.browser);
            let name = browser_name(&id);
            let major = p.browser_version.split('.').next().unwrap_or_default();
            let left = w.deadline.map(|d| d.saturating_duration_since(now).as_secs_f64().ceil() as i64).unwrap_or(0);
            let meta = format!("{} · {}", t.ltr(&format!("{name} {major}").trim().to_string()), t.t("pairing.expires", &[("seconds", left.into())]));
            (
                crate::Dialog {
                    shown: true,
                    kind: 0,
                    title: t.t("pairing.title", &[("browser", name.into())]).into(),
                    body: format!("{}\n\n{meta}", t.s("pairing.body")).into(),
                    detail: format!("{}: {}", t.s("pairing.code"), p.code).into(),
                    ok: t.s("pairing.allow").into(),
                    ok_kind: 1,
                    cancel: t.s("pairing.deny").into(),
                    extra: "".into(),
                },
                String::new(),
            )
        }
        Prompt::Insecure(h) => {
            let mut body = t.s("insecure.body");
            if h.private {
                body = format!("{body}\n{}", t.s("insecure.private"));
            }
            let what = if h.file_name.is_empty() { h.host.clone() } else { format!("{} · {}", display_safe(&h.file_name), h.host) };
            (
                crate::Dialog {
                    shown: true,
                    kind: 1,
                    title: t.s("insecure.title").into(),
                    body: body.into(),
                    detail: what.into(),
                    ok: t.s("insecure.anyway").into(),
                    ok_kind: 1,
                    cancel: t.s("common.cancel").into(),
                    extra: "".into(),
                },
                if h.host.is_empty() { String::new() } else { t.t("insecure.trust", &[("host", t.ltr(&h.host).into())]) },
            )
        }
        Prompt::Confirm(v) => {
            let first = v.items.first();
            let title = first.and_then(|i| i.title.as_deref().or(i.file_name.as_deref()).map(display_safe)).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| t.s("window.add"));
            let mut lines = Vec::new();
            for i in v.items.iter().take(5) {
                let mut parts = Vec::new();
                if v.items.len() > 1 {
                    if let Some(n) = i.title.as_deref().or(i.file_name.as_deref()) {
                        parts.push(display_safe(n));
                    }
                }
                if let Some(c) = &i.choice {
                    parts.push(format!("{}: {}", t.s("add.media.choice"), display_safe(c)));
                }
                if let Some(s) = i.size_bytes {
                    parts.push(format!("{}: {}{}", t.s("add.size"), if i.size_exact { "" } else { "~" }, t.bytes(s)));
                }
                if let Some(d) = i.disk_bytes {
                    parts.push(t.t("add.media.diskNeeded", &[("size", t.bytes(d).into())]));
                }
                if !parts.is_empty() {
                    lines.push(parts.join(" · "));
                }
            }
            if v.private {
                lines.push(t.s("insecure.private"));
            }
            let hosts = hosts_of(v);
            (
                crate::Dialog {
                    shown: true,
                    kind: 0,
                    title: title.into(),
                    body: lines.join("\n").into(),
                    detail: if hosts.is_empty() { String::new() } else { format!("{}: {}", t.s("add.host"), hosts.join(", ")) }.into(),
                    ok: t.s("add.now").into(),
                    ok_kind: 1,
                    cancel: t.s("common.cancel").into(),
                    extra: t.s("add.later").into(),
                },
                String::new(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_browser::protocol::BrowserKind;
    use voltget_browser_bridge::ConfirmItem;

    fn link(url: &str) -> ReviewLink {
        ReviewLink { url: url.into(), referrer: Some("https://site.example/page".into()), cookie: Some("sid=secret".into()), user_agent: None, file_name: Some("a.zip".into()), browser: Some("Chrome".into()), private: false }
    }

    /// Run-2 lead 1: quick download and Add Batch create a browser's link
    /// with the browser as its source, as Add Download does.
    #[test]
    fn quick_download_and_batch_create_a_browsers_link_as_a_pages_link() {
        let src = include_str!("bridge.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let quick = &code[code.find("fn quick(l: ReviewLink)").unwrap()..];
        let create = quick.find("core.create_download(req)").unwrap();
        assert!(quick[..create].contains("req.source = Some(l.source());") && quick[..create].contains("req.started_by_user = true;"), "{}", &quick[..create]);
        let batch = include_str!("batch.rs").replace("\r\n", "\n");
        assert!(batch.contains("browser: l.browser, private: l.private }"), "Add Batch drops who sent its links");
    }

    /// Every bridge event has a consumer in this app, and each the one the
    /// WebView2 shell gives it. (The match in `plan` has no wildcard: a new
    /// event does not compile until it has one.)
    #[test]
    fn every_bridge_event_has_its_consumer() {
        let pairing = PendingPairing { pairing_id: "0123456789abcdef0123456789abcdef".into(), code: "1234".into(), browser: BrowserKind::Chrome, browser_version: "130.0".into(), extension_id: "x".into(), expires_in_secs: 120 };
        let held = HeldDownload { download_id: 7, host: "plain.example".into(), file_name: "f.bin".into(), browser: None, private: false };
        let view = ConfirmView { confirm_id: "c1".into(), items: vec![ConfirmItem { title: Some("Clip".into()), file_name: None, host: "v.example".into(), choice: None, size_bytes: None, size_exact: false, disk_bytes: None, media: true }], browser: None, private: false };
        let cases: Vec<(BridgeEvent, Vec<Act>)> = vec![
            (BridgeEvent::PairingRequested(pairing.clone()), vec![Act::Ask(Prompt::Pairing(pairing.clone())), Act::Facts]),
            (BridgeEvent::PairingResolved { pairing_id: pairing.pairing_id.clone(), approved: true }, vec![Act::Settle(format!("p:{}", pairing.pairing_id)), Act::Facts]),
            (BridgeEvent::ClientsChanged, vec![Act::Facts]),
            (BridgeEvent::InsecureDownloadHeld(held.clone()), vec![Act::Ask(Prompt::Insecure(held.clone()))]),
            (BridgeEvent::InsecureDownloadResolved { download_id: 7 }, vec![Act::Settle("h:7".into())]),
            (BridgeEvent::DownloadStarted { download_id: 9 }, vec![Act::Progress(9)]),
            (BridgeEvent::ConfirmDownload(view.clone()), vec![Act::Ask(Prompt::Confirm(view.clone()))]),
            (BridgeEvent::ConfirmResolved { confirm_id: "c1".into() }, vec![Act::Settle("c:c1".into())]),
            (BridgeEvent::RefreshCaptured { download_id: 3, link: link("https://dl.example/a.zip") }, vec![Act::Refresh(3, link("https://dl.example/a.zip"))]),
            (BridgeEvent::ReviewRequested(vec![link("https://dl.example/a.zip")]), vec![Act::Review(vec![link("https://dl.example/a.zip")])]),
        ];
        for (ev, want) in cases {
            let name = format!("{:?}", std::mem::discriminant(&ev));
            assert_eq!(plan(ev), want, "{name}");
        }
        // a question and the event that settles it share a key
        assert_eq!(Prompt::Pairing(pairing.clone()).key(), format!("p:{}", pairing.pairing_id));
        assert_eq!(Prompt::Insecure(held).key(), "h:7");
        assert_eq!(Prompt::Confirm(view).key(), "c:c1");
    }

    /// The cookie a browser link carries is never in a log line.
    #[test]
    fn a_reviewed_links_cookie_is_never_in_its_debug_text() {
        let acts = plan(BridgeEvent::ReviewRequested(vec![link("https://dl.example/a.zip?token=t0p")]));
        let s = format!("{acts:?}");
        assert!(!s.contains("secret") && !s.contains("t0p"), "{s}");
    }

    /// ENG-081 and O3-7: no build opens the pipe to an unverified client; a
    /// development build serves no browser pipe at all.
    #[test]
    fn only_a_release_build_serves_the_pipe_and_only_to_the_host_beside_it() {
        assert_eq!(pipe_clients(false, None), PipeClients::Nobody);
        let dir = std::env::temp_dir().join(format!("voltget-native-pipe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("VoltGet.exe");
        assert_eq!(pipe_clients(false, Some(&exe)), PipeClients::Only(dir.join(HOST_EXE)));
        assert_eq!(host_in(&dir), None);
        std::fs::write(dir.join(HOST_EXE), b"").unwrap();
        assert_eq!(pipe_clients(false, Some(&exe)), PipeClients::Only(dir.join(HOST_EXE)));
        assert_eq!(host_in(&dir), Some(dir.join(HOST_EXE)));
        assert_eq!(pipe_clients(true, Some(&exe)), PipeClients::Off);
        assert_eq!(pipe_clients(true, None), PipeClients::Off);
        let _ = std::fs::remove_dir_all(&dir);
        // this test binary is a development build: its own answer is Off
        if cfg!(debug_assertions) {
            assert_eq!(pipe_clients(cfg!(debug_assertions), std::env::current_exe().ok().as_deref()), PipeClients::Off);
        }
    }

    /// The source serves the pipe only through `pipe_clients` (no other
    /// route to `server::serve`), and Options' policy uses this one service.
    #[test]
    fn one_service_and_one_way_to_the_pipe() {
        let src = include_str!("bridge.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        assert_eq!(code.matches("server::serve(").count(), 1);
        assert_eq!(code.matches("BridgeService::new(").count(), 1);
        let serve_fn = &code[code.find("fn serve(").unwrap()..];
        assert!(serve_fn.find("pipe_clients(cfg!(debug_assertions)").unwrap() < serve_fn.find("server::serve(").unwrap());
        let options = include_str!("options/pages_sources.rs");
        assert!(!options.contains("BridgeService::new("), "Options keeps no bridge of its own");
        assert!(options.contains("crate::bridge::require()"));
    }

    #[test]
    fn quick_download_is_only_for_https_sites_named_by_name_and_never_a_page() {
        assert_eq!(quick_site("https://Files.Example.com/a.zip").as_deref(), Some("files.example.com"));
        for no in ["http://files.example.com/a.zip", "https://1.2.3.4/a.zip", "https://[::1]/a.zip", "https://u:p@files.example.com/a.zip", "ftp://files.example.com/a", "not a link"] {
            assert_eq!(quick_site(no), None, "{no}");
        }
        assert!(is_web_page(Some("text/html; charset=utf-8")));
        assert!(is_web_page(Some("application/xhtml+xml")));
        assert!(!is_web_page(Some("application/zip")));
        assert!(!is_web_page(Some("text/htmlx")));
        assert!(!is_web_page(None));
    }

    /// Round 93 (owner requirement 1): a browser download's Progress window
    /// opens at once, quietly (no focus taken, no main window), and only
    /// through `crate::present`, which knows the setting.
    #[test]
    fn a_browser_downloads_progress_window_opens_at_once_and_quietly() {
        let src = include_str!("bridge.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(code.contains("Act::Progress(id) => watch_progress(id),"));
        assert!(!code.contains("crate::progress::open"), "never past the rule, nor the activating open");
        let wp = &code[code.find("fn watch_progress(").unwrap()..];
        let wp = &wp[..wp.find("\n}\n").unwrap()];
        assert!(wp.contains("crate::present::started(id)") && !wp.contains("spawn"), "at once, not after a read: {wp}");
        assert!(include_str!("present.rs").contains("pref_bool(\"showProgressWindow\", true)"), "the setting still decides");
        assert!(!include_str!("windows.rs").contains("crate::bridge::on_events"), "nothing waits for a transfer any more");
    }

    /// Batch 3 review: what a page names is shown without the characters
    /// that would reorder it, and a confirmation names each host once.
    #[test]
    fn a_page_cannot_reorder_what_a_question_shows() {
        assert_eq!(display_safe("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
        for c in ['\u{200E}', '\u{200F}', '\u{061C}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}'] {
            assert_eq!(display_safe(&format!("a{c}b.exe")), "ab.exe", "{:04X}", c as u32);
        }
        assert_eq!(display_safe("فيلم ٢.mp4"), "فيلم ٢.mp4", "a right-to-left name keeps its letters");
        let item = |title: &str, host: &str| ConfirmItem { title: Some(title.into()), file_name: None, host: host.into(), choice: Some("1080p\u{202E}4pm".into()), size_bytes: None, size_exact: false, disk_bytes: None, media: true };
        let v = ConfirmView { confirm_id: "c".into(), items: vec![item("a\u{202E}exe.txt", "a.example"), item("b", "b.example"), item("c", "a.example"), item("d", "")], browser: None, private: false };
        assert_eq!(hosts_of(&v), vec!["a.example", "b.example"], "each host once, even apart");
        let held = HeldDownload { download_id: 7, host: "plain.example".into(), file_name: "invoice\u{202E}fdp.exe".into(), browser: None, private: false };
        let now = Instant::now();
        for p in [Prompt::Insecure(held), Prompt::Confirm(v)] {
            let (d, _) = view(&Waiting { key: p.key(), prompt: p, deadline: None }, now);
            let shown = format!("{}{}{}", d.title, d.body, d.detail);
            assert!(!shown.contains('\u{202E}'), "{shown:?}");
        }
    }

    /// Batch 3 review: the questions answer the keyboard (Escape is the
    /// cancel, which never approves), start on the cancel button, and their
    /// approving button waits a moment after it appears.
    #[test]
    fn the_question_dialog_answers_the_keyboard_and_holds_its_approve_button() {
        let src = include_str!("../ui/main.slint").replace("\r\n", "\n");
        let at = src.find("if dialog.shown: Rectangle {").expect("the dialog layer");
        let dlg = &src[at..at + src[at..].find("// \u{2500}\u{2500} .menu:").expect("the menus, drawn last")];
        assert!(dlg.contains("if (e.text == Key.Escape && dialog.cancel != \"\") { root.dialog-answer(\"cancel\"); return accept; }"), "Escape is Cancel");
        assert!(!dlg.contains("Key.Return"), "Enter approves nothing by itself");
        assert!(dlg.contains("init => { self.focus(); } focus-req: root.dialog-focus;"), "Cancel has the keyboard first, for each new dialog");
        assert!(dlg.contains("changed req => { if (dialog.cancel == \"\") { self.focus(); } }"), "a dialog with no Cancel takes the keyboard itself");
        assert_eq!(dlg.matches("enabled: root.dialog-ok-ready;").count(), 2, "OK and the extra button are held");
        // a held button never clicks from the keyboard, even when it kept the focus
        let btn = include_str!("../ui/widgets.slint").replace("\r\n", "\n");
        assert!(
            btn.contains("            if (!root.enabled) { return reject; }\n            if (e.text == \" \" || e.text == \"\\n\") { root.clicked(); return accept; }"),
            "Btn's keys wait for enabled"
        );
        assert!(OK_HOLD >= Duration::from_millis(500) && OK_HOLD <= Duration::from_millis(1000));
        let w = include_str!("windows.rs").replace("\r\n", "\n");
        let with = &w[w.find("pub fn dialog_with(").unwrap()..];
        let with = &with[..with.find("\n}\n").unwrap()];
        assert!(with.contains("m.win.set_dialog_ok_ready(true);") && with.contains("m.win.set_dialog_focus("), "{with}");
        let hold = &w[w.find("pub fn dialog_hold_ok(").unwrap()..];
        let hold = &hold[..hold.find("\n}\n").unwrap()];
        assert!(hold.contains("m.win.set_dialog_ok_ready(false);"), "{hold}");
        assert!(hold.contains("if dialog_gen() == gen {\n                    m.win.set_dialog_ok_ready(true);"), "a later dialog's hold is its own: {hold}");
        let answer = &w[w.find("pub fn dialog_answer(").unwrap()..];
        let answer = &answer[..answer.find("\n}\n").unwrap()];
        let guard = answer.find("if held_back(a, m.win.get_dialog_ok_ready()) {").expect("the backstop");
        assert!(guard < answer.find("f(a);").unwrap() && guard < answer.find("set_dialog(").unwrap(), "checked before anything is answered: {answer}");
        assert!(crate::windows::held_back("ok", false) && crate::windows::held_back("extra", false));
        assert!(!crate::windows::held_back("cancel", false), "Cancel works at once");
        assert!(!crate::windows::held_back("ok", true) && !crate::windows::held_back("extra", true));
        // each question shown is held, at once
        let b = include_str!("bridge.rs").replace("\r\n", "\n");
        let code = &b[..b.find("#[cfg(test)]").unwrap()];
        let pump = &code[code.find("fn pump() {").unwrap()..];
        let pump = &pump[..pump.find("\n}\n").unwrap()];
        let shown = pump.find("let gen = crate::windows::dialog_with(d, &check, move |a| answered(&k, a));").expect("pump shows the question");
        let held = pump.find("crate::windows::dialog_hold_ok(gen, OK_HOLD);").expect("and holds it");
        assert!(shown < held && !pump[shown..held].contains("SHOWN"), "{pump}");
        assert_eq!(code.matches("crate::windows::dialog_with(").count(), 1, "no question shown another way");
    }

    /// Batch 3 review: a question waits only for another dialog of its own
    /// layer, which is drawn over Refresh, Tags, the speed limit, Info and
    /// Customize Toolbar (BrowserPrompts after them in MainWindow.tsx); when
    /// it goes, the overlay under it has the keyboard again.
    #[test]
    fn a_question_shows_over_the_other_overlays_at_once() {
        let b = include_str!("bridge.rs").replace("\r\n", "\n");
        let code = &b[..b.find("#[cfg(test)]").unwrap()];
        let pump = &code[code.find("fn pump() {").unwrap()..];
        let pump = &pump[..pump.find("\n}\n").unwrap()];
        assert!(pump.contains("    if m.win.get_dialog().shown {\n        // another question or dialog of this layer"), "{pump}");
        assert!(!pump.contains("get_modal()"), "Refresh, Tags... do not hold a question");
        let src = include_str!("../ui/main.slint").replace("\r\n", "\n");
        let layer = src.find("    if dialog.shown: Rectangle {").unwrap();
        for o in ["speed", "info", "tags", "tbc", "refresh", "toast"] {
            let at = src.find(&format!("    if {o}.shown: Rectangle {{")).unwrap_or_else(|| panic!("{o}"));
            assert!(at < layer, "{o} is drawn under the questions");
        }
        assert!(src.contains("changed dialog-up => { if (!root.dialog-up && root.modal) { root.overlay-refocus += 1; } }"));
        assert_eq!(src.matches("property <int> back: root.overlay-refocus;\n").count(), 5, "each overlay takes the keyboard back");
        assert_eq!(src.matches("changed back => { self.focus(); }").count(), 5);
    }

    #[test]
    fn every_question_is_said_in_every_language() {
        for loc in crate::i18n::SUPPORTED.iter().copied() {
            let t = crate::i18n::I18n::new(loc);
            for k in ["pairing.title", "pairing.body", "pairing.code", "pairing.allow", "pairing.deny", "pairing.expires", "insecure.title", "insecure.body", "insecure.private", "insecure.trust", "insecure.anyway", "add.now", "add.later", "add.media.choice", "add.media.expired", "add.host", "quick.started", "common.undo"] {
                assert!(t.has(k), "{loc} {k}");
            }
        }
    }
}
