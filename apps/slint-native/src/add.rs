// SPDX-License-Identifier: AGPL-3.0-only
//! Add Download (AddWindow.tsx / addFlow.tsx): the URL is probed as it is
//! typed (debounced), what was found is shown in one line, and Download Now
//! turns this window into the download's Progress window in the same place
//! (GUI-018). Probes this window started are let go when it closes, unless
//! the download took them (`DialogProbes` in the WebView2 shell).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use voltget_app_api::{ChecksumAlgorithm, ChecksumSpec, ChecksumTrust, CreateDownloadRequest, DownloadId, DownloadSource, DownloadSourceKind, DownloadState, PreDownloadStatus, ProbeContext, ProbeInfo};
use voltget_browser_bridge::ReviewLink;

use crate::app;
use crate::frame::FrameSpec;
use crate::AddWindow;

struct State {
    probed: Option<String>,
    info: Option<ProbeInfo>,
    seq: u64,
    queue_ids: Vec<Option<voltget_app_api::QueueId>>,
    category_ids: Vec<Option<String>>,
    handed_over: bool,
    /// What the browser sent with its link, and the origin it was sent for.
    browser: Option<(String, ProbeContext)>,
    /// Who sent that link (the browser, and whether from a private window):
    /// the download's `source` while the link is still the browser's.
    browser_source: Option<DownloadSource>,
    /// The link as Add read it from the clipboard or from a file dropped on
    /// VoltGet: while the address is still that text, whoever wrote it chose
    /// it, not the user (audit run 3, F7). See [`pasted_source`].
    pasted: Option<String>,
    /// The site "Always download from {site} without asking" is offered for now.
    trust: Option<String>,
    /// RC2 issue 12: the download running while this window is open, what it
    /// has staged, and whether Cancel is asking before it deletes that.
    pre: Option<DownloadId>,
    pre_bytes: u64,
    confirm: bool,
    /// The link it was begun for; a begin still on its way; and Download
    /// Now / Later pressed meanwhile, done once the begin has answered.
    pre_url: Option<String>,
    pre_pending: bool,
    pending_add: Option<bool>,
    /// Round 98 (A2): the download is being made; (A3) the download this link already is.
    adding: bool,
    existing: Option<u64>,
    /// N2: the address can be added; the link a checksum was typed for, and
    /// the checksum the download running ahead was begun with.
    link_ok: bool,
    sum_for: String,
    pre_sum: Option<String>,
}

/// The SHA-256 typed in Add Download: none, a digest (in lower case), or
/// something that is not one.
pub fn sha256_given(text: &str) -> Result<Option<String>, ()> {
    let v = text.trim().to_ascii_lowercase();
    match v.len() {
        0 => Ok(None),
        64 if v.bytes().all(|b| b.is_ascii_hexdigit()) => Ok(Some(v)),
        _ => Err(()),
    }
}

/// The links in what was typed or pasted (anything with a scheme).
pub fn links_in(text: &str) -> Vec<String> {
    text.split_whitespace().filter(|p| p.contains("://")).map(str::to_string).collect()
}

/// What a press of Download Now or Download Later does (round 98, A2: Enter
/// held down, or Enter and a click in the same moment, made two downloads).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Press {
    /// One is being made already, or waits for the download ahead to answer.
    Ignore,
    /// The download ahead is still being begun: done once it has answered.
    Wait,
    Create,
}

pub fn press(adding: bool, waiting: bool, pre_pending: bool) -> Press {
    if adding || waiting {
        Press::Ignore
    } else if pre_pending {
        Press::Wait
    } else {
        Press::Create
    }
}

pub struct AddCtl {
    pub win: AddWindow,
    st: RefCell<State>,
    debounce: slint::Timer,
    pre_timer: slint::Timer,
}

thread_local! {
    static OPEN: RefCell<Vec<Rc<AddCtl>>> = const { RefCell::new(Vec::new()) };
}

/// Open Add Download, or bring the open one forward with this URL.
pub fn open(url: Option<String>) {
    if let Some(existing) = OPEN.with(|o| o.borrow().first().cloned()) {
        if let Some(u) = url {
            // a link from elsewhere: nothing a browser sent earlier goes with it
            existing.st.borrow_mut().browser = None;
            existing.st.borrow_mut().browser_source = None;
            existing.st.borrow_mut().pasted = None;
            // round 97 (G6): nor the name it gave its link: the new link was saved under it
            existing.win.set_save_as("".into());
            existing.win.set_url(u.clone().into());
            existing.url_changed(u);
        }
        let _ = existing.win.show();
        crate::windows::bring_forward(existing.win.window());
        existing.win.invoke_focus_url();
        return;
    }
    let ctl = AddCtl::new();
    OPEN.with(|o| o.borrow_mut().push(ctl.clone()));
    // Centred on the main window, as Tauri placed it.
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(ctl.win.window(), m.win.window(), (544.0, 232.0));
    }
    let _ = ctl.win.show();
    crate::frame::attach(&ctl.win, FrameSpec { caption: 34.0, buttons: 2, max_index: None, resizable: false, start_hole: 0.0 }, app::dark(), {
        let w = ctl.win.as_weak();
        move |s| {
            if let Some(w) = w.upgrade() {
                w.set_inactive(!s.active);
            }
        }
    });
    ctl.win.invoke_focus_url();
    match url {
        Some(u) => {
            ctl.win.set_url(u.clone().into());
            ctl.url_changed(u);
        }
        None => {
            // Paste a link from the clipboard, as the WebView2 Add window did.
            if let Some(u) = crate::shellops::clipboard_link() {
                // the clipboard's link, not the user's (F7)
                ctl.st.borrow_mut().pasted = Some(u.trim().to_string());
                ctl.win.set_url(u.clone().into());
                ctl.url_changed(u);
            }
        }
    }
}

/// Add Download with a link read from the clipboard (the clipboard monitor's
/// recent link, its toast) or from a file dropped on VoltGet. A web page can
/// set the clipboard and anyone can write a link list, so the link is asked
/// for as one a page chose while it stays that text: its probe, any
/// pre-download and the download carry [`DownloadSourceKind::Clipboard`],
/// and the Core gives them a page's rules: the Windows logon only at a
/// listed site, nothing on this computer (audit run 3, F7). Typed or edited,
/// the address is the user's. No link: the clipboard's own, as `open(None)`.
pub fn open_pasted(url: Option<String>) {
    let Some(u) = url else { return open(None) };
    open(Some(u.clone()));
    if let Some(a) = OPEN.with(|o| o.borrow().first().cloned()) {
        a.st.borrow_mut().pasted = Some(u.trim().to_string());
    }
}

/// What a link Add read from the clipboard or a dropped file carries as its
/// source while it is still that text (F7); `None` once typed or edited.
pub fn pasted_source(link: &str, pasted: &Option<String>) -> Option<DownloadSource> {
    let p = pasted.as_deref()?;
    (link.trim() == p).then(|| DownloadSource { kind: DownloadSourceKind::Clipboard, browser: None, private: false })
}

