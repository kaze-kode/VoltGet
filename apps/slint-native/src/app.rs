// SPDX-License-Identifier: AGPL-3.0-only
//! The application: the Core started exactly as the WebView2 shell starts it
//! (`apps/desktop/src-tauri/src/lib.rs` setup), one subscriber on its event
//! broadcast routed to the windows on the UI thread, the languages, the theme,
//! and the windows' shared state.
//!
//! ```text
//!   Slint windows  ──callbacks──►  VoltGetCore (in-process, no IPC, no JSON)
//!                  ◄──events────   one broadcast subscriber → UI thread, batched
//! ```

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value};
use slint::ComponentHandle;
use voltget_app_api::{CoreConfig, CoreEvent, VoltGetCore};

use crate::i18n::I18n as Lang;
use crate::prefs::Prefs;
use crate::{I18n, Theme};

/// What every thread may reach.
pub struct Shared {
    pub core: Arc<VoltGetCore>,
    pub rt: tokio::runtime::Handle,
    pub data_dir: PathBuf,
    pub prefs: Prefs,
    pub version: String,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

/// The app's runtime, once it has started.
#[cfg(not(windows))]
pub fn runtime() -> Option<tokio::runtime::Handle> {
    SHARED.get().map(|s| s.rt.clone())
}

pub fn shared() -> &'static Arc<Shared> {
    SHARED.get().expect("the app has started")
}

pub fn core() -> Arc<VoltGetCore> {
    shared().core.clone()
}

/// Run `fut` on the Core's runtime; `then` gets its result on the UI thread
/// (a local task of the event loop awaiting the runtime's join handle).
pub fn spawn<T: Send + 'static>(fut: impl std::future::Future<Output = T> + Send + 'static, then: impl FnOnce(T) + 'static) {
    let handle = shared().rt.spawn(fut);
    let _ = slint::spawn_local(async move {
        if let Ok(out) = handle.await {
            then(out);
        }
    });
}

/// A command on the Core's runtime. A refusal is said (`fail(e)`: a toast in
/// the user's language), never only logged: a button whose command the Core
/// refused must not look as if it did nothing (V1 checklist item 4).
pub fn run<E: Into<crate::error::UiError> + Send + 'static>(what: &'static str, fut: impl std::future::Future<Output = Result<(), E>> + Send + 'static) {
    shared().rt.spawn(async move {
        if let Err(e) = fut.await {
            let e: crate::error::UiError = e.into();
            tracing::warn!(error = %e, what, "command failed");
            // any thread: the toast is shown on the UI's
            let _ = slint::invoke_from_event_loop(move || crate::tools::command_failed(&e));
        }
    });
}

// ── UI-thread state ─────────────────────────────────────────────────────────

