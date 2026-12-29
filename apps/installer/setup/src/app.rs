// SPDX-License-Identifier: AGPL-3.0-only
//! The window (Slint, `ui/setup.slint`) and what each of its controls does.
//!
//! It replaces the Tauri page (`ui/app.js` + commands) one for one, over the
//! same install driver (`flow.rs`): every choice the window makes is checked
//! again here (and, for All users, again inside the elevated helper); the
//! window can choose a scope, a folder, the three options and one of the
//! installer's languages, and ask to install, stop, launch or close. It never
//! names a payload, a registry key or a file to copy.
//!
//! Progress, stage ticks and the outcome arrive from the install thread
//! through `slint::invoke_from_event_loop`; nothing on the UI thread waits
//! for the engine, and no timer drives progress.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use voltget_installer::existing::{self, Decision, Installed};
use voltget_installer::lang::{self, Language};
use voltget_installer::payload::Payload;
use voltget_installer::plan;
use voltget_installer::scope::{self, Scope};
use voltget_installer::sys::{self as esys, shell, System};
use voltget_installer::{names, Hive, RegValue, Stage};

use crate::cli::Args;
use crate::flow::{self, Choice, Control, Failure, Notice, Outcome, Sink};
use crate::i18n;
use crate::text::{ltr, Words};

slint::include_modules!();

const LANGUAGES_JSON: &str = include_str!("../ui/locales/languages.json");

/// The language screen's names, each in its own script (`languages.json`).
fn language_names() -> Vec<(String, String)> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(LANGUAGES_JSON).unwrap_or_default();
    lang::LANGUAGES
        .iter()
        .map(|l| {
            let name = rows.iter().find(|r| r["tag"] == l.tag).and_then(|r| r["name"].as_str()).unwrap_or(l.tag).to_string();
            (l.tag.to_string(), name)
        })
        .collect()
}

/// The font each language is shown in (app.css `:lang()` stacks): Inter,
/// bundled, for Latin, Cyrillic and Vietnamese; Windows' own UI font for
/// Arabic and the CJK languages.
pub fn font_for(tag: &str) -> &'static str {
    match tag {
        "ar" | "fa" => "Segoe UI",
        "ja" => "Yu Gothic UI",
        "ko" => "Malgun Gothic",
        "zh-CN" => "Microsoft YaHei UI",
        "zh-TW" => "Microsoft JhengHei UI",
        _ => "Inter Variable",
    }
}

fn is_cjk(tag: &str) -> bool {
    matches!(tag, "ja" | "ko" | "zh-CN" | "zh-TW")
}

/// Whether the scope's desktop shortcut starts the install in `dir`.
fn has_desktop_shortcut(sys: &System, s: Scope, dir: &Path) -> bool {
    let lnk = plan::shortcut_paths(s, &sys.places).1;
    lnk.is_file() && shell::shortcut_target(&lnk).map(|t| scope::same_path(&t, &plan::app_exe(dir))).unwrap_or(false)
}

fn autostart_on(sys: &System) -> bool {
    matches!(sys.reg.get(Hive::User, names::RUN_KEY, names::RUN_VALUE), Some(RegValue::Sz(_)))
}

/// What an update (`/UPDATE`, the in-app updater) installs: the installed
/// copy's scope, folder and choices. Just me first: a user sees one VoltGet.
pub fn update_choice(sys: &System, args: &Args) -> Option<Choice> {
    let installed = existing::find(sys);
    let i = installed.iter().find(|i| i.scope == Scope::User).or_else(|| installed.first())?;
    Some(Choice {
        scope: i.scope,
        dir: i.dir.display().to_string(),
        desktop: has_desktop_shortcut(sys, i.scope, &i.dir),
        launch: args.restart,
        autostart: false,
        // An explicit /LANG=, else what the installed copy recorded: an
        // unattended update never invents a choice.
        language: i18n::unattended(sys, args).map(|l| l.tag.to_string()),
    })
}

/// Text for a native caption (window title, folder dialog): one short line.
fn caption(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(120).collect()
}

/// What one scope offers: its default folder, an installed copy's fixed one,
/// and what installing there would be.
struct ScopeInfo {
    default_dir: String,
    fixed_dir: Option<String>,
    decision: Decision,
}

fn scope_info(sys: &System, installed: &[Installed], version: &str, s: Scope) -> ScopeInfo {
    let decision = existing::decide(installed, s, version);
    ScopeInfo { default_dir: sys.places.default_dir(s).display().to_string(), fixed_dir: decision.fixed_dir().map(|d| d.display().to_string()), decision }
}

