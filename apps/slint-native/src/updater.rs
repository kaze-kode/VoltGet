// SPDX-License-Identifier: AGPL-3.0-only
//! The application updater, in the shell: where releases come from, when to
//! check, telling the user, and installing (docs/UPDATER.md).
//!
//! The logic (sources, signatures, staging, the state machine, the four
//! choices) is `voltget-update`'s, hosted by the Core. The shell decides:
//!
//! * **Configuration.** The release source, its fallback and the public key
//!   are build inputs (`updater.json`, or `VOLTGET_UPDATER_*` at build time);
//!   a build without a key says updates are not set up.
//! * **Installing.** Windows: VoltGet stops exactly as it does on Exit,
//!   downloads paused with their progress saved, then starts the verified
//!   installer and ends; the installer starts the new version. Linux: the
//!   files are replaced while VoltGet runs (`launch::linux`), and only when
//!   that has worked does it stop and become the new version. Whatever was
//!   transferring carries on after either (`resume-after-update.json`).
//! * **When.** Never while something runs, unless the user says now. The
//!   automatic choice also waits until VoltGet's window has not been in
//!   front for a while.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use voltget_app_api::update::service::UpdateNotice;
use voltget_app_api::update::{StagedPackage, Target, UpdateMode, UpdateService, UpdateState, UpdateStatus};
use voltget_app_api::UpdaterConfig;

use crate::app;
use crate::i18n::I18n;

/// Start-up is left alone this long before the first check.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);
/// A recovered staged package is verified this long after start-up.
const RESTORE_AFTER: Duration = Duration::from_secs(5);
/// When an automatic check was due but the updater was busy.
const BUSY_RETRY: Duration = Duration::from_secs(60 * 60);
/// What the next start carries on with, written just before installing.
const RESUME_FILE: &str = "resume-after-update.json";
/// One older than this is from some other occasion and is not acted on.
const RESUME_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// How often "when nothing runs" looks.
const LOOK: Duration = Duration::from_secs(5);
/// The automatic choice: how long nobody has had VoltGet in front.
const UNWATCHED_FOR: Duration = Duration::from_secs(5 * 60);

/// What this copy is updated with. `None`: something else updates it (a
/// distribution's own package, a folder the user cannot write).
#[cfg(windows)]
fn target() -> Option<Target> {
    Some(Target::WINDOWS_X64)
}

#[cfg(target_os = "linux")]
fn target() -> Option<Target> {
    use voltget_app_api::update::launch::linux::Installed;
    match placed() {
        Installed::Package => Some(Target::LINUX_X64_DEB),
        Installed::Folder(_) => Some(Target::LINUX_X64_TAR),
        Installed::Other => None,
    }
}

/// This copy, looked at once: its own path reads differently once an update
/// has replaced the file.
#[cfg(target_os = "linux")]
fn placed() -> &'static voltget_app_api::update::launch::linux::Installed {
    static KIND: std::sync::OnceLock<voltget_app_api::update::launch::linux::Installed> = std::sync::OnceLock::new();
    KIND.get_or_init(|| voltget_app_api::update::launch::linux::installed(own_path()))
}

fn own_path() -> &'static Path {
    static EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    EXE.get_or_init(|| std::env::current_exe().unwrap_or_default())
}

/// Whether this copy updates itself at all. Where it does not, every surface
/// that offers it is hidden.
pub fn offered() -> bool {
    target().is_some()
}

/// Whether an update can be installed with nobody there: not where the
/// system asks for a password or an administrator first.
fn unattended() -> bool {
    if cfg!(windows) {
        !["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"].iter().filter_map(std::env::var_os).any(|p| !p.is_empty() && own_path().starts_with(&p))
    } else {
        target() != Some(Target::LINUX_X64_DEB)
    }
}