thread_local! {
    static LANG: RefCell<Rc<Lang>> = RefCell::new(Rc::new(Lang::new("en")));
    static REV: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    static DARK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn lang() -> Rc<Lang> {
    LANG.with(|l| l.borrow().clone())
}

pub fn dark() -> bool {
    DARK.with(|d| d.get())
}

/// Tests only (round 94's gallery): the language and the theme the windows
/// on this thread are drawn in.
#[cfg(test)]
pub fn set_look_for_test(locale: &'static str, dark: bool) {
    crate::fonts::apply(locale);
    LANG.with(|l| *l.borrow_mut() = Rc::new(Lang::new(locale)));
    REV.with(|r| r.set(r.get() + 1));
    DARK.with(|d| d.set(dark));
}

pub fn prefs() -> Map<String, Value> {
    // empty before the app has started (the menus' tests build menus without it)
    SHARED.get().map(|s| s.prefs.get()).unwrap_or_default()
}

pub fn pref_bool(key: &str, absent: bool) -> bool {
    prefs().get(key).and_then(Value::as_bool).unwrap_or(absent)
}

pub fn pref_str(key: &str) -> Option<String> {
    prefs().get(key).and_then(Value::as_str).map(str::to_string)
}

/// Whether Windows' apps use the dark theme.
fn windows_dark() -> bool {
    crate::hkcu::get_dword(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "AppsUseLightTheme").map(|v| v == 0).unwrap_or(false)
}

/// The theme in effect: the preference, or Windows' when it is "system".
pub fn resolve_dark() -> bool {
    match pref_str("theme").as_deref() {
        Some("dark") | Some("green") => true,
        Some("light") => false,
        _ => windows_dark(),
    }
}

/// Wire one window's globals (each Slint window has its own instance of
/// them): the language's lookups and the theme.
#[macro_export]
macro_rules! globals {
    ($w:expr) => {{
        use slint::ComponentHandle;
        let w = &$w;
        let i = w.global::<$crate::I18n>();
        i.on_lookup(|k, _| $crate::app::lang().s(&k).into());
        i.on_lookup1(|k, n, v, _| $crate::app::lang().t(&k, &[(n.as_str(), v.as_str().into())]).into());
        i.on_lookup2(|k, n1, v1, n2, v2, _| $crate::app::lang().t(&k, &[(n1.as_str(), v1.as_str().into()), (n2.as_str(), v2.as_str().into())]).into());
        i.on_lookupn(|k, n, v, _| $crate::app::lang().t(&k, &[(n.as_str(), (v as i64).into())]).into());
        i.on_num(|n, _| $crate::app::lang().num(n as f64, 0).into());
        i.on_rtl_text(|s| $crate::i18n::first_strong_rtl(&s));
        // text-transform: uppercase, which desktop.css turns off in the languages without case
        i.on_lookupu(|k, _| {
            let l = $crate::app::lang();
            let s = l.s(&k);
            if matches!(l.locale, "ar" | "ar-EG" | "fa" | "ja" | "ko" | "zh-CN" | "zh-TW" | "hi" | "th") { s.into() } else { s.to_uppercase().into() }
        });
        w.global::<$crate::MenuNav>().on_step(|entries, from, dir| $crate::app::menu_step(&entries, from, dir));
        w.global::<$crate::MenuNav>().on_find(|entries, from, key| $crate::app::menu_find(&entries, from, &key));
        w.global::<$crate::MenuNav>().on_top(|entries, i, h| $crate::app::menu_top(&entries, i, h));
        $crate::app::apply_globals(w.global::<$crate::I18n>(), w.global::<$crate::Theme>());
    }};
}

/// Round 98 (M2): one more step of the keyboard's Tab walk, for a layer that
/// keeps the keyboard (`TrapEdge`). A layer with nothing to stop on would send
/// the walk round and round between its two ends: more than a few steps in a
/// moment are not taken (the keyboard then rests on an end, inside the layer).
pub fn focus_step(window: &slint::Window, forward: bool) {
    thread_local! {
        static RECENT: std::cell::Cell<(Option<std::time::Instant>, u32)> = const { std::cell::Cell::new((None, 0)) };
    }
    let now = std::time::Instant::now();
    let n = RECENT.with(|r| {
        let (since, n) = r.get();
        let next = match since {
            Some(s) if now.duration_since(s) < std::time::Duration::from_millis(250) => (Some(s), n + 1),
            _ => (Some(now), 1),
        };
        r.set(next);
        next.1
    });
    if !focus_step_allowed(n) {
        return;
    }
    let inner = slint::private_unstable_api::re_exports::WindowInner::from_pub(window);
    if forward {
        inner.focus_next_item();
    } else {
        inner.focus_previous_item();
    }
}

/// Whether the `n`th step within a quarter second is taken.
pub fn focus_step_allowed(n: u32) -> bool {
    n <= 6
}

/// MenuNav.step: the next focusable entry (ui/Menu.tsx's isFocusable).
pub fn menu_step(entries: &slint::ModelRc<crate::MenuEntry>, from: i32, dir: i32) -> i32 {
    use slint::Model;
    let n = entries.row_count() as i32;
    let ok = |i: i32| entries.row_data(i as usize).is_some_and(|e| !e.separator && e.enabled);
    match dir {
        0 => (0..n).find(|i| ok(*i)).unwrap_or(-1),
        2 => (0..n).rev().find(|i| ok(*i)).unwrap_or(-1),
        d => {
            // round 98 (M11): from nowhere (a menu opened by the mouse), Up is the last entry, as Down is the
            // first; it was the one above the last
            let mut i = if from < 0 && d < 0 { 0 } else { from };
            for _ in 0..n {
                i = (i + d + n) % n;
                if ok(i) {
                    return i;
                }
            }
            from
        }
    }
}

/// MenuNav.find: the next focusable item whose label starts with the typed
/// letter (Menu.tsx's type-ahead), or -1.
pub fn menu_find(entries: &slint::ModelRc<crate::MenuEntry>, from: i32, key: &str) -> i32 {
    use slint::Model;
    let mut it = key.chars();
    let (Some(c), None) = (it.next(), it.next()) else { return -1 };
    if c == ' ' || c.is_control() {
        return -1;
    }
    let want = crate::mnemonic::plain(c);
    let n = entries.row_count() as i32;
    for k in 1..=n {
        let i = (from.max(0) + k) % n;
        if let Some(e) = entries.row_data(i as usize) {
            if !e.separator && e.enabled && crate::mnemonic::initial(&e.text) == want {
                return i;
            }
        }
    }
    -1
}

/// MenuNav.top: the top of row `i` in a menu (7 px a separator, `h` an item).
pub fn menu_top(entries: &slint::ModelRc<crate::MenuEntry>, i: i32, h: f32) -> f32 {
    use slint::Model;
    (0..i.max(0) as usize).filter_map(|j| entries.row_data(j)).map(|e| if e.separator { 7.0 } else { h }).sum()
}

pub fn apply_globals(i: I18n<'_>, t: Theme<'_>) {
    let l = lang();
    i.set_locale(l.locale.into());
    i.set_rtl(l.rtl());
    i.set_rev(REV.with(|r| r.get()));
    t.set_dark(dark());
    t.set_compact(pref_str("density").as_deref() == Some("compact"));
    t.set_tall_script(matches!(l.locale, "hi" | "th" | "ar" | "ar-EG" | "fa"));
    t.set_caseless_fig(matches!(l.locale, "ar" | "ar-EG" | "fa" | "ja" | "ko" | "zh-CN" | "zh-TW"));
    t.set_caseless(matches!(l.locale, "ar" | "ar-EG" | "fa" | "ja" | "ko" | "zh-CN" | "zh-TW" | "hi" | "th"));
    t.set_rtl(l.rtl());
    t.set_font(crate::fonts::family(l.locale).into());
}

/// The language or the theme changed: every open window follows.
pub fn refresh_look() {
    let system = crate::i18n::system_tags();
    let locale = crate::i18n::effective(pref_str("language").as_deref(), &system);
    if lang().locale != locale {
        crate::fonts::apply(locale);
        LANG.with(|l| *l.borrow_mut() = Rc::new(Lang::new(locale)));
        REV.with(|r| r.set(r.get() + 1));
    }
    DARK.with(|d| d.set(resolve_dark()));
    crate::windows::each(|w| w.refresh_look());
}

// ── events ──────────────────────────────────────────────────────────────────

/// A Core event, or "you missed some: re-read the snapshot".
pub enum UiEvent {
    Core(CoreEvent),
    Desync,
}

static PENDING: Mutex<Vec<UiEvent>> = Mutex::new(Vec::new());
static SCHEDULED: AtomicBool = AtomicBool::new(false);

fn deliver(ev: UiEvent) {
    PENDING.lock().unwrap().push(ev);
    // One hop to the UI thread per batch, however many events arrive.
    if !SCHEDULED.swap(true, Ordering::AcqRel) {
        let _ = slint::invoke_from_event_loop(|| {
            SCHEDULED.store(false, Ordering::Release);
            let batch = std::mem::take(&mut *PENDING.lock().unwrap());
            crate::windows::route(batch);
        });
    }
}

fn forward_events(core: Arc<VoltGetCore>) {
    let mut rx = core.subscribe_events();
    shared().rt.spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => deliver(UiEvent::Core(ev)),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "event consumer lagged; the windows resync");
                    deliver(UiEvent::Desync);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

// ── start and stop ──────────────────────────────────────────────────────────

static LOG_FILE: OnceLock<Arc<voltget_app_api::logfile::LogSink>> = OnceLock::new();

pub fn log_dir() -> Option<PathBuf> {
    LOG_FILE.get().and_then(|s| s.dir().map(std::path::Path::to_path_buf))
}

#[cfg(all(feature = "qa-trust-roots", not(debug_assertions)))]
compile_error!("qa-trust-roots is for debug QA builds only; it must never reach a release build");

fn start_logging() {
    use tracing_subscriber::prelude::*;
    let sink = voltget_app_api::logfile::LogSink::new();
    let _ = LOG_FILE.set(sink.clone());
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::try_from_env("VOLTGET_LOG").unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")))
        .with(tracing_subscriber::fmt::layer())
        .with(voltget_app_api::logfile::layer(sink))
        .init();
}

/// The OAuth registrations this build was made with (lib.rs `cloud_apps`).
fn cloud_apps() -> voltget_app_api::cloud::CloudApps {
    use voltget_app_api::cloud::{OAuthClient, TokenServiceApp};
    let client = |id: Option<&'static str>, secret: Option<&'static str>| {
        id.filter(|i| !i.trim().is_empty()).map(|i| OAuthClient { client_id: i.trim().to_string(), client_secret: secret.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()) })
    };
    let service = |id: Option<&'static str>, url: Option<&'static str>| {
        let url = url.map(str::trim).filter(|u| u.starts_with("https://") && u.len() > 8)?;
        Some(TokenServiceApp { client: client(id, None)?, service: url.trim_end_matches('/').to_string() })
    };
    voltget_app_api::cloud::CloudApps {
        google: client(option_env!("VOLTGET_GOOGLE_CLIENT_ID"), option_env!("VOLTGET_GOOGLE_CLIENT_SECRET")),
        microsoft: client(option_env!("VOLTGET_MICROSOFT_CLIENT_ID"), None),
        dropbox: client(option_env!("VOLTGET_DROPBOX_APP_KEY"), None),
        box_com: service(option_env!("VOLTGET_BOX_CLIENT_ID"), option_env!("VOLTGET_BOX_TOKEN_SERVICE")),
        pcloud: service(option_env!("VOLTGET_PCLOUD_CLIENT_ID"), option_env!("VOLTGET_PCLOUD_TOKEN_SERVICE")),
        mediafire: option_env!("VOLTGET_MEDIAFIRE_APP_ID")
            .map(str::trim)
            .filter(|i| !i.is_empty())
            .map(|id| voltget_app_api::cloud::MediaFireApp { application_id: id.to_string(), api_key: None }),
    }
}