/// "Download with VoltGet" from the browser (BrowserPrompts.tsx
/// `reviewLinks`): Add Download with the link, its name, and what the browser
/// would have sent for it (its page, the site's cookie, its user agent), for
/// the user to see what it is and confirm. Nothing is created until they do.
pub fn open_from_browser(l: ReviewLink) {
    open(Some(l.url.clone()));
    // in place before the first probe (debounced): it asks as the download will
    if let Some(a) = OPEN.with(|o| o.borrow().first().cloned()) {
        a.st.borrow_mut().browser = origin(&l.url).map(|o| (o, crate::bridge::context_of(&l)));
        a.st.borrow_mut().browser_source = Some(l.source());
        if let Some(n) = browser_name(l.file_name.as_deref()) {
            a.win.set_save_as(n.into());
        }
        a.offer_trust();
    }
}

/// The name a page gave a link, for the Save as box: without the characters
/// that reorder what follows them (`bridge::display_safe`), so the box reads
/// as the name the request then carries (batch 3 review); `invoice\u{202E}fdp.exe`
/// would read "invoiceexe.pdf". Blank is none.
fn browser_name(n: Option<&str>) -> Option<String> {
    let n = crate::bridge::display_safe(n?);
    let n = n.trim();
    (!n.is_empty()).then(|| n.to_string())
}

/// The most sites quick download keeps, and the longest name it keeps
/// (prefs.rs: `quickDownloadSites` is a `StringList(64, 128)`).
const QUICK_SITES_MAX: usize = 64;
const QUICK_SITE_LEN: usize = 128;

/// The site Add Download offers to trust for quick download (AddWindow.tsx
/// `quick.trust`, GUI-019): the only way a site joins the list, as in the
/// WebView2 app (batch 3 review: the native app had none, so quick download
/// could never be set up). Offered only for a link the browser sent and
/// while it stays on the origin it was sent for (a link edited to another
/// site is the user's own, and is never trusted from here), from an https
/// site named by name (`bridge::quick_site`), not in the list yet, while
/// the list has room for it.
pub fn trust_offer(link: &str, browser: &Option<(String, ProbeContext)>, sites: &[String]) -> Option<String> {
    scoped(link, browser)?;
    let site = crate::bridge::quick_site(link.trim())?;
    (site.len() <= QUICK_SITE_LEN && sites.len() < QUICK_SITES_MAX && !sites.contains(&site)).then_some(site)
}

/// Whether "Always download from {site} without asking" stays ticked when
/// the site offered changes from `was` to `now`: another site, or none,
/// unticks it.
fn trust_kept(ticked: bool, was: &Option<String>, now: &Option<String>) -> bool {
    ticked && was == now
}

/// The site to trust once the download is made: the box ticked, for the
/// link being added, the very site it named.
fn trust_to_save(ticked: bool, offered: &Option<String>, link: &str, browser: &Option<(String, ProbeContext)>, sites: &[String]) -> Option<String> {
    if !ticked {
        return None;
    }
    trust_offer(link, browser, sites).filter(|s| offered.as_ref() == Some(s))
}

/// The quick-download list to save once the download is made: `None` when
/// nothing was trusted.
fn sites_after_add(trust: Option<&str>, sites: &[String]) -> Option<Vec<String>> {
    trust.map(|site| with_site(sites, site))
}

/// The quick-download list with `site` added at its end (once).
pub fn with_site(sites: &[String], site: &str) -> Vec<String> {
    let mut v = sites.to_vec();
    if !v.iter().any(|s| s == site) {
        v.push(site.to_string());
    }
    v
}

/// An http(s) link's origin (scheme, host, port).
fn origin(link: &str) -> Option<String> {
    let u = url::Url::parse(link.trim()).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.origin().ascii_serialization())
}

/// What the browser sent, for `link`: only while the link is still on the
/// origin it was sent for. A link edited to another site never takes the
/// first site's cookie with it.
pub fn scoped(link: &str, browser: &Option<(String, ProbeContext)>) -> Option<ProbeContext> {
    let (from, ctx) = browser.as_ref()?;
    (origin(link).as_deref() == Some(from.as_str())).then(|| ctx.clone())
}

pub fn any_open() -> bool {
    OPEN.with(|o| !o.borrow().is_empty())
}

pub fn each(f: impl Fn(&AddCtl)) {
    OPEN.with(|o| o.borrow().iter().for_each(|c| f(c)));
}