pub fn config(current_version: &str) -> UpdaterConfig {
    // No source and no key: no request is ever made.
    let Some(target) = target() else { return UpdaterConfig::new(current_version) };
    let mut cfg = UpdaterConfig::built(current_version, target);
    cfg.unattended_install = unattended();
    #[cfg(debug_assertions)]
    dev_seam(&mut cfg);
    cfg
}

/// Development only: a local QA update server (`qa_update_server`), with its
/// TEST key, and a pretend current version. Plain HTTP is accepted from here
/// and nowhere else. A release build does not contain this function.
#[cfg(debug_assertions)]
fn dev_seam(cfg: &mut UpdaterConfig) {
    use voltget_app_api::update::{ManifestSource, UpdateSource};
    let at = |k: &str| std::env::var(k).ok().and_then(|url| ManifestSource::insecure_for_testing(&url).ok()).map(|s| Arc::new(s) as Arc<dyn UpdateSource>);
    if let Some(s) = at("VOLTGET_DEV_UPDATE_MANIFEST") {
        cfg.source = Some(s);
        cfg.mirror = at("VOLTGET_DEV_UPDATE_MIRROR");
    }
    if let Ok(key) = std::env::var("VOLTGET_DEV_UPDATE_PUBKEY") {
        cfg.public_key = Some(key);
    }
    if let Ok(v) = std::env::var("VOLTGET_DEV_UPDATE_VERSION") {
        cfg.current_version = v;
    }
}

fn first_check_after() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(s) = std::env::var("VOLTGET_DEV_UPDATE_FIRST_CHECK").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_secs(s);
    }
    FIRST_CHECK_AFTER
}

// ── across the update ──

/// What the start after an update carries on with.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct CarryOn {
    /// Downloads that were transferring.
    ids: Vec<u64>,
    /// VoltGet was in the notification area, and goes back there.
    hidden: bool,
}

/// Atomic: a crash while writing leaves the old one or none, never half.
fn write_carry_on(path: &Path, c: &CarryOn) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(c).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

/// Read once and removed, whatever it holds.
fn take_carry_on(path: &Path, max_age: Duration) -> CarryOn {
    let meta = std::fs::metadata(path).ok();
    let fresh = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age <= max_age);
    let c = (fresh && meta.is_some_and(|m| m.len() <= 64 * 1024)).then(|| std::fs::read(path).ok()).flatten();
    let _ = std::fs::remove_file(path);
    c.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn carry_on_file() -> PathBuf {
    app::shared().data_dir.join("state").join(RESUME_FILE)
}

/// Before the first window: downloads an update paused on its way out carry
/// on, whatever became of the update itself. Whether this start stays in the
/// notification area, as VoltGet was.
pub fn after_update() -> bool {
    let c = take_carry_on(&carry_on_file(), RESUME_MAX_AGE);
    if !c.ids.is_empty() {
        let core = app::core();
        app::shared().rt.spawn(async move {
            for id in c.ids {
                if let Err(e) = core.resume(voltget_app_api::DownloadId(id)).await {
                    tracing::info!(id, error = %e, "a download paused for the update was not resumed");
                }
            }
        });
    }
    c.hidden
}

thread_local! {
    static WATCH: slint::Timer = slint::Timer::default();
    /// The last moment VoltGet was in front.
    static SEEN: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    /// "Update Now" or "when transfers finish" was pressed: install without
    /// waiting for the window to be left alone.
    static ASKED: Cell<bool> = const { Cell::new(false) };
    /// "Update Now": the download on its way is to be installed.
    static THEN_INSTALL: Cell<bool> = const { Cell::new(false) };
    /// The update dialog shows, and follows the state.
    static SHOWS: Cell<bool> = const { Cell::new(false) };
    static ALL_NOTES: Cell<bool> = const { Cell::new(false) };
    static INSTALLING: Cell<bool> = const { Cell::new(false) };
    static SAID_UPDATED: Cell<bool> = const { Cell::new(false) };
    static LAST: RefCell<Option<UpdateStatus>> = const { RefCell::new(None) };
}

