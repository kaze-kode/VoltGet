// SPDX-License-Identifier: AGPL-3.0-only
//! Browser Integration (windows/BrowserWindow.tsx, OptionsPanels.tsx
//! `BrowserCenter`, windows/BrowserSetup.tsx) and the status bar's browser
//! summary (main/StatusBar.tsx `summarizeBrowsers`).
//!
//! ```text
//!   Browser          Extension               Native host       Status
//!   Google Chrome    Connected               Configured        Connected ✓      [Remove]
//!   Microsoft Edge   Waiting for extension   Configured        Extension missing [Connect]
//!   Firefox          Not added               Not set up        Not set up       [Connect]
//! ```
//!
//! * **Reading writes nothing.** The rows come from each browser's own
//!   registration (`Registrar::is_registered` / `health`), whether the
//!   browser is on this PC, the bridge's paired clients and its pending
//!   pairings. No read moves a manifest or touches a registry key (GUI-071):
//!   the WebView2 shell's migration of a shared manifest runs here only on
//!   the user's own Connect, Repair or Remove. A browser an older build set
//!   up on that shared manifest reads as needing repair (`left_on_shared`),
//!   not as never set up, so its Repair is offered and moves it.
//! * **Writes only on the user's click**, and never in a development build
//!   (ENG-081): Connect registers VoltGet's native host for that browser,
//!   then opens the extension's store listing when it is published there
//!   (none is yet) or the folder VoltGet ships, for "Load unpacked". The
//!   extension is never installed by VoltGet. Remove and Disconnect are
//!   asked first.
//! * Every registration goes through [`Hosts`]: the user's own keys in the
//!   app, a stand-in in the tests, which never touch the real HKCU or a
//!   browser profile and never start a browser.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use voltget_browser::origin::Allowlist;
use voltget_browser::registration::{default_manifest_dir, Registrar, RegistrationError, RegistrationHealth, SandboxedBrowser, TargetBrowser};
use voltget_browser_bridge::BridgeService;

use crate::app;
use crate::bridge::{browser_name, kind_id};
use crate::error::UiError;
use crate::frame::FrameSpec;
use crate::i18n::I18n as Lang;
use crate::options::build::{self, button, cells, stack, text, CtlExt, Page};
use crate::{BrowserWindow, OptDialog, OptRow, OptToast};

// ── where registrations are read and written ───────────────────────────────

/// A browser's native-messaging registration, read and written. The app's is
/// the user's own (HKCU and VoltGet's manifest folder); the tests' is a
/// stand-in, so no test writes the real registry.
pub trait Hosts {
    fn registered(&self, b: TargetBrowser) -> bool;
    fn health(&self, b: TargetBrowser, host: Option<&Path>) -> RegistrationHealth;
    fn installed(&self, b: TargetBrowser) -> bool;
    fn register(&self, b: TargetBrowser, host: &Path) -> Result<(), String>;
    fn unregister(&self, b: TargetBrowser) -> Result<(), String>;
}

/// This user's registrations.
struct UserHosts(Registrar);

impl UserHosts {
    /// A registration from a build that shared one manifest between browsers
    /// becomes each browser's own, before a change the user asked for (never
    /// on a read).
    fn adopt(&self) {
        if let Err(e) = self.0.adopt_family_manifests() {
            tracing::warn!(error = %e, "could not move the shared native messaging manifest");
        }
    }
}

impl Hosts for UserHosts {
    fn registered(&self, b: TargetBrowser) -> bool {
        self.0.is_registered(b)
    }
    fn health(&self, b: TargetBrowser, host: Option<&Path>) -> RegistrationHealth {
        let h = self.0.health(b, host, &Allowlist::builtin());
        // registry and file reads only: the shared manifest is moved by a Repair the user asks for
        let shared = self.0.family_manifest_path(if b == TargetBrowser::Firefox { "firefox" } else { "chromium" });
        left_on_shared(h, b, self.0.registered_manifest(b).as_deref(), &shared, shared.is_file())
    }
    fn installed(&self, b: TargetBrowser) -> bool {
        b.installed()
    }
    fn register(&self, b: TargetBrowser, host: &Path) -> Result<(), String> {
        self.adopt();
        self.0.register(b, host, &Allowlist::builtin()).map(|_| ()).map_err(|e| match e {
            // Linux: the browser has never been started by this user; said as such, not as an error
            RegistrationError::NotSetUp(..) => format!("{NOT_STARTED}{}", b.id()),
            e => e.to_string(),
        })
    }
    fn unregister(&self, b: TargetBrowser) -> Result<(), String> {
        self.adopt();
        self.0.unregister(b).map_err(|e| e.to_string())
    }
}

/// A browser whose own key still points at the manifest a whole family
/// shared in an older build (`Registrar::adopt_family_manifests`) works, but
/// `health` finds no manifest of its own and says Absent: it would read "Not
/// set up", with "setup needed" in the status bar (batch 3 review). It is
/// said to need repair instead (Broken), so Repair is offered; the user's
/// Repair adopts the shared manifest and registers it afresh. Only for a
/// browser with a key of its own, and only a key naming that very file, as
/// the adoption itself decides.
pub fn left_on_shared(h: RegistrationHealth, b: TargetBrowser, key_points_at: Option<&Path>, shared: &Path, shared_exists: bool) -> RegistrationHealth {
    if h == RegistrationHealth::Absent && b.has_own_key() && shared_exists && key_points_at == Some(shared) {
        RegistrationHealth::Broken
    } else {
        h
    }
}

fn user_hosts() -> Option<UserHosts> {
    default_manifest_dir().map(|d| UserHosts(Registrar::user(d)))
}

// ── the facts ───────────────────────────────────────────────────────────────

/// One browser as the shell reads it (browser.rs `IntegrationStatus`).
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub browser: TargetBrowser,
    pub registered: bool,
    pub host_installed: bool,
    /// The browser itself is on this PC (informational).
    pub browser_installed: bool,
    pub health: RegistrationHealth,
    /// Tested end to end with VoltGet's extension and host.
    pub verified: bool,
    /// The user removed it: VoltGet does not set it up again by itself.
    pub removed: bool,
}

/// Browsers verified end to end (Chrome, Edge, Brave, Firefox). Opera and
/// Vivaldi load the Chrome extension but are offered, never claimed.
pub fn verified(b: TargetBrowser) -> bool {
    matches!(b, TargetBrowser::Chrome | TargetBrowser::Edge | TargetBrowser::Brave | TargetBrowser::Firefox)
}

/// The extension's listing in each browser's store. Empty until it is
/// published: a guessed id would send users to someone else's extension.
pub fn store_url(b: TargetBrowser) -> Option<&'static str> {
    match b {
        TargetBrowser::Chrome | TargetBrowser::Brave | TargetBrowser::Edge | TargetBrowser::Firefox | TargetBrowser::Opera | TargetBrowser::Vivaldi => None,
        #[cfg(target_os = "linux")]
        TargetBrowser::Chromium => None,
    }
}

/// Every browser's state, read only.
pub fn read(h: &dyn Hosts, host: Option<&Path>, removed: &[String]) -> Vec<Status> {
    TargetBrowser::ALL
        .iter()
        .map(|b| Status {
            browser: *b,
            registered: h.registered(*b),
            host_installed: host.is_some(),
            browser_installed: h.installed(*b),
            health: h.health(*b, host),
            verified: verified(*b),
            removed: removed.iter().any(|x| x == b.id()),
        })
        .collect()
}

/// A paired browser, without its token digest.
#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub install_id: String,
    /// Which browser, by id (`chrome`, `brave`…): what a row matches on.
    pub kind: String,
    pub name: String,
    pub version: String,
    pub paired_at_unix: u64,
    pub last_seen_unix: u64,
    pub sites_off: bool,
    pub private_off: bool,
}