impl AddCtl {
    fn new() -> Rc<Self> {
        let win = AddWindow::new().expect("the Add Download window");
        crate::globals!(win);
        let ctl = Rc::new(AddCtl {
            win,
            st: RefCell::new(State { probed: None, info: None, seq: 0, queue_ids: vec![], category_ids: vec![], handed_over: false, browser: None, browser_source: None, pasted: None, trust: None, pre: None, pre_bytes: 0, confirm: false, pre_url: None, pre_pending: false, pending_add: None, adding: false, existing: None, link_ok: false, sum_for: String::new(), pre_sum: None }),
            debounce: slint::Timer::default(),
            pre_timer: slint::Timer::default(),
        });
        ctl.fill_choices();
        let me = Rc::downgrade(&ctl);
        ctl.win.on_url_edited({
            let me = me.clone();
            move |u| {
                if let Some(m) = me.upgrade() {
                    m.url_changed(u.to_string());
                }
            }
        });
        ctl.win.on_close_request({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.request_close();
                }
            }
        });
        ctl.win.window().on_close_requested({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    if !m.request_close() {
                        return slint::CloseRequestResponse::KeepWindowShown;
                    }
                }
                slint::CloseRequestResponse::HideWindow
            }
        });
        ctl.win.on_pre_off({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    // Off for every window: the Core stops them all and deletes what they staged.
                    m.forget_pre();
                    app::run("turn off downloading while Add Download is open", async move { app::core().set_predownload(false).await });
                }
            }
        });
        ctl.win.on_minimize({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.win.window().set_minimized(true);
                }
            }
        });
        ctl.win.on_add({
            let me = me.clone();
            move |now| {
                if let Some(m) = me.upgrade() {
                    m.add(now);
                }
            }
        });
        ctl.win.on_browse({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    let start = m.win.get_save_to().to_string();
                    let mut d = rfd::FileDialog::new();
                    if !start.is_empty() {
                        d = d.set_directory(start);
                    }
                    let me = Rc::downgrade(&m);
                    crate::aside::pick(m.win.window(), d, crate::aside::Ask::Folder, move |p| {
                        if let Some(m) = me.upgrade() {
                            m.win.set_save_to(p.to_string_lossy().to_string().into());
                            m.preview();
                        }
                    });
                }
            }
        });
        ctl.win.on_details_toggled({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.preview();
                }
            }
        });
        // the magnet notice's Add Torrent: the link goes there, and this window closes
        ctl.win.on_notice_act({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    let link = m.win.get_url().trim().to_string();
                    let existing = m.st.borrow().existing;
                    let links = links_in(&link);
                    if crate::torrent::is_magnet(&link) {
                        crate::windows::open_magnet(link);
                        m.close();
                    } else if links.len() > 1 {
                        // round 98 (A11): the links go to Batch Download
                        crate::windows::open_batch_with(links);
                        m.close();
                    } else if let Some(id) = existing {
                        // round 98 (A3): Show Existing
                        crate::windows::show_main();
                        if let Some(w) = crate::windows::main() {
                            w.show_download(id);
                        }
                        m.close();
                    }
                }
            }
        });
        ctl.win.on_checksum_edited({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.checksum_changed();
                }
            }
        });
        ctl.win.on_options_changed({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.preview();
                }
            }
        });
        ctl
    }

    pub fn refresh_look(&self) {
        crate::globals!(self.win);
        self.fill_choices();
    }

    fn fill_choices(&self) {
        let t = app::lang();
        let (cats, queues, dir) = match crate::windows::main().and_then(|m| m.snapshot_view()) {
            Some(v) => v,
            None => (vec![], vec![], String::new()),
        };
        let mut cat_names: Vec<SharedString> = vec![t.s("add.categoryAuto").into()];
        let mut cat_ids = vec![None];
        for (id, name) in cats {
            cat_names.push(name.into());
            cat_ids.push(Some(id));
        }
        let mut q_names: Vec<SharedString> = vec![t.s("add.queueAuto").into()];
        let mut q_ids = vec![None];
        for (id, name) in queues {
            q_names.push(name.into());
            q_ids.push(Some(id));
        }
        self.win.set_categories(ModelRc::new(VecModel::from(cat_names)));
        self.win.set_queues(ModelRc::new(VecModel::from(q_names)));
        self.win.set_save_to_placeholder(dir.into());
        let mut st = self.st.borrow_mut();
        st.category_ids = cat_ids;
        st.queue_ids = q_ids;
    }

    fn url_changed(self: &Rc<Self>, url: String) {
        let t = app::lang();
        let url = url.trim().to_string();
        let lower = url.to_ascii_lowercase();
        let many = links_in(&url).len();
        let is_link = lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("ftp://");
        // the notice's button: Add Torrent for a magnet link; round 98 (A11): Batch Download for several links
        // (the notice said to use it and offered no way there)
        let magnet = crate::torrent::is_magnet(&url);
        self.win.set_notice_magnet(magnet);
        self.win.set_notice_error(false);
        self.win.set_notice_detail("".into());
        self.win.set_notice_action(if magnet {
            t.s("menu.addTorrent").into()
        } else if many > 1 {
            t.s("add.openInBatch").into()
        } else {
            "".into()
        });
        self.win.set_notice(if lower.starts_with("magnet:") {
            t.s("add.magnetOpens")
        } else if many > 1 {
            t.t("add.manyUrls", &[("count", many.into())])
        } else {
            String::new()
        }
        .into());
        // N2: a checksum is one file's: another link's is not checked against it.
        if !self.win.get_checksum().is_empty() && self.st.borrow().sum_for != url {
            self.win.set_checksum("".into());
        }
        self.st.borrow_mut().link_ok = is_link && many <= 1;
        self.offer_add();
        {
            let mut st = self.st.borrow_mut();
            st.seq += 1;
            st.info = None;
            st.existing = None;
        }
        // round 98 (A6): nothing of the link before it stays on screen while this one is checked
        self.clear_facts();
        self.offer_trust();
        // Another address: the download running for the last one goes. The
        // same link again (a browser re-sending it) keeps it.
        if self.st.borrow().pre_url.as_deref() != Some(url.as_str()) {
            self.drop_pre();
        }
        if !is_link || many > 1 {
            self.win.set_probe_state(0);
            self.release_probe();
            return;
        }
        self.win.set_probe_state(1);
        let me = Rc::downgrade(self);
        self.debounce.start(slint::TimerMode::SingleShot, Duration::from_millis(350), move || {
            if let Some(m) = me.upgrade() {
                m.probe(url.clone());
            }
        });
    }

    /// The buttons: a link, and no checksum that is not one (its reason shown).
    fn offer_add(&self) {
        let bad = sha256_given(&self.win.get_checksum()).is_err();
        self.win.set_checksum_error(if bad { app::lang().s("add.sha256Invalid") } else { String::new() }.into());
        self.win.set_can_add(self.st.borrow().link_ok && !bad);
    }

    /// N2: a checksum typed, changed or taken away. What downloads ahead was
    /// begun without it and would not be checked against it: it is begun again.
    fn checksum_changed(self: &Rc<Self>) {
        self.offer_add();
        let url = self.win.get_url().trim().to_string();
        self.st.borrow_mut().sum_for = url.clone();
        let Ok(sum) = sha256_given(&self.win.get_checksum()) else { return };
        let (ahead, seq, info) = {
            let st = self.st.borrow();
            (st.pre.is_some() && st.pre_sum != sum, st.seq, st.info.clone())
        };
        if ahead {
            self.drop_pre();
            if let Some(info) = info {
                self.begin_pre(url, seq, &info);
            }
        }
    }

    fn release_probe(&self) {
        if let Some(u) = self.st.borrow_mut().probed.take() {
            app::core().release_probe(&u);
        }
    }

    /// Show, change or take away "Always download from {site} without
    /// asking" for the link as it is now. Another site, or none, unticks it.
    fn offer_trust(&self) {
        let url = self.win.get_url().to_string();
        let site = trust_offer(&url, &self.st.borrow().browser, &crate::bridge::quick_sites());
        let mut st = self.st.borrow_mut();
        if !trust_kept(self.win.get_trust(), &st.trust, &site) {
            self.win.set_trust(false);
        }
        let t = app::lang();
        self.win.set_trust_text(site.as_ref().map(|s| t.t("quick.trust", &[("site", t.ltr(s).into())])).unwrap_or_default().into());
        self.win.set_trust_help(if site.is_some() { t.s("quick.trustHelp") } else { String::new() }.into());
        st.trust = site;
    }

    /// The site to trust once the download is created: the box ticked, for
    /// the link being added.
    fn trust_chosen(&self, link: &str) -> Option<String> {
        let st = self.st.borrow();
        trust_to_save(self.win.get_trust(), &st.trust, link, &st.browser, &crate::bridge::quick_sites())
    }

    /// Nothing is known of this link (yet): "…" for each fact, as the
    /// reference shows while it has no answer (round 98, A6).
    fn clear_facts(&self) {
        let w = &self.win;
        w.set_fact_name("…".into());
        w.set_fact_size("…".into());
        w.set_fact_host("…".into());
        w.set_fact_type("…".into());
        w.set_fact_type_sub("".into());
        w.set_fact_resume("…".into());
        w.set_will_save("".into());
        w.set_will_save_path("".into());
        w.set_save_as_placeholder("".into());
    }

    /// Round 98 (A3): a link that is already in the list says so, with a way
    /// to it, before a second copy is made (the reference asks; this window
    /// tells and leaves both buttons, so the choice stays the user's).
    fn look_for_existing(self: &Rc<Self>, url: String) {
        let seq = self.st.borrow().seq;
        let me = Rc::downgrade(self);
        app::spawn(async move { app::core().find_existing(&url).await }, move |found| {
            let Some(m) = me.upgrade() else { return };
            if m.st.borrow().seq != seq {
                return;
            }
            // only a download the list shows (not the one this window is downloading ahead)
            let Some(d) = found.and_then(|id| crate::windows::main().and_then(|w| w.download(id.0))) else { return };
            m.st.borrow_mut().existing = Some(d.id.0);
            let t = app::lang();
            m.win.set_notice_magnet(false);
            m.win.set_notice_error(false);
            m.win.set_notice_detail("".into());
            m.win.set_notice(t.s(existing_key(d.state == voltget_app_api::DownloadState::Completed)).into());
            m.win.set_notice_action(t.s("duplicate.showExisting").into());
        });
    }

    fn probe(self: &Rc<Self>, url: String) {
        self.release_probe();
        self.look_for_existing(url.clone());
        let seq = self.st.borrow().seq;
        self.st.borrow_mut().probed = Some(url.clone());
        let me = Rc::downgrade(self);
        let u = url.clone();
        // Asked as the download will be: a browser's link with the browser
        // as its source whatever headers it came with (run 5), a pasted or
        // dropped one as the clipboard's (F7), a typed one as the user's.
        let (ctx, source) = {
            let st = self.st.borrow();
            match scoped(&url, &st.browser) {
                Some(c) => (Some(c), st.browser_source.clone()),
                None => (None, pasted_source(&url, &st.pasted)),
            }
        };
        app::spawn(
            async move {
                match (ctx, source) {
                    (None, None) => app::core().probe_url(&u).await,
                    (c, s) => app::core().probe_url_from(&u, &c.unwrap_or_default(), s).await,
                }
            },
            move |r| {
            let Some(m) = me.upgrade() else { return };
            if m.st.borrow().seq != seq {
                return;
            }
            let t = app::lang();
            match r {
                Ok(info) => {
                    m.win.set_probe_state(2);
                    m.win.set_found_name(info.file_name.clone().into());
                    let size = info.size.map(|s| t.bytes(s)).unwrap_or_else(|| t.s("add.sizeUnknown"));
                    m.win.set_found_size(size.clone().into());
                    m.win.set_fact_name(info.file_name.clone().into());
                    m.win.set_fact_size(size.into());
                    m.win.set_fact_host(url::Url::parse(&info.final_url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default().into());
                    let cat_key = format!("category.{}", info.category);
                    let cat = if t.has(&cat_key) { t.s(&cat_key) } else { info.category.clone() };
                    // the automatic choice names what was detected: "Automatic (Video)"
                    {
                        use slint::Model;
                        let cats = m.win.get_categories();
                        if cats.row_count() > 0 {
                            cats.set_row_data(0, t.t("add.categoryAutoDetected", &[("category", cat.clone().into())]).into());
                        }
                    }
                    m.win.set_fact_type(cat.into());
                    // `<span className="muted" dir="ltr"> · {content_type}</span>`
                    m.win.set_fact_type_sub(info.content_type.as_ref().map(|ct| t.ltr(&format!(" · {ct}"))).unwrap_or_default().into());
                    m.win.set_fact_resume(t.s(if info.range_capable { "add.resumeYes" } else { "add.resumeNo" }).into());
                    m.win.set_save_as_placeholder(info.file_name.clone().into());
                    m.st.borrow_mut().info = Some(info.clone());
                    m.preview();
                    m.begin_pre(url.clone(), seq, &info);
                }
                Err(e) => {
                    tracing::info!(error = %e, "the link could not be probed");
                    m.win.set_probe_state(3);
                    m.clear_facts();
                }
            }
            },
        );
    }

    fn request(&self, start: bool) -> CreateDownloadRequest {
        let st = self.st.borrow();
        let dir = self.win.get_save_to().to_string();
        let mut req = CreateDownloadRequest::new(self.win.get_url().trim().to_string(), dir);
        let name = self.win.get_save_as().trim().to_string();
        if !name.is_empty() {
            req.file_name = Some(name);
        }
        req.start_immediately = start;
        req.category = st.category_ids.get(self.win.get_category().max(0) as usize).cloned().flatten();
        req.queue = st.queue_ids.get(self.win.get_queue().max(0) as usize).cloned().flatten();
        if let Some(info) = &st.info {
            req.size_hint = info.size;
            req.mime_hint = info.content_type.clone();
        }
        req.checksum = sha256_given(&self.win.get_checksum()).ok().flatten().map(|value| ChecksumSpec { algorithm: ChecksumAlgorithm::Sha256, value, trust: ChecksumTrust::User });
        if let Some(c) = scoped(&req.url, &st.browser) {
            req.referer = c.referrer;
            req.cookie = c.cookie;
            req.user_agent = c.user_agent;
            // still the browser's link: a page chose it, and it is asked for
            // as one (run-2 lead 1); pressing Download is the user's own start
            req.source = st.browser_source.clone();
            req.started_by_user = start;
        }
        // Still the text read from the clipboard or a dropped file: the
        // clipboard's link (F7); pressing Download is the user's own start.
        if req.source.is_none() {
            if let Some(s) = pasted_source(&req.url, &st.pasted) {
                req.source = Some(s);
                req.started_by_user = start;
            }
        }
        req
    }

    fn preview(self: &Rc<Self>) {
        if self.win.get_probe_state() != 2 {
            return;
        }
        let req = self.request(false);
        let me = Rc::downgrade(self);
        app::spawn(async move { app::core().preview_destination(&req).await }, move |p| {
            if let Some(m) = me.upgrade() {
                let t = app::lang();
                let key = if p.renamed { "add.willRename" } else { "add.willSave" };
                m.win.set_will_save(t.s(key).into());
                m.win.set_will_save_path(t.ltr(&p.file_name).into());
                if m.win.get_save_to().is_empty() {
                    m.win.set_save_to_placeholder(p.folder.into());
                }
            }
        });
    }

    fn add(self: &Rc<Self>, now: bool) {
        {
            let mut st = self.st.borrow_mut();
            match press(st.adding, st.pending_add.is_some(), st.pre_pending) {
                Press::Ignore => return,
                Press::Wait => {
                    // Answered once the download ahead has started or been refused.
                    st.pending_add = Some(now);
                    drop(st);
                    self.win.set_busy(true);
                    return;
                }
                Press::Create => st.adding = true,
            }
        }
        self.win.set_busy(true);
        let req = self.request(now);
        let trust = self.trust_chosen(&req.url);
        let me = Rc::downgrade(self);
        let url = req.url.clone();
        let pre = self.st.borrow_mut().pre.take();
        self.pre_timer.stop();
        app::spawn(
            async move {
                let core = app::core();
                match pre {
                    // Download Now: it goes on from what it staged (RC2 issue 12).
                    Some(id) if now => match core.commit_predownload(id, req.clone()).await {
                        Ok(id) => Ok(id),
                        Err(e) => {
                            tracing::info!(error = %e, "the download ahead could not be used; it is downloaded as usual");
                            let _ = core.discard_predownload(id).await;
                            core.create_download(req).await
                        }
                    },
                    // Download Later: no byte of the file is kept, only the task.
                    Some(id) => {
                        if let Ok(c) = core.discard_predownload(id).await {
                            if !c.left_behind.is_empty() {
                                tracing::warn!(left = ?c.left_behind, "Download Later: staged data left for the next start's sweep");
                            }
                        }
                        core.create_download(req).await
                    }
                    None => core.create_download(req).await,
                }
            },
            move |r| {
            let Some(m) = me.upgrade() else { return };
            match r {
                Ok(id) => {
                    // the site the user now trusts for quick download (GUI-019), once the download is made
                    if let Some(sites) = sites_after_add(trust.as_deref(), &crate::bridge::quick_sites()) {
                        crate::windows::set_pref("quickDownloadSites", serde_json::json!(sites));
                    }
                    if now {
                        // GUI-018: this window becomes the download's window, in
                        // the same place; the probe's connections go with it.
                        let centre = crate::windows::centre_of(m.win.window());
                        m.st.borrow_mut().handed_over = true;
                        m.st.borrow_mut().probed = None;
                        crate::progress::open_added(id.0, centre);
                        let core = app::core();
                        let u = url.clone();
                        app::shared().rt.spawn(async move {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            core.release_probe(&u);
                        });
                    }
                    m.close();
                }
                Err(e) => {
                    // round 98 (A4): the refusal in the user's language (it was the Core's English sentence in
                    // every language), that sentence kept under it as the detail
                    let e = crate::error::UiError::from(e);
                    crate::tools::log_refusal(&e);
                    m.forget_pre();
                    m.st.borrow_mut().adding = false;
                    m.win.set_busy(false);
                    m.win.set_notice_magnet(false);
                    m.win.set_notice_action("".into());
                    m.win.set_notice_error(true);
                    m.win.set_notice_detail(e.message.clone().into());
                    m.win.set_notice(app::lang().s(crate::tools::command_error_key(e.kind)).into());
                }
            }
            },
        );
    }

    /// Cancel or the window's close: when bytes were downloaded ahead, the
    /// first asks whether to delete them; the second closes. True once closed.
    fn request_close(&self) -> bool {
        // round 98 (A12): not while the download is being made, by the title bar's X, Alt+F4 or Escape either
        // (Cancel is disabled then): closed, the answer found no window, so the Progress window never opened
        // and a ticked "Always download from this site" was not saved
        if self.win.get_busy() {
            return false;
        }
        let (has, bytes, asked) = {
            let st = self.st.borrow();
            (st.pre.is_some(), st.pre_bytes, st.confirm)
        };
        if has && bytes > 0 && !asked {
            self.st.borrow_mut().confirm = true;
            let t = app::lang();
            self.win.set_confirm_text(t.t("add.pre.confirm", &[("done", t.bytes(bytes).into())]).into());
            return false;
        }
        self.close();
        true
    }

    /// Start downloading now, when the user turned that on (RC2 issue 12).
    /// A refusal (off, a quota, no room, too many) changes nothing here.
    fn begin_pre(self: &Rc<Self>, url: String, seq: u64, info: &ProbeInfo) {
        if self.st.borrow().pre.is_some() || self.st.borrow().handed_over {
            return;
        }
        let mut req = self.request(false);
        if req.url != url {
            return;
        }
        req.size_hint = info.size;
        let sum = req.checksum.as_ref().map(|c| c.value.clone());
        let me = Rc::downgrade(self);
        self.st.borrow_mut().pre_pending = true;
        app::spawn(
            async move {
                match app::core().begin_predownload(req).await {
                    Ok(id) => Some(id),
                    Err(e) => {
                        tracing::debug!(error = %e, "not downloading ahead");
                        None
                    }
                }
            },
            move |id| {
                let window = me.upgrade();
                if let Some(m) = &window {
                    m.st.borrow_mut().pre_pending = false;
                }
                let current = window.clone().filter(|m| {
                    let st = m.st.borrow();
                    st.seq == seq && st.pre.is_none() && !st.handed_over && m.win.window().is_visible()
                });
                match (id, current) {
                    (Some(id), Some(m)) => {
                        {
                            let mut st = m.st.borrow_mut();
                            st.pre = Some(id);
                            st.pre_url = Some(url);
                            st.pre_sum = sum;
                        }
                        let w = Rc::downgrade(&m);
                        m.pre_timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), move || {
                            if let Some(m) = w.upgrade() {
                                m.poll_pre();
                            }
                        });
                        m.poll_pre();
                    }
                    // The window moved on meanwhile: nothing of it is kept.
                    (Some(id), None) => discard(id),
                    (None, _) => {}
                }
                if let Some(m) = window {
                    let pending = m.st.borrow_mut().pending_add.take();
                    if let Some(now) = pending {
                        m.add(now);
                    }
                }
            },
        );
    }

    fn poll_pre(self: &Rc<Self>) {
        let Some(id) = self.st.borrow().pre else {
            self.pre_timer.stop();
            return;
        };
        let me = Rc::downgrade(self);
        app::spawn(async move { app::core().predownload_status(id).await }, move |s| {
            let Some(m) = me.upgrade() else { return };
            if m.st.borrow().pre != Some(id) {
                return;
            }
            match s {
                Some(s) => m.show_pre(&s),
                None => m.forget_pre(),
            }
        });
    }

    /// What is in, truthfully: the staged bytes the Core counts, never more.
    fn show_pre(&self, s: &PreDownloadStatus) {
        let t = app::lang();
        let done = t.bytes(s.downloaded_bytes);
        self.st.borrow_mut().pre_bytes = s.downloaded_bytes;
        let stopped = matches!(s.state, DownloadState::Failed | DownloadState::Cancelled | DownloadState::Paused | DownloadState::Queued);
        let (state, text) = if s.transfer_done {
            (2, t.t("add.pre.done", &[("done", done.into())]))
        } else if stopped {
            (3, t.t("add.pre.stopped", &[("done", done.into())]))
        } else {
            match s.total_bytes.filter(|n| *n > 0) {
                Some(total) => (1, t.t("add.pre.running", &[("done", done.into()), ("total", t.bytes(total).into()), ("speed", t.speed(s.speed_bps).into())])),
                None => (1, t.t("add.pre.runningUnknown", &[("done", done.into()), ("speed", t.speed(s.speed_bps).into())])),
            }
        };
        let fraction = s.total_bytes.filter(|n| *n > 0).map(|n| (s.downloaded_bytes as f64 / n as f64).min(1.0) as f32).unwrap_or(-1.0);
        self.win.set_pre_state(state);
        self.win.set_pre_text(text.into());
        self.win.set_pre_note(t.s("add.pre.note").into());
        self.win.set_pre_fraction(fraction);
        if self.st.borrow().confirm {
            self.win.set_confirm_text(t.t("add.pre.confirm", &[("done", t.bytes(s.downloaded_bytes).into())]).into());
        }
    }

    /// This window no longer has a pre-download (the Core let it go).
    fn forget_pre(&self) {
        self.pre_timer.stop();
        {
            let mut st = self.st.borrow_mut();
            st.pre = None;
            st.pre_url = None;
            st.pre_bytes = 0;
            st.confirm = false;
        }
        self.win.set_pre_state(0);
        self.win.set_confirm_text("".into());
    }

    /// Stop this window's pre-download and delete what it staged.
    fn drop_pre(&self) {
        let id = self.st.borrow().pre;
        self.forget_pre();
        if let Some(id) = id {
            discard(id);
        }
    }

    fn close(&self) {
        if !self.st.borrow().handed_over {
            self.release_probe();
        }
        self.drop_pre();
        let _ = self.win.hide();
        let me = self as *const AddCtl;
        OPEN.with(|o| o.borrow_mut().retain(|c| !std::ptr::eq(Rc::as_ptr(c), me)));
    }
}