/// Follow the updater, recover the last run, and make the automatic checks.
pub fn start() {
    #[cfg(target_os = "linux")]
    if let voltget_app_api::update::launch::linux::Installed::Folder(dir) = placed() {
        // What an update that was stopped halfway left.
        let _ = voltget_app_api::update::launch::linux::clear(&dir.join(".voltget-update"));
    }
    let Some(svc) = app::core().updater() else { return };
    let mut rx = svc.subscribe();
    app::shared().rt.spawn(async move {
        loop {
            let status = rx.borrow_and_update().clone();
            let _ = slint::invoke_from_event_loop(move || on_status(status));
            if rx.changed().await.is_err() {
                return;
            }
        }
    });
    let reader = svc.clone();
    app::shared().rt.spawn(async move {
        tokio::time::sleep(first_check_after()).await;
        site_reader(reader).await;
    });
    app::shared().rt.spawn(async move {
        tokio::time::sleep(RESTORE_AFTER).await;
        svc.restore().await;
        svc.run_schedule(first_check_after().saturating_sub(RESTORE_AFTER), BUSY_RETRY).await;
    });
}

/// How often the site reader is looked at while VoltGet runs.
const SITE_READER_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// The site reader (yt-dlp) follows the same choice as VoltGet itself. It is
/// a file VoltGet alone runs, kept beside the last one: installing it
/// interrupts nothing, and waits for nothing.
async fn site_reader(svc: Arc<UpdateService>) {
    let core = app::core();
    if !core.site_reader().await.can_update {
        return;
    }
    let mut told = None;
    loop {
        match svc.status().mode {
            UpdateMode::Manual => {}
            UpdateMode::Automatic => match core.update_site_reader().await {
                Ok(done) => tracing::info!(?done, "site reader"),
                Err(e) => tracing::info!(error = %e, "the site reader was not updated"),
            },
            UpdateMode::Download | UpdateMode::Notify => match core.check_site_reader().await {
                Ok(Some(v)) if told.as_ref() != Some(&v) => {
                    told = Some(v.clone());
                    let _ = slint::invoke_from_event_loop(move || announce_site_reader(&v));
                }
                Ok(_) => {}
                Err(e) => tracing::info!(error = %e, "the site reader was not looked at"),
            },
        }
        let next = tokio::time::Instant::now() + SITE_READER_EVERY;
        let before = svc.status().mode;
        // A new choice is acted on without waiting for tomorrow.
        while tokio::time::Instant::now() < next && svc.status().mode == before {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }
}

fn announce_site_reader(version: &str) {
    let t = app::lang();
    let body = format!("{}: {}", t.s("media.siteReader.title"), t.ltr(version));
    crate::notify::post(
        "site-reader".into(),
        crate::notify::Category::Update,
        crate::notice::NoticeKind::Info,
        t.s("notify.update.available.title"),
        body.clone(),
        String::new(),
        vec![("open".into(), t.s("update.view"))],
        Some(body),
        Box::new(|a| {
            if a == "open" {
                crate::options::open(Some("media"));
            }
        }),
    );
}

fn on_status(s: UpdateStatus) {
    crate::options::on_update(&s);
    crate::about::on_update(&s);
    if s.just_updated && !SAID_UPDATED.with(|x| x.replace(true)) {
        let t = app::lang();
        crate::windows::in_app_toast(t.t("update.justUpdated", &[("version", shown_version(&t, &s.current_version).into())]), String::new(), crate::notice::NoticeKind::Success, None, |_| {});
    }
    match s.state {
        // "Update Now" goes through to the end: straight on when nothing
        // runs, else the question what to do with what does.
        UpdateState::Ready if THEN_INSTALL.with(|x| x.replace(false)) => {
            let core = app::core();
            app::spawn(async move { core.active_work().await.is_idle() }, |idle| if idle { install() } else { open() });
        }
        UpdateState::Failed | UpdateState::Available | UpdateState::UpToDate => {
            THEN_INSTALL.with(|x| x.set(false));
            ASKED.with(|x| x.set(false));
        }
        _ => {}
    }
    WATCH.with(|w| match s.waiting_for_idle {
        true if !w.running() => w.start(slint::TimerMode::Repeated, LOOK, look),
        true => {}
        false => w.stop(),
    });
    let shown = SHOWS.with(Cell::get);
    if let Some(n) = s.notice {
        if !(shown && crate::windows::main_showing()) {
            announce(n, &s);
        }
    }
    LAST.with(|l| *l.borrow_mut() = Some(s));
    if shown {
        show();
    }
}

/// The user looks at VoltGet: its window is in front, or one asks something.
fn in_use() -> bool {
    crate::windows::main_showing() || crate::add::any_open() || crate::options::is_open() || crate::progress::any_open()
}

/// "When nothing runs": is it now?
fn look() {
    let now = std::time::Instant::now();
    let seen = SEEN.with(|s| {
        if in_use() || s.get().is_none() {
            s.set(Some(now));
        }
        s.get().unwrap_or(now)
    });
    if !ASKED.with(Cell::get) && now - seen < UNWATCHED_FOR {
        return;
    }
    let core = app::core();
    app::spawn(async move { core.active_work().await.is_idle() }, |idle| {
        let still = app::core().updater().is_some_and(|u| u.status().waiting_for_idle);
        // A queue may start its next download a moment after one ends.
        thread_local!(static IDLE: Cell<bool> = const { Cell::new(false) });
        if IDLE.with(|i| i.replace(idle)) && idle && still {
            install();
        }
    });
}

fn announce(n: UpdateNotice, s: &UpdateStatus) {
    use crate::notice::NoticeKind;
    let t = app::lang();
    let version = s.release.as_ref().map(|r| shown_version(&t, &r.version)).unwrap_or_default();
    let (kind, title, body, action) = match n {
        UpdateNotice::Available => (NoticeKind::Info, "notify.update.available.title", t.t("update.available", &[("version", version.into())]), ("open", t.s("update.view"))),
        UpdateNotice::Ready => (NoticeKind::Success, "notify.update.ready.title", t.t("update.ready", &[("version", version.into())]), ("open", t.s("update.install"))),
        UpdateNotice::Failed => (NoticeKind::Warn, "notify.update.failed.title", fault_text(&t, s), ("open", t.s("update.view"))),
    };
    let title = t.s(title);
    crate::notify::post(
        "update".into(),
        crate::notify::Category::Update,
        kind,
        title,
        body.clone(),
        String::new(),
        vec![(action.0.into(), action.1)],
        Some(body),
        Box::new(|a| {
            if a == "open" {
                crate::windows::show_main();
                open();
            }
        }),
    );
}

// ── the dialog (UpdateDialog.tsx) ──

/// "1.0.0" reads "1.0", left to right in any language.
fn shown_version(t: &I18n, v: &str) -> String {
    t.ltr(v.strip_suffix(".0").filter(|x| x.matches('.').count() >= 1).unwrap_or(v))
}

fn fault_text(t: &I18n, s: &UpdateStatus) -> String {
    let code = s.fault.and_then(|f| serde_json::to_value(f).ok()).and_then(|v| v.as_str().map(str::to_string));
    t.s(code.as_deref().map(crate::tools::fault_key).unwrap_or("update.fault.generic"))
}

/// `2026-10-01T12:00:00Z` in Unix milliseconds.
fn unix_ms(iso: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| iso.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm) = (n(11..13).unwrap_or(0), n(14..16).unwrap_or(0));
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || iso.as_bytes()[4] != b'-' {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some((days * 86_400 + hh * 3600 + mm * 60) * 1000)
}

/// Lines of release notes shown before "View release notes".
const SUMMARY_LINES: usize = 6;

/// What a press of one of the dialog's buttons does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Close,
    Later,
    Check,
    Download,
    Cancel,
    InstallNow,
    InstallWhenIdle,
}