/// What the problem screen's buttons do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbMode {
    /// Try again (retry) or back, then Close Installer.
    Plain { retry: bool },
    /// VoltGet is running: close it and install, try again, cancel.
    Running,
    /// A conflict: back, Close Installer.
    Back,
}

/// The engine's side, shared with the install thread.
struct Shared {
    sys: Arc<System>,
    payload: &'static Payload<'static>,
    ctl: Arc<Control>,
    installing: AtomicBool,
    succeeded: AtomicBool,
    installed_dir: Mutex<Option<PathBuf>>,
}

/// One progress report: percent, the stage running, every stage's state.
type Report = (f64, Option<Stage>, Vec<(Stage, &'static str)>);

/// The window's own state, on the UI thread.
struct Ui {
    w: SetupWindow,
    shared: Arc<Shared>,
    args: Args,
    words: Cell<Words>,
    user: ScopeInfo,
    machine: ScopeInfo,
    passive: Option<Choice>,
    folder_failure: RefCell<Option<Option<Failure>>>,
    notice_key: Cell<Option<&'static str>>,
    last_request: RefCell<Option<Choice>>,
    prob: Cell<ProbMode>,
    language_from_welcome: Cell<bool>,
    check_timer: slint::Timer,
    /// The last progress report, to word again after a language change.
    progress: RefCell<Report>,
    update_run: Cell<bool>,
    stopping: Cell<bool>,
}

impl Ui {
    fn wd(&self) -> Words {
        self.words.get()
    }

    fn scope(&self) -> Scope {
        if self.w.get_scope_machine() {
            Scope::Machine
        } else {
            Scope::User
        }
    }

    fn info(&self, s: Scope) -> &ScopeInfo {
        match s {
            Scope::User => &self.user,
            Scope::Machine => &self.machine,
        }
    }

    /// `ctaLabel`: Install, Update or Reinstall, by what installing here is.
    fn cta(&self) -> String {
        self.wd().t(match self.info(self.scope()).decision {
            Decision::Upgrade { .. } => "action.update",
            Decision::Reinstall { .. } => "action.reinstall",
            _ => "action.install",
        })
    }

    /// `applyLanguage`: every word in `l`, and the bar's direction.
    fn apply_language(&self, l: Language) {
        self.words.set(Words(l));
        let wd = self.wd();
        let t = self.w.global::<T>();
        let rtl = lang::rtl(l);
        crate::frame::RTL.with(|r| r.set(rtl));
        t.set_rtl(rtl);
        t.set_font(font_for(l.tag).into());
        t.set_cjk(is_cjk(l.tag));
        let s = |k: &str| SharedString::from(wd.t(k));
        t.set_title(caption(&wd.t("window.title")).into());
        t.set_minimize(s("window.minimize"));
        t.set_close(s("window.close"));
        t.set_lang_title(s("language.title"));
        t.set_lang_continue(s("language.continue"));
        t.set_lang_change(s("language.change"));
        t.set_lang_name(language_names().into_iter().find(|(tag, _)| tag == l.tag).map(|(_, n)| n).unwrap_or_default().into());
        t.set_welcome_title(s("welcome.title"));
        t.set_welcome_lede(s("welcome.lede"));
        t.set_advanced(s("welcome.advanced"));
        t.set_opt_desktop(s("option.desktop"));
        t.set_opt_launch(s("option.launch"));
        t.set_opt_autostart(s("option.autostart"));
        t.set_back(s("action.back"));
        t.set_adv_title(s("advanced.title"));
        t.set_scope_legend(s("scope.legend"));
        t.set_scope_user(s("scope.user"));
        t.set_scope_recommended(s("scope.recommended"));
        t.set_scope_user_detail(s("scope.user.detail"));
        t.set_scope_machine(s("scope.machine"));
        t.set_scope_machine_detail(s("scope.machine.detail"));
        t.set_folder_label(s("folder.label"));
        t.set_browse(s("folder.browse"));
        t.set_stop_title(s("stop.title"));
        t.set_stop_text(s("stop.text"));
        t.set_stop_yes(s("stop.yes"));
        t.set_stop_no(s("stop.no"));
        t.set_done_title(s("complete.title"));
        t.set_done_lede(s("complete.lede"));
        t.set_launch(s("complete.launch"));
        t.set_close_installer(s("action.close_installer"));
        t.set_version(format!("V{} Final · by KazeKode", self.shared.payload.manifest.version).into());
        let update = self.update_run.get();
        t.set_inst_title(s(if update { "installing.title_update" } else { "installing.title" }));
        t.set_inst_lede(s(if update { "installing.lede_update" } else { "installing.lede" }));
        self.rerender();
        let (p, cur, states) = self.progress.borrow().clone();
        self.render_progress(p, cur, &states);
    }

    /// `rerender`: what is worded from state, again in the current language.
    fn rerender(&self) {
        let wd = self.wd();
        let t = self.w.global::<T>();
        t.set_cta(self.cta().into());
        t.set_hint(wd.t(if self.info(self.scope()).fixed_dir.is_some() { "folder.hint_fixed" } else { "folder.hint" }).into());
        if let Some(k) = self.notice_key.get() {
            t.set_notice(wd.t(k).into());
        }
        match self.folder_failure.borrow().as_ref() {
            Some(Some(f)) => t.set_folder_error(wd.describe(f, false).message.into()),
            Some(None) => t.set_folder_error(wd.folder(None).into()),
            None => {}
        }
    }

    // ── the language screen ──

    fn languages_model(&self) {
        let items: Vec<LangItem> = language_names().into_iter().map(|(tag, name)| LangItem { font: font_for(&tag).into(), tag: tag.into(), name: name.into() }).collect();
        self.w.set_languages(ModelRc::new(VecModel::from(items)));
    }

    /// `preview`: the heading and Continue in the language picked; nothing else yet.
    fn preview(&self, i: usize) {
        let l = lang::LANGUAGES[i.min(lang::LANGUAGES.len() - 1)];
        self.w.set_lang_index(i as i32);
        self.w.set_preview_title(lang::text(l, "language.title").into());
        self.w.set_preview_continue(lang::text(l, "language.continue").into());
        self.w.set_preview_font(font_for(l.tag).into());
        self.w.set_preview_rtl(lang::rtl(l));
    }

    fn open_language(&self, from_welcome: bool) {
        self.language_from_welcome.set(from_welcome);
        let i = lang::LANGUAGES.iter().position(|l| l.tag == self.wd().tag()).unwrap_or(0);
        self.preview(i);
        self.show(0);
    }

    fn show(&self, screen: i32) {
        if screen == 1 {
            // Welcome's primary action stands where the approved design puts it
            // in every language (`anchorWelcome`): a long title or lede takes
            // its extra lines from the space above the logo.
            let wd = self.wd();
            let long = wd.t("welcome.title").chars().count() > 34 || wd.t("welcome.lede").chars().count() > 92;
            self.w.set_anchored_pad(long);
        }
        self.w.set_screen(screen);
    }

    // ── the folder ──

    /// `setFolderError`: `None` clears it; `Some(None)` is a folder unusable for no named reason.
    fn set_folder_error(&self, failure: Option<Option<Failure>>) {
        let t = self.w.global::<T>();
        let text = match &failure {
            None => String::new(),
            Some(Some(f)) => self.wd().describe(f, false).message,
            Some(None) => self.wd().folder(None),
        };
        t.set_folder_error(text.into());
        self.w.set_folder_bad(failure.is_some());
        *self.folder_failure.borrow_mut() = failure;
    }

    /// `check_folder`: what `flow::resolve` says of this scope and folder;
    /// `Err(None)`: unusable, with no reason given (`folder.unusable`).
    fn check(&self, s: Scope, dir: &str) -> Result<(), Option<Failure>> {
        let c = Choice { scope: s, dir: dir.to_string(), desktop: false, launch: false, autostart: false, language: None };
        match flow::resolve(&self.shared.sys, self.shared.payload, &c) {
            Ok(_) => Ok(()),
            Err(Outcome::Failed { failure, .. }) => Err(Some(failure)),
            Err(_) => Err(None),
        }
    }

    fn check_folder(&self) -> bool {
        let r = self.check(self.scope(), self.w.get_dir().as_str());
        let ok = r.is_ok();
        self.set_folder_error(r.err());
        ok
    }

    /// `applyScope`: the folder follows the scope; an installed copy's is kept.
    fn apply_scope(&self) {
        let info = self.info(self.scope());
        let fixed = info.fixed_dir.clone();
        self.w.set_dir(fixed.clone().unwrap_or_else(|| info.default_dir.clone()).into());
        self.w.set_dir_fixed(fixed.is_some());
        self.hide_notice();
        self.rerender();
        self.check_folder();
    }

    fn hide_notice(&self) {
        self.notice_key.set(None);
        self.w.set_notice_shown(false);
    }

    fn show_notice(&self, key: &'static str) {
        self.notice_key.set(Some(key));
        self.w.global::<T>().set_notice(self.wd().t(key).into());
        self.w.set_notice_shown(true);
    }

    fn request(&self) -> Choice {
        Choice {
            scope: self.scope(),
            dir: self.w.get_dir().to_string(),
            desktop: self.w.get_opt_desktop(),
            launch: self.w.get_opt_launch(),
            autostart: self.w.get_opt_autostart(),
            language: Some(self.wd().tag().to_string()),
        }
    }

    // ── progress ──

    fn render_stages(&self, states: &[(Stage, &'static str)]) {
        let wd = self.wd();
        let items: Vec<StageItem> = Stage::ALL
            .iter()
            .map(|s| {
                let st = states.iter().find(|(x, _)| x == s).map(|(_, v)| *v).unwrap_or("pending");
                StageItem {
                    label: wd.t(&format!("stage.{}", stage_key(*s))).into(),
                    state: match st {
                        "done" => 2,
                        "active" => 1,
                        _ => 0,
                    },
                    state_label: wd.t(&format!("state.{st}")).into(),
                }
            })
            .collect();
        self.w.set_stages(ModelRc::new(VecModel::from(items)));
    }

    /// `renderProgress`: the bar, the percentage and what is happening now.
    fn render_progress(&self, value: f64, current: Option<Stage>, states: &[(Stage, &'static str)]) {
        let wd = self.wd();
        self.render_stages(states);
        self.w.set_progress(value as f32);
        let t = self.w.global::<T>();
        t.set_pct(wd.percent(value).into());
        let now = if self.stopping.get() {
            wd.t("progress.stopping")
        } else {
            match current {
                Some(s) => wd.tp("progress.installing", &[("stage", wd.t(&format!("stage.{}", stage_key(s))))]),
                None if value > 0.0 => wd.t("progress.finishing"),
                None => wd.t("progress.preparing"),
            }
        };
        t.set_now(now.into());
    }

    fn reset_progress(&self, update: bool) {
        self.update_run.set(update);
        self.stopping.set(false);
        let wd = self.wd();
        let t = self.w.global::<T>();
        t.set_inst_title(wd.t(if update { "installing.title_update" } else { "installing.title" }).into());
        t.set_inst_lede(wd.t(if update { "installing.lede_update" } else { "installing.lede" }).into());
        *self.progress.borrow_mut() = (0.0, None, Vec::new());
        self.render_progress(0.0, None, &[]);
        self.w.set_confirm_stop(false);
    }

    // ── the problem screen ──

    fn problem(&self, title: String, message: String, detail: Option<String>, mode: ProbMode, warn: bool) {
        let wd = self.wd();
        let t = self.w.global::<T>();
        t.set_prob_title(title.into());
        t.set_prob_text(message.into());
        self.w.set_prob_detail_shown(detail.is_some());
        t.set_prob_detail(detail.unwrap_or_default().into());
        self.w.set_prob_warn(warn);
        self.w.set_prob_busy(false);
        self.prob.set(mode);
        match mode {
            ProbMode::Running => {
                self.w.set_prob_primary_shown(true);
                t.set_prob_primary(wd.t("running.close").into());
                t.set_prob_secondary(wd.t("running.retry").into());
                self.w.set_prob_tertiary_shown(true);
                t.set_prob_tertiary(wd.t("running.cancel").into());
            }
            ProbMode::Back => {
                self.w.set_prob_primary_shown(false);
                t.set_prob_secondary(wd.t("action.back").into());
                self.w.set_prob_tertiary_shown(true);
                t.set_prob_tertiary(wd.t("action.close_installer").into());
            }
            ProbMode::Plain { retry } => {
                self.w.set_prob_primary_shown(true);
                t.set_prob_primary(wd.t(if retry { "action.try_again" } else { "action.back" }).into());
                t.set_prob_secondary(wd.t("action.close_installer").into());
                self.w.set_prob_tertiary_shown(false);
            }
        }
        self.show(5);
    }
}

fn stage_key(s: Stage) -> String {
    serde_json::to_value(s).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

fn notice_key(n: Notice) -> String {
    serde_json::to_value(n).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

thread_local! {
    /// The window's state, for what the install thread sends to the UI thread.
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

fn ui() -> Option<Rc<Ui>> {
    UI.with(|u| u.borrow().clone())
}

/// The install thread's progress, carried to the UI thread.
struct EventSink;

impl Sink for EventSink {
    fn progress(&self, percent: f64, states: &[(Stage, &'static str)], current: Option<Stage>) {
        let states = states.to_vec();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = ui() {
                *u.progress.borrow_mut() = (percent, current, states.clone());
                u.render_progress(percent, current, &states);
            }
        });
    }
}

/// A folder picker's owner: the setup window, so the dialog is modal to it.
struct Owner(std::num::NonZeroIsize);

mod rwh {
    pub use slint::winit_030::winit::raw_window_handle::*;
}

impl rwh::HasWindowHandle for Owner {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        // SAFETY: the setup window outlives the modal dialog it owns.
        Ok(unsafe { rwh::WindowHandle::borrow_raw(rwh::RawWindowHandle::Win32(rwh::Win32WindowHandle::new(self.0))) })
    }
}

impl rwh::HasDisplayHandle for Owner {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Ok(rwh::DisplayHandle::windows())
    }
}

/// Start the install the window chose (`install` in app.js).
fn install(u: &Rc<Ui>, req: Option<Choice>) {
    let req = req.unwrap_or_else(|| u.request());
    let wd = u.wd();
    let decision = u.info(req.scope).decision.clone();
    if matches!(decision, Decision::Downgrade { .. } | Decision::OtherScope { .. }) {
        let s = wd.describe(&Failure::Conflict { decision }, false);
        u.problem(s.title, s.message, None, ProbMode::Back, true);
        return;
    }
    // The updater's own request goes straight to the install, which reports
    // any problem with the folder itself (the page did the same); anything
    // else is sent back to the folder first.
    let from_updater = u.passive.as_ref().is_some_and(|p| p.scope == req.scope && p.dir == req.dir);
    if !from_updater && u.check(req.scope, &req.dir).is_err() {
        u.show(2);
        u.check_folder();
        return;
    }
    // One of the sixteen, by its own tag, or none.
    let mut c = req.clone();
    c.language = c.language.as_deref().and_then(lang::by_tag).map(|l| l.tag.to_string());
    if u.shared.installing.swap(true, Ordering::SeqCst) {
        return;
    }
    *u.last_request.borrow_mut() = Some(req);
    u.reset_progress(matches!(decision, Decision::Upgrade { .. }) || u.passive.is_some());
    u.show(3);
    let shared = u.shared.clone();
    let wait = u.args.passive || u.args.update;
    let passive = u.args.passive;
    std::thread::spawn(move || {
        let outcome = flow::run(&shared.sys, shared.payload, &c, &shared.ctl, &EventSink, wait);
        // Success is known before "installing" ends: a close in between
        // (quit) must not relaunch the old copy of a finished /R update.
        if let Outcome::Done { dir, .. } = &outcome {
            *shared.installed_dir.lock().unwrap() = Some(dir.clone());
            shared.succeeded.store(true, Ordering::SeqCst);
        }
        shared.installing.store(false, Ordering::SeqCst);
        let done = matches!(outcome, Outcome::Done { .. });
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = ui() {
                finished(&u, outcome);
            }
        });
        if done && passive {
            // The updater's run: VoltGet was started again (/R); close.
            std::thread::sleep(std::time::Duration::from_millis(1200));
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
        }
    });
}

/// The outcome, shown (`done` / `declined` / `in_use` / `failed`).
fn finished(u: &Rc<Ui>, outcome: Outcome) {
    let wd = u.wd();
    u.w.set_confirm_stop(false);
    u.stopping.set(false);
    match outcome {
        Outcome::Done { warnings, .. } => {
            let states: Vec<(Stage, &'static str)> = Stage::ALL.iter().map(|s| (*s, "done")).collect();
            *u.progress.borrow_mut() = (100.0, None, states.clone());
            u.render_progress(100.0, None, &states);
            u.w.set_warnings_shown(!warnings.is_empty());
            let text = warnings.iter().map(|w| wd.t(&format!("warning.{}", notice_key(*w)))).collect::<Vec<_>>().join(" ");
            u.w.global::<T>().set_warnings(text.into());
            u.show(4);
        }
        Outcome::Declined => {
            if u.passive.is_some() {
                // The updater's run asks no questions: say what happened, offer again.
                u.problem(wd.t("declined_update.title"), wd.t("declined_update.text"), None, ProbMode::Plain { retry: true }, true);
                return;
            }
            // Back where the choice is made, with everything as the user left it.
            u.show(2);
            u.show_notice("notice.declined");
        }
        Outcome::InUse => u.problem(wd.t("running.title"), wd.t("running.text"), None, ProbMode::Running, true),
        Outcome::Failed { failure, retry, technical, rollback } => {
            let d = wd.describe(&failure, u.passive.is_some());
            let mut detail = Vec::new();
            if !rollback.is_empty() {
                detail.push(wd.tp("detail.not_undone", &[("list", ltr(&rollback.join("; ")))]));
            } else if !d.quiet {
                detail.push(wd.t("detail.nothing_changed"));
            }
            if d.technical && !technical.is_empty() {
                detail.push(wd.tp("detail.technical", &[("text", ltr(&technical))]));
            }
            let detail = (!detail.is_empty()).then(|| detail.join(" "));
            u.problem(d.title, d.message, detail, ProbMode::Plain { retry }, false);
        }
    }
}

/// Close the window, unless an install is running (`quit`). An update that
/// did not take, started with /R: VoltGet comes back as it was.
fn quit(u: &Rc<Ui>) {
    if u.shared.installing.load(Ordering::SeqCst) {
        return;
    }
    if u.args.restart && !u.shared.succeeded.load(Ordering::SeqCst) {
        if let Some(c) = update_choice(&u.shared.sys, &u.args) {
            let _ = shell::launch_as_user(&plan::app_exe(Path::new(&c.dir)), "");
        }
    }
    let _ = slint::quit_event_loop();
}

fn on_launch(u: &Rc<Ui>) {
    let dir = u.shared.installed_dir.lock().unwrap().clone();
    let ok = dir.is_some_and(|d| shell::launch_as_user(&plan::app_exe(&d), "").map_err(|e| crate::log::line(&format!("launch: {e}"))).is_ok());
    if ok {
        quit(u);
    } else {
        u.w.set_warnings_shown(true);
        u.w.global::<T>().set_warnings(u.wd().t("launch.failed").into());
    }
}

fn on_browse(u: &Rc<Ui>) {
    let start = esys::fs::existing_ancestor(Path::new(u.w.get_dir().as_str())).unwrap_or_else(|| PathBuf::from(r"C:\"));
    let mut d = rfd::FileDialog::new().set_title(caption(&u.wd().t("folder.browse_title"))).set_directory(start);
    if let Some(h) = crate::frame::hwnd_of(u.w.window()).and_then(|h| std::num::NonZeroIsize::new(h as isize)) {
        d = d.set_parent(&Owner(h));
    }
    if let Some(picked) = d.pick_folder() {
        u.w.set_dir(scope::browse_target(&picked, &esys::fs::DiskProbe).display().to_string().into());
        u.check_folder();
    }
}

fn on_prob_primary(u: &Rc<Ui>) {
    match u.prob.get() {
        ProbMode::Running => {
            let Some(req) = u.last_request.borrow().clone() else { return };
            u.w.set_prob_busy(true);
            // Graceful only: Windows asks VoltGet to close; nothing is forced.
            let closed = scope::check_syntax(&req.dir, 240).map(|d| esys::rm::close_gracefully(&flow::exes(&d)).unwrap_or(false)).unwrap_or(false);
            u.w.set_prob_busy(false);
            if closed {
                install(u, Some(req));
            } else {
                u.w.set_prob_detail_shown(true);
                u.w.global::<T>().set_prob_detail(u.wd().t("running.still_open").into());
            }
        }
        ProbMode::Plain { retry } => {
            let last = u.last_request.borrow().clone();
            match (retry, last) {
                (true, Some(r)) => install(u, Some(r)),
                _ => u.show(1),
            }
        }
        ProbMode::Back => u.show(1),
    }
}

/// Every callback the window has, to the functions above. Each holds a weak
/// reference: the window owns nothing that owns it.
fn wire(u: &Rc<Ui>) {
    let w = &u.w;
    macro_rules! on {
        ($setter:ident, |$u:ident $(, $a:ident)*| $body:expr) => {{
            let me = Rc::downgrade(u);
            w.$setter(move |$($a),*| {
                if let Some($u) = me.upgrade() {
                    #[allow(clippy::redundant_closure_call)]
                    $body
                }
            });
        }};
    }
    on!(on_pick_language, |u, i| u.preview(i.max(0) as usize));
    on!(on_language_continue, |u| {
        // Words only: the scope, the folder and every option stay as they are.
        let l = lang::LANGUAGES[(u.w.get_lang_index().max(0) as usize).min(lang::LANGUAGES.len() - 1)];
        u.apply_language(l);
        u.show(1);
    });
    on!(on_open_language, |u| u.open_language(true));
    on!(on_install, |u| install(&u, None));
    on!(on_show_advanced, |u| u.show(2));
    on!(on_back_to_welcome, |u| u.show(1));
    on!(on_scope_changed, |u, _m| u.apply_scope());
    on!(on_dir_edited, |u, _d| {
        // Checked once typing pauses (250 ms), as the page did.
        let me = Rc::downgrade(&u);
        u.check_timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(250), move || {
            if let Some(u) = me.upgrade() {
                u.check_folder();
            }
        });
    });
    on!(on_browse, |u| on_browse(&u));
    // The desktop shortcut box is on both screens: one choice (a two-way binding).
    on!(on_option_changed, |u, _o, _v| drop(u));
    on!(on_ask_stop, |u| u.w.set_confirm_stop(true));
    on!(on_stop_no, |u| u.w.set_confirm_stop(false));
    on!(on_stop_yes, |u| {
        u.w.set_confirm_stop(false);
        u.stopping.set(true);
        u.w.global::<T>().set_now(u.wd().t("progress.stopping").into());
        u.shared.ctl.cancel();
    });
    on!(on_launch, |u| on_launch(&u));
    on!(on_close_installer, |u| quit(&u));
    on!(on_prob_primary, |u| on_prob_primary(&u));
    on!(on_prob_secondary, |u| match u.prob.get() {
        ProbMode::Running => {
            let last = u.last_request.borrow().clone();
            install(&u, last)
        }
        ProbMode::Back => u.show(1),
        ProbMode::Plain { .. } => quit(&u),
    });
    on!(on_prob_tertiary, |u| match u.prob.get() {
        ProbMode::Running => u.show(1),
        _ => quit(&u),
    });
    on!(on_minimize, |u| u.w.window().set_minimized(true));
    on!(on_close_window, |u| {
        if u.shared.installing.load(Ordering::SeqCst) {
            u.w.set_confirm_stop(true);
        } else {
            quit(&u);
        }
    });
    on!(on_escape, |u| {
        if u.w.get_confirm_stop() {
            u.w.set_confirm_stop(false);
        } else if u.w.get_screen() == 2 || (u.w.get_screen() == 0 && u.language_from_welcome.get()) {
            u.show(1);
        }
    });
    // Windows' own close (Alt+F4, the taskbar) asks the same question while installing.
    let me = Rc::downgrade(u);
    w.window().on_close_requested(move || {
        let Some(u) = me.upgrade() else { return slint::CloseRequestResponse::HideWindow };
        if u.shared.installing.load(Ordering::SeqCst) {
            u.w.set_confirm_stop(true);
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            quit(&u);
            slint::CloseRequestResponse::HideWindow
        }
    });
}

/// Remove what earlier runs left in %TEMP%: the WebView2 profile folders of
/// setups before the native window (their process gone), and an uninstaller
/// that moved itself out of the folder it removed.
pub fn clean_temp_leftovers() {
    let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(pid) = name.strip_prefix("voltget-setup-webview-").and_then(|p| p.parse::<u32>().ok()) {
            if pid != std::process::id() {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
        if name.starts_with("voltget-uninstall-") && name.ends_with(".exe") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The window's size in logical pixels (`setup.slint`: 468 × 604).
const WINDOW_SIZE: (f64, f64) = (468.0, 604.0);

/// The top-left corner, in logical pixels, that centres a window of `size`
/// on the primary monitor's work area (the taskbar excluded).
fn centred(size: (f64, f64)) -> Option<(f64, f64)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: SPI_GETWORKAREA writes one RECT to the pointer given.
    if unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut r as *mut RECT).cast(), 0) } == 0 {
        return None;
    }
    // SAFETY: no arguments; the system DPI (the manifest is per-monitor aware,
    // and the primary monitor's DPI is the system DPI at start).
    let scale = f64::from(unsafe { GetDpiForSystem() }.max(96)) / 96.0;
    let (w, h) = (f64::from(r.right - r.left) / scale, f64::from(r.bottom - r.top) / scale);
    if w < size.0 || h < size.1 {
        return None;
    }
    Some((f64::from(r.left) / scale + (w - size.0) / 2.0, f64::from(r.top) / scale + (h - size.1) / 2.0))
}

pub fn run(sys: System, payload: &'static Payload<'static>, args: Args) {
    // The same windowing as VoltGet itself: winit, the software renderer.
    // Undecorated, it keeps Windows' shadow (as VoltGet) and opens centred on
    // the primary work area (the Tauri window's `center`).
    let selector = slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).with_winit_window_attributes_hook(|attrs| {
        use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
        let attrs = attrs.with_undecorated_shadow(true);
        match centred(WINDOW_SIZE) {
            Some((x, y)) => attrs.with_position(slint::winit_030::winit::dpi::LogicalPosition::new(x, y)),
            None => attrs,
        }
    });
    if let Err(e) = selector.select() {
        crate::log::line(&format!("window backend: {e}"));
    }
    let w = SetupWindow::new().expect("the setup window could not be created");
    let version = payload.manifest.version.clone();
    let installed = existing::find(&sys);
    let default_scope = args.scope.unwrap_or_else(|| existing::default_scope(&installed));
    let upgrading = installed.iter().find(|i| i.scope == default_scope).map(|i| i.dir.clone());
    let passive = if args.passive { update_choice(&sys, &args) } else { None };
    let initial = i18n::initial(&sys, &args);
    let desktop = upgrading.as_ref().map(|d| has_desktop_shortcut(&sys, default_scope, d)).unwrap_or(true);
    let autostart = upgrading.is_some() && autostart_on(&sys);
    let u = Rc::new(Ui {
        user: scope_info(&sys, &installed, &version, Scope::User),
        machine: scope_info(&sys, &installed, &version, Scope::Machine),
        shared: Arc::new(Shared { sys: Arc::new(sys), payload, ctl: Arc::new(Control::default()), installing: AtomicBool::new(false), succeeded: AtomicBool::new(false), installed_dir: Mutex::new(None) }),
        w,
        args,
        words: Cell::new(Words(initial)),
        passive,
        folder_failure: RefCell::new(None),
        notice_key: Cell::new(None),
        last_request: RefCell::new(None),
        prob: Cell::new(ProbMode::Plain { retry: false }),
        language_from_welcome: Cell::new(false),
        check_timer: slint::Timer::default(),
        progress: RefCell::new((0.0, None, Vec::new())),
        update_run: Cell::new(false),
        stopping: Cell::new(false),
    });
    UI.with(|x| *x.borrow_mut() = Some(u.clone()));
    wire(&u);
    u.languages_model();
    u.w.set_scope_machine(default_scope == Scope::Machine);
    // An update keeps what the user had; a first install offers the shortcut.
    u.w.set_opt_desktop(desktop);
    u.w.set_opt_launch(true);
    u.w.set_opt_autostart(autostart);
    u.apply_language(initial);
    u.apply_scope();
    crate::frame::attach(&u.w, crate::frame::FrameSpec { caption: 44.0, buttons: 2, max_index: None, resizable: false, start_hole: 0.0 }, true, |_| {});
    let _ = u.w.show();
    if let Some(p) = u.passive.clone() {
        // The in-app updater: straight to Installing, with the installed choices.
        install(&u, Some(p));
    } else {
        // Interactive runs open on the language screen.
        u.open_language(false);
    }
    if let Err(e) = slint::run_event_loop() {
        crate::log::line(&format!("window: {e}"));
    }
    let _ = u.w.hide();
    UI.with(|x| *x.borrow_mut() = None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_has_a_name_in_its_own_script_and_a_font() {
        let names = language_names();
        assert_eq!(names.len(), lang::LANGUAGES.len());
        for (tag, name) in &names {
            assert!(!name.is_empty() && (name != tag || tag == "en"), "{tag}");
            assert!(!font_for(tag).is_empty());
        }
        assert_eq!(names.iter().find(|(t, _)| t == "ar").unwrap().1, "العربية");
        assert_eq!(font_for("ar"), "Segoe UI");
        assert_eq!(font_for("ru"), "Inter Variable");
    }

    #[test]
    fn captions_are_one_short_line() {
        assert_eq!(caption("VoltGet\nSetup\t!"), "VoltGetSetup!");
        assert_eq!(caption(&"x".repeat(500)).chars().count(), 120);
    }
}