/// Say why there is no VoltGet window, in the user's language, before there
/// is an app to say it: it ended without a word. The reason itself is in the
/// log, whose folder the message names; it is English and may hold paths.
fn say_not_started(key: &str, app_data: Option<&std::path::Path>) {
    let pref = app_data.and_then(|d| Prefs::load(d).get().get("language").and_then(|v| v.as_str()).map(str::to_string));
    let t = Lang::new(crate::i18n::effective(pref.as_deref(), &crate::i18n::system_tags()));
    let folder = log_dir().or_else(|| app_data.map(|d| d.join("logs"))).map(|d| d.display().to_string()).unwrap_or_default();
    let text = t.t(key, &[("folder", folder.into())]);
    #[cfg(not(windows))]
    eprintln!("{text}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_RIGHT, MB_RTLREADING, MB_SETFOREGROUND};
        let w = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (text, title) = (w(&text), w("VoltGet"));
        let side = if t.rtl() { MB_RTLREADING | MB_RIGHT } else { 0 };
        // SAFETY: two NUL-terminated strings that outlive the call, no owner.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR | MB_SETFOREGROUND | side) };
    }
}

fn start_core(rt: &tokio::runtime::Runtime, app_data: &std::path::Path) -> Result<VoltGetCore, String> {
    let state_dir = app_data.join("state");
    if let Some(sink) = LOG_FILE.get() {
        sink.set_dir(app_data.join("logs"), 14);
    }
    let download_dir = crate::folders::default_download_dir(crate::known::downloads(), crate::known::profile())
        .ok_or(if cfg!(windows) { "Windows reported no Downloads or profile folder for this user" } else { "no Downloads or home folder was found for this user (XDG_DOWNLOAD_DIR, HOME)" })?;
    let mut config = CoreConfig::new(state_dir.clone(), download_dir);
    // The local API the command line talks to (docs/LOCAL-API.md): this
    // user's pipe only, token-checked, off in Options if unwanted.
    config.local_api = true;
    config.cloud_apps = cloud_apps();
    {
        let mut sources: Vec<Box<dyn voltget_helpers::HelperSource>> = Vec::new();
        if let Some(bundled) = voltget_helpers::resolve::Bundled::beside_exe() {
            sources.push(Box::new(bundled));
        }
        if cfg!(debug_assertions) {
            if let Some(cache) = voltget_helpers::resolve::DevCache::from_env() {
                sources.push(Box::new(cache));
            }
        }
        if !sources.is_empty() {
            config.helpers = Some(Arc::new(voltget_helpers::Helpers::new(Box::new(voltget_helpers::resolve::Chain(sources)), state_dir.join("helper-check"))));
        }
    }
    if cfg!(debug_assertions) {
        if let Some(base) = std::env::var_os("VOLTGET_DEV_DEBRID_API") {
            config.debrid_api_base = Some(base.to_string_lossy().into_owned());
        }
    }
    config.updater = Some(crate::updater::config(env!("CARGO_PKG_VERSION")));
    // On a worker with the runtime's 8 MiB stack, never polled on the main
    // thread (1 MiB on Windows): a debug build's start overflows that.
    let started = rt.block_on(async { tokio::spawn(VoltGetCore::start(config)).await }).map_err(|e| format!("the VoltGet core stopped while starting: {e}"))?;
    started.map_err(|e| format!("could not start the VoltGet core: {e}"))
}

