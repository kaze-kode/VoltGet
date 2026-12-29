// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's Tauri 2 desktop shell.
//!
//! This crate owns windows and IPC. It owns **no** download logic. Every
//! command is a translation of a frontend request into a call on
//! [`voltget_app_api::VoltGetCore`], and every event is a Core event forwarded
//! outward. If anything here ever needs to decide about ranges, connections,
//! retries, disk layout or persistence, it is in the wrong crate.
//!
//! ```text
//!   React  ──►  bridge::commands  ──►  voltget-app-api  ──►  VoltGet Core
//!          ◄──  bridge::events    ◄──
//! ```
//!
//! The shell depends only on `voltget-app-api`; `voltget-core` is not a runtime
//! dependency, so reaching into the scheduler or the ledger from here does not
//! merely violate a convention, it does not compile.
//!
//! The logic lives in a library rather than straight in `main.rs` so the IPC
//! surface can be driven by tests against Tauri's mock runtime. A bridge that
//! is only ever exercised by a human clicking around is a bridge with no
//! regression coverage.

pub mod automation;
pub mod autostart;
pub mod brand;
pub mod bridge;
pub mod caption;
pub mod chime;
pub mod invite;
pub mod dropped;
pub mod explorer;
pub mod folders;
pub mod browser;
mod hkcu;
mod clipboard;
#[cfg(debug_assertions)]
mod dev_scanner;
pub mod notice;
pub mod toast;
pub mod launch;
pub mod lifecycle;
pub mod native;
pub mod platform;
pub mod prefs;
pub mod protocol;
pub mod torrent;
pub mod torrent_tools;
pub mod theme;
#[cfg(test)]
mod installer_tests;
pub mod tray;
pub mod updater;
pub mod window_state;
pub mod windows;

use std::sync::Arc;

use tauri::{Emitter, Manager};

use voltget_app_api::{CoreConfig, VoltGetCore};

/// The Core, as Tauri managed state.
pub struct AppCore(pub Arc<VoltGetCore>);

/// The addresses each Add Download window had the Core probe. Whatever those
/// probes kept for a download (their connections) is let go with the window
/// ([`VoltGetCore::release_probe`]), however it closed: its own buttons, the
/// title bar, or the app going away.
///
/// An Add window that becomes a download's Progress window (GUI-018) hands
/// its probes to that download instead ([`DialogProbes::hand_over`]): the
/// download takes what they kept as it starts, and the rest is let go once it
/// is past its start ([`settle_handed_probes`]).
#[derive(Default)]
pub struct DialogProbes(std::sync::Mutex<ProbeHolders>);

#[derive(Default)]
pub struct ProbeHolders {
    /// Per window label, the addresses it probed.
    windows: std::collections::HashMap<String, std::collections::HashSet<String>>,
    /// Per download, the addresses its Add window probed before it became the
    /// download's Progress window.
    handed: std::collections::HashMap<u64, std::collections::HashSet<String>>,
}

impl DialogProbes {
    pub fn started(&self, window: &str, url: &str) {
        self.0.lock().unwrap().windows.entry(window.to_string()).or_default().insert(url.to_string());
    }

    /// The window no longer wants its probe of `url`. True when it had one:
    /// only then is there anything of its own to let go.
    pub fn forget(&self, window: &str, url: &str) -> bool {
        self.0.lock().unwrap().windows.get_mut(window).is_some_and(|urls| urls.remove(url))
    }

    /// What `window` had probed, now that it is gone.
    pub fn window_closed(&self, window: &str) -> Vec<String> {
        self.0.lock().unwrap().windows.remove(window).map(|urls| urls.into_iter().collect()).unwrap_or_default()
    }

    /// The Add window `window` became download `id`'s Progress window: its
    /// probes are the download's now, not the window's.
    pub fn hand_over(&self, window: &str, id: u64) {
        let mut h = self.0.lock().unwrap();
        if let Some(urls) = h.windows.remove(window) {
            h.handed.entry(id).or_default().extend(urls);
        }
    }

    /// Whether any download holds handed probes (a cheap test for the event
    /// pump, which sees every progress event).
    pub fn any_handed(&self) -> bool {
        !self.0.lock().unwrap().handed.is_empty()
    }

    /// Download `id` is past its start: what its Add window probed, to let go.
    pub fn settled(&self, id: u64) -> Vec<String> {
        self.0.lock().unwrap().handed.remove(&id).map(|urls| urls.into_iter().collect()).unwrap_or_default()
    }
}