/// The notice for a link that is already in the list (round 98, A3).
pub fn existing_key(completed: bool) -> &'static str {
    if completed {
        "duplicate.bodyCompleted"
    } else {
        "duplicate.bodyInProgress"
    }
}

/// Delete a pre-download in the background; a clean-up that left anything
/// says so (the next start's sweep removes it).
fn discard(id: DownloadId) {
    app::spawn(async move { app::core().discard_predownload(id).await }, |r| {
        if let Ok(c) = r {
            if !c.left_behind.is_empty() {
                tracing::warn!(left = ?c.left_behind, "a pre-download's staged data could not all be deleted");
                crate::windows::in_app_toast(app::lang().s("add.pre.cleanupFailed"), String::new(), crate::notice::NoticeKind::Warn, None, |_| {});
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A browser's cookie goes only with a link on the origin it was sent for:
    /// the link edited to another site, or to plain http, takes none of it.
    /// N2: what is typed for a checksum is a digest, nothing, or refused:
    /// never passed over.
    #[test]
    fn a_checksum_is_a_digest_or_nothing() {
        let sum = "AB".repeat(32);
        assert_eq!(super::sha256_given(""), Ok(None));
        assert_eq!(super::sha256_given("  \t"), Ok(None));
        assert_eq!(super::sha256_given(&format!(" {sum} ")), Ok(Some(sum.to_lowercase())));
        for wrong in ["abc", &sum[1..], &format!("{sum}0"), &"zz".repeat(32), &"ab ".repeat(21)] {
            assert_eq!(super::sha256_given(wrong), Err(()), "{wrong}");
        }
    }

    #[test]
    fn what_the_browser_sent_stays_with_its_origin() {
        let ctx = ProbeContext { referrer: Some("https://files.example/page".into()), cookie: Some("sid=1".into()), user_agent: Some("UA".into()) };
        let held = origin("https://files.example/a.zip").map(|o| (o, ctx.clone()));
        assert_eq!(scoped("https://files.example/b.zip?x=1", &held), Some(ctx.clone()));
        assert_eq!(scoped(" https://FILES.example:443/c ", &held), Some(ctx));
        for other in ["https://evil.example/a.zip", "http://files.example/a.zip", "https://files.example:8443/a.zip", "https://sub.files.example/a.zip", "not a link"] {
            assert_eq!(scoped(other, &held), None, "{other}");
        }
        assert_eq!(scoped("https://files.example/a.zip", &None), None);
        assert_eq!(origin("ftp://files.example/a"), None);
    }

    /// Batch 3 review: quick download is set up from Add Download, as in the
    /// WebView2 app: offered for a link the browser sent, on an https site
    /// named by name, never for one the user typed or edited to elsewhere.
    #[test]
    fn quick_download_is_offered_for_the_browsers_https_site_only() {
        let ctx = ProbeContext { referrer: None, cookie: Some("sid=1".into()), user_agent: None };
        let from = |link: &str| origin(link).map(|o| (o, ctx.clone()));
        let none: Vec<String> = vec![];
        let held = from("https://Files.Example/a.zip");
        assert_eq!(trust_offer("https://files.example/a.zip", &held, &none).as_deref(), Some("files.example"));
        assert_eq!(trust_offer(" https://files.example/b.zip ", &held, &none).as_deref(), Some("files.example"), "another file of the same origin");
        // typed, not from the browser
        assert_eq!(trust_offer("https://files.example/a.zip", &None, &none), None);
        // edited to another site, or to plain http
        for other in ["https://evil.example/a.zip", "http://files.example/a.zip", "https://files.example:8443/a.zip"] {
            assert_eq!(trust_offer(other, &held, &none), None, "{other}");
        }
        // plain http, an address, a user name: never a quick-download site
        for link in ["http://plain.example/a.zip", "https://10.0.0.2/a.zip", "https://[::1]/a.zip", "https://u:p@files.example/a.zip"] {
            assert_eq!(trust_offer(link, &from(link), &none), None, "{link}");
        }
        // already trusted, or no room left
        assert_eq!(trust_offer("https://files.example/a.zip", &held, &["files.example".to_string()]), None);
        let full: Vec<String> = (0..QUICK_SITES_MAX).map(|i| format!("s{i}.example")).collect();
        assert_eq!(trust_offer("https://files.example/a.zip", &held, &full), None);
        let long = format!("https://{}.example/a.zip", "a".repeat(QUICK_SITE_LEN));
        assert_eq!(trust_offer(&long, &from(&long), &none), None, "a name the list cannot keep");
        // the list a trusted site makes is one the preferences accept, at the most it can hold
        let almost: Vec<String> = (0..QUICK_SITES_MAX - 1).map(|i| format!("s{i}.example")).collect();
        let site = trust_offer("https://files.example/a.zip", &held, &almost).expect("room for one more");
        let list = with_site(&almost, &site);
        assert_eq!(list.len(), QUICK_SITES_MAX);
        assert!(crate::prefs::valid("quickDownloadSites", &serde_json::json!(list)));
        assert!(!crate::prefs::valid("quickDownloadSites", &serde_json::json!(with_site(&list, "one-more.example"))), "the limits here are the preference's");
        assert_eq!(with_site(&list, &site), list, "once");
        // its words exist in every language
        for lang in crate::i18n::SUPPORTED.iter().copied() {
            let t = crate::i18n::I18n::new(lang);
            assert!(t.has("quick.trust") && t.has("quick.trustHelp"), "{lang}");
            assert!(t.t("quick.trust", &[("site", "files.example".into())]).contains("files.example"), "{lang}");
        }
    }

    /// Batch 3 review: ticking "Always download from {site} without asking"
    /// and adding the download puts the site in `quickDownloadSites`; an
    /// unticked box, or one ticked for another site than the link's now,
    /// adds nothing.
    #[test]
    fn a_trusted_site_is_saved_once_the_download_is_added() {
        let ctx = ProbeContext { referrer: None, cookie: None, user_agent: None };
        let held = origin("https://files.example/a.zip").map(|o| (o, ctx));
        let offered = Some("files.example".to_string());
        let none: Vec<String> = vec![];
        let link = "https://files.example/a.zip";
        assert_eq!(trust_to_save(true, &offered, link, &held, &none), offered, "ticked: saved");
        assert_eq!(trust_to_save(false, &offered, link, &held, &none), None, "unticked");
        assert_eq!(trust_to_save(true, &Some("other.example".into()), link, &held, &none), None, "ticked for another site");
        assert_eq!(trust_to_save(true, &None, link, &held, &none), None, "nothing was offered");
        assert_eq!(trust_to_save(true, &offered, "https://evil.example/a.zip", &held, &none), None, "the link changed under the tick");
        // what is saved: the list with the site at its end, or nothing
        let old = vec!["a.example".to_string()];
        assert_eq!(sites_after_add(Some("files.example"), &old), Some(vec!["a.example".to_string(), "files.example".to_string()]));
        assert_eq!(sites_after_add(None, &old), None);
        // the box unticks when the site offered changes, and only then
        assert!(trust_kept(true, &offered, &offered));
        assert!(!trust_kept(true, &offered, &Some("other.example".into())));
        assert!(!trust_kept(true, &offered, &None));
        assert!(!trust_kept(false, &offered, &offered));
        // the window goes through exactly these
        let src = include_str!("add.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(code.contains("trust_to_save(self.win.get_trust(), &st.trust, link, &st.browser, &crate::bridge::quick_sites())"));
        assert!(code.contains("if !trust_kept(self.win.get_trust(), &st.trust, &site) {\n            self.win.set_trust(false);"));
        let add = &code[code.find("    fn add(self: &Rc<Self>, now: bool) {").unwrap()..];
        let add = &add[..add.find("\n    }\n").unwrap()];
        let made = add.find("Ok(id) => {").expect("once the download is made");
        let saved = add.find("if let Some(sites) = sites_after_add(trust.as_deref(), &crate::bridge::quick_sites()) {\n                        crate::windows::set_pref(\"quickDownloadSites\", serde_json::json!(sites));").expect("the list is saved");
        assert!(made < saved && add.find("let trust = self.trust_chosen(&req.url);").is_some_and(|t| t < made), "{add}");
    }

    /// Run-2 lead 1: a download made from the browser's link says the
    /// browser sent it, so the Core asks for it as a page's link; a link the
    /// user typed, or edited to another site, says nothing and is theirs.
    #[test]
    fn a_browsers_link_is_created_with_the_browser_as_its_source() {
        let src = include_str!("add.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let ofb = &code[code.find("pub fn open_from_browser(").unwrap()..];
        let ofb = &ofb[..ofb.find("\n}\n").unwrap()];
        assert!(ofb.contains("browser_source = Some(l.source());"), "{ofb}");
        let req = &code[code.find("fn request(&self, start: bool)").unwrap()..];
        let req = &req[..req.find("\n    }\n").unwrap()];
        let scoped_at = req.find("if let Some(c) = scoped(&req.url, &st.browser) {").expect("the browser's context is scoped to its origin");
        let set_at = req.find("req.source = st.browser_source.clone();").expect("the request carries the browser as its source");
        assert!(set_at > scoped_at && !req[..scoped_at].contains("req.source"), "the source goes with the browser's link only:\n{req}");
        assert!(req[scoped_at..].contains("req.started_by_user = start;"));
        // a link from elsewhere drops it with the browser's context
        let open = &code[code.find("pub fn open(url: Option<String>)").unwrap()..];
        let open = &open[..open.find("\n}\n").unwrap()];
        assert!(open.contains("browser = None;") && open.contains("browser_source = None;"), "{open}");
        // and what the browser's link carries is the source an unreviewed add gets
        let l = ReviewLink { url: "https://files.example/a.zip".into(), referrer: None, cookie: None, user_agent: None, file_name: None, browser: Some("Brave".into()), private: true };
        let s = l.source();
        assert_eq!((s.kind, s.browser.as_deref(), s.private), (voltget_app_api::DownloadSourceKind::BrowserAdd, Some("Brave"), true));
    }

    /// Audit run 3, F7: a link Add Download reads from the clipboard (its own
    /// pre-fill, the clipboard monitor's recent link, the clipboard toast) or
    /// from a file dropped on VoltGet was chosen by whoever wrote that text,
    /// a web page that set the clipboard included. Its probe ran about 350 ms
    /// later, before any confirmation, as a typed address: the Windows logon
    /// for a dotless or `localhost` host and access to this computer. Now the
    /// probe and the download carry where it came from, as a browser's link
    /// does; the same text typed or edited by the user is theirs.
    #[test]
    fn a_pasted_or_dropped_link_is_not_asked_for_as_typed() {
        let fix = |s: &str| s.replace("\r\n", "\n");
        let body = |code: &str, sig: &str, end: &str| -> String {
            let at = code.find(sig).unwrap_or_else(|| panic!("{sig}"));
            let b = &code[at..];
            b[..b.find(end).unwrap_or(b.len())].to_string()
        };
        let src = fix(include_str!("add.rs"));
        let add = src.split("#[cfg(test)]").next().unwrap();
        let open = body(add, "pub fn open(url: Option<String>)", "\n}\n");
        let clip_at = open.find("crate::shellops::clipboard_link()").expect("Add pre-fills the clipboard's link");
        assert!(open[clip_at..].contains(".pasted = Some("), "the clipboard's link is marked as the clipboard's:\n{open}");
        assert!(open[..clip_at].contains("pasted = None;"), "a link from elsewhere is not:\n{open}");
        let probe = body(add, "fn probe(self: &Rc<Self>, url: String)", "\n    }\n");
        assert!(probe.contains("pasted_source(&url, &"), "the probe asks for a pasted link as one:\n{probe}");
        let req = body(add, "fn request(&self, start: bool)", "\n    }\n");
        assert!(req.contains("pasted_source(&req.url, &st.pasted)"), "the download is made as one:\n{req}");
        let win = fix(include_str!("windows.rs"));
        let dropped = body(&win, "pub fn dropped(", "\n}\n");
        assert!(!dropped.contains("open_add(") && dropped.matches("open_add_pasted(").count() == 2, "a dropped file's link:\n{dropped}");
        let main = fix(include_str!("mainwin.rs"));
        assert!(main.contains("\"add\" => crate::windows::open_add_pasted(crate::clipboard::take_recent()),"), "toolbar Add and Ctrl+N");
        let notify = fix(include_str!("notify.rs"));
        assert!(notify.contains("u => crate::windows::open_add_pasted(u.cloned()),"), "the clipboard toast's Download");
    }

    /// F7: the clipboard's source goes with the very text read, and only it.
    #[test]
    fn only_the_text_read_from_the_clipboard_is_the_clipboards() {
        let read = Some("http://fileserver/x.zip".to_string());
        let s = pasted_source(" http://fileserver/x.zip ", &read).expect("the text read");
        assert_eq!((s.kind, s.browser, s.private), (DownloadSourceKind::Clipboard, None, false));
        assert_eq!(pasted_source("http://fileserver/y.zip", &read), None, "edited: the user's");
        assert_eq!(pasted_source("http://fileserver/x.zip", &None), None, "typed: the user's");
    }

    /// Batch 3 review: Add Download from the browser shows the page's name
    /// in Save as without the characters that would reorder it.
    #[test]
    fn the_browsers_name_reads_as_it_will_be_asked_for() {
        assert_eq!(browser_name(Some("invoice\u{202E}fdp.exe")).as_deref(), Some("invoicefdp.exe"));
        assert_eq!(browser_name(Some("  \u{2066}report.pdf\u{2069} ")).as_deref(), Some("report.pdf"));
        assert_eq!(browser_name(Some("فيلم ٢.mp4")).as_deref(), Some("فيلم ٢.mp4"), "a right-to-left name keeps its letters");
        assert_eq!(browser_name(Some(" \u{202E} ")), None, "blank once cleaned");
        assert_eq!(browser_name(None), None);
        let src = include_str!("add.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        let ofb = &code[code.find("pub fn open_from_browser(").unwrap()..];
        let ofb = &ofb[..ofb.find("\n}\n").unwrap()];
        assert!(ofb.contains("browser_name(l.file_name.as_deref())") && ofb.matches("set_save_as(").count() == 1, "{ofb}");
    }

    /// Round 97 (G6): a new link handed to the open Add Download (browser,
    /// clipboard, launch, a dropped .url) drops the name an earlier browser
    /// link gave: the new link was saved under it. The browser's own name, if
    /// it gave one, is set after (`open_from_browser` calls `open` first).
    #[test]
    fn a_new_link_in_the_open_window_drops_the_earlier_links_name() {
        let src = include_str!("add.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        let open = &code[code.find("pub fn open(url: Option<String>) {").unwrap()..];
        let reuse = &open[..open.find("        let _ = existing.win.show();").unwrap()];
        let clear = reuse.find("existing.win.set_save_as(\"\".into());").expect("the earlier name cleared");
        assert!(clear < reuse.find("existing.url_changed(u);").unwrap(), "{reuse}");
        let ofb = &code[code.find("pub fn open_from_browser(").unwrap()..];
        assert!(ofb.find("open(Some(l.url.clone()));").unwrap() < ofb.find("a.win.set_save_as(n.into());").unwrap());
    }

    // ── round 98 ──

    /// A2: Enter in the address box went straight to `add`, which had no guard: Enter held down (or Enter
    /// and a click together) made the same download twice. One press makes one download.
    #[test]
    fn one_press_makes_one_download() {
        assert_eq!(press(false, false, false), Press::Create);
        assert_eq!(press(true, false, false), Press::Ignore, "one is being made");
        assert_eq!(press(false, true, false), Press::Ignore, "a press already waits for the download ahead");
        assert_eq!(press(false, false, true), Press::Wait);
        let src = include_str!("add.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let f = &code[code.find("    fn add(self: &Rc<Self>, now: bool)").expect("add")..];
        let f = &f[..f.find("\n    }\n").unwrap()];
        assert!(f.contains("press(st.adding, st.pending_add.is_some(), st.pre_pending)"), "add asks press() first");
        let ui = include_str!("../ui/add.slint").replace("\r\n", "\n");
        assert_eq!(ui.matches("accepted => { if (root.can-add && !root.busy) { root.add(true); } }").count(), 4, "Enter in the four boxes is Download Now, when it can be");
        assert_eq!(ui.matches("accepted =>").count(), 4, "and in no other");
        assert!(!ui.contains("accepted => { root.add(true); }"), "no Enter that skips the button's own conditions");
    }

    /// A11: the notice for several links offers Batch Download with those links.
    #[test]
    fn several_links_are_found_in_what_was_pasted() {
        assert_eq!(links_in("https://a.example/1.zip\nhttp://b.example/2.zip  ftp://c.example/3"), ["https://a.example/1.zip", "http://b.example/2.zip", "ftp://c.example/3"]);
        assert_eq!(links_in("just words"), Vec::<String>::new());
        assert_eq!(links_in(" https://a.example/1.zip ").len(), 1);
    }

    /// A3: a link already in the list says so (the reference's two sentences).
    #[test]
    fn a_link_already_in_the_list_is_named() {
        for lang in ["en", "ar"] {
            let l = crate::i18n::I18n::new(lang);
            for done in [true, false] {
                let s = l.s(existing_key(done));
                assert!(!s.is_empty() && s != existing_key(done), "{lang}: {}", existing_key(done));
            }
            assert_ne!(l.s("duplicate.showExisting"), "duplicate.showExisting");
            assert_ne!(l.s("add.openInBatch"), "add.openInBatch");
        }
        let src = include_str!("add.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("find_existing(&url)"), "the list is asked about the link");
    }

    /// A4 and A12: a refusal is told in the user's language with the Core's words under it; the window
    /// does not close while the download is being made.
    #[test]
    fn a_refusal_is_told_in_the_users_language() {
        let src = include_str!("add.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(!code.contains("set_notice(e.to_string().into())"), "not the Core's English sentence as the message");
        assert!(code.contains("command_error_key(e.kind)") && code.contains("set_notice_detail(e.message.clone().into())"));
        let f = &code[code.find("fn request_close").expect("request_close")..];
        let f = &f[..f.find("\n    }\n").unwrap()];
        assert!(f.contains("get_busy()"), "closing waits for the download being made");
    }

    /// A5, A9: Escape closes the window from anywhere in it; the question Cancel asks ("Delete the 45 MB
    /// already downloaded?") has a line of its own above the buttons instead of being cut beside them.
    #[test]
    fn the_window_closes_on_escape_and_its_question_has_room() {
        let ui = include_str!("../ui/add.slint").replace("\r\n", "\n");
        assert!(ui.contains("wfs := FocusScope") && ui.contains("if (e.text == Key.Escape) { root.close-request(); return accept; }"));
        let bar = ui.find("        ButtonBar {").expect("the button bar");
        let q = ui.find("Txt { text: root.confirm-text;").expect("the question");
        assert!(q < bar, "the question is above the button bar, not in it");
        assert!(ui[q..bar].contains("wrap: word-wrap"), "and wraps");
    }
}