/// The dialog for a state: the view, and what its two buttons beside Close do.
pub fn view(t: &I18n, s: &UpdateStatus, busy: bool, all_notes: bool) -> (crate::InfoView, Press, Press, Press) {
    let r = s.release.as_ref();
    let version = r.map(|r| shown_version(t, &r.version)).unwrap_or_default();
    let mut v = crate::InfoView { shown: true, wide: true, progress: -1.0, title: t.s("update.title").into(), close: t.s("common.close").into(), ..Default::default() };
    let mut does = (Press::Close, Press::Close, Press::Close);
    match s.state {
        UpdateState::Idle | UpdateState::Checking => v.body = t.s("update.checking").into(),
        UpdateState::UpToDate => {
            v.body = t.s("update.upToDate").into();
            v.close_primary = true;
        }
        UpdateState::Available => {
            v.title = t.t("update.available", &[("version", version.clone().into())]).into();
            let mut facts = vec![(t.s("options.updates.current"), shown_version(t, &s.current_version)), (t.s("update.new"), version)];
            if let Some(n) = r.and_then(|r| r.size) {
                facts.push((t.s("update.size"), t.ltr(&t.bytes(n))));
            }
            if let Some(ms) = r.and_then(|r| r.published.as_deref()).and_then(unix_ms) {
                facts.push((t.s("update.published"), crate::dates::date_only(ms, t.locale)));
            }
            v.facts = crate::tools::kv(facts);
            let notes = r.map(|r| r.notes.trim()).unwrap_or_default();
            if !notes.is_empty() {
                let lines: Vec<&str> = notes.lines().collect();
                let more = lines.len() > SUMMARY_LINES;
                v.notes_title = t.s("update.notes").into();
                v.notes = if more && !all_notes { format!("{}…", lines[..SUMMARY_LINES].join("\n")) } else { notes.to_string() }.into();
                if more {
                    v.link = t.s(if all_notes { "update.hideNotes" } else { "update.viewNotes" }).into();
                }
            }
            v.close = t.s("update.remind").into();
            v.action = t.s("update.now").into();
            does = (Press::Later, Press::Close, Press::Download);
        }
        UpdateState::Downloading => {
            v.title = t.t("update.available", &[("version", version.into())]).into();
            v.body = t.s("update.downloading").into();
            let got = t.bytes(s.received);
            v.progress = s.total.filter(|n| *n > 0).map(|n| (s.received as f32 / n as f32).min(1.0)).unwrap_or(0.0);
            v.progress_text = t.ltr(&s.total.map(|n| t.t("update.progress", &[("received", got.clone().into()), ("total", t.bytes(n).into())])).unwrap_or(got)).into();
            v.close = t.s("update.hide").into();
            v.close_primary = true;
            v.extra = t.s("update.cancelDownload").into();
            does.1 = Press::Cancel;
        }
        UpdateState::Verifying => {
            v.body = t.s("update.verifying").into();
            v.close = t.s("update.hide").into();
        }
        UpdateState::Ready => {
            v.title = t.t("update.ready", &[("version", version.into())]).into();
            v.close = t.s("update.remind").into();
            v.action = t.s("update.installNow").into();
            does = (Press::Later, Press::InstallWhenIdle, Press::InstallNow);
            let mut lines = Vec::new();
            if s.fault.is_some() {
                lines.push(fault_text(t, s));
            }
            lines.push(t.s(if s.waiting_for_idle { "update.waiting" } else { "update.readyBody" }));
            if !s.waiting_for_idle && !unattended() {
                lines.push(t.s("update.asksSystem"));
            }
            if busy && !s.waiting_for_idle {
                lines.push(t.s("update.busy"));
                v.extra = t.s("update.installWhenIdle").into();
            }
            v.body = lines.join("\n\n").into();
        }
        UpdateState::Installing => {
            v.body = t.s("update.installing").into();
            v.close = "".into();
        }
        UpdateState::Failed => {
            v.title = t.s(if s.security { "update.rejected.title" } else if r.is_some() { "update.failedDownload" } else { "update.unableToCheck" }).into();
            v.body = fault_text(t, s).into();
            v.body_error = s.security;
            // A rejected package is never offered again: only a new check.
            // Without an update source there is nothing to press.
            if s.configured {
                let again = !s.security && r.is_some();
                v.action = t.s(if again { "update.tryAgain" } else { "update.checkAgain" }).into();
                does.2 = if again { Press::Download } else { Press::Check };
            } else {
                v.close_primary = true;
            }
        }
    }
    (v, does.0, does.1, does.2)
}