/// A window is gone: whatever its probes kept for a download is let go.
/// Called for every destroyed window.
pub fn release_closed_window_probes<R: tauri::Runtime>(window: &tauri::Window<R>) {
    if let (Some(probes), Some(core)) = (window.try_state::<DialogProbes>(), window.try_state::<AppCore>()) {
        for url in probes.window_closed(window.label()) {
            core.0.release_probe(&url);
        }
    }
}

/// Whether a download in `state` is past its start: its preparation took
/// what the dialog's probe kept, or never will (it is paused, failed, done).
/// Queued and Probing are still on the way to that point.
pub fn past_start(state: voltget_app_api::DownloadState) -> bool {
    !matches!(state, voltget_app_api::DownloadState::Queued | voltget_app_api::DownloadState::Probing)
}

/// Download `id` is past its start (or gone): let go of what its Add
/// window's probes kept that it did not take. A release after the download
/// took it finds nothing left but the window's hold on the address.
pub fn settle_handed_probes<R: tauri::Runtime>(app: &tauri::AppHandle<R>, id: u64) {
    if let (Some(probes), Some(core)) = (app.try_state::<DialogProbes>(), app.try_state::<AppCore>()) {
        for url in probes.settled(id) {
            core.0.release_probe(&url);
        }
    }
}

/// How long handed probes are kept at most for a download that never reports
/// leaving its start: longer than the probe's connection is kept warm anyway
/// (the clients' idle timeout, 15 s), so this only tidies up.
pub const HANDED_PROBES_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// [`settle_handed_probes`] after [`HANDED_PROBES_FOR`], whatever happens.
pub fn settle_handed_probes_later<R: tauri::Runtime>(app: &tauri::AppHandle<R>, id: u64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(HANDED_PROBES_FOR).await;
        settle_handed_probes(&app, id);
    });
}

/// Development only: `VOLTGET_DEV_ZOOM=1.5` renders every window at that
/// scale, which is how the layout is checked at 125–200 % on a machine whose
/// display scaling cannot be changed. Release builds ignore it.
pub fn dev_zoom<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    let z = dev_zoom_factor();
    if z != 1.0 {
        let _ = window.set_zoom(z);
    }
}

/// The development zoom (1 when there is none, and always in a release
/// build). A window is made that many times its size too, as that display
/// scale would make it, so its first frame is the one a user there sees:
/// zoomed alone, a window opened at its 100 % size and its page re-fitted it
/// on screen, which the layout checks (GUI-114) counted as a jump.
pub fn dev_zoom_factor() -> f64 {
    if !cfg!(debug_assertions) {
        return 1.0;
    }
    std::env::var("VOLTGET_DEV_ZOOM").ok().and_then(|v| v.parse::<f64>().ok()).filter(|z| (0.5..=3.0).contains(z)).unwrap_or(1.0)
}

/// Stop the Core cleanly: running downloads pause with their progress saved
/// and the job store is flushed. Safe to call more than once.
pub async fn shutdown_core<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(state) = app.try_state::<AppCore>() {
        if let Err(e) = state.0.clone().shutdown().await {
            tracing::error!(error = %e, "core shutdown failed");
        }
    }
}

fn pref_str<R: tauri::Runtime>(app: &tauri::AppHandle<R>, key: &str) -> Option<String> {
    app.try_state::<prefs::AppPrefs>()?.0.get().get(key)?.as_str().map(str::to_string)
}

fn pref_bool<R: tauri::Runtime>(app: &tauri::AppHandle<R>, key: &str) -> bool {
    pref_bool_or(app, key, false)
}

fn pref_bool_or<R: tauri::Runtime>(app: &tauri::AppHandle<R>, key: &str, absent: bool) -> bool {
    app.try_state::<prefs::AppPrefs>()
        .and_then(|p| p.0.get().get(key).and_then(|v| v.as_bool()))
        .unwrap_or(absent)
}