/// The core's shutdown, on a worker for the reason its start is.
async fn shut_down(core: Arc<VoltGetCore>) -> Result<(), String> {
    match tokio::spawn(async move { core.shutdown().await }).await {
        Ok(done) => done.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

thread_local! {
    /// The next window made is shown without activation (`quietly`).
    static QUIET_NEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make a window inside `make` that is first shown without being activated.
pub fn quietly<T>(make: impl FnOnce() -> T) -> T {
    QUIET_NEXT.with(|q| q.set(true));
    let made = make();
    QUIET_NEXT.with(|q| q.set(false));
    made
}

pub fn main() {
    start_logging();
    #[cfg(all(feature = "qa-trust-roots", debug_assertions))]
    if let Some(path) = std::env::var_os("VOLTGET_DEV_TRUST_DER") {
        if let Ok(der) = std::fs::read(&path) {
            voltget_app_api::qa_trust_der(der);
        }
    }

    // Development only: scratch data beside an installed VoltGet.
    let isolated = cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_DATA").is_some();
    if !isolated {
        match crate::single::claim() {
            crate::single::Instance::First => {}
            crate::single::Instance::Forwarded => return,
            #[cfg(windows)]
            crate::single::Instance::Busy => {
                tracing::error!("another VoltGet runs on this data and does not answer");
                // At sign-in nobody asked for a window, and the other one is there.
                if !std::env::args().any(|a| a == crate::autostart::STARTUP) {
                    say_not_started("error.start.busy", crate::known::app_data_dir().as_deref());
                }
                return;
            }
        }
    }

    // The software renderer only: no GPU context, no Skia, no WebView.
    // Undecorated windows keep Windows' shadow (`"shadow": true` in tauri.conf.json).
    let selector = slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).with_winit_window_attributes_hook(|attrs| {
        #[cfg(windows)]
        let attrs = {
            use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
            attrs.with_undecorated_shadow(true)
        };
        // A window made for the browser (its download's Progress window) is
        // first shown without being activated (SW_SHOWNOACTIVATE).
        if QUIET_NEXT.with(std::cell::Cell::get) {
            attrs.with_active(false)
        } else {
            attrs
        }
    });
    if let Err(e) = selector.select() {
        tracing::error!(error = %e, "the winit backend with the software renderer is unavailable");
        return;
    }
    // Linux: the desktop finds VoltGet's name and icon (its desktop entry)
    // by this id, on Wayland and X11.
    #[cfg(target_os = "linux")]
    if let Err(e) = slint::set_xdg_app_id("com.voltget.desktop") {
        tracing::debug!(error = %e, "the application id was not set");
    }

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(8 << 20).thread_name("voltget-core").build().expect("a tokio runtime");
    let app_data = match std::env::var_os("VOLTGET_DEV_DATA") {
        Some(dir) if cfg!(debug_assertions) => PathBuf::from(dir),
        _ => match crate::known::app_data_dir() {
            Some(d) => d,
            None => {
                if cfg!(windows) {
                    tracing::error!("Windows reported no AppData folder");
                } else {
                    tracing::error!("no data folder was found for this user (XDG_DATA_HOME, HOME)");
                }
                return;
            }
        },
    };
    // A home folder on Linux may be open to the other accounts of the
    // machine. The list of downloads, their addresses and the logs are this
    // account's alone, as they are in a Windows profile.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&app_data);
        if let Err(e) = std::fs::set_permissions(&app_data, std::fs::Permissions::from_mode(0o700)) {
            tracing::warn!(error = %e, "the data folder could not be closed to other accounts");
        }
    }
    let core = match start_core(&rt, &app_data) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            tracing::error!(error = %e, "start failed");
            say_not_started("error.start.failed", Some(&app_data));
            return;
        }
    };

    let prefs = Prefs::load(&app_data);
    prefs.apply_restored(&app_data.join("state").join(voltget_app_api::portable::UI_RESTORED));
    let _ = SHARED.set(Arc::new(Shared { core: core.clone(), rt: rt.handle().clone(), data_dir: app_data.clone(), prefs, version: env!("CARGO_PKG_VERSION").to_string() }));

    // The language and theme before the first window.
    let system = crate::i18n::system_tags();
    // First launch (no language stored yet): the one picked in VoltGet Setup,
    // else Windows' (boot.ts `resolveLanguage`), stored once.
    if !pref_str("language").is_some_and(|p| crate::i18n::stored_pref_valid(&p)) {
        let (first, explicit) = crate::i18n::first_run(&system, crate::i18n::installer_language().as_deref());
        let chosen = if explicit { first } else { "system" };
        let mut patch = Map::new();
        patch.insert("language".into(), Value::String(chosen.into()));
        if let Some(s) = SHARED.get() {
            if let Err(e) = s.prefs.set(patch) {
                tracing::warn!(error = ?e, "the first launch's language could not be stored");
            }
        }
        // A new install starts downloading while Add Download is open
        // (round 93, owner requirement 4; disclosed in Add Download and in
        // Settings › Connections). An update never gets here: its language is
        // stored, and so is its own choice.
        match rt.block_on(core.predownload_first_run_default()) {
            Ok(on) => tracing::info!(on, "first launch: downloading while Add Download is open"),
            Err(e) => tracing::warn!(error = %e, "the first launch's pre-download default could not be stored"),
        }
    }
    let locale = crate::i18n::effective(pref_str("language").as_deref(), &system);
    LANG.with(|l| *l.borrow_mut() = Rc::new(Lang::new(locale)));
    DARK.with(|d| d.set(resolve_dark()));
    crate::fonts::apply(locale);

    forward_events(core.clone());
    if !isolated {
        crate::single::listen(|argv| {
            let _ = slint::invoke_from_event_loop(move || crate::launch::second_launch(argv));
        });
    }

    let argv: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    // As lib.rs setup: the tray and the clipboard listener either way, the
    // keep-awake/wake-timer watch, then the window, then repairs.
    crate::tray::install();
    crate::clipboard::install();
    crate::automation::start_watch();
    // browser integration: one bridge service for the app, the pipe in a release build (bridge.rs)
    crate::bridge::start();
    crate::windows::start(&argv);
    crate::bridge::ready();
    crate::browser::start_status();
    crate::autostart::repair_at_launch();
    crate::protocol::repair_at_launch();
    crate::updater::start();
    #[cfg(target_os = "linux")]
    rt.spawn(leave_when_told());

    if let Err(e) = slint::run_event_loop_until_quit() {
        tracing::error!(error = %e, "event loop ended with an error");
    }

    // Stop the Core cleanly: running downloads pause with their progress
    // saved and the job store is flushed. An exit with downloads running
    // began it inside the loop, behind "Saving downloads": wait for that one.
    crate::windows::before_exit();
    let begun = SHUTDOWN.lock().unwrap().take();
    match begun {
        Some(h) => {
            let _ = rt.block_on(h);
        }
        None => {
            if let Err(e) = rt.block_on(shut_down(core.clone())) {
                tracing::error!(error = %e, "core shutdown failed");
            }
        }
    }
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    crate::updater::finish();
}

