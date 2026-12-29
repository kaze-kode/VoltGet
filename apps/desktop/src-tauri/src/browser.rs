// SPDX-License-Identifier: AGPL-3.0-only
//! Browser integration in the shell: start the bridge, forward its events,
//! and expose the handful of commands the settings UI needs.
//!
//! The shell still owns no logic here. Pairing, handoff and validation live in
//! `voltget-browser-bridge`; registration lives in `voltget-browser`. Every
//! command below checks its arguments' shape at the Rust boundary before
//! passing them on — the webview is not trusted to send well-formed ids.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

use voltget_app_api::VoltGetCore;
use voltget_browser::origin::Allowlist;
use voltget_browser::protocol::BrowserKind;
use voltget_browser::protocol::ClientState;
use voltget_browser::registration::{default_manifest_dir, Registrar, RegistrationError, RegistrationHealth, TargetBrowser};
use voltget_browser::validate;
use voltget_browser_bridge::{
    BridgeEvent, BridgePolicy, BridgeService, HeldDownload, InsecureDecision, PairedClient, PendingPairing,
};

use crate::bridge::BridgeError;

pub const EV_PAIRING_REQUESTED: &str = "voltget://browser_pairing_requested";
pub const EV_PAIRING_RESOLVED: &str = "voltget://browser_pairing_resolved";
pub const EV_CLIENTS_CHANGED: &str = "voltget://browser_clients_changed";
pub const EV_INSECURE_HELD: &str = "voltget://browser_insecure_download_held";
pub const EV_INSECURE_RESOLVED: &str = "voltget://browser_insecure_download_resolved";
/// Links from the browser's "Download with VoltGet", for the Add Download
/// window (Owner Override 05). To the main window only: they carry the
/// site's cookie for the link.
pub const EV_REVIEW: &str = "voltget://browser_review";
/// The link the browser sent for a download whose Refresh Download Address
/// waited for one (ENG-045). To the main window only: it carries the site's
/// cookie for the link.
pub const EV_REFRESH_CAPTURED: &str = "voltget://browser_refresh_captured";
/// A browser request VoltGet confirms first (video tab, context menu).
pub const EV_CONFIRM_DOWNLOAD: &str = "voltget://browser_confirm_download";
pub const EV_CONFIRM_RESOLVED: &str = "voltget://browser_confirm_resolved";

/// Executable name of the Native Messaging host shipped beside the app.
const HOST_EXE: &str = "voltget-nm-host.exe";

/// The bridge service, as Tauri managed state.
pub struct AppBrowser(pub Arc<BridgeService>);

fn invalid(message: &str) -> BridgeError {
    BridgeError {
        kind: "invalid_request",
        message: message.to_string(),
    }
}

/// The host in `dir`, if it is there.
///
/// Split out from `shipped_host` so the packaged layout can be tested: Tauri
/// copies the `externalBin` sidecar next to the application executable, and a
/// packaging change that puts it anywhere else would otherwise only show up as
/// browser integration silently not working on a user's machine.
pub fn host_in(dir: &Path) -> Option<PathBuf> {
    let host = dir.join(HOST_EXE);
    host.is_file().then_some(host)
}

/// The host next to this executable, if it is installed there.
fn shipped_host() -> Option<PathBuf> {
    host_in(std::env::current_exe().ok()?.parent()?)
}

/// Who may connect to the pipe.
#[derive(Debug, PartialEq, Eq)]
enum PipeClients {
    /// Only this executable: the host beside the app.
    Only(PathBuf),
    /// No one: an app that cannot tell where it is, so cannot name the host
    /// it would accept (O3-7).
    Nobody,
    /// No pipe at all: a development (debug) build never serves the
    /// browser's pipe, not even to the host beside it (ENG-081).
    Off,
}

/// The only executable allowed to connect to the pipe: the host beside the
/// app, in a release build. A missing or moved host means no browser can
/// connect (fail closed), and so does not knowing where the app is (`exe` is
/// `None` when Windows would not say). A development build serves no pipe,
/// whatever its environment: the owner rejected development pipe
/// connections, the expected host's included (ENG-081).
fn pipe_clients(debug_build: bool, exe: Option<&Path>) -> PipeClients {
    if debug_build {
        return PipeClients::Off;
    }
    match exe.and_then(Path::parent) {
        Some(dir) => PipeClients::Only(dir.join(HOST_EXE)),
        None => PipeClients::Nobody,
    }
}

/// Create the service, pump its events to the webview, and serve the pipe.
pub fn start<R: Runtime>(
    app: &AppHandle<R>,
    core: Arc<VoltGetCore>,
    state_dir: PathBuf,
) -> Result<Arc<BridgeService>, String> {
    std::fs::create_dir_all(&state_dir).map_err(|e| e.to_string())?;
    let service = Arc::new(
        BridgeService::new(core, &state_dir, env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?,
    );
    forward_events(app.clone(), service.clone());
    serve(service.clone());
    Ok(service)
}

/// Links to review and video choices that arrived before the main window's
/// page was listening (a cold start from the browser's native host): held
/// here, oldest first, and handed over when it says it is (GUI-009). Before
/// this, an event sent while the page still loaded was simply lost.
struct HeldPrompts {
    ready: bool,
    held: Vec<(&'static str, serde_json::Value)>,
}

/// At most this many wait for the page; a page that never loads must not
/// let the list grow without end.
const MAX_HELD_PROMPTS: usize = 32;

impl HeldPrompts {
    /// One prompt for the main window: `Some` to send it now, `None` when it
    /// is held (or, past [`MAX_HELD_PROMPTS`], let go).
    fn offer(&mut self, name: &'static str, payload: serde_json::Value) -> Option<(&'static str, serde_json::Value)> {
        if self.ready {
            return Some((name, payload));
        }
        if self.held.len() < MAX_HELD_PROMPTS {
            self.held.push((name, payload));
        }
        None
    }

    /// The page listens: what was held, oldest first. Nothing is held after.
    fn release(&mut self) -> Vec<(&'static str, serde_json::Value)> {
        self.ready = true;
        std::mem::take(&mut self.held)
    }
}

fn held_prompts() -> &'static Mutex<HeldPrompts> {
    static HELD: std::sync::OnceLock<Mutex<HeldPrompts>> = std::sync::OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HeldPrompts { ready: false, held: Vec::new() }))
}