fn restore_main_window<R: tauri::Runtime>(app: &tauri::App<R>, state: &window_state::WindowState, show: bool) {
    let Some(main) = app.get_webview_window(windows::MAIN) else { return };
    let monitors: Vec<window_state::Area> = main
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            let a = m.work_area();
            (a.position.x, a.position.y, a.size.width, a.size.height)
        })
        .collect();
    match state.saved() {
        Some(b) if window_state::reachable(&b, &monitors) => {
            // Saved at another display scale: the same size on screen at
            // this one, then kept whole on its monitor (GUI-117).
            let scale = main
                .available_monitors()
                .unwrap_or_default()
                .iter()
                .find(|m| {
                    let a = m.work_area();
                    windows::area_for((b.x, b.y, b.width, b.height), &monitors) == Some((a.position.x, a.position.y, a.size.width, a.size.height))
                })
                .map(|m| m.scale_factor())
                .unwrap_or(0.0);
            let b = window_state::fit(window_state::rescaled(b, state.saved_scale(), scale), &monitors);
            let _ = main.set_size(tauri::PhysicalSize::new(b.width, b.height));
            let _ = main.set_position(tauri::PhysicalPosition::new(b.x, b.y));
            if b.maximized {
                let _ = main.maximize();
            }
        }
        _ => {
            // First launch: the default size, unless the screen is smaller.
            // The whole window must fit (1080p at 150 %); `set_size` takes the client.
            let mut larger_than_screen = false;
            if let (Ok(pos), Ok(size), Ok(inner)) = (main.outer_position(), main.outer_size(), main.inner_size()) {
                let b = window_state::Bounds { x: pos.x, y: pos.y, width: size.width, height: size.height, maximized: false };
                let f = window_state::fit(b, &monitors);
                if f != b {
                    let (w, h) = window_state::client_for(&f, (size.width, size.height), (inner.width, inner.height));
                    let _ = main.set_size(tauri::PhysicalSize::new(w, h));
                    // Its minimum size still does not fit (1080p at 200 %):
                    // maximised, it fills the work area exactly.
                    larger_than_screen = main.outer_size().map(|s| s.width > f.width + 1 || s.height > f.height + 1).unwrap_or(false);
                }
            }
            let _ = main.center();
            if larger_than_screen {
                let _ = main.maximize();
            }
        }
    }
    dev_zoom(&main);
    // Started by the browser's native host for a download: stay in the
    // notification area rather than interrupt whatever the user is doing.
    if show {
        let _ = main.show();
        crate::windows::bring_forward(&main);
    }
}

/// The log file's sink, for setup to point at the data folder.
static LOG_FILE: std::sync::OnceLock<std::sync::Arc<voltget_app_api::logfile::LogSink>> = std::sync::OnceLock::new();

/// Where VoltGet's own log files are written, once logging has started.
pub(crate) fn log_dir() -> Option<std::path::PathBuf> {
    LOG_FILE.get().and_then(|s| s.dir().map(std::path::Path::to_path_buf))
}

/// Build and run the desktop application.
#[cfg(all(feature = "qa-trust-roots", not(debug_assertions)))]
compile_error!("qa-trust-roots is for debug QA builds only; it must never reach a release build");

/// QA builds only: trust the local test server's certificate named by
/// `VOLTGET_DEV_TRUST_DER`, before anything opens a connection.
#[cfg(all(feature = "qa-trust-roots", debug_assertions))]
fn qa_trust_roots() {
    if let Some(path) = std::env::var_os("VOLTGET_DEV_TRUST_DER") {
        match std::fs::read(&path) {
            Ok(der) => {
                voltget_app_api::qa_trust_der(der);
                tracing::warn!("QA build: an extra test certificate is trusted (VOLTGET_DEV_TRUST_DER)");
            }
            Err(e) => tracing::warn!(error = %e, "QA build: VOLTGET_DEV_TRUST_DER could not be read"),
        }
    }
}