/// Help › Check for Updates, and Options': the updater's own check, its
/// answer in the update dialog.
pub fn check() {
    let Some(svc) = app::core().updater() else { return };
    let s = svc.status();
    open();
    // What is known or under way is shown, not asked for again.
    if !matches!(s.state, UpdateState::Downloading | UpdateState::Verifying | UpdateState::Ready | UpdateState::Installing) {
        app::shared().rt.spawn(async move { svc.check(true).await });
    }
}

/// The dialog, as things stand.
pub fn open() {
    SHOWS.with(|x| x.set(true));
    ALL_NOTES.with(|x| x.set(false));
    if let Some(s) = app::core().updater().map(|u| u.status()) {
        LAST.with(|l| *l.borrow_mut() = Some(s));
    }
    show();
}

fn show() {
    let Some(s) = LAST.with(|l| l.borrow().clone()) else { return };
    if s.state != UpdateState::Ready {
        return show_with(&s, false);
    }
    // What an installation would interrupt.
    let core = app::core();
    app::spawn(async move { !core.active_work().await.is_idle() }, move |busy| {
        let same = LAST.with(|l| l.borrow().as_ref().is_some_and(|l| l.seq == s.seq));
        if same && SHOWS.with(Cell::get) {
            show_with(&s, busy);
        }
    });
}