/// To the main window now if its page listens, else held for it.
fn to_main_prompts<R: Runtime>(app: &AppHandle<R>, name: &'static str, payload: serde_json::Value) {
    let (now, kept) = {
        let mut h = held_prompts().lock().unwrap_or_else(|e| e.into_inner());
        let before = h.held.len();
        let now = h.offer(name, payload);
        (now, h.held.len() > before)
    };
    let Some((name, payload)) = now else {
        // GUI-009: when a cold start's prompt waited for the page (the event name only, never its links), or was
        // let go because MAX_HELD_PROMPTS were already waiting.
        if kept {
            tracing::info!(event = name, "a browser prompt waits for the main window to listen");
        } else {
            tracing::warn!(event = name, "a browser prompt was let go: too many were already waiting for the main window");
        }
        return;
    };
    if let Err(e) = app.emit_to(crate::windows::MAIN, name, payload) {
        tracing::warn!(error = %e, event = name, "could not hand a browser prompt to the main window");
    }
}

/// The main window's page listens for the browser's prompts: what arrived
/// before it did is handed over now, in order.
#[tauri::command]
pub fn browser_prompts_ready<R: Runtime>(app: AppHandle<R>) {
    let held = held_prompts().lock().unwrap_or_else(|e| e.into_inner()).release();
    // GUI-009: the moment the page listens, and how many prompts waited for it.
    tracing::info!(held = held.len(), "the main window listens for browser prompts");
    for (name, payload) in held {
        if let Err(e) = app.emit_to(crate::windows::MAIN, name, payload) {
            tracing::warn!(error = %e, event = name, "could not hand a held browser prompt to the main window");
        }
    }
}

pub fn forward_events<R: Runtime>(app: AppHandle<R>, service: Arc<BridgeService>) {
    let mut rx = service.subscribe();
    tauri::async_runtime::spawn(async move {
        while let Ok(event) = rx.recv().await {
            let name = match &event {
                BridgeEvent::PairingRequested(_) => EV_PAIRING_REQUESTED,
                BridgeEvent::PairingResolved { .. } => EV_PAIRING_RESOLVED,
                BridgeEvent::ClientsChanged => EV_CLIENTS_CHANGED,
                BridgeEvent::InsecureDownloadHeld(_) => EV_INSECURE_HELD,
                BridgeEvent::InsecureDownloadResolved { .. } => EV_INSECURE_RESOLVED,
                BridgeEvent::ReviewRequested(links) => {
                    // The main window opens the Add Download window (or Add
                    // Batch, for several) with them; no other window hears it.
                    to_main_prompts(&app, EV_REVIEW, serde_json::to_value(links).unwrap_or_default());
                    continue;
                }
                BridgeEvent::RefreshCaptured { download_id, link } => {
                    // The Refresh dialog of that download, in the main window.
                    let payload = serde_json::json!({
                        "download_id": download_id,
                        "url": link.url,
                        "referrer": link.referrer,
                        "cookie": link.cookie,
                        "user_agent": link.user_agent,
                    });
                    to_main_prompts(&app, EV_REFRESH_CAPTURED, payload);
                    continue;
                }
                BridgeEvent::ConfirmDownload(view) => {
                    // A media choice for VoltGet's confirmation: to the main
                    // window, which opens Add Download in its media mode.
                    to_main_prompts(&app, EV_CONFIRM_DOWNLOAD, serde_json::to_value(view).unwrap_or_default());
                    continue;
                }
                BridgeEvent::ConfirmResolved { .. } => EV_CONFIRM_RESOLVED,
                BridgeEvent::DownloadStarted { download_id } => {
                    // Shown like a download started in the app: its Progress
                    // window, if that is on, once it transfers.
                    if let Some(core) = app.try_state::<crate::AppCore>() {
                        let core = core.0.clone();
                        let _ = crate::lifecycle::watch(&app, &core, *download_id).await;
                    }
                    continue;
                }
            };
            // A question for the user (pairing, a held plain-HTTP download)
            // brings VoltGet forward from the main window's prompt, through
            // `show_main_window` — the tray's one show path — not from here.
            if let Err(e) = app.emit(name, &event) {
                tracing::warn!(error = %e, event = name, "could not emit a browser event");
            }
        }
    });
}

#[cfg(windows)]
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
    let cfg = voltget_browser_bridge::ServerConfig {
        pipe_name,
        expected_host,
        allowlist: Allowlist::builtin(),
    };
    tauri::async_runtime::spawn(async move {
        if let Err(e) = voltget_browser_bridge::server::serve(service, cfg).await {
            // Most likely another VoltGet already owns the pipe.
            tracing::error!(error = %e, "browser bridge stopped");
        }
    });
}

#[cfg(not(windows))]
fn serve(_service: Arc<BridgeService>) {
    tracing::warn!("browser integration is only implemented for Windows");
}

// ── commands ───────────────────────────────────────────────────────────────