pub fn run() {
    use tracing_subscriber::prelude::*;
    // The console as before, and the log file (JSON lines, redacted,
    // bounded; docs/OBSERVABILITY.md), which starts writing once setup
    // knows the data folder.
    let log_file = voltget_app_api::logfile::LogSink::new();
    let _ = LOG_FILE.set(log_file.clone());
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_env("VOLTGET_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(voltget_app_api::logfile::layer(log_file))
        .init();
    #[cfg(all(feature = "qa-trust-roots", debug_assertions))]
    qa_trust_roots();

    // Development only: a QA instance on scratch data (`VOLTGET_DEV_DATA`)
    // runs beside an installed VoltGet instead of handing its launch to it.
    // The local-API pipe then stays the installed one's; it logs that and
    // carries on without it, unless `VOLTGET_DEV_PIPE_SUFFIX` gives this
    // instance one of its own. A development build serves no browser pipe
    // at all (ENG-081).
    let isolated = cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_DATA").is_some();
    let mut builder = tauri::Builder::default();
    if !isolated {
        // First, so a second launch never gets as far as starting a Core.
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // Windows starting VoltGet at sign-in after the user already
            // opened it, or the browser's host: the running instance stays as
            // it is. One process, one tray icon, one clipboard listener.
            if autostart::second_launch_shows(&argv) {
                tray::show_main(app);
            }
            // Links on the second launch's command line go to this instance.
            launch::route(app, &argv);
        }));
    }
    let app = builder
        // Torrents from launches wait here until the Torrent window takes
        // them; a second launch can arrive while setup is still running.
        .manage(launch::Intents::default())
        .manage(DialogProbes::default())
        .invoke_handler(bridge::handler())
        .setup(|app| {
            // Paths come from Tauri's platform-correct resolver rather than
            // being assembled by hand.
            let app_data = app.path().app_data_dir()?;
            // Development only: run against a scratch data directory, so a
            // QA session never touches the user's real downloads list.
            let app_data = match std::env::var_os("VOLTGET_DEV_DATA") {
                Some(dir) if cfg!(debug_assertions) => std::path::PathBuf::from(dir),
                _ => app_data,
            };
            let state_dir = app_data.join("state");
            if let Some(sink) = LOG_FILE.get() {
                sink.set_dir(app_data.join("logs"), 14);
            }
            // This user's Downloads known folder, asked of Windows now: never a
            // path built from a user name or compiled in (folders.rs).
            let download_dir = folders::default_download_dir(app.path().download_dir().ok(), app.path().home_dir().ok())
                .ok_or("Windows reported no Downloads or profile folder for this user")?;

            let mut config = CoreConfig::new(state_dir.clone(), download_dir);
            // The local API the command line talks to (docs/LOCAL-API.md):
            // this user's pipe only, token-checked, off in Options if unwanted.
            config.local_api = true;
            // Cloud Export's OAuth app registrations, from the build's own
            // configuration (VOLTGET_*_CLIENT_ID at build time). A build
            // without one offers that provider as unavailable and says why.
            config.cloud_apps = cloud_apps();
            // Media helpers (FFmpeg, yt-dlp, the JavaScript runtime yt-dlp
            // uses): installed with VoltGet in `media\` beside it (Video
            // Intelligence V1, docs/MEDIA-HELPERS.md), and in a development
            // build the verified development cache (`VOLTGET_DEV_HELPERS`)
            // after it. Either way a helper runs only if every one of its
            // files is an approved build. Without one, formats that need it
            // say so.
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
                    config.helpers = Some(Arc::new(voltget_helpers::Helpers::new(
                        Box::new(voltget_helpers::resolve::Chain(sources)),
                        state_dir.join("helper-check"),
                    )));
                }
            }

            // Development only: a simulated malware scanner, for QA of the
            // states Microsoft Defender will not produce on demand. A release
            // build does not contain it and always uses Defender.
            #[cfg(debug_assertions)]
            if let Some(scanner) = dev_scanner::DevScanner::from_env() {
                config.scanner = Some(scanner);
            }

            // Development only, like the data directory above: point the
            // debrid provider's API at a stand-in so the whole flow can be
            // exercised by hand without a paid account. A release build
            // ignores it and always uses the provider's own address.
            if cfg!(debug_assertions) {
                if let Some(base) = std::env::var_os("VOLTGET_DEV_DEBRID_API") {
                    config.debrid_api_base = Some(base.to_string_lossy().into_owned());
                }
            }

            // The application updater: this build's release source and
            // public key, and the version the About window shows.
            config.updater = Some(updater::config(&app.package_info().version.to_string()));

            // Starting the Core reads the job store and reconstructs whatever
            // the last run left behind. The frontend then asks for a snapshot;
            // it never rebuilds authoritative state from its own storage.
            let core = tauri::async_runtime::block_on(VoltGetCore::start(config))
                .map_err(|e| format!("could not start the VoltGet core: {e}"))?;
            let core = Arc::new(core);

            bridge::forward_events(app.handle().clone(), core.clone());

            // Browser integration is an addition, never a precondition: if it
            // cannot start (another VoltGet owns the pipe, say) the app still
            // runs, and the reason is logged.
            let browser_state = app_data.join("browser");
            browser::repair_on_start();
            match browser::start(app.handle(), core.clone(), browser_state) {
                Ok(service) => {
                    app.manage(browser::AppBrowser(service));
                }
                Err(e) => tracing::error!(error = %e, "browser integration could not start"),
            }

            let loaded_prefs = prefs::Prefs::load(&app_data);
            // A restore the Core applied at this start carries UI settings too.
            loaded_prefs.apply_restored(&app_data.join("state").join(voltget_app_api::portable::UI_RESTORED));
            app.manage(prefs::AppPrefs(loaded_prefs));
            // After the preferences: it reads which browsers the user removed.
            browser::provision_on_start(app.handle());
            app.manage(platform::Picked::default());
            // Torrents dropped on the main window, kept by info hash until the
            // Torrent window has read them (see `dropped`).
            let dropped_dir = app_data.join("dropped");
            dropped::tidy(&dropped_dir, std::time::SystemTime::now());
            app.manage(dropped::DroppedDir(dropped_dir));
            // Files dropped on the Cloud File Explorer, until it uploads them.
            app.manage(explorer::Drops::default());
            app.manage(lifecycle::AppLifecycle::default());
            app.manage(lifecycle::AppAdoptions::default());
            app.manage(windows::ProgressPool::default());
            windows::watch_spare(app.handle());
            app.manage(AppCore(core));
            app.manage(automation::AppAutomation {
                state: automation::Automation::default(),
                exec: Box::new(automation::power::WindowsExecutor),
            });
            automation::start_watch(app.handle());
            // After the Core: it recovers the last run's update and schedules
            // the automatic checks, none of which run during start-up.
            updater::start(app.handle(), &state_dir);
            tray::install(app.handle())?;
            // The title bar's and the taskbar's icons, each at this scaling's
            // own size; the tool windows get theirs as they are built.
            if let Some(main) = app.get_webview_window(windows::MAIN) {
                if let Some(icon) = brand::small_icon() {
                    let _ = main.set_icon(icon);
                }
                brand::apply(&main);
                // Still hidden: its title bar is in VoltGet's theme before
                // the first time it is shown.
                let _ = main.set_theme(theme::current(app.handle()));
                // Its own title bar (the page's), as the Progress window's:
                // Windows' rounded corners and resize borders, no system
                // edge line, and Snap Layouts on its maximize button.
                windows::own_frame(&main);
                caption::install(&main);
            }
            // After prefs, because it reads the stored setting to
            // decide whether to start watching at all.
            clipboard::install(app.handle());
            let state = window_state::WindowState::load(&app_data);
            // A sign-in launch starts in the tray unless the user asked for
            // the window; a manual launch is always shown. The tray and the
            // clipboard listener above are installed either way.
            // `args_os`, lossily: `args()` panics on an argument that is not
            // valid Unicode, and a registered file type now brings such
            // names here. A lossy path is not a file, and is refused.
            let argv: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
            let quiet = pref_bool_or(app.handle(), "startMinimized", true);
            restore_main_window(app, &state, autostart::start_mode(&argv, quiet) == autostart::Start::Shown);
            autostart::repair_at_launch();
            protocol::repair_at_launch();
            app.manage(state);
            // The whole command line, executable first, as a second launch's
            // arrives: Windows' `--magnet`/`--torrent-file` forms are exact.
            launch::route(app.handle(), &argv);
            launch::ready(app.handle());
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                windows::window_gone(window.app_handle(), window.label());
                if let Some(a) = window.try_state::<lifecycle::AppAdoptions>() {
                    a.0.lock().unwrap().window_gone(window.label());
                }
                release_closed_window_probes(window);
                // Options closed mid sign-in: the Core stops waiting for a
                // code nobody can enter now (GUI-106).
                if windows::ends_cloud_sign_ins(window.label()) {
                    if let Some(state) = window.try_state::<AppCore>() {
                        let core = state.0.clone();
                        tauri::async_runtime::spawn(async move {
                            let ended = core.cancel_all_cloud_sign_ins().await;
                            if ended > 0 {
                                tracing::info!(ended, "Options closed: its cloud sign-ins ended");
                            }
                        });
                    }
                }
            }
            // A torrent that arrived while the Torrent window was closing
            // is not lost with it: the window comes back for what waits.
            if window.label() == windows::TORRENT && matches!(event, tauri::WindowEvent::Destroyed) {
                let app = window.app_handle().clone();
                tauri::async_runtime::spawn(async move { launch::torrent_window_closed(&app).await });
            }
            // Only the main window's life is the app's life. A tool window
            // closing is just a view going away.
            if window.label() != windows::MAIN {
                return;
            }
            match event {
                tauri::WindowEvent::Resized(_)
                    if window.is_minimized().unwrap_or(false) && pref_bool(window.app_handle(), "minimizeToTray") =>
                {
                    tray::hide_main(window.app_handle());
                }
                tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                    let maximized = window.is_maximized().unwrap_or(false);
                    let minimized = window.is_minimized().unwrap_or(false);
                    if let (false, Some(state)) = (minimized, window.try_state::<window_state::WindowState>()) {
                        state.set_maximized(maximized);
                    }
                    let normal = !maximized && !minimized;
                    if let (true, Some(state), Ok(pos), Ok(size)) = (
                        normal,
                        window.try_state::<window_state::WindowState>(),
                        window.outer_position(),
                        window.inner_size(),
                    ) {
                        let b = window_state::Bounds { x: pos.x, y: pos.y, width: size.width, height: size.height, maximized: false };
                        if let Ok(outer) = window.outer_size() {
                            state.track_frame((outer.width, outer.height), (size.width, size.height));
                        }
                        let monitors: Vec<window_state::Area> = window
                            .current_monitor()
                            .ok()
                            .flatten()
                            .map(|m| {
                                let a = m.work_area();
                                vec![(a.position.x, a.position.y, a.size.width, a.size.height)]
                            })
                            .unwrap_or_default();
                        if !window_state::looks_maximized(&b, &monitors) {
                            state.track_at(b, window.scale_factor().unwrap_or(0.0));
                        }
                    }
                }
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if let Some(state) = window.try_state::<window_state::WindowState>() {
                        state.save(window.is_maximized().unwrap_or(false));
                    }
                    let exiting = window.try_state::<tray::TrayState>().map(|t| t.exiting()).unwrap_or(true);
                    if !exiting {
                        api.prevent_close();
                        if pref_str(window.app_handle(), "closeAction").as_deref() == Some("exit") {
                            // The frontend asks first when downloads are
                            // running, then exits through `app_exit`.
                            let _ = window.emit_to(windows::MAIN, tray::EV_TRAY, "exit");
                        } else {
                            tray::hide_main(window.app_handle());
                            // The window has gone somewhere the user cannot
                            // see; the frontend decides whether this is the
                            // first time and says so in their language.
                            let _ = window.emit_to(windows::MAIN, notice::EV_HIDDEN_TO_TRAY, ());
                        }
                        return;
                    }
                    // Owned windows go with their owner; this makes sure of it
                    // for any that were not owned.
                    for (label, w) in window.app_handle().webview_windows() {
                        if label != windows::MAIN {
                            let _ = w.destroy();
                        }
                    }
                }
                _ => {}
            }
            if let tauri::WindowEvent::Destroyed = event {
                // Shutdown pauses running downloads and flushes the job store,
                // so progress survives the window closing.
                if let Some(state) = window.try_state::<AppCore>() {
                    let core = state.0.clone();
                    tauri::async_runtime::block_on(async move {
                        if let Err(e) = core.shutdown().await {
                            tracing::error!(error = %e, "core shutdown failed");
                        }
                    });
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building the VoltGet shell");
    app.run(|handle, event| {
        // Windows ending the session, or any exit not already routed through
        // `app_exit`: stop the Core so progress is saved. Never a prompt here;
        // nothing may hold up a Windows shutdown.
        if let tauri::RunEvent::Exit = event {
            if let Some(state) = handle.try_state::<window_state::WindowState>() {
                state.save_last();
            }
            // Before the Core, because it is instant: unregister the
            // clipboard listener and join its thread rather than leave the
            // process to take it down.
            clipboard::shutdown(handle);
            // A toast left in the notification centre could not reach an
            // exited VoltGet: take them away (see toast.rs).
            toast::clear();
            tauri::async_runtime::block_on(shutdown_core(handle));
        }
    });
}

/// The OAuth registrations this build was made with. Desktop apps' client
/// ids (and Google's installed-app secret) are not confidential (RFC 8252):
/// they say which app is asking, the user's sign-in says who.
///
/// Box and pCloud need a client secret for their code exchange; it is never
/// built in. A build names a token service (`https://…`) run by whoever
/// ships it, which holds the secret; without one those providers say they
/// are not available in this build. MediaFire needs an app registered with
/// MediaFire without the "secret key" requirement: only its id is built in.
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
            .map(voltget_cloud_app),
    }
}

/// MediaFire's app, by id only: no API key is built in.
fn voltget_cloud_app(id: &str) -> voltget_app_api::cloud::MediaFireApp {
    voltget_app_api::cloud::MediaFireApp { application_id: id.to_string(), api_key: None }
}