fn show_with(s: &UpdateStatus, busy: bool) {
    let (v, close, extra, action) = view(&app::lang(), s, busy, ALL_NOTES.with(Cell::get));
    crate::tools::show(
        v,
        Some(Box::new(move |a| match a {
            "link" => {
                ALL_NOTES.with(|x| x.set(!x.get()));
                show();
            }
            "extra" => press(extra),
            "action" => press(action),
            _ => {
                SHOWS.with(|x| x.set(false));
                press(close);
            }
        })),
    );
}

fn press(p: Press) {
    let Some(svc) = app::core().updater() else { return };
    // The service starts work of its own: on the runtime.
    let on = |f: fn(&Arc<UpdateService>)| {
        app::shared().rt.spawn(async move { f(&svc) });
    };
    match p {
        Press::Close => {}
        Press::Later => {
            THEN_INSTALL.with(|x| x.set(false));
            on(|s| {
                s.later();
            });
        }
        Press::Check => check(),
        Press::Download => {
            SHOWS.with(|x| x.set(true));
            THEN_INSTALL.with(|x| x.set(true));
            on(|s| {
                s.download();
            });
        }
        Press::Cancel => {
            THEN_INSTALL.with(|x| x.set(false));
            on(|s| {
                s.cancel_download();
            });
        }
        Press::InstallNow => install(),
        Press::InstallWhenIdle => {
            ASKED.with(|x| x.set(true));
            on(|s| {
                s.set_waiting_for_idle(true);
            });
        }
    }
}

/// Options: the user's choice.
pub fn set_mode(mode: UpdateMode) {
    if let Some(svc) = app::core().updater() {
        // It may start a download: on the runtime.
        app::shared().rt.spawn(async move { svc.set_mode(mode) });
    }
}

// ── installing ──