/// Refresh Download Address, "Get It from the Browser" (ENG-045): the next
/// link the browser sends from this download's sites goes to its Refresh
/// dialog instead of becoming a new download; and the page its link came
/// from, when VoltGet knows it, opens in the browser for the user to click
/// the link again. True when a page was opened.
#[tauri::command]
pub async fn browser_refresh_arm(state: State<'_, AppBrowser>, core: State<'_, crate::AppCore>, id: u64) -> Result<bool, BridgeError> {
    state.0.arm_refresh(id).await.map_err(|e| invalid(&e.to_string()))?;
    let Some(page) = core.0.refresh_page(voltget_app_api::DownloadId(id)).await else { return Ok(false) };
    Ok(open_web_page(&page))
}

/// The Refresh dialog closed: the browser's links are new downloads again.
#[tauri::command]
pub fn browser_refresh_disarm(state: State<'_, AppBrowser>, id: u64) {
    state.0.disarm_refresh(id);
}

/// Open an http(s) page in the user's default browser. Only a download's own
/// recorded page comes here ([`browser_refresh_arm`]).
fn open_web_page(page: &str) -> bool {
    if !(page.starts_with("https://") || page.starts_with("http://")) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (op, file) = (wide("open"), wide(page));
        // SAFETY: NUL-terminated strings that outlive the call; no owner window.
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
        r as isize > 32
    }
    #[cfg(not(windows))]
    false
}

#[tauri::command]
pub fn browser_pending_pairings(state: State<'_, AppBrowser>) -> Vec<PendingPairing> {
    state.0.pending_pairings()
}

#[tauri::command]
pub fn browser_resolve_pairing(
    state: State<'_, AppBrowser>,
    pairing_id: String,
    approve: bool,
) -> Result<bool, BridgeError> {
    if pairing_id.len() != 32 || !pairing_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(invalid("invalid pairing id"));
    }
    Ok(state.0.resolve_pairing(&pairing_id, approve))
}

/// A paired client, without its token digest: the UI has no use for it.
#[derive(Debug, Serialize)]
pub struct ClientView {
    pub install_id: String,
    /// Which browser, by id (`chrome`, `brave`…): what a row matches on.
    pub kind: BrowserKind,
    /// Its name, for display.
    pub browser: String,
    pub browser_version: String,
    pub extension_version: String,
    pub extension_id: String,
    pub paired_at_unix: u64,
    pub last_seen_unix: u64,
    /// What the extension last reported it may do; absent until it has.
    pub state: Option<ClientState>,
}

impl From<PairedClient> for ClientView {
    fn from(c: PairedClient) -> Self {
        Self {
            install_id: c.install_id,
            kind: c.browser,
            browser: c.browser.display_name().to_string(),
            browser_version: c.browser_version,
            extension_version: c.extension_version,
            extension_id: c.origin.extension_id().to_string(),
            paired_at_unix: c.paired_at_unix,
            last_seen_unix: c.last_seen_unix,
            state: c.state,
        }
    }
}

#[tauri::command]
pub fn browser_clients(state: State<'_, AppBrowser>) -> Vec<ClientView> {
    state.0.clients().into_iter().map(ClientView::from).collect()
}

#[tauri::command]
pub fn browser_revoke_client(state: State<'_, AppBrowser>, install_id: String) -> Result<bool, BridgeError> {
    validate::uuid("install id", &install_id).map_err(|e| invalid(&e.to_string()))?;
    state.0.revoke(&install_id).map_err(|e| BridgeError {
        kind: "store",
        message: e.to_string(),
    })
}

#[tauri::command]
pub fn browser_policy(state: State<'_, AppBrowser>) -> BridgePolicy {
    state.0.policy()
}

#[tauri::command]
pub fn browser_set_policy(state: State<'_, AppBrowser>, policy: BridgePolicy) -> Result<(), BridgeError> {
    state.0.set_policy(policy).map_err(|e| BridgeError { kind: "io", message: e.to_string() })
}

/// Plain-HTTP browser downloads waiting for "Download anyway" or "Cancel".
#[tauri::command]
pub async fn browser_held_downloads(state: State<'_, AppBrowser>) -> Result<Vec<HeldDownload>, BridgeError> {
    Ok(state.0.held_downloads().await)
}

/// The user's answer to "Connection isn't secure". Only this window can give
/// it: no browser request reaches this path.
#[tauri::command]
pub async fn browser_decide_insecure(
    state: State<'_, AppBrowser>,
    download_id: u64,
    decision: InsecureDecision,
) -> Result<(), BridgeError> {
    Ok(state.0.decide_insecure(download_id, decision).await?)
}

/// What a browser request waiting for confirmation shows (title, choice,
/// size, host). `None` once it was confirmed, dismissed or expired.
#[tauri::command]
pub fn browser_pending_confirmation(state: State<'_, AppBrowser>, confirm_id: String) -> Option<voltget_browser_bridge::ConfirmView> {
    state.0.pending_confirmation(&confirm_id)
}

/// The user started a confirmed browser request from VoltGet's window: the
/// downloads are created only now. Only this window can do it; no browser
/// request reaches this path.
#[tauri::command]
pub async fn browser_confirm_download(
    state: State<'_, AppBrowser>,
    confirm_id: String,
    destination_dir: Option<String>,
    file_name: Option<String>,
    start: bool,
) -> Result<Vec<u64>, BridgeError> {
    state.0.confirm_pending(&confirm_id, destination_dir, file_name, start).await.map_err(|message| BridgeError { kind: "invalid", message })
}

/// The user closed the confirmation: nothing is downloaded.
#[tauri::command]
pub fn browser_dismiss_download(state: State<'_, AppBrowser>, confirm_id: String) {
    state.0.dismiss_pending(&confirm_id);
}

#[tauri::command]
pub fn browser_trusted_http_sites(state: State<'_, AppBrowser>) -> Vec<String> {
    state.0.trusted_http_sites()
}