fn clients_of(b: &BridgeService) -> Vec<Client> {
    b.clients()
        .into_iter()
        .map(|c| Client {
            install_id: c.install_id,
            kind: kind_id(&c.browser),
            name: c.browser.display_name().to_string(),
            version: c.browser_version,
            paired_at_unix: c.paired_at_unix,
            last_seen_unix: c.last_seen_unix,
            sites_off: c.state.as_ref().is_some_and(|s| s.host_access == Some(false)),
            private_off: c.state.as_ref().is_some_and(|s| s.incognito_allowed == Some(false)),
        })
        .collect()
}

/// What the rows and the status bar are made from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facts {
    pub status: Vec<Status>,
    pub clients: Vec<Client>,
    /// The browser of each pairing waiting for the user's answer.
    pub pending: Vec<String>,
    /// Linux: browsers installed as a snap or a Flatpak, which cannot start
    /// VoltGet's host (never registered; the page says why). Empty elsewhere.
    pub sandboxed: Vec<SandboxedBrowser>,
}

fn removed_browsers() -> Vec<String> {
    app::prefs().get("browsersRemoved").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn facts_now(svc: Option<Arc<BridgeService>>, removed: &[String]) -> Facts {
    let host = crate::bridge::shipped_host();
    let status = user_hosts().map(|h| read(&h, host.as_deref(), removed)).unwrap_or_default();
    let (clients, pending) = svc.map(|b| (clients_of(&b), b.pending_pairings().iter().map(|p| kind_id(&p.browser)).collect())).unwrap_or_default();
    let sandboxed = voltget_browser::registration::sandboxed_browsers_found();
    Facts { status, clients, pending, sandboxed }
}

/// Read the facts off the UI thread (registry and file reads only), then `then` on it.
fn read_facts(then: impl FnOnce(Facts) + 'static) {
    let removed = removed_browsers();
    let svc = crate::bridge::service();
    app::spawn(async move { tokio::task::spawn_blocking(move || facts_now(svc, &removed)).await.ok() }, move |f| {
        if let Some(f) = f {
            set_summary(&f);
            then(f);
        }
    });
}

// ── the rows (BrowserSetup.tsx) ─────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext {
    Connected,
    Connecting,
    Waiting,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Configured,
    Missing,
    Repair,
    Removed,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Connected,
    Connecting,
    AddExtension,
    Repair,
    NotSetUp,
    Removed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub browser: TargetBrowser,
    pub verified: bool,
    pub registered: bool,
    pub ext: Ext,
    pub host: Host,
    pub status: RowStatus,
}

/// The rows, for the browsers on this PC (and any set up whose browser has
/// since gone). `connecting`: the browsers whose Connect is under way here.
pub fn rows(f: &Facts, connecting: &HashSet<TargetBrowser>) -> Vec<Row> {
    TargetBrowser::ALL
        .iter()
        .filter_map(|b| {
            let s = f.status.iter().find(|x| x.browser == *b)?;
            if !s.browser_installed && !s.registered {
                return None;
            }
            let paired = f.clients.iter().any(|c| c.kind == b.id());
            let asking = f.pending.iter().any(|p| p == b.id());
            let ext = if paired {
                Ext::Connected
            } else if asking {
                Ext::Connecting
            } else if connecting.contains(b) {
                Ext::Waiting
            } else {
                Ext::Missing
            };
            let host = if !s.host_installed {
                Host::Unavailable
            } else if s.health.needs_repair() {
                Host::Repair
            } else if s.registered {
                Host::Configured
            } else if s.removed {
                Host::Removed
            } else {
                Host::Missing
            };
            let status = if host == Host::Repair {
                RowStatus::Repair
            } else if paired && s.registered {
                RowStatus::Connected
            } else if asking {
                RowStatus::Connecting
            } else if host == Host::Removed {
                RowStatus::Removed
            } else if s.registered {
                RowStatus::AddExtension
            } else {
                RowStatus::NotSetUp
            };
            Some(Row { browser: *b, verified: s.verified, registered: s.registered, ext, host, status })
        })
        .collect()
}

/// Supported browsers not on this PC, for the line under the table.
pub fn absent(status: &[Status]) -> Vec<TargetBrowser> {
    TargetBrowser::ALL.iter().copied().filter(|b| status.iter().any(|s| s.browser == *b && !s.browser_installed && !s.registered)).collect()
}

fn ext_key(e: Ext) -> &'static str {
    match e {
        Ext::Connected => "browser.ext.connected",
        Ext::Connecting => "browser.ext.connecting",
        Ext::Waiting => "browser.ext.waiting",
        Ext::Missing => "browser.ext.missing",
    }
}

fn host_key(h: Host) -> &'static str {
    match h {
        Host::Configured => "browser.host.configured",
        Host::Missing => "browser.host.missing",
        Host::Repair => "browser.host.repair",
        Host::Removed => "browser.host.removed",
        Host::Unavailable => "browser.host.unavailable",
    }
}

fn status_key(s: RowStatus) -> &'static str {
    match s {
        RowStatus::Connected => "browser.stateConnected",
        RowStatus::Connecting => "browser.ext.connecting",
        RowStatus::AddExtension => "browser.status.addExtension",
        RowStatus::Repair => "browser.stateNeedsRepair",
        RowStatus::NotSetUp => "browser.stateNotSetUp",
        RowStatus::Removed => "browser.host.removed",
    }
}

/// The address of a browser's extensions page, for the guide.
pub fn extensions_page(b: TargetBrowser) -> &'static str {
    match b {
        TargetBrowser::Edge => "edge://extensions",
        TargetBrowser::Brave => "brave://extensions",
        TargetBrowser::Opera => "opera://extensions",
        TargetBrowser::Vivaldi => "vivaldi://extensions",
        TargetBrowser::Firefox => "about:debugging#/runtime/this-firefox",
        TargetBrowser::Chrome => "chrome://extensions",
        #[cfg(target_os = "linux")]
        TargetBrowser::Chromium => "chrome://extensions",
    }
}

// ── the status bar (StatusBar.tsx) ─────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SumState {
    /// Not read yet.
    Unknown,
    Connected,
    Partial,
    Setup,
    Connecting,
    Attention,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Connected,
    Ready,
    NotSetUp,
    Repair,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub state: SumState,
    pub connected: usize,
    /// Browsers on this PC VoltGet can work with.
    pub total: usize,
    pub rows: Vec<(TargetBrowser, RowState)>,
}

impl Summary {
    pub fn unknown() -> Self {
        Summary { state: SumState::Unknown, connected: 0, total: 0, rows: Vec::new() }
    }
}

/// Every browser on this PC in one state, from the same facts as the rows.
/// Browsers not on this PC, removed ones and untested ones never set up are
/// not counted.
pub fn summarize(status: &[Status], clients: &[Client], pending: usize) -> Summary {
    let rows: Vec<(TargetBrowser, RowState)> = status
        .iter()
        .filter(|s| s.registered || (s.browser_installed && !s.removed && s.verified))
        .map(|s| {
            let state = if s.health.needs_repair() {
                RowState::Repair
            } else if !s.registered {
                RowState::NotSetUp
            } else if clients.iter().any(|c| c.kind == s.browser.id()) {
                RowState::Connected
            } else {
                RowState::Ready
            };
            (s.browser, state)
        })
        .collect();
    let connected = rows.iter().filter(|r| r.1 == RowState::Connected).count();
    let total = rows.len();
    let state = if rows.iter().any(|r| r.1 == RowState::Repair) {
        SumState::Attention
    } else if pending > 0 {
        SumState::Connecting
    } else if total == 0 {
        SumState::None
    } else if connected == total {
        SumState::Connected
    } else if connected > 0 {
        SumState::Partial
    } else {
        SumState::Setup
    };
    Summary { state, connected, total, rows }
}