/// Leave: windows close, the Core stops (after the event loop returns).
pub fn exit() {
    let _ = slint::quit_event_loop();
}

/// The Core's shutdown, when it began while the event loop still runs.
static SHUTDOWN: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

/// Leave with downloads running (`windows::exit_requested`): the Core
/// shuts down while the windows still draw, so the main window can say it is
/// saving them (each download's final save to disk, on a slow disk seconds)
/// instead of standing frozen, and the loop ends once it is done.
pub fn shut_down_then_exit() {
    let core = core();
    let h = shared().rt.spawn(async move {
        if let Err(e) = core.shutdown().await {
            tracing::error!(error = %e, "core shutdown failed");
        }
        let _ = slint::invoke_from_event_loop(exit);
    });
    *SHUTDOWN.lock().unwrap() = Some(h);
}

/// How long Windows lets a program take to answer that the session ends
/// before it offers to end it (5 s), with a margin.
#[cfg(windows)]
const SESSION_END: std::time::Duration = std::time::Duration::from_millis(4500);

/// Windows is signing out, restarting or shutting down, and ends this process
/// once its windows have answered (`single::proc_`): the main window's place
/// is kept and the downloads saved now, as at Exit. What does not finish in
/// time is what the last checkpoints hold.
#[cfg(windows)]
pub fn session_ends() {
    let Some(s) = SHARED.get() else { return };
    tracing::info!("the Windows session is ending; saving");
    if let Some(m) = crate::windows::main() {
        m.save_place();
    }
    let core = s.core.clone();
    let (done, is_done) = std::sync::mpsc::channel();
    // where the end of `main` waits for it, when the process lives that long
    let mut begun = SHUTDOWN.lock().unwrap();
    if begun.is_none() {
        *begun = Some(s.rt.spawn(async move {
            if let Err(e) = core.shutdown().await {
                tracing::error!(error = %e, "core shutdown failed");
            }
            let _ = done.send(());
        }));
        drop(begun);
        if is_done.recv_timeout(SESSION_END).is_err() {
            tracing::warn!("the session ends before every download was saved");
        }
    }
    exit();
}