#[tauri::command]
pub fn browser_forget_http_site(state: State<'_, AppBrowser>, host: String) -> Result<bool, BridgeError> {
    state.0.forget_http_site(&host).map_err(|e| BridgeError {
        kind: "store",
        message: e.to_string(),
    })
}

#[derive(Debug, Serialize)]
pub struct IntegrationStatus {
    pub browser: TargetBrowser,
    pub registered: bool,
    pub host_installed: bool,
    /// Whether the browser itself is on this PC (informational).
    pub browser_installed: bool,
    /// What its registration looks like against this VoltGet's host.
    pub health: RegistrationHealth,
    /// Tested end to end with VoltGet's extension and host. Opera and Vivaldi
    /// load the Chrome extension, but no release has been verified in them,
    /// so they are offered and never claimed.
    pub verified: bool,
    /// The extension's page in this browser's official store, once it is
    /// published there ([`store_url`]). Absent: installed by hand from the
    /// folder VoltGet ships.
    pub store_url: Option<&'static str>,
    /// The user removed it: VoltGet does not set it up again by itself.
    pub removed: bool,
}

/// Browsers verified end to end (Phase C gate: Chrome, Edge, Brave, Firefox).
pub fn verified(b: TargetBrowser) -> bool {
    matches!(b, TargetBrowser::Chrome | TargetBrowser::Edge | TargetBrowser::Brave | TargetBrowser::Firefox)
}

/// The extension's listing in each browser's official store. Every entry is
/// empty until the extension is published: an invented or guessed store id
/// would send users to someone else's extension. Publishing fills in these
/// lines and nothing else; Connect then opens the listing ("Add to Chrome")
/// instead of the folder. A future managed deployment would add its policy
/// route beside this, never in place of it.
pub fn store_url(b: TargetBrowser) -> Option<&'static str> {
    match b {
        TargetBrowser::Chrome | TargetBrowser::Brave => None,
        TargetBrowser::Edge => None,
        TargetBrowser::Firefox => None,
        TargetBrowser::Opera | TargetBrowser::Vivaldi => None,
    }
}

/// The browsers the user removed, from the preferences.
fn removed_browsers<R: Runtime>(app: &AppHandle<R>) -> Vec<String> {
    app.try_state::<crate::prefs::AppPrefs>()
        .and_then(|p| p.0.get().get("browsersRemoved").cloned())
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .unwrap_or_default()
}

fn set_removed<R: Runtime>(app: &AppHandle<R>, browser: TargetBrowser, removed: bool) {
    let Some(prefs) = app.try_state::<crate::prefs::AppPrefs>() else { return };
    let id = browser.id().to_string();
    let mut list = removed_browsers(app);
    list.retain(|b| *b != id);
    if removed {
        list.push(id);
    }
    let mut patch = serde_json::Map::new();
    patch.insert("browsersRemoved".into(), serde_json::json!(list));
    if let Ok(values) = prefs.0.set(patch) {
        let _ = app.emit(crate::prefs::EV_PREFS, &values);
    }
}

/// Whether a registrar asks to move the shared manifest now, or only when a
/// failed move is due to be tried again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Now,
    IfDue,
}

/// The first wait after a failed move, doubled after each further one up to
/// [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// Moving the manifest a build shared between browsers
/// ([`Registrar::adopt_family_manifests`]), which every [`registrar`] asks for
/// and the status bar reads every 30 s. While a browser holds the file the
/// move fails each time, so a failure is logged once per run of failures,
/// with one INFO line when a move works again, and a poll
/// ([`Attempt::IfDue`]) tries less often the longer the run: 30 s, doubling to
/// 30 min. A user's own action ([`Attempt::Now`]) always tries.
struct ManifestAdoption {
    /// The last move failed; the failure has been logged.
    failing: AtomicBool,
    /// After a failure: when a poll may try again, and the wait that set it.
    retry: Mutex<Option<(Instant, Duration)>>,
}

impl ManifestAdoption {
    const fn new() -> Self {
        Self {
            failing: AtomicBool::new(false),
            retry: Mutex::new(None),
        }
    }

    fn run(&self, r: &Registrar, now: Instant, when: Attempt) {
        // Held across the move, so two commands never race over one file.
        let mut retry = self.retry.lock().unwrap_or_else(|e| e.into_inner());
        if when == Attempt::IfDue && retry.is_some_and(|(at, _)| now < at) {
            return;
        }
        let moved = r.adopt_family_manifests();
        self.report(&moved);
        *retry = match moved {
            Ok(_) => None,
            Err(_) => {
                let wait = retry.map_or(RETRY_FIRST, |(_, last)| (last * 2).min(RETRY_MAX));
                Some((now + wait, wait))
            }
        };
    }

    /// Say that moving the manifest failed, or works again.
    fn report(&self, moved: &Result<u32, RegistrationError>) {
        match moved {
            Err(e) if !self.failing.swap(true, Ordering::SeqCst) => {
                tracing::warn!(error = %e, "could not move the shared native messaging manifest")
            }
            Ok(_) if self.failing.swap(false, Ordering::SeqCst) => {
                tracing::info!("the shared native messaging manifest can be moved again")
            }
            _ => {}
        }
        if let Ok(n @ 1..) = moved {
            tracing::info!(browsers = n, "gave each browser its own native messaging manifest");
        }
    }
}

static ADOPTION: ManifestAdoption = ManifestAdoption::new();

/// Whether this copy may move manifests and rewrite the browsers' registry
/// keys while it only reads their status: an installed release build, as
/// the shell's other registrations allow (`autostart::registrable`). A
/// development build, or one on scratch data (`VOLTGET_DEV_DATA`), reads and
/// changes nothing (ENG-081, GUI-071): its status reads used to rewrite the
/// installed copy's native-messaging registration.
pub fn adoption_allowed(debug: bool, dev_data: bool) -> bool {
    !debug && !dev_data
}