/// The status bar's words for the summary.
pub fn label(s: &Summary, t: &Lang) -> String {
    let only = (s.total == 1).then(|| browser_name(s.rows[0].0.id()));
    match s.state {
        SumState::Unknown => t.s("statusbar.browser"),
        SumState::Attention => t.s("statusbar.browsersAttention"),
        SumState::Connecting => t.s("statusbar.browsersConnecting"),
        SumState::None => t.s("statusbar.browserNone"),
        SumState::Connected => match only {
            Some(b) => t.t("statusbar.browserOneConnected", &[("browser", b.into())]),
            None => t.t("statusbar.browsersSome", &[("connected", s.connected.into()), ("total", s.total.into())]),
        },
        SumState::Partial => t.t("statusbar.browsersSome", &[("connected", s.connected.into()), ("total", s.total.into())]),
        SumState::Setup => match only {
            Some(b) => t.t("statusbar.browserOneSetup", &[("browser", b.into())]),
            None => t.s("statusbar.browsersSetup"),
        },
    }
}

/// Said in the warning colour: something to do (`.sb-browser.attention`).
pub fn attention(s: &Summary) -> bool {
    matches!(s.state, SumState::Attention | SumState::Setup | SumState::None)
}

/// One line a browser, then what a click does (the tooltip, as the accessible description).
pub fn tip(s: &Summary, t: &Lang) -> String {
    let mut lines: Vec<String> = s
        .rows
        .iter()
        .map(|(b, st)| {
            let k = match st {
                RowState::Connected => "browser.stateConnected",
                RowState::Ready => "browser.stateReady",
                RowState::NotSetUp => "browser.stateNotSetUp",
                RowState::Repair => "browser.stateNeedsRepair",
            };
            format!("{} — {}", browser_name(b.id()), t.s(k))
        })
        .collect();
    lines.push(t.s("statusbar.browserTip"));
    lines.join("\n")
}

thread_local! {
    static SUMMARY: RefCell<Summary> = RefCell::new(Summary::unknown());
    static SB_POLL: slint::Timer = slint::Timer::default();
}

pub fn status_text() -> String {
    SUMMARY.with(|s| label(&s.borrow(), &app::lang()))
}

pub fn status_attention() -> bool {
    SUMMARY.with(|s| attention(&s.borrow()))
}

pub fn status_tip() -> String {
    SUMMARY.with(|s| tip(&s.borrow(), &app::lang()))
}

/// Support information's line, in English: how many browsers are connected
/// and whether this copy listens for them. No path, id or address.
pub fn support_line() -> String {
    SUMMARY.with(|s| support_text(&s.borrow(), crate::bridge::serving(), cfg!(debug_assertions)))
}

pub fn support_text(s: &Summary, serving: bool, debug: bool) -> String {
    let state = match s.state {
        SumState::Unknown => "not read yet",
        SumState::Connected => "connected",
        SumState::Partial => "partly connected",
        SumState::Setup => "setup needed",
        SumState::Connecting => "connecting",
        SumState::Attention => "repair needed",
        SumState::None => "no browser set up",
    };
    let pipe = if serving {
        "listening for browsers"
    } else if debug {
        "not listening (development build)"
    } else {
        "not listening"
    };
    format!("{} of {} browsers connected, {state}; {pipe}", s.connected, s.total)
}

fn set_summary(f: &Facts) {
    let s = summarize(&f.status, &f.clients, f.pending.len());
    let changed = SUMMARY.with(|x| {
        let mut x = x.borrow_mut();
        let changed = *x != s;
        *x = s;
        changed
    });
    if changed {
        if let Some(m) = crate::windows::main() {
            m.refresh_chrome();
        }
    }
}

/// The status bar's summary: read now, then every 30 s while the main window
/// shows (GUI-070), and whenever the bridge says something changed.
pub fn start_status() {
    read_facts(|_| {});
    SB_POLL.with(|t| {
        t.start(slint::TimerMode::Repeated, Duration::from_secs(30), || {
            if crate::windows::main().is_some_and(|m| m.win.window().is_visible()) {
                read_facts(|_| {});
            }
        })
    });
}

/// The bridge's state changed (a pairing, a client, the pipe): the window
/// and the status bar read it again.
pub fn changed() {
    match OPEN.with(|o| o.borrow().clone()) {
        Some(w) => w.reload(),
        None => read_facts(|_| {}),
    }
}

// ── what the buttons do ────────────────────────────────────────────────────

/// ENG-081: a development build sets up, repairs and removes no browser
/// integration; it would point the user's browsers at a build folder.
pub fn writes_allowed(debug: bool) -> Result<(), UiError> {
    if debug {
        return Err(UiError { kind: "registration", message: "a development build does not change browser integration".into() });
    }
    Ok(())
}

/// `Hosts::register`'s answer for a browser whose own folder is not there
/// yet (Linux: never started by this user), followed by its id.
const NOT_STARTED: &str = "browser-not-started:";

fn registration(e: String) -> UiError {
    match e.strip_prefix(NOT_STARTED) {
        Some(id) => UiError { kind: "browser_not_started", message: id.to_string() },
        None => UiError { kind: "registration", message: e },
    }
}

fn no_host() -> UiError {
    UiError { kind: "invalid_request", message: "the VoltGet browser host is not installed beside the app".into() }
}

/// Connect's first step: VoltGet's host for this browser, registered when it
/// is not, or no longer fits. Returns whether it wrote.
pub fn connect_host(h: &dyn Hosts, b: TargetBrowser, host: Option<&Path>, s: Option<&Status>, debug: bool) -> Result<bool, UiError> {
    let host = host.ok_or_else(no_host)?;
    if s.is_some_and(|s| s.registered && !s.health.needs_repair()) {
        return Ok(false);
    }
    writes_allowed(debug)?;
    h.register(b, host).map_err(registration)?;
    Ok(true)
}

/// Repair: this browser set up again for this VoltGet.
pub fn repair(h: &dyn Hosts, b: TargetBrowser, host: Option<&Path>, debug: bool) -> Result<(), UiError> {
    let host = host.ok_or_else(no_host)?;
    writes_allowed(debug)?;
    h.register(b, host).map_err(registration)
}

/// Repair All: every browser the user set up, written afresh. A browser
/// that is not set up stays that way: setting one up is its own Connect.
pub fn repair_all(h: &dyn Hosts, host: Option<&Path>, status: &[Status], debug: bool) -> Result<Vec<TargetBrowser>, UiError> {
    let host = host.ok_or_else(no_host)?;
    writes_allowed(debug)?;
    let mut done = Vec::new();
    for s in status.iter().filter(|s| s.registered || s.health.needs_repair()) {
        h.register(s.browser, host).map_err(registration)?;
        done.push(s.browser);
    }
    Ok(done)
}

/// Remove: this browser's registration, and nothing else.
pub fn remove(h: &dyn Hosts, b: TargetBrowser, debug: bool) -> Result<(), UiError> {
    writes_allowed(debug)?;
    h.unregister(b).map_err(registration)
}

/// The extension VoltGet ships (`extension\` beside VoltGet.exe), for loading
/// it by hand until it is in the stores. A development build falls back to
/// the source folder.
pub fn extension_dir(exe_dir: Option<&Path>, debug: bool) -> Option<PathBuf> {
    let bundled = exe_dir.map(|d| d.join("extension"));
    let dev = debug.then(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("extensions").join("browser"));
    [bundled, dev].into_iter().flatten().find(|d| d.join("manifest.json").is_file())
}

fn shipped_extension() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    extension_dir(exe.as_deref().and_then(Path::parent), cfg!(debug_assertions))
}

/// How Connect offers the extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Store,
    Folder,
}

/// Connect's second step: the store listing when there is one, else the
/// folder. Opens a page or a folder for the user; installs nothing.
fn offer_extension(b: TargetBrowser) -> Result<Via, UiError> {
    if let Some(url) = store_url(b) {
        crate::shellops::open_url(url);
        return Ok(Via::Store);
    }
    let dir = shipped_extension().ok_or_else(|| UiError { kind: "missing_file", message: "this build does not include the browser extension".into() })?;
    crate::shellops::open_folder(&dir.to_string_lossy());
    Ok(Via::Folder)
}