/// What the end of `main` still has to do (`finish`).
enum Last {
    /// Windows: start the installer, held open since it was verified.
    #[cfg(windows)]
    Installer(Arc<UpdateService>, StagedPackage),
    /// Linux: the files are in place; become the new version.
    #[cfg(target_os = "linux")]
    Restart,
}
static LAST_THING: Mutex<Option<Last>> = Mutex::new(None);

/// Verify once more, then install.
fn install() {
    if INSTALLING.with(|x| x.replace(true)) {
        return;
    }
    let Some(svc) = app::core().updater() else { return };
    let core = app::core();
    let hidden = !crate::windows::main_visible();
    app::spawn(
        async move {
            let verifier = svc.clone();
            let package = tokio::task::spawn_blocking(move || verifier.prepare_install()).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            tracing::info!(version = %package.version, "installing the update");
            let last = put_in_place(svc, package).await?;
            let ids = core.list_downloads().await.into_iter().filter(|d| d.state.is_active()).map(|d| d.id.0).collect();
            if let Err(e) = write_carry_on(&carry_on_file(), &CarryOn { ids, hidden }) {
                tracing::warn!(error = %e, "could not note what to carry on with after the update");
            }
            Ok::<_, String>(last)
        },
        |r| {
            INSTALLING.with(|x| x.set(false));
            match r {
                Ok(last) => {
                    *LAST_THING.lock().unwrap() = Some(last);
                    crate::windows::leave_for_update();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the update could not be installed");
                    if !crate::windows::main_showing() {
                        return;
                    }
                    open();
                }
            }
        },
    );
}

/// Windows: nothing yet; the installer runs once VoltGet has ended.
#[cfg(windows)]
async fn put_in_place(svc: Arc<UpdateService>, package: StagedPackage) -> Result<Last, String> {
    Ok(Last::Installer(svc, package))
}

/// Linux: replace the files now, with VoltGet running on the old ones. The
/// password window may take a while, or be dismissed: nothing has stopped.
#[cfg(target_os = "linux")]
async fn put_in_place(svc: Arc<UpdateService>, mut package: StagedPackage) -> Result<Last, String> {
    use voltget_app_api::update::launch::linux::{install_package, replace_folder, Installed};
    let done = tokio::task::spawn_blocking(move || match placed() {
        Installed::Package => install_package(&package),
        Installed::Folder(dir) => replace_folder(&mut package, dir),
        Installed::Other => Err(std::io::Error::other("this copy is updated by something else")),
    })
    .await
    .map_err(|e| e.to_string())?;
    done.map(|()| Last::Restart).map_err(|e| {
        svc.install_failed(&e.to_string());
        e.to_string()
    })
}