/// ENG-081 (the owner's policy): a development build sets up, repairs and
/// removes no browser integration. It would point the user's browsers at a
/// build folder, or take the installed copy's registration away. Release
/// builds are unchanged.
pub fn registration_writes(debug: bool) -> Result<(), BridgeError> {
    if debug {
        return Err(BridgeError { kind: "registration", message: "a development build does not change browser integration".into() });
    }
    Ok(())
}

/// The per-user registrar, with a registration from a build that shared one
/// manifest between Chromium browsers first given to each browser as its own
/// (a no-op once done), so every command sees per-browser state.
fn registrar(when: Attempt) -> Result<Registrar, BridgeError> {
    let r = default_manifest_dir()
        .map(Registrar::user)
        .ok_or_else(|| invalid("LOCALAPPDATA is not set"))?;
    prepare(&r, &ADOPTION, when, cfg!(debug_assertions), std::env::var_os("VOLTGET_DEV_DATA").is_some());
    Ok(r)
}

/// What a registrar is given before a status read or a command uses it: an
/// installed release build first gives each browser its own manifest; a
/// development build, or one on scratch data, changes nothing (ENG-081). Apart
/// from [`registrar`] so the rule can be tested against a test root.
fn prepare(r: &Registrar, adoption: &ManifestAdoption, when: Attempt, debug: bool, dev_data: bool) {
    if adoption_allowed(debug, dev_data) {
        adoption.run(r, Instant::now(), when);
    }
}

#[tauri::command]
pub fn browser_integration_status<R: Runtime>(app: AppHandle<R>) -> Result<Vec<IntegrationStatus>, BridgeError> {
    let r = registrar(Attempt::IfDue)?;
    let host = shipped_host();
    let allow = Allowlist::builtin();
    let removed = removed_browsers(&app);
    Ok(TargetBrowser::ALL
        .iter()
        .map(|b| IntegrationStatus {
            browser: *b,
            registered: r.is_registered(*b),
            host_installed: host.is_some(),
            browser_installed: b.installed(),
            health: r.health(*b, host.as_deref(), &allow),
            verified: verified(*b),
            store_url: store_url(*b),
            removed: removed.iter().any(|x| x == b.id()),
        })
        .collect())
}

/// Repair Browser Integration: write every verified browser on this PC
/// afresh (manifest, key, host path,
/// allowed extension ids), and repair any other browser the user set up.
/// Browsers the user removed are left alone. Pairings are not touched: they
/// live in the bridge, not in the registration. Returns the browsers now set
/// up.
#[tauri::command]
pub fn browser_repair_all<R: Runtime>(app: AppHandle<R>) -> Result<Vec<TargetBrowser>, BridgeError> {
    let host = shipped_host().ok_or_else(|| invalid("the VoltGet browser host is not installed beside the app"))?;
    registration_writes(cfg!(debug_assertions))?;
    let r = registrar(Attempt::Now)?;
    let allow = Allowlist::builtin();
    let removed = removed_browsers(&app);
    let mut done = Vec::new();
    for b in TargetBrowser::ALL {
        let wanted = (verified(b) && b.installed() && !removed.iter().any(|x| x == b.id())) || r.is_registered(b);
        if wanted {
            r.register(b, &host, &allow).map_err(|e| BridgeError { kind: "registration", message: e.to_string() })?;
            done.push(b);
        }
    }
    tracing::info!(browsers = ?done, "repaired browser integration");
    Ok(done)
}

/// Connect's install step for one browser: its store listing when the
/// extension is published there ([`store_url`]), else the folder VoltGet
/// ships, for "Load unpacked". Returns which was opened: `"store"` or
/// `"folder"`.
#[tauri::command]
pub fn browser_install_extension<R: Runtime>(app: AppHandle<R>, browser: TargetBrowser) -> Result<&'static str, BridgeError> {
    if let Some(url) = store_url(browser) {
        tauri_plugin_opener::open_url(url, None::<&str>).map_err(|e| BridgeError { kind: "open", message: e.to_string() })?;
        return Ok("store");
    }
    browser_open_extension_folder(app)?;
    Ok("folder")
}

/// Register again every browser that is set up but whose registration no
/// longer matches this VoltGet (moved, reinstalled, a key removed, a new
/// extension id). Browsers that are not set up are left alone.
#[tauri::command]
pub fn browser_repair() -> Result<Vec<TargetBrowser>, BridgeError> {
    let host = shipped_host().ok_or_else(|| invalid("the VoltGet browser host is not installed beside the app"))?;
    registration_writes(cfg!(debug_assertions))?;
    let repaired = registrar(Attempt::Now)?.repair(&host, &Allowlist::builtin()).map_err(|e| BridgeError {
        kind: "registration",
        message: e.to_string(),
    })?;
    if !repaired.is_empty() {
        tracing::info!(?repaired, "repaired browser registrations");
    }
    Ok(repaired)
}

/// The browser extension VoltGet ships (the `extension/` resource), for
/// loading it by hand until it is in the browsers' stores. A development
/// build falls back to the source folder.
fn extension_dir<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    let bundled = app.path().resource_dir().ok().map(|d| d.join("extension"));
    let dev = cfg!(debug_assertions).then(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../extensions/browser"));
    [bundled, dev].into_iter().flatten().find(|d| d.join("manifest.json").is_file())
}

#[tauri::command]
pub fn browser_open_extension_folder<R: Runtime>(app: AppHandle<R>) -> Result<(), BridgeError> {
    let dir = extension_dir(&app).ok_or_else(|| BridgeError { kind: "missing_file", message: "this build does not include the browser extension".into() })?;
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| BridgeError { kind: "open", message: e.to_string() })
}