fn set_removed(b: TargetBrowser, removed: bool) {
    let mut list = removed_browsers();
    list.retain(|x| x != b.id());
    if removed {
        list.push(b.id().to_string());
    }
    crate::windows::set_pref("browsersRemoved", serde_json::json!(list));
}

// ── the page ────────────────────────────────────────────────────────────────

/// What the page shows beside the facts.
#[derive(Default)]
pub struct Ui {
    pub error: String,
    pub notice: String,
    pub busy: bool,
    pub serving: bool,
    pub working: HashSet<TargetBrowser>,
    pub connecting: HashMap<TargetBrowser, Via>,
    pub copied: HashSet<TargetBrowser>,
    pub locale: &'static str,
}

/// How long Connect keeps watching for the extension (CONNECT_WATCH_MS).
const CONNECT_WATCH: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(2);

/// The page, as BrowserCenter renders it.
pub fn page(p: &mut Page, t: &Lang, f: Option<&Facts>, ui: &Ui) {
    if !ui.error.is_empty() {
        p.notice(&ui.error, 5);
        p.block(0.0);
    }
    if !ui.serving {
        p.notice(&t.s("browser.notListening"), 4);
        p.block(0.0);
    }
    let host_missing = f.is_some_and(|f| f.status.iter().any(|s| !s.host_installed));
    p.section(&t.s("browser.browsers"), &t.s(if host_missing { "browser.hostMissing" } else { "browser.browsersHelp" }));
    p.actions_start(vec![
        button("repairAll", &t.s("browser.repairAll")).small().on(!ui.busy && !host_missing && f.is_some()),
        button("extFolder", &t.s("browser.openExtensionFolder")).small().ghost().on(!ui.busy),
    ]);
    if !ui.notice.is_empty() {
        p.help(&ui.notice);
    }
    let head = |k: &str| text(t.s(k)).small().weight(600).tone(1).truncate();
    p.table_begin();
    p.table_head(cells(vec![head("browser.col.browser").fr(1.3), head("browser.col.extension").fr(1.2), head("browser.col.host").fr(1.0), head("browser.col.status").fr(1.1), text("").label(&t.s("browser.col.actions"))]));
    let connecting: HashSet<TargetBrowser> = ui.connecting.keys().copied().collect();
    let shown = f.map(|f| rows(f, &connecting)).unwrap_or_default();
    if f.is_none() {
        p.table_row(cells(vec![text("…").tone(1)]), false);
    }
    for r in &shown {
        let b = r.browser;
        let name = browser_name(b.id());
        let pending = ui.working.contains(&b);
        let who = if r.verified { text(name).truncate().fr(1.3) } else { stack(name.to_string(), t.s("browser.untested"), 2, String::new()).fr(1.3) };
        let mut st = t.s(status_key(r.status));
        if r.status == RowStatus::Connected {
            st.push_str(" ✓");
        }
        let tone = match r.status {
            RowStatus::Repair => 4,
            RowStatus::Connected => 3,
            _ => 0,
        };
        let mut c = vec![who, text(t.s(ext_key(r.ext))).truncate().fr(1.2), text(t.s(host_key(r.host))).truncate().fr(1.0), text(st).tone(tone).truncate().fr(1.1)];
        if r.status == RowStatus::Repair {
            c.push(button(&format!("repair:{}", b.id()), &t.s("browser.repair")).small().primary().on(!pending));
        } else if r.status != RowStatus::Connected && r.host != Host::Unavailable {
            let again = r.ext == Ext::Waiting;
            c.push(
                button(&format!("connect:{}", b.id()), &t.s(if again { "browser.connectAgain" } else { "browser.connect" }))
                    .small()
                    .primary()
                    .on(!pending && r.ext != Ext::Connecting)
                    .label(&t.t("browser.connectOne", &[("browser", name.into())])),
            );
        }
        if r.registered {
            c.push(button(&format!("remove:{}", b.id()), &t.s("browser.remove")).small().on(!pending).label(&t.t("browser.removeOne", &[("browser", name.into())])));
        }
        if c.len() == 4 {
            c.push(text(""));
        }
        p.table_row(cells(c), false);
    }
    p.table_end();
    // the one manual step, under the table, for each browser whose Connect opened the folder
    for r in shown.iter().filter(|r| r.ext == Ext::Waiting && ui.connecting.get(&r.browser) == Some(&Via::Folder)) {
        let b = r.browser;
        let name = browser_name(b.id());
        let firefox = b == TargetBrowser::Firefox;
        p.block(0.0);
        p.legend_bold(&t.t("browser.guideTitle", &[("browser", name.into())]));
        p.li_with(cells(vec![
            text(format!("1. {}", t.t("browser.guideStep1", &[("browser", name.into())]))),
            text(extensions_page(b)).mono().ltr(),
            button(&format!("copy:{}", b.id()), &t.s(if ui.copied.contains(&b) { "browser.copied" } else { "browser.copy" })).small().ghost(),
        ]));
        p.marked("2.", &t.s(if firefox { "browser.guideStep2Firefox" } else { "browser.guideStep2Chromium" }));
        p.marked("3.", &t.s(if firefox { "browser.guideStep3Firefox" } else { "browser.guideStep3Chromium" }));
        p.help_tone(&t.s("browser.guideAuto"), 1);
    }
    if shown.iter().any(|r| r.ext == Ext::Connecting) {
        p.help_tone(&t.s("browser.approveInVoltGet"), 1);
    }
    if let Some(f) = f {
        let gone = absent(&f.status);
        if !gone.is_empty() {
            let names: Vec<&str> = gone.iter().map(|b| browser_name(b.id())).collect();
            p.help(&t.t("browser.notFound", &[("browsers", names.join(", ").into())]));
        }
        // Linux: a snap or Flatpak browser's sandbox cannot start the host, so it is never set up
        for s in &f.sandboxed {
            let packaging = match s.packaging {
                voltget_browser::registration::Packaging::Snap => "Snap",
                voltget_browser::registration::Packaging::Flatpak => "Flatpak",
            };
            p.help(&t.t("browser.sandboxed", &[("browser", browser_name(s.id).into()), ("packaging", packaging.into())]));
        }
    }

    p.section(&t.s("browser.connected"), "");
    let clients = f.map(|f| f.clients.as_slice()).unwrap_or_default();
    if clients.is_empty() {
        p.p_plain(&t.s("browser.connectedEmpty"), 1);
    } else {
        let when = |unix: u64| if unix > 0 { crate::dates::date_time(unix as i64 * 1000, ui.locale) } else { "—".to_string() };
        p.table_begin();
        for c in clients {
            let major = c.version.split('.').next().unwrap_or_default();
            let mut perms = Vec::new();
            if c.sites_off {
                perms.push(t.s("browser.permSitesOff"));
            }
            if c.private_off {
                perms.push(t.s("browser.permPrivateOff"));
            }
            let used = t.t("browser.pairedLastUsed", &[("paired", when(c.paired_at_unix).into()), ("used", when(c.last_seen_unix).into())]);
            p.table_row(
                cells(vec![
                    text(format!("{} {major}", c.name)).ltr().truncate().fr(1.0),
                    stack(used, perms.join(" · "), 4, String::new()).fr(1.6),
                    button(&format!("disconnect:{}", c.install_id), &t.s("browser.disconnect")).small().on(!ui.busy),
                ]),
                false,
            );
        }
        p.table_end();
    }
    p.block(0.0);
    p.help(&t.s("browser.policyElsewhere"));
    p.actions_start(vec![button("policy", &t.s("options.page.browserClipboard")).small()]);
}

// ── the window ──────────────────────────────────────────────────────────────

struct Bw {
    win: BrowserWindow,
    rows: Rc<VecModel<OptRow>>,
    toasts: Rc<VecModel<OptToast>>,
    toast_seq: Cell<i32>,
    facts: RefCell<Option<Facts>>,
    error: RefCell<String>,
    notice: RefCell<String>,
    busy: Cell<bool>,
    working: RefCell<HashSet<TargetBrowser>>,
    connecting: RefCell<HashMap<TargetBrowser, (Instant, Via)>>,
    copied: RefCell<HashSet<TargetBrowser>>,
    ask_then: RefCell<Option<Box<dyn FnOnce(i32)>>>,
    poll: slint::Timer,
    active: Cell<bool>,
}