/// The very end of `main`: everything is saved and closed.
pub fn finish() {
    let Some(last) = LAST_THING.lock().unwrap().take() else { return };
    match last {
        #[cfg(windows)]
        Last::Installer(svc, package) => {
            if let Err(e) = voltget_app_api::update::launch::start_installer(&package) {
                // Come back, with the update still Ready.
                tracing::error!(error = %e, "the installer could not be started");
                svc.install_failed(&e.to_string());
                let _ = std::process::Command::new(own_path()).spawn();
            }
        }
        #[cfg(target_os = "linux")]
        Last::Restart => {
            use std::os::unix::process::CommandExt;
            let e = std::process::Command::new(own_path()).exec();
            tracing::error!(error = %e, "the new version could not be started");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_app_api::update::service::ReleaseInfo;
    use voltget_app_api::update::FaultCode;

    #[test]
    fn the_sources_are_ours_and_no_private_key_is_in_the_file() {
        use voltget_app_api::update::{DistributionSite, GitHubReleases};
        let text = include_str!("../../desktop/src-tauri/updater.json");
        let b: serde_json::Value = serde_json::from_str(text).unwrap();
        assert!(GitHubReleases::parse(b["github"].as_str().unwrap()).is_ok() && DistributionSite::new(b["site"].as_str().unwrap()).is_ok());
        let text = text.to_ascii_lowercase();
        assert!(!text.contains("secret key") && !text.contains("private key:"), "a private key in updater.json");
        // Without a key nothing is asked of anyone.
        let cfg = UpdaterConfig::built("1.0.0", Target::WINDOWS_X64);
        assert_eq!((cfg.source.is_some(), cfg.mirror.is_some()), (cfg.public_key.is_some(), cfg.public_key.is_some()));
    }

    #[test]
    fn what_to_carry_on_with_is_read_once_and_only_while_fresh() {
        let dir = std::env::temp_dir().join(format!("voltget-carry-on-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RESUME_FILE);
        assert_eq!(take_carry_on(&path, RESUME_MAX_AGE), CarryOn::default());
        let c = || CarryOn { ids: vec![3, 7], hidden: true };
        write_carry_on(&path, &c()).unwrap();
        assert_eq!(take_carry_on(&path, RESUME_MAX_AGE), c());
        assert!(!path.exists(), "taken, not left for another start");
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(take_carry_on(&path, RESUME_MAX_AGE), CarryOn::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_release_date_is_read() {
        assert_eq!(unix_ms("1970-01-02T00:01:00Z"), Some(86_460_000));
        assert_eq!(unix_ms("2026-12-28T00:00:00Z"), Some(1_798_416_000_000));
        assert_eq!(unix_ms("soon"), None);
    }

    fn status(state: UpdateState) -> UpdateStatus {
        UpdateStatus {
            state,
            configured: true,
            current_version: "1.0.0".into(),
            release: Some(ReleaseInfo { version: "1.1.0".into(), published: Some("2026-12-28T00:00:00Z".into()), notes: (1..=9).map(|n| format!("- {n}\n")).collect(), size: Some(5 << 20) }),
            received: 1 << 20,
            total: Some(4 << 20),
            fault: None,
            security: false,
            last_checked_unix: None,
            auto_check: true,
            mode: UpdateMode::Notify,
            dismissed: false,
            waiting_for_idle: false,
            just_updated: false,
            manual: true,
            notice: None,
            seq: 1,
        }
    }

    #[test]
    fn each_state_says_what_it_is_and_offers_only_what_it_can_do() {
        use slint::Model;
        let t = I18n::new("en");
        let (v, close, _, action) = view(&t, &status(UpdateState::Available), false, false);
        assert_eq!((v.action.as_str(), v.close.as_str(), close, action), ("Update Now", "Remind Me Later", Press::Later, Press::Download));
        let facts: Vec<String> = v.facts.iter().map(|r| r.value.to_string()).collect();
        assert!(facts.len() == 4 && facts[1].contains("1.1") && facts[2].contains("5.00 MB"), "{facts:?}");
        assert!(v.notes.ends_with("- 6…") && !v.link.is_empty());
        assert!(view(&t, &status(UpdateState::Available), false, true).0.notes.ends_with("- 9"));
        let (v, _, extra, _) = view(&t, &status(UpdateState::Downloading), false, false);
        assert!((v.progress - 0.25).abs() < 0.001 && extra == Press::Cancel && v.action.is_empty());
        // Busy: the choice to wait; not busy: no such button.
        assert!(!view(&t, &status(UpdateState::Ready), true, false).0.extra.is_empty());
        assert!(view(&t, &status(UpdateState::Ready), false, false).0.extra.is_empty());
        // Rejected: no way around it, only a new check.
        let mut s = status(UpdateState::Failed);
        (s.fault, s.security) = (Some(FaultCode::SignatureInvalid), true);
        let (v, _, _, action) = view(&t, &s, false, false);
        assert!(v.body_error && action == Press::Check);
        (s.fault, s.security) = (Some(FaultCode::Offline), false);
        assert_eq!(view(&t, &s, false, false).3, Press::Download);
        s.configured = false;
        assert!(view(&t, &s, false, false).0.action.is_empty());
    }
}