/// At start-up, an installed VoltGet quietly repairs the registrations the
/// user set up (after an update moved the host, say). A development build
/// never does: it would point the user's browsers at a build folder.
pub fn repair_on_start() {
    if cfg!(debug_assertions) {
        return;
    }
    let (Some(host), Ok(r)) = (shipped_host(), registrar(Attempt::Now)) else { return };
    match r.repair(&host, &Allowlist::builtin()) {
        Ok(v) if v.is_empty() => {}
        Ok(v) => tracing::info!(repaired = ?v, "repaired browser registrations at start-up"),
        Err(e) => tracing::warn!(error = %e, "could not repair browser registrations"),
    }
}

/// Which browsers a start sets up by itself: verified, on this PC, not set
/// up yet, and not removed by the user.
pub fn to_provision(candidates: &[(TargetBrowser, bool, bool)], removed: &[String]) -> Vec<TargetBrowser> {
    candidates
        .iter()
        .filter(|(b, installed, registered)| verified(*b) && *installed && !*registered && !removed.iter().any(|x| x == b.id()))
        .map(|(b, _, _)| *b)
        .collect()
}

/// The native host needs no user step, so an installed VoltGet registers it
/// with every verified browser on this PC at start (the installer's first
/// launch included). Per user, idempotent, and only VoltGet's own key and
/// manifest; it lets VoltGet's extension, and only it, talk to the host once
/// the user adds the extension. A browser the user removed stays removed. A
/// development build never does this (it would point the browsers at a
/// build folder).
pub fn provision_on_start<R: Runtime>(app: &AppHandle<R>) {
    if cfg!(debug_assertions) {
        return;
    }
    let (Some(host), Ok(r)) = (shipped_host(), registrar(Attempt::Now)) else { return };
    let candidates: Vec<_> = TargetBrowser::ALL.iter().map(|b| (*b, b.installed(), r.is_registered(*b))).collect();
    for b in to_provision(&candidates, &removed_browsers(app)) {
        match r.register(b, &host, &Allowlist::builtin()) {
            Ok(_) => tracing::info!(browser = b.id(), "set up the browser host"),
            Err(e) => tracing::warn!(browser = b.id(), error = %e, "could not set up the browser host"),
        }
    }
}

/// Register the shipped host with the chosen browsers. The browser list is an
/// enum, so nothing but the four known targets can be named, and the host
/// path is never taken from the webview.
#[tauri::command]
pub fn browser_register<R: Runtime>(app: AppHandle<R>, browsers: Vec<TargetBrowser>) -> Result<(), BridgeError> {
    let host = shipped_host().ok_or_else(|| invalid("the VoltGet browser host is not installed beside the app"))?;
    registration_writes(cfg!(debug_assertions))?;
    let r = registrar(Attempt::Now)?;
    for b in browsers {
        r.register(b, &host, &Allowlist::builtin()).map_err(|e| BridgeError {
            kind: "registration",
            message: e.to_string(),
        })?;
        set_removed(&app, b, false);
    }
    Ok(())
}