thread_local! {
    static OPEN: RefCell<Option<Rc<Bw>>> = const { RefCell::new(None) };
}

/// Open Browser Integration, or bring it forward (the toolbar's Browser, the
/// Tools menu, the status bar, Options, the Guide).
pub fn open() {
    if let Some(w) = OPEN.with(|o| o.borrow().clone()) {
        let _ = w.win.show();
        crate::windows::bring_forward(w.win.window());
        w.reload();
        return;
    }
    let win = BrowserWindow::new().expect("the Browser Integration window");
    crate::globals!(win);
    win.global::<crate::OptGrid>().on_fr_unit(|ctls, free| build::fr_unit(ctls.iter().map(|c| (c.fr, c.min_w)), free));
    let rows = Rc::new(VecModel::default());
    let toasts = Rc::new(VecModel::default());
    win.set_rows(ModelRc::from(rows.clone()));
    win.set_toasts(ModelRc::from(toasts.clone()));
    let w = Rc::new(Bw {
        win,
        rows,
        toasts,
        toast_seq: Cell::new(0),
        facts: RefCell::new(None),
        error: RefCell::new(String::new()),
        notice: RefCell::new(String::new()),
        busy: Cell::new(false),
        working: RefCell::new(HashSet::new()),
        connecting: RefCell::new(HashMap::new()),
        copied: RefCell::new(HashSet::new()),
        ask_then: RefCell::new(None),
        poll: slint::Timer::default(),
        active: Cell::new(true),
    });
    let me = Rc::downgrade(&w);
    w.win.on_act(move |id, v| {
        if let Some(w) = me.upgrade() {
            w.act(&id, &v);
        }
    });
    let me = Rc::downgrade(&w);
    w.win.on_dialog_answer(move |i| {
        if let Some(w) = me.upgrade() {
            w.answer(i);
        }
    });
    w.win.on_close_request(close);
    w.win.on_focus_step({
        let ww = w.win.as_weak();
        move |forward| {
            if let Some(w) = ww.upgrade() {
                app::focus_step(w.window(), forward);
            }
        }
    });
    w.win.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::KeepWindowShown
    });
    let ww = w.win.as_weak();
    w.win.on_minimize(move || {
        if let Some(w) = ww.upgrade() {
            w.window().set_minimized(true);
        }
    });
    let ww = w.win.as_weak();
    w.win.on_toggle_maximize(move || {
        if let Some(w) = ww.upgrade() {
            let m = w.window().is_maximized();
            w.window().set_maximized(!m);
        }
    });
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(w.win.window(), m.win.window(), (660.0, 504.0));
    }
    let _ = w.win.show();
    let me = Rc::downgrade(&w);
    crate::frame::attach(&w.win, FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = me.upgrade() {
            w.win.set_inactive(!s.active);
            w.win.set_is_max(s.maximized);
            w.win.set_max_hot(s.max_hot);
            w.win.set_max_down(s.max_down);
            // the window coming back: what changed meanwhile (a browser added its extension)
            if s.active && !w.active.get() {
                w.reload();
            }
            w.active.set(s.active);
        }
    });
    OPEN.with(|o| *o.borrow_mut() = Some(w.clone()));
    w.render();
    w.reload();
}

fn close() {
    if let Some(w) = OPEN.with(|o| o.borrow_mut().take()) {
        w.poll.stop();
        let _ = w.win.hide();
    }
}

pub fn refresh_look() {
    if let Some(w) = OPEN.with(|o| o.borrow().clone()) {
        crate::globals!(w.win);
        w.render();
    }
}

impl Bw {
    fn render(&self) {
        let t = app::lang();
        let ui = Ui {
            error: self.error.borrow().clone(),
            notice: self.notice.borrow().clone(),
            busy: self.busy.get(),
            serving: crate::bridge::serving(),
            working: self.working.borrow().clone(),
            connecting: self.connecting.borrow().iter().map(|(b, (_, v))| (*b, *v)).collect(),
            copied: self.copied.borrow().clone(),
            locale: t.locale,
        };
        let mut p = Page::new();
        page(&mut p, &t, self.facts.borrow().as_ref(), &ui);
        build::apply(&self.rows, p.rows);
    }

    /// Read the facts again; a Connect still waiting is watched every 2 s, for
    /// at most ten minutes or until its extension pairs.
    fn reload(self: &Rc<Self>) {
        let me = Rc::downgrade(self);
        read_facts(move |f| {
            let Some(w) = me.upgrade() else { return };
            let now = Instant::now();
            w.connecting.borrow_mut().retain(|b, (at, _)| !f.clients.iter().any(|c| c.kind == b.id()) && now.duration_since(*at) < CONNECT_WATCH);
            *w.facts.borrow_mut() = Some(f);
            w.watch();
            w.render();
        });
    }

    fn watch(self: &Rc<Self>) {
        if self.connecting.borrow().is_empty() {
            self.poll.stop();
        } else if !self.poll.running() {
            let me = Rc::downgrade(self);
            self.poll.start(slint::TimerMode::Repeated, POLL, move || {
                if let Some(w) = me.upgrade() {
                    w.reload();
                }
            });
        }
    }

    fn status_of(&self, b: TargetBrowser) -> Option<Status> {
        self.facts.borrow().as_ref().and_then(|f| f.status.iter().find(|s| s.browser == b).cloned())
    }

    fn fail(&self, e: &UiError) {
        crate::tools::log_refusal(e);
        let t = app::lang();
        *self.error.borrow_mut() = if e.kind == "browser_not_started" {
            t.t("browser.stateNotStarted", &[("browser", browser_name(&e.message).into())])
        } else {
            t.s(crate::tools::command_error_key(e.kind))
        };
    }

    /// A change to one browser: its row is busy meanwhile, and shows what is read after it, never an assumed result.
    fn act_on(self: &Rc<Self>, b: TargetBrowser, work: impl FnOnce(&Rc<Self>) -> Result<(), UiError>) {
        self.working.borrow_mut().insert(b);
        self.error.borrow_mut().clear();
        self.notice.borrow_mut().clear();
        self.render();
        if let Err(e) = work(self) {
            self.fail(&e);
        }
        self.working.borrow_mut().remove(&b);
        self.reload();
    }