/// Linux: signing out, restarting or shutting down sends SIGTERM (a closed
/// terminal SIGHUP, Ctrl+C SIGINT), which ended the process where it stood.
/// The main window's place is kept and the downloads saved, as at Exit. The
/// system gives a program far longer than that before it kills it.
#[cfg(target_os = "linux")]
async fn leave_when_told() {
    use tokio::signal::unix::{signal, SignalKind};
    // Started with `nohup`: SIGHUP is ignored, and stays so.
    // SAFETY: reads this process's own setting into a zeroed structure.
    let keeps_hup = unsafe {
        let mut now: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut now) == 0 && now.sa_sigaction == libc::SIG_IGN
    };
    let (mut term, mut int) = match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
        (Ok(t), Ok(i)) => (t, i),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(error = %e, "a sign-out will not be heard");
            return;
        }
    };
    let mut hup = if keeps_hup { None } else { signal(SignalKind::hangup()).ok() };
    let hung_up = async {
        match hup.as_mut() {
            Some(h) => h.recv().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
        _ = hung_up => {}
    }
    tracing::info!("told to end by the system; saving");
    let _ = slint::invoke_from_event_loop(|| {
        if let Some(m) = crate::windows::main() {
            m.save_place();
        }
        // an Exit may have begun it already
        if SHUTDOWN.lock().unwrap().is_none() {
            shut_down_then_exit();
        }
    });
}