#[tauri::command]
pub fn browser_unregister<R: Runtime>(app: AppHandle<R>, browsers: Vec<TargetBrowser>) -> Result<(), BridgeError> {
    registration_writes(cfg!(debug_assertions))?;
    let r = registrar(Attempt::Now)?;
    for b in browsers {
        r.unregister(b).map_err(|e| BridgeError {
            kind: "registration",
            message: e.to_string(),
        })?;
        // Removed on purpose: not set up again at the next start.
        set_removed(&app, b, true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use TargetBrowser::*;

    #[test]
    fn prompts_before_the_page_listens_are_held_in_order_and_bounded() {
        // GUI-009: a cold start from the browser's native host.
        let mut h = HeldPrompts { ready: false, held: Vec::new() };
        for i in 0..40 {
            assert!(h.offer(if i % 2 == 0 { EV_REVIEW } else { "voltget://video_choice" }, serde_json::json!({ "n": i })).is_none(), "{i}: sent before the page listened");
        }
        let held = h.release();
        assert_eq!(held.len(), MAX_HELD_PROMPTS, "at most 32 wait");
        let order: Vec<i64> = held.iter().map(|(_, p)| p["n"].as_i64().unwrap()).collect();
        assert_eq!(order, (0..32).collect::<Vec<i64>>(), "oldest first, the earliest kept");
        assert_eq!(held[1].0, "voltget://video_choice");
        // Once it listens, each goes at once and nothing waits.
        assert_eq!(h.offer(EV_REVIEW, serde_json::json!({ "n": 99 })), Some((EV_REVIEW, serde_json::json!({ "n": 99 }))));
        assert!(h.release().is_empty());
    }

    #[test]
    fn only_an_installed_release_copy_moves_manifests_while_reading_status() {
        // ENG-081, GUI-071: a development build, or one on scratch data,
        // reads the browsers' state and writes nothing.
        assert!(adoption_allowed(false, false));
        assert!(!adoption_allowed(true, false));
        assert!(!adoption_allowed(false, true));
        assert!(!adoption_allowed(true, true));
    }

    /// ENG-081 acceptance: "Debug build status read leaves HKCU and manifest
    /// dir byte-identical (snapshot test); release build still migrates." A
    /// test root (`HKCU\Software\VoltGetTest-eng081-*`) and a temporary
    /// manifest folder hold the legacy shape an installed release build
    /// migrates: one shared Chromium manifest that Chrome's and Edge's keys
    /// point at. A development build, or scratch data, reads it and leaves the
    /// subtree and the folder byte-identical; a release build gives each
    /// browser its own manifest. It writes a scratch HKCU key, so it is not in
    /// the gate (ENG-081 policy): run in the owner-approved D16 session.
    #[cfg(windows)]
    #[test]
    #[ignore = "ENG-081 snapshot: writes a scratch HKCU key; run in the D16 session (owner-approved)"]
    fn a_development_status_read_changes_nothing_and_a_release_one_still_migrates() {
        use voltget_browser::registration::HostManifest;
        struct Scratch(PathBuf, String);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
                let _ = std::process::Command::new("reg").args(["delete", &format!(r"HKCU\{}", self.1), "/f"]).output();
            }
        }
        let n = format!("{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let scratch = Scratch(std::env::temp_dir().join(format!("voltget-eng081-{n}")), format!(r"Software\VoltGetTest-eng081-{n}"));
        let r = Registrar::under_test_root(&scratch.0, scratch.1.clone());
        std::fs::create_dir_all(&scratch.0).unwrap();
        let shared = r.family_manifest_path("chromium");
        let host = std::env::current_exe().unwrap();
        let m = HostManifest::for_browser(Chrome, &host, &Allowlist::builtin());
        std::fs::write(&shared, serde_json::to_vec(&m).unwrap()).unwrap();
        for b in [Chrome, Edge] {
            let out = std::process::Command::new("reg").args(["add", &format!(r"HKCU\{}", r.key_path(b)), "/ve", "/d", &shared.to_string_lossy(), "/f"]).output().unwrap();
            assert!(out.status.success(), "staging {b:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        // The subtree as `reg query /s` prints it, and every file with its bytes.
        let snapshot = || {
            let keys = std::process::Command::new("reg").args(["query", &format!(r"HKCU\{}", scratch.1), "/s"]).output().unwrap();
            let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&scratch.0).unwrap().map(|e| e.unwrap().path()).map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap())).collect();
            files.sort();
            (String::from_utf8_lossy(&keys.stdout).into_owned(), files)
        };
        let before = snapshot();
        assert!(before.0.contains("chromium"), "staged: {}", before.0);
        for (debug, dev_data) in [(true, false), (true, true), (false, true)] {
            prepare(&r, &ManifestAdoption::new(), Attempt::Now, debug, dev_data);
            assert!(snapshot() == before, "debug {debug}, scratch data {dev_data}: the registry or the manifest folder changed");
        }
        prepare(&r, &ManifestAdoption::new(), Attempt::Now, false, false);
        assert!(!shared.exists(), "a release build still migrates the shared manifest");
        assert!(r.is_registered(Chrome) && r.is_registered(Edge), "each browser has its own manifest");
        assert!(snapshot() != before);
    }

    /// ENG-081, the gate's half of the snapshot test above, which writes no
    /// registry key: a test root that does not exist (adoption only reads it)
    /// and a temporary folder holding a shared manifest that no key points at.
    /// A development build, or scratch data, leaves the folder byte-identical;
    /// a release build runs the adoption, which drops the unused shared file.
    #[cfg(windows)]
    #[test]
    fn a_development_status_read_runs_no_manifest_adoption() {
        struct Dir(PathBuf);
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let n = format!("{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let dir = Dir(std::env::temp_dir().join(format!("voltget-eng081-gate-{n}")));
        std::fs::create_dir_all(&dir.0).unwrap();
        let r = Registrar::under_test_root(&dir.0, format!(r"Software\VoltGetTest-eng081-absent-{n}"));
        let shared = r.family_manifest_path("chromium");
        std::fs::write(&shared, b"{\"name\":\"legacy shared manifest\"}").unwrap();
        let files = || {
            let mut f: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().path()).map(|p| { let b = std::fs::read(&p).unwrap(); (p, b) }).collect();
            f.sort();
            f
        };
        let before = files();
        for (debug, dev_data) in [(true, false), (true, true), (false, true)] {
            prepare(&r, &ManifestAdoption::new(), Attempt::Now, debug, dev_data);
            assert!(files() == before, "debug {debug}, scratch data {dev_data}: the manifest folder changed");
        }
        prepare(&r, &ManifestAdoption::new(), Attempt::Now, false, false);
        assert!(!shared.exists(), "a release build runs the adoption (the unused shared manifest goes)");
        assert!(!r.is_registered(Chrome) && !r.is_registered(Edge), "and registers nothing it was not asked to");
    }

    /// ENG-081 (owner policy, R5): a development build writes no browser
    /// registration, from any command; a release build may. Decided without
    /// touching the registry or a manifest.
    #[test]
    fn a_development_build_changes_no_browser_registration() {
        let err = registration_writes(true).unwrap_err();
        assert_eq!(err.kind, "registration");
        assert!(err.message.contains("development build"), "{}", err.message);
        assert!(registration_writes(false).is_ok());
        // This test binary is a development build: its own answer is a refusal.
        if cfg!(debug_assertions) {
            assert!(registration_writes(cfg!(debug_assertions)).is_err());
        }
    }

    #[test]
    fn a_start_sets_up_only_verified_browsers_on_this_pc_the_user_kept() {
        let pc = [(Chrome, true, false), (Edge, true, true), (Brave, false, false), (Firefox, true, false), (Opera, true, false), (Vivaldi, true, false)];
        // Edge is already set up, Brave is not on this PC, Opera and Vivaldi
        // are not verified.
        assert_eq!(to_provision(&pc, &[]), vec![Chrome, Firefox]);
        // Removed by the user: stays removed.
        assert_eq!(to_provision(&pc, &["firefox".to_string()]), vec![Chrome]);
    }

    /// O3-7, ENG-081: no build opens the pipe to an unverified client. Not
    /// knowing where the app is accepts nobody; otherwise only the host
    /// beside the app, there or not (the owner rejected development pipe
    /// connections). A release build's answer.
    #[test]
    fn no_build_accepts_an_unverified_pipe_client() {
        assert_eq!(pipe_clients(false, None), PipeClients::Nobody);
        let dir = std::env::temp_dir().join(format!("voltget-pipe-clients-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("voltget.exe");
        // The host beside the app, present or not (a missing host means no
        // browser connects): never anyone else.
        assert_eq!(pipe_clients(false, Some(&exe)), PipeClients::Only(dir.join(HOST_EXE)));
        std::fs::write(dir.join(HOST_EXE), b"").unwrap();
        assert_eq!(pipe_clients(false, Some(&exe)), PipeClients::Only(dir.join(HOST_EXE)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ENG-081 (owner correction): a development build serves no browser
    /// pipe, not even to the expected host beside it, wherever it is and
    /// whatever its environment says. Decided without opening any pipe.
    #[test]
    fn a_development_build_serves_no_browser_pipe() {
        let dir = std::env::temp_dir().join(format!("voltget-pipe-off-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(HOST_EXE), b"").unwrap();
        let exe = dir.join("voltget.exe");
        assert_eq!(pipe_clients(true, Some(&exe)), PipeClients::Off);
        assert_eq!(pipe_clients(true, None), PipeClients::Off);
        let _ = std::fs::remove_dir_all(&dir);
        // This test binary is a development build: its own answer is Off.
        if cfg!(debug_assertions) {
            assert_eq!(pipe_clients(cfg!(debug_assertions), std::env::current_exe().ok().as_deref()), PipeClients::Off);
        }
    }

    #[test]
    fn no_store_listing_is_claimed_before_the_extension_is_published() {
        for b in TargetBrowser::ALL {
            assert_eq!(store_url(b), None, "{b:?}");
        }
        assert!(verified(Chrome) && verified(Edge) && verified(Brave) && verified(Firefox));
        assert!(!verified(Opera) && !verified(Vivaldi));
    }

    /// What the layer below saw: level and message.
    #[derive(Clone, Default)]
    struct Capture(Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            struct Message<'a>(&'a mut String);
            impl tracing::field::Visit for Message<'_> {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        *self.0 = format!("{value:?}");
                    }
                }
            }
            let mut message = String::new();
            event.record(&mut Message(&mut message));
            self.0.lock().unwrap().push((*event.metadata().level(), message));
        }
    }

    impl Capture {
        fn count(&self, level: tracing::Level, text: &str) -> usize {
            self.0.lock().unwrap().iter().filter(|(l, m)| *l == level && m.contains(text)).count()
        }
    }

    /// A manifest folder and a registry root of the test's own, gone when it
    /// ends. The root is under `Software\VoltGet-Test-`, never a browser's key.
    #[cfg(windows)]
    struct Scratch {
        dir: PathBuf,
        root: String,
    }

    #[cfg(windows)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            let _ = crate::hkcu::delete_tree(&self.root);
        }
    }

    /// The installed app's log for 2026-09-28: a browser held the manifest
    /// for hours, and the status bar's 30 s poll warned on every read. A
    /// streak of failures is said once, polls back off (30 s, doubling), and
    /// once the move works it is said, so the next streak is said too.
    #[cfg(windows)]
    #[test]
    fn a_locked_shared_manifest_is_warned_about_once_per_streak_and_polled_less_often() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::time::Duration;
        use tracing_subscriber::prelude::*;

        let capture = Capture::default();
        let _log = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let n = format!("{}-{nanos}", std::process::id());
        let scratch = Scratch {
            dir: std::env::temp_dir().join(format!("voltget-adopt-{n}")),
            root: format!(r"Software\VoltGet-Test-adopt-{n}"),
        };
        let r = Registrar::under_test_root(&scratch.dir, scratch.root.clone());
        let shared = scratch.dir.join(format!("{}.chromium.json", voltget_browser::HOST_NAME));
        let own = scratch.dir.join(format!("{}.chrome.json", voltget_browser::HOST_NAME));
        std::fs::create_dir_all(&scratch.dir).unwrap();
        // What an old build left: Chrome's key names the shared manifest,
        // and Chrome's own manifest is held open by someone else.
        let old_build = || {
            std::fs::write(&shared, b"{}").unwrap();
            crate::hkcu::set_string(&r.key_path(Chrome), "", &shared.to_string_lossy()).unwrap();
            std::fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(&own).unwrap()
        };
        const WARNING: &str = "could not move the shared native messaging manifest";
        let adoption = ManifestAdoption::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);

        // Ten minutes of the status bar's polls against a held file.
        let held = old_build();
        for s in (0..=600).step_by(30) {
            adoption.run(&r, at(s), Attempt::IfDue);
        }
        assert_eq!(capture.count(tracing::Level::WARN, WARNING), 1, "one streak, one warning");

        // Tried at 0, 30, 90, 210 and 450 s; next at 930. Freed at 600, the
        // 630 s poll does not try yet, and the 930 s one moves it.
        drop(held);
        adoption.run(&r, at(630), Attempt::IfDue);
        assert_eq!(r.registered_manifest(Chrome), Some(shared.clone()), "not due yet");
        adoption.run(&r, at(930), Attempt::IfDue);
        assert_eq!(r.registered_manifest(Chrome), Some(own.clone()), "moved once due");
        assert_eq!(capture.count(tracing::Level::INFO, "can be moved again"), 1);

        // A new streak is said again, and a user's own action (Repair) does
        // not wait for the poll's back-off.
        let held = old_build();
        adoption.run(&r, at(960), Attempt::IfDue);
        assert_eq!(capture.count(tracing::Level::WARN, WARNING), 2, "a new streak, a new warning");
        drop(held);
        adoption.run(&r, at(961), Attempt::Now);
        assert_eq!(r.registered_manifest(Chrome), Some(own.clone()), "Repair tries at once");
    }
}