    fn act(self: &Rc<Self>, id: &str, _v: &str) {
        let target = |p: &str| id.strip_prefix(p).and_then(TargetBrowser::from_id);
        if id == "repairAll" {
            self.error.borrow_mut().clear();
            let status = self.facts.borrow().as_ref().map(|f| f.status.clone()).unwrap_or_default();
            let r = user_hosts().ok_or_else(no_host).and_then(|h| repair_all(&h, crate::bridge::shipped_host().as_deref(), &status, cfg!(debug_assertions)));
            match r {
                Ok(done) => {
                    let t = app::lang();
                    let names: Vec<&str> = done.iter().map(|b| browser_name(b.id())).collect();
                    *self.notice.borrow_mut() = if done.is_empty() { t.s("browser.repairedNone") } else { t.t("browser.repairedAll", &[("browsers", names.join(", ").into())]) };
                    tracing::info!(browsers = ?done, "repaired browser integration");
                }
                Err(e) => self.fail(&e),
            }
            self.reload();
        } else if id == "extFolder" {
            self.error.borrow_mut().clear();
            match shipped_extension() {
                Some(dir) => crate::shellops::open_folder(&dir.to_string_lossy()),
                None => self.fail(&UiError { kind: "missing_file", message: "this build does not include the browser extension".into() }),
            }
            self.render();
        } else if id == "policy" {
            crate::options::open(Some("browser"));
        } else if let Some(b) = target("connect:") {
            self.act_on(b, |w| {
                let wrote = user_hosts().ok_or_else(no_host).and_then(|h| connect_host(&h, b, crate::bridge::shipped_host().as_deref(), w.status_of(b).as_ref(), cfg!(debug_assertions)))?;
                if wrote {
                    set_removed(b, false);
                    tracing::info!(browser = b.id(), "set up the browser host");
                }
                let via = offer_extension(b)?;
                w.connecting.borrow_mut().insert(b, (Instant::now(), via));
                Ok(())
            });
        } else if let Some(b) = target("repair:") {
            self.act_on(b, |_| {
                user_hosts().ok_or_else(no_host).and_then(|h| repair(&h, b, crate::bridge::shipped_host().as_deref(), cfg!(debug_assertions)))?;
                // set up again by the user: no longer one they removed (browser_register)
                set_removed(b, false);
                Ok(())
            });
        } else if let Some(b) = target("remove:") {
            // Removing takes VoltGet out of that browser: asked first (GUI-081)
            let t = app::lang();
            let me = Rc::downgrade(self);
            self.ask(
                t.t("browser.removeTitle", &[("browser", browser_name(b.id()).into())]),
                t.s("browser.removeBody"),
                vec![(t.s("common.cancel"), 0), (t.s("browser.remove"), 3)],
                Box::new(move |i| {
                    let Some(w) = me.upgrade() else { return };
                    if i == 1 {
                        w.act_on(b, |_| {
                            user_hosts().ok_or_else(no_host).and_then(|h| remove(&h, b, cfg!(debug_assertions)))?;
                            // removed on purpose: not offered as "not set up" again
                            set_removed(b, true);
                            Ok(())
                        });
                    }
                }),
            );
        } else if let Some(b) = target("copy:") {
            // round 98 (R14): "Copied" only when it is on the clipboard (another program may hold it)
            if crate::shellops::copy_text(extensions_page(b)) {
                self.copied.borrow_mut().insert(b);
            }
            self.render();
        } else if let Some(install_id) = id.strip_prefix("disconnect:") {
            let name = self.facts.borrow().as_ref().and_then(|f| f.clients.iter().find(|c| c.install_id == install_id).map(|c| c.name.clone())).unwrap_or_default();
            let t = app::lang();
            let me = Rc::downgrade(self);
            let install_id = install_id.to_string();
            self.ask(
                t.t("browser.disconnectTitle", &[("browser", name.into())]),
                t.s("browser.disconnectBody"),
                vec![(t.s("common.cancel"), 0), (t.s("browser.disconnect"), 3)],
                Box::new(move |i| {
                    let Some(w) = me.upgrade() else { return };
                    if i != 1 {
                        return;
                    }
                    w.error.borrow_mut().clear();
                    let r = crate::bridge::require().and_then(|b| b.revoke(&install_id).map_err(|e| UiError { kind: "store", message: e.to_string() }));
                    if let Err(e) = r {
                        w.fail(&e);
                    }
                    w.reload();
                }),
            );
        } else {
            tracing::debug!(id, "browser integration: nothing answers this control");
        }
    }

    fn ask(&self, title: String, body: String, buttons: Vec<(String, i32)>, then: Box<dyn FnOnce(i32)>) {
        *self.ask_then.borrow_mut() = Some(then);
        self.win.set_dialog(OptDialog {
            shown: true,
            tone: 1,
            title: title.into(),
            body: body.into(),
            detail: "".into(),
            buttons: build::strings(buttons.iter().map(|b| b.0.clone())),
            kinds: ModelRc::new(VecModel::from(buttons.iter().map(|b| b.1).collect::<Vec<_>>())),
            cancel: 0,
        });
    }

    fn answer(&self, i: i32) {
        self.win.set_dialog(OptDialog::default());
        if let Some(f) = self.ask_then.borrow_mut().take() {
            f(i);
        }
    }