/// The main window's icon handle etc. need the component type in scope.
pub fn _assert_component<C: ComponentHandle>(_c: &C) {}

#[cfg(test)]
mod tests98 {
    use super::*;

    /// Round 98 (M11): from nowhere (a menu opened with the mouse) Up is the last entry; the menu's
    /// sideways arrows are mirrored once, not twice.
    #[test]
    fn up_from_nowhere_is_the_last_entry() {
        let e = |id: &str| crate::MenuEntry { id: id.into(), text: id.into(), enabled: true, ..Default::default() };
        let m = slint::ModelRc::new(slint::VecModel::from(vec![e("a"), e("b"), e("c")]));
        assert_eq!(menu_step(&m, -1, -1), 2);
        assert_eq!(menu_step(&m, -1, 1), 0);
        assert_eq!(menu_step(&m, 2, 1), 0);
        assert_eq!(menu_step(&m, 0, -1), 2);
        let w = include_str!("../ui/widgets.slint").replace("\r\n", "\n");
        assert!(!w.contains("root.sideways(I18n.rtl ? -1 : 1)") && !w.contains("root.sideways(I18n.rtl ? 1 : -1)"));
        assert!(w.contains("if (e.text == into && !is-sub) { root.sideways(1); return accept; }"));
    }
}