    #[allow(dead_code)]
    fn toast(self: &Rc<Self>, text: String, kind: i32) {
        let id = self.toast_seq.get() + 1;
        self.toast_seq.set(id);
        while self.toasts.row_count() >= 4 {
            self.toasts.remove(0);
        }
        self.toasts.push(OptToast { id, kind, text: text.into() });
        let me = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::from_millis(if kind == 2 { 8000 } else { 2600 }), move || {
            if let Some(w) = me.upgrade() {
                if let Some(i) = w.toasts.iter().position(|t| t.id == id) {
                    w.toasts.remove(i);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell as Cell2;
    use TargetBrowser::*;

    /// A stand-in for the registry: what is set up, and every write asked of it.
    #[derive(Default)]
    struct Fake {
        set_up: Cell2<HashSet<TargetBrowser>>,
        broken: HashSet<TargetBrowser>,
        on_pc: HashSet<TargetBrowser>,
        writes: Cell2<Vec<String>>,
        reads: Cell2<usize>,
    }

    impl Hosts for Fake {
        fn registered(&self, b: TargetBrowser) -> bool {
            *self.reads.borrow_mut() += 1;
            self.set_up.borrow().contains(&b)
        }
        fn health(&self, b: TargetBrowser, _host: Option<&Path>) -> RegistrationHealth {
            *self.reads.borrow_mut() += 1;
            if self.broken.contains(&b) {
                RegistrationHealth::HostMissing
            } else if self.set_up.borrow().contains(&b) {
                RegistrationHealth::Ready
            } else {
                RegistrationHealth::Absent
            }
        }
        fn installed(&self, b: TargetBrowser) -> bool {
            self.on_pc.contains(&b)
        }
        fn register(&self, b: TargetBrowser, _host: &Path) -> Result<(), String> {
            self.writes.borrow_mut().push(format!("register {}", b.id()));
            self.set_up.borrow_mut().insert(b);
            Ok(())
        }
        fn unregister(&self, b: TargetBrowser) -> Result<(), String> {
            self.writes.borrow_mut().push(format!("unregister {}", b.id()));
            self.set_up.borrow_mut().remove(&b);
            Ok(())
        }
    }

    fn fake(on_pc: &[TargetBrowser], set_up: &[TargetBrowser]) -> Fake {
        Fake { on_pc: on_pc.iter().copied().collect(), set_up: Cell2::new(set_up.iter().copied().collect()), ..Default::default() }
    }

    fn client(kind: &str) -> Client {
        Client { install_id: format!("id-{kind}"), kind: kind.into(), name: browser_name(kind).into(), version: "130.0.1".into(), paired_at_unix: 1, last_seen_unix: 2, sites_off: false, private_off: false }
    }

    const HOST: &str = r"C:\Program Files\VoltGet\voltget-nm-host.exe";

    /// GUI-071: reading every browser's state, as the window and the status
    /// bar do, writes nothing.
    #[test]
    fn reading_the_rows_writes_nothing() {
        let h = fake(&[Chrome, Edge, Firefox], &[Edge]);
        let s = read(&h, Some(Path::new(HOST)), &[]);
        assert_eq!(s.len(), TargetBrowser::ALL.len());
        assert!(*h.reads.borrow() >= 12);
        assert!(h.writes.borrow().is_empty(), "{:?}", h.writes.borrow());
        let f = Facts { status: s.clone(), clients: vec![], pending: vec![], ..Default::default() };
        let _ = rows(&f, &HashSet::new());
        let _ = summarize(&s, &[], 0);
        assert!(h.writes.borrow().is_empty());
        // the window's read goes only through `read` (no adoption, no register on read)
        let src = include_str!("browser.rs").replace("\r\n", "\n");
        let facts = &src[src.find("fn facts_now(").unwrap()..];
        let facts = &facts[..facts.find("\n}\n").unwrap()];
        assert!(!facts.contains("register") && !facts.contains("adopt"), "{facts}");
    }

    /// Batch 3 review: a browser an older build set up on the shared manifest
    /// reads as needing repair, never as "Not set up", and reading moves nothing.
    /// Windows only: no Linux build ever wrote a shared manifest.
    #[cfg(windows)]
    #[test]
    fn a_browser_left_on_the_shared_manifest_reads_as_needing_repair() {
        let shared = Path::new(r"C:\Users\me\AppData\Local\VoltGet\NativeMessagingHosts\com.voltget.host.chromium.json");
        let other = Path::new(r"C:\Users\me\AppData\Local\VoltGet\NativeMessagingHosts\com.voltget.host.chrome.json");
        assert_eq!(left_on_shared(RegistrationHealth::Absent, Chrome, Some(shared), shared, true), RegistrationHealth::Broken);
        assert!(left_on_shared(RegistrationHealth::Absent, Edge, Some(shared), shared, true).needs_repair());
        // not that file, the file gone, no key, or a key that is not its own: as read
        assert_eq!(left_on_shared(RegistrationHealth::Absent, Chrome, Some(other), shared, true), RegistrationHealth::Absent);
        assert_eq!(left_on_shared(RegistrationHealth::Absent, Chrome, Some(shared), shared, false), RegistrationHealth::Absent);
        assert_eq!(left_on_shared(RegistrationHealth::Absent, Chrome, None, shared, true), RegistrationHealth::Absent);
        assert_eq!(left_on_shared(RegistrationHealth::Absent, TargetBrowser::Opera, Some(shared), shared, true), RegistrationHealth::Absent);
        // set up already: what the registration says stands
        for h in [RegistrationHealth::Ready, RegistrationHealth::HostMissing, RegistrationHealth::Broken] {
            assert_eq!(left_on_shared(h, Chrome, Some(shared), shared, true), h);
        }
        // as the rows and the status bar then show it: Repair, not Not set up
        let h = fake(&[Chrome], &[]);
        let mut s = read(&h, Some(Path::new(HOST)), &[]);
        let chrome = s.iter_mut().find(|x| x.browser == Chrome).unwrap();
        chrome.health = left_on_shared(chrome.health, Chrome, Some(shared), shared, true);
        let f = Facts { status: s.clone(), clients: vec![], pending: vec![], ..Default::default() };
        let row = rows(&f, &HashSet::new()).into_iter().find(|r| r.browser == Chrome).unwrap();
        assert_eq!((row.host, row.status), (Host::Repair, RowStatus::Repair));
        assert_eq!(summarize(&s, &[], 0).state, SumState::Attention);
        assert!(h.writes.borrow().is_empty());
        // the real read goes through it, with reads only
        let src = include_str!("browser.rs").replace("\r\n", "\n");
        let health = &src[src.find("    fn health(&self, b: TargetBrowser, host: Option<&Path>) -> RegistrationHealth {\n        let h").unwrap()..];
        let health = &health[..health.find("\n    }\n").unwrap()];
        assert!(health.contains("left_on_shared(") && !health.contains("adopt") && !health.contains("register("), "{health}");
    }

    #[test]
    fn the_rows_say_what_each_browser_needs() {
        let h = Fake { broken: [Firefox].into_iter().collect(), ..fake(&[Chrome, Edge, Brave, Firefox], &[Chrome, Edge, Firefox]) };
        let mut s = read(&h, Some(Path::new(HOST)), &["brave".into()]);
        // Opera is set up though not on this PC any more: still listed
        s.iter_mut().find(|x| x.browser == Opera).unwrap().registered = true;
        let f = Facts { status: s.clone(), clients: vec![client("chrome")], pending: vec!["edge".into()], ..Default::default() };
        let r = rows(&f, &HashSet::new());
        let by = |b: TargetBrowser| r.iter().find(|x| x.browser == b).cloned().unwrap();
        assert_eq!(r.iter().map(|x| x.browser).collect::<Vec<_>>(), [Chrome, Edge, Brave, Firefox, Opera]);
        assert_eq!((by(Chrome).ext, by(Chrome).host, by(Chrome).status), (Ext::Connected, Host::Configured, RowStatus::Connected));
        assert_eq!((by(Edge).ext, by(Edge).status), (Ext::Connecting, RowStatus::Connecting));
        assert_eq!((by(Brave).host, by(Brave).status), (Host::Removed, RowStatus::Removed));
        assert_eq!((by(Firefox).host, by(Firefox).status), (Host::Repair, RowStatus::Repair));
        assert!(!by(Opera).verified);
        // Chromium is listed where VoltGet can set it up
        #[cfg(windows)]
        assert_eq!(absent(&s), [Vivaldi]);
        #[cfg(not(windows))]
        assert_eq!(absent(&s), [Vivaldi, TargetBrowser::Chromium]);
        // a Connect under way waits for the extension
        let waiting = rows(&Facts { clients: vec![], pending: vec![], ..f.clone() }, &[Chrome].into_iter().collect());
        assert_eq!(waiting[0].ext, Ext::Waiting);
        // no host beside the app: nothing can be connected
        let none = read(&h, None, &[]);
        assert!(rows(&Facts { status: none, ..Default::default() }, &HashSet::new()).iter().all(|r| r.host == Host::Unavailable));
    }

    /// The status bar is computed from the rows and the paired clients, never assumed.
    #[test]
    fn the_status_bar_says_what_the_rows_say() {
        let t = Lang::new("en");
        let st = |on_pc: &[TargetBrowser], set_up: &[TargetBrowser]| read(&fake(on_pc, set_up), Some(Path::new(HOST)), &[]);
        assert_eq!(label(&Summary::unknown(), &t), "Browser");
        let s = summarize(&st(&[], &[]), &[], 0);
        assert_eq!((s.state, label(&s, &t)), (SumState::None, "Browser: not set up".to_string()));
        assert!(attention(&s));
        let s = summarize(&st(&[Chrome], &[]), &[], 0);
        assert_eq!((s.state, label(&s, &t)), (SumState::Setup, "Google Chrome: setup needed".to_string()));
        let s = summarize(&st(&[Chrome, Edge], &[Chrome, Edge]), &[], 0);
        assert_eq!((s.state, label(&s, &t)), (SumState::Setup, "Browsers: setup needed".to_string()));
        let s = summarize(&st(&[Chrome, Edge], &[Chrome, Edge]), &[client("chrome")], 0);
        assert_eq!((s.state, label(&s, &t)), (SumState::Partial, "Browsers: 1/2 connected".to_string()));
        assert!(!attention(&s));
        let s = summarize(&st(&[Chrome], &[Chrome]), &[client("chrome")], 0);
        assert_eq!((s.state, label(&s, &t)), (SumState::Connected, "Google Chrome connected".to_string()));
        assert!(tip(&s, &t).starts_with("Google Chrome — Connected\n"));
        let s = summarize(&st(&[Chrome], &[Chrome]), &[], 1);
        assert_eq!(s.state, SumState::Connecting);
        // untested browsers on this PC, never set up, are not counted; set up, they are
        assert_eq!(summarize(&st(&[Opera], &[]), &[], 0).total, 0);
        assert_eq!(summarize(&st(&[Opera], &[Opera]), &[], 0).total, 1);
        // the old constant is gone
        let src = include_str!("windows.rs");
        assert!(!src.contains("statusbar.browsersSetup"), "the status bar's browser text is computed, not fixed");
    }

    /// Writes only on the user's own action, and never from a development build (ENG-081).
    #[test]
    fn registration_changes_only_when_the_user_asks_and_never_in_a_development_build() {
        let host = Path::new(HOST);
        let h = fake(&[Chrome, Edge], &[Edge]);
        let s = read(&h, Some(host), &[]);
        let of = |b: TargetBrowser| s.iter().find(|x| x.browser == b).cloned();
        // development build: refused, nothing written
        let e = connect_host(&h, Chrome, Some(host), of(Chrome).as_ref(), true).unwrap_err();
        assert_eq!(e.kind, "registration");
        assert!(remove(&h, Edge, true).is_err() && repair(&h, Edge, Some(host), true).is_err() && repair_all(&h, Some(host), &s, true).is_err());
        assert!(h.writes.borrow().is_empty());
        // no host beside the app: refused before anything
        assert!(connect_host(&h, Chrome, None, of(Chrome).as_ref(), false).is_err());
        assert!(h.writes.borrow().is_empty());
        // release: Connect registers the browser asked for, and only it
        assert!(connect_host(&h, Chrome, Some(host), of(Chrome).as_ref(), false).unwrap());
        assert_eq!(*h.writes.borrow(), ["register chrome"]);
        // already set up and fitting: Connect writes nothing more (it only offers the extension)
        let s2 = read(&h, Some(host), &[]);
        assert!(!connect_host(&h, Chrome, Some(host), s2.iter().find(|x| x.browser == Chrome), false).unwrap());
        assert_eq!(h.writes.borrow().len(), 1);
        // Repair All writes only the browsers that were set up
        assert_eq!(repair_all(&h, Some(host), &s2, false).unwrap(), [Chrome, Edge]);
        remove(&h, Edge, false).unwrap();
        assert_eq!(h.writes.borrow().last().unwrap(), "unregister edge");
        // this test binary is a development build: its own answer is a refusal
        if cfg!(debug_assertions) {
            assert!(writes_allowed(cfg!(debug_assertions)).is_err());
        }
    }

    /// The extension is never installed by VoltGet: no store listing is
    /// claimed before it is published, so Connect opens the shipped folder.
    #[test]
    fn connect_offers_the_extension_and_installs_nothing() {
        for b in TargetBrowser::ALL {
            assert_eq!(store_url(b), None, "{b:?}");
        }
        assert!(verified(Chrome) && verified(Edge) && verified(Brave) && verified(Firefox) && !verified(Opera) && !verified(Vivaldi));
        let dir = std::env::temp_dir().join(format!("voltget-native-ext-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("extension")).unwrap();
        assert_eq!(extension_dir(Some(&dir), false), None, "a folder without its manifest is not the extension");
        std::fs::write(dir.join("extension").join("manifest.json"), b"{}").unwrap();
        assert_eq!(extension_dir(Some(&dir), false), Some(dir.join("extension")));
        let _ = std::fs::remove_dir_all(&dir);
        // what Connect does after the host: open a page or a folder, nothing else
        let src = include_str!("browser.rs").replace("\r\n", "\n");
        let offer = &src[src.find("fn offer_extension(").unwrap()..];
        let offer = &offer[..offer.find("\n}\n").unwrap()];
        assert!(offer.contains("open_url") && offer.contains("open_folder") && !offer.contains("register"), "{offer}");
    }

    fn texts(p: &Page) -> Vec<String> {
        p.rows.iter().flat_map(|r| std::iter::once(r.text.to_string()).chain(r.ctls.iter().map(|c| format!("{}|{}|{}", c.id, c.text, c.enabled)))).collect()
    }

    /// Remove only for a browser that is set up; Connect only where the host
    /// is installed; Disconnect for each paired browser; the guide once the
    /// folder was opened.
    #[test]
    fn the_page_offers_only_what_can_be_done() {
        let t = Lang::new("en");
        let h = fake(&[Chrome, Edge], &[Chrome]);
        let f = Facts { status: read(&h, Some(Path::new(HOST)), &[]), clients: vec![client("chrome")], pending: vec![], ..Default::default() };
        let mut p = Page::new();
        page(&mut p, &t, Some(&f), &Ui { serving: true, locale: "en", ..Default::default() });
        let all = texts(&p).join("\n");
        assert!(all.contains("remove:chrome|Remove|true"));
        assert!(!all.contains("remove:edge"));
        assert!(all.contains("connect:edge|Connect|true"));
        assert!(!all.contains("connect:chrome"), "a connected browser has nothing to connect");
        assert!(all.contains("disconnect:id-chrome|Disconnect|true"));
        assert!(!all.contains("Add the VoltGet extension"));
        assert!(!all.contains("not listening"));
        // after Connect opened the folder: the steps for that browser
        let mut p = Page::new();
        let ui = Ui { serving: true, connecting: [(Edge, Via::Folder)].into_iter().collect(), locale: "en", ..Default::default() };
        page(&mut p, &t, Some(&f), &ui);
        let all = texts(&p).join("\n");
        assert!(all.contains("Add the VoltGet extension to Microsoft Edge"), "{all}");
        assert!(all.contains("edge://extensions"));
        assert!(all.contains("connect:edge|Open again|true"));
        // no host beside the app (a development build): no Connect, the reason said
        let none = Facts { status: read(&h, None, &[]), ..Default::default() };
        let mut p = Page::new();
        page(&mut p, &t, Some(&none), &Ui { locale: "en", ..Default::default() });
        let all = texts(&p).join("\n");
        assert!(!all.contains("connect:"), "{all}");
        assert!(all.contains(&t.s("browser.hostMissing")));
        assert!(all.contains(&t.s("browser.notListening")));
        assert!(all.contains("repairAll|Repair All|false"));
    }

    #[test]
    fn support_information_says_the_facts_in_english() {
        let s = summarize(&read(&fake(&[Chrome, Edge], &[Chrome, Edge]), Some(Path::new(HOST)), &[]), &[client("chrome")], 0);
        assert_eq!(support_text(&s, true, false), "1 of 2 browsers connected, partly connected; listening for browsers");
        assert_eq!(support_text(&Summary::unknown(), false, true), "0 of 0 browsers connected, not read yet; not listening (development build)");
    }

    #[test]
    fn every_text_of_the_window_is_in_every_language() {
        let keys = [
            "window.browser", "browser.browsers", "browser.browsersHelp", "browser.hostMissing", "browser.repairAll", "browser.openExtensionFolder", "browser.col.browser",
            "browser.col.extension", "browser.col.host", "browser.col.status", "browser.col.actions", "browser.untested", "browser.repair", "browser.connect", "browser.connectAgain",
            "browser.connectOne", "browser.remove", "browser.removeOne", "browser.removeTitle", "browser.removeBody", "browser.guideTitle", "browser.guideStep1", "browser.guideStep2Chromium",
            "browser.guideStep3Chromium", "browser.guideStep2Firefox", "browser.guideStep3Firefox", "browser.guideAuto", "browser.copy", "browser.copied", "browser.approveInVoltGet",
            "browser.notFound", "browser.connected", "browser.connectedEmpty", "browser.pairedLastUsed", "browser.permSitesOff", "browser.permPrivateOff", "browser.disconnect",
            "browser.disconnectTitle", "browser.disconnectBody", "browser.policyElsewhere", "options.page.browserClipboard", "browser.repairedAll", "browser.repairedNone",
            "browser.notListening", "statusbar.browser", "statusbar.browsersAttention", "statusbar.browsersConnecting", "statusbar.browserNone", "statusbar.browserOneConnected",
            "statusbar.browsersSome", "statusbar.browserOneSetup", "statusbar.browsersSetup", "statusbar.browserTip", "error.command.registration",
        ];
        for loc in crate::i18n::SUPPORTED.iter().copied() {
            let t = Lang::new(loc);
            for k in keys {
                assert!(t.has(k), "{loc} {k}");
            }
        }
        for s in [ext_key(Ext::Missing), host_key(Host::Unavailable), status_key(RowStatus::AddExtension)] {
            assert!(Lang::new("fa").has(s));
        }
    }

    /// Round 98 (M2): the window's question keeps the keyboard.
    #[test]
    fn the_question_keeps_the_keyboard() {
        let ui = include_str!("../ui/browser.slint").replace("\r\n", "\n");
        let q = &ui[ui.find("    if root.dialog.shown: Rectangle {").expect("the question")..];
        let (s, e, b) = (q.find("bqt-s := TrapEdge").expect("its first end"), q.find("bqt-e := TrapEdge").expect("its last end"), q.find("for b[i] in root.dialog.buttons: Btn").unwrap());
        assert!(s < b && b < e, "the buttons are between the two ends");
        assert!(q.contains("if (e.text == Key.Tab) { root.trap-dir = 1; return reject; }"));
        let src = include_str!("browser.rs").replace("\r\n", "\n");
        assert!(src.split("#[cfg(test)]").next().unwrap().contains("w.win.on_focus_step("));
    }
}
