// SPDX-License-Identifier: AGPL-3.0-only
//! A download waiting for a login (RC2 issue 07): the WebView2 LoginBox
//! (PropertiesWindow.tsx), in Properties › General and in the Progress window
//! while the Core holds the download in `WaitReason::Credentials`.
//!
//! The login given here becomes the download's own (`set_download_login`),
//! which the Core puts before any site login (`request_context`). "For the
//! whole site" saves it for the site (`set_site_login`) only once this
//! download has gone on with it (the Core reports it Downloading or
//! Completed: the site took it), never before: a mistyped password is then
//! sent once, by this download, and is neither saved for the site nor sent
//! by the site's other waiting downloads (batch 2 review). Refused,
//! cancelled, failed or removed first, it is not saved. A login is only ever
//! sent by the Core, to the origin that asked for it, in answer to its
//! challenge.
//!
//! Precedence: the download keeps the login given here as its own, the site
//! box ticked or not, and its own login comes before the site's. A later
//! change of the site's login (Options > Site logins) therefore does not
//! reach this download; when the site refuses its own login again, the
//! download waits and its box takes a new one. (The Core refuses to change a
//! transferring download's login, so the own copy cannot be dropped once the
//! site has it.)
//!
//! The password goes from the box to the Core and nowhere else: never logged,
//! never put in a label or a message, never shown back; the window clears its
//! box as it hands it over. Cancel empties the boxes and leaves the download
//! waiting. When the site refuses the new login too, the download waits again
//! (the Core never retries a refused login by itself) and the box says so.

use std::cell::RefCell;
use std::collections::HashMap;

use voltget_app_api::{CoreEvent, DownloadId, DownloadState, DownloadSummary, ErrorCode, LoginRequest, WaitReason};

use crate::app::{self, UiEvent};
use crate::i18n::I18n;

/// What a download waiting for a login asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    /// The host a site login would be saved for (`None`: its address has none).
    pub site: Option<String>,
    /// The proxy, not the site, refused: a download's login cannot answer that.
    pub proxy: bool,
}

/// The download waits for a login (Queued, `WaitReason::Credentials`).
pub fn wait_of(d: &DownloadSummary) -> Option<Wait> {
    if d.state != DownloadState::Queued || d.waiting != Some(WaitReason::Credentials) {
        return None;
    }
    let proxy = d.error.as_ref().is_some_and(|e| e.code == ErrorCode::ProxyAuthRejected);
    Some(Wait { site: host(&d.url), proxy })
}

fn host(u: &str) -> Option<String> {
    url::Url::parse(u).ok().and_then(|x| x.host_str().map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string())).filter(|h| !h.is_empty())
}

/// Where a download's login box stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    /// Nothing given yet (or Cancel): the box takes a login.
    #[default]
    Ready,
    /// Handed to the Core, no answer yet. `left`: the download was seen to
    /// leave the wait meanwhile (its state events can come before the answer).
    Busy { left: bool },
    /// The Core took it. `left`: the download was seen to go again.
    Sent { left: bool },
    /// It went again with the login given here, and was refused again.
    Refused,
}

/// The box's state machine, one per download (Properties and Progress share it).
#[derive(Debug, Default)]
pub struct Form {
    phase: Phase,
    /// "For the whole site" was ticked: saved for the site once this download
    /// has gone on with the login (see the module's note), else dropped.
    site: Option<SiteSave>,
    /// What the download was seen doing past the wait while the login was
    /// still on its way to the Core.
    seen: Option<Outcome>,
}

/// A login to save for a site. `Debug` shows the user name and the address,
/// never the password (`LoginRequest`'s own `Debug` redacts it).
#[derive(Debug)]
pub struct SiteSave {
    pub url: String,
    pub login: LoginRequest,
}

/// One submission: the download's own login (`set_download_login`).
/// `Debug` never shows the password.
#[derive(Debug)]
pub struct Plan {
    pub id: DownloadId,
    pub login: LoginRequest,
}

/// Where the download went after the login was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Downloading or Completed: the site took the login.
    Accepted,
    /// Failed or Cancelled: the box has nothing more to do.
    Ended,
}

impl Outcome {
    /// What a state the download changed to says of the login given.
    pub fn of(state: DownloadState) -> Option<Self> {
        match state {
            DownloadState::Downloading | DownloadState::Completed => Some(Outcome::Accepted),
            DownloadState::Failed | DownloadState::Cancelled => Some(Outcome::Ended),
            _ => None,
        }
    }
}

/// What to do with a form once the download has an outcome: drop it (its
/// work is over) and, when the site took the login, save it for the site.
#[derive(Debug, Default)]
pub struct Settled {
    pub remove: bool,
    pub save: Option<SiteSave>,
}

impl Form {
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// What the download is now (`waiting`: it waits for a login).
    pub fn observe(&mut self, waiting: bool) {
        self.phase = match (self.phase, waiting) {
            (Phase::Busy { .. }, false) => Phase::Busy { left: true },
            (Phase::Sent { .. }, false) => Phase::Sent { left: true },
            // it went with the login given here, and waits again: refused,
            // and never saved for the site
            (Phase::Sent { left: true }, true) => {
                self.site = None;
                Phase::Refused
            }
            (Phase::Refused, false) => Phase::Ready,
            (p, _) => p,
        };
    }

    /// The download reached `outcome`. Once the Core has answered for the
    /// login (not while it is still on its way), the form is done: removed,
    /// and its site login handed out to be saved when the site took it.
    pub fn settle(&mut self, outcome: Outcome) -> Settled {
        match self.phase {
            Phase::Busy { .. } => {
                self.seen = Some(outcome);
                Settled::default()
            }
            _ => Settled { remove: true, save: if outcome == Outcome::Accepted { self.site.take() } else { None } },
        }
    }

    /// The Core said the download changed state (it went again).
    pub fn went(&mut self) {
        self.phase = match self.phase {
            Phase::Busy { .. } => Phase::Busy { left: true },
            Phase::Sent { .. } => Phase::Sent { left: true },
            p => p,
        };
    }

    /// Submit: the user name trimmed, never empty; nothing while the last
    /// one is still on its way, nor for a proxy's refusal. With `for_site`
    /// (and a site to save it for) the login waits in the form, to be saved
    /// for the site once the download has gone on with it.
    pub fn submit(&mut self, d: &DownloadSummary, user: &str, password: String, for_site: bool) -> Option<Plan> {
        let wait = wait_of(d).filter(|w| !w.proxy)?;
        let user = user.trim();
        if user.is_empty() || matches!(self.phase, Phase::Busy { .. } | Phase::Sent { left: false }) {
            return None;
        }
        self.phase = Phase::Busy { left: false };
        self.seen = None;
        let login = LoginRequest { username: user.to_string(), password };
        self.site = (for_site && wait.site.is_some()).then(|| SiteSave { url: d.url.clone(), login: login.clone() });
        Some(Plan { id: d.id, login })
    }

    /// The Core's answer: taken, or refused (said as a toast; the box takes
    /// another, and nothing is saved for the site). An outcome seen while
    /// the login was on its way settles the form now.
    pub fn finish(&mut self, ok: bool) -> Settled {
        if let Phase::Busy { left } = self.phase {
            self.phase = if ok { Phase::Sent { left } } else { Phase::Ready };
            if !ok {
                self.site = None;
                self.seen = None;
            }
        }
        match self.seen.take() {
            Some(outcome) => self.settle(outcome),
            None => Settled::default(),
        }
    }

    /// Cancel: the download goes on waiting, the box takes a login again,
    /// and nothing is saved for the site. Not while the login is on its way
    /// to the Core (it cannot be called back).
    pub fn cancel(&mut self) {
        if !matches!(self.phase, Phase::Busy { .. }) {
            self.phase = Phase::Ready;
            self.site = None;
            self.seen = None;
        }
    }
}

/// A user name the box can send: something besides spaces. A window checks
/// it before it takes the password out of its box, so a submit refused for
/// it leaves the typed password where it was.
pub fn user_ok(user: &str) -> bool {
    !user.trim().is_empty()
}

/// The box as a window shows it. No field ever holds what was typed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    pub shown: bool,
    pub proxy: bool,
    pub busy: bool,
    /// Cancel can be pressed: at any time but while the login is on its way
    /// to the Core, so a box stuck on a login the Core took is never stuck.
    pub can_cancel: bool,
    /// What it is for (the proxy's refusal in its case).
    pub help: String,
    /// "Save it for everything from {site}"; empty: no site to save it for.
    pub site: String,
    /// The site refused the login given here too.
    pub note: String,
}

pub fn view(wait: Option<&Wait>, phase: Phase, t: &I18n) -> View {
    let Some(w) = wait else { return View::default() };
    View {
        shown: true,
        proxy: w.proxy,
        busy: matches!(phase, Phase::Busy { .. } | Phase::Sent { left: false }),
        can_cancel: !w.proxy && !matches!(phase, Phase::Busy { .. }),
        help: t.s(if w.proxy { "error.proxy.auth" } else { "props.login.help" }),
        site: match (&w.site, w.proxy) {
            (Some(s), false) => t.t("props.login.forSite", &[("site", t.ltr(s).as_str().into())]),
            _ => String::new(),
        },
        note: if phase == Phase::Refused && !w.proxy { t.s("props.login.refused") } else { String::new() },
    }
}

thread_local! {
    static FORMS: RefCell<HashMap<u64, Form>> = RefCell::new(HashMap::new());
}

/// Download `d`'s box as a window shows it now. A form whose download went
/// on or ended (an event missed) is settled here too: none is kept past its
/// use (batch 2 review: one used to stay for every login ever given).
pub fn current(d: &DownloadSummary, t: &I18n) -> View {
    let wait = wait_of(d);
    let (phase, save) = FORMS.with(|f| {
        let mut f = f.borrow_mut();
        let Some(form) = f.get_mut(&d.id.0) else { return (Phase::Ready, None) };
        form.observe(wait.is_some());
        let p = form.phase();
        let settled = match Outcome::of(d.state) {
            Some(o) if wait.is_none() => form.settle(o),
            _ => Settled { remove: p == Phase::Ready && wait.is_none(), save: None },
        };
        if settled.remove {
            f.remove(&d.id.0);
        }
        (if settled.remove { Phase::Ready } else { p }, settled.save)
    });
    save_for_site(save);
    view(wait.as_ref(), phase, t)
}

/// What one Core event says of a download's login form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// The download went again; with an outcome when the state says one.
    Went(Option<Outcome>),
    /// The download no longer exists.
    Removed,
}

/// The download an event is about, and what it says of its login form.
///
/// An HTTP download is reported Downloading only in its progress events:
/// the Core changes its state (`DownloadStateChanged`) to Probing when it
/// goes again with the login, and next to Completed, while the move to
/// Downloading happens inside its progress reports (batch 3 review). A
/// progress event in Downloading is therefore the site taking the login,
/// as a state change to Downloading is; without it a site login would be
/// saved only when the download completes, and never when it fails later.
pub fn seen_in(ev: &UiEvent) -> Option<(u64, Seen)> {
    match ev {
        UiEvent::Core(CoreEvent::DownloadStateChanged { id, state, .. }) if *state != DownloadState::Queued => Some((id.0, Seen::Went(Outcome::of(*state)))),
        UiEvent::Core(CoreEvent::DownloadProgress(p)) if p.state == DownloadState::Downloading => Some((p.id.0, Seen::Went(Some(Outcome::Accepted)))),
        UiEvent::Core(CoreEvent::DownloadRemoved { id }) => Some((id.0, Seen::Removed)),
        _ => None,
    }
}

/// Apply a batch of Core events to the forms; the site logins to save now.
fn apply(forms: &mut HashMap<u64, Form>, batch: &[UiEvent]) -> Vec<SiteSave> {
    let mut saves = Vec::new();
    for (id, seen) in batch.iter().filter_map(seen_in) {
        match seen {
            Seen::Removed => {
                forms.remove(&id);
            }
            Seen::Went(outcome) => {
                let Some(form) = forms.get_mut(&id) else { continue };
                form.went();
                if let Some(o) = outcome {
                    let settled = form.settle(o);
                    saves.extend(settled.save);
                    if settled.remove {
                        forms.remove(&id);
                    }
                }
            }
        }
    }
    saves
}

/// Core events: a download whose login is on its way went again; one that
/// went on with it, or ended, settles its form.
pub fn on_events(batch: &[UiEvent]) {
    let saves = FORMS.with(|f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            return Vec::new();
        }
        apply(&mut f, batch)
    });
    for s in saves {
        save_for_site(Some(s));
    }
}

/// Save a login the site took for the whole site. A refusal is said in the
/// Core's words, which never carry the password (`credentials::validate`).
fn save_for_site(save: Option<SiteSave>) {
    let Some(SiteSave { url, login }) = save else { return };
    let core = app::core();
    app::spawn(async move { core.set_site_login(&url, &login.username, &login.password).await.map(|_| ()) }, |r| {
        if let Err(e) = r {
            crate::tools::command_failed(&e.into());
        }
    });
}

/// Give download `d` the login typed in a window's box. `password` is the
/// box's text, already cleared there. `taken` runs once the Core has it (the
/// window empties its user name too). Whether it went or not, both windows
/// showing the download show its box again.
pub fn submit(d: &DownloadSummary, user: &str, password: String, for_site: bool, taken: impl FnOnce() + 'static) {
    let id = d.id.0;
    let Some(plan) = FORMS.with(|f| f.borrow_mut().entry(id).or_default().submit(d, user, password, for_site)) else { return };
    refresh(id);
    let core = app::core();
    app::spawn(
        // the download's own login now; the site's once the download has gone on with it
        async move { core.set_download_login(plan.id, Some(plan.login)).await },
        move |r| {
            let save = FORMS.with(|f| {
                let mut f = f.borrow_mut();
                let form = f.get_mut(&id)?;
                let settled = form.finish(r.is_ok());
                if settled.remove {
                    f.remove(&id);
                }
                settled.save
            });
            save_for_site(save);
            match r {
                Ok(()) => taken(),
                // the Core's words, which never carry the login (credentials::validate). Round 98 (R9): said in
                // the download's Properties window when it is open (the login may have been typed there, in front
                // of the main window), else in the main window as before
                Err(e) => crate::props::failed(id, &e.into()),
            }
            refresh(id);
        },
    );
}

/// Cancel in a window's box: the download keeps waiting.
pub fn cancel(id: u64) {
    FORMS.with(|f| {
        if let Some(form) = f.borrow_mut().get_mut(&id) {
            form.cancel();
        }
    });
    refresh(id);
}

fn refresh(id: u64) {
    crate::props::rerender(id);
    crate::progress::rerender(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "Pa55-w0rd!sekr1t";

    fn waiting(code: &str, url: &str) -> DownloadSummary {
        serde_json::from_value(serde_json::json!({
            "id": 41, "url": url, "file_name": "a.zip",
            "destination": "C:\\Users\\me\\Downloads\\a.zip", "state": "queued", "waiting": "credentials", "total_bytes": 2048,
            "downloaded_bytes": 0, "speed_bps": 0, "eta_seconds": null, "created_at_unix": 1_700_000_000,
            "error": { "kind": "auth_required", "code": code, "message": "401", "retryable": false },
            "queue_id": 0, "category": "archives", "priority": "normal", "exports": []
        }))
        .expect("a summary")
    }

    fn site() -> DownloadSummary {
        waiting("http_unauthorized", "https://files.example.com:8443/a.zip")
    }

    #[test]
    fn the_box_is_for_a_download_the_site_or_the_ftp_server_refused() {
        let w = wait_of(&site()).expect("a login wait");
        assert_eq!(w, Wait { site: Some("files.example.com".into()), proxy: false });
        let ftp = waiting("ftp_not_logged_in", "ftp://ftp.example.org/pub/a.iso");
        assert_eq!(wait_of(&ftp), Some(Wait { site: Some("ftp.example.org".into()), proxy: false }));
        // the proxy refused: no login box, the proxy's settings instead
        let proxy = waiting("proxy_auth_rejected", "https://files.example.com/a.zip");
        assert_eq!(wait_of(&proxy).map(|w| w.proxy), Some(true));
        let mut p = proxy.clone();
        assert!(Form::default().submit(&p, "alice", SECRET.into(), false).is_none(), "a proxy refusal is not answered with a site login");
        // nothing else waits for a login
        for (state, wait) in [("queued", Some("retrying")), ("queued", None), ("paused", None), ("failed", None), ("downloading", None)] {
            let mut d = site();
            d.state = serde_json::from_value(serde_json::json!(state)).unwrap();
            d.waiting = wait.map(|w| serde_json::from_value(serde_json::json!(w)).unwrap());
            assert_eq!(wait_of(&d), None, "{state} {wait:?}");
        }
        p.waiting = None;
        assert_eq!(wait_of(&p), None);
        let t = I18n::new("en");
        assert_eq!(view(None, Phase::Ready, &t), View::default(), "nothing shown");
    }

    #[test]
    fn submit_gives_the_download_its_own_login_and_keeps_the_sites_for_later() {
        let d = site();
        let mut f = Form::default();
        assert!(f.submit(&d, "   ", SECRET.into(), false).is_none(), "a user name is needed");
        assert!(!user_ok("   ") && !user_ok("") && user_ok(" alice "), "the windows check the same before they take the password");
        assert_eq!(f.phase(), Phase::Ready);
        let p = f.submit(&d, "  alice ", SECRET.into(), false).expect("a plan");
        assert_eq!(p.login.username, "alice", "trimmed");
        assert_eq!(p.login.password, SECRET, "the password as typed");
        assert_eq!(p.id, d.id);
        assert_eq!(f.phase(), Phase::Busy { left: false });
        assert!(f.submit(&d, "alice", SECRET.into(), false).is_none(), "not twice while on its way");
        // no site box: nothing is ever saved for the site
        let s = f.finish(true);
        assert!(s.save.is_none() && !s.remove);
        let s = f.settle(Outcome::Accepted);
        assert!(s.remove && s.save.is_none());

        // an address with no host has no site to save it for
        let mut magnetish = site();
        magnetish.url = "data:,x".into();
        let mut f = Form::default();
        f.submit(&magnetish, "alice", SECRET.into(), true).expect("a plan");
        f.finish(true);
        assert!(f.settle(Outcome::Accepted).save.is_none());
    }

    /// Batch 2 review: with the site box ticked, the login is saved for the
    /// site only once this download has gone on with it. A wrong one (the
    /// download waits again) is never saved, so it wakes none of the site's
    /// other downloads and this download is not sent it a second time.
    #[test]
    fn the_site_gets_the_login_only_once_the_download_went_on_with_it() {
        let d = site();
        // taken by the Core, then the download goes on: saved for the site, the form done
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), true).expect("a plan");
        assert!(f.finish(true).save.is_none(), "nothing saved when the Core has only taken it");
        f.went();
        let s = f.settle(Outcome::Accepted);
        assert!(s.remove);
        let save = s.save.expect("saved for the site");
        assert_eq!((save.url.as_str(), save.login.username.as_str(), save.login.password.as_str()), (d.url.as_str(), "alice", SECRET));

        // the download went on before the Core's answer came back: saved with the answer
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), true).expect("a plan");
        f.went();
        let s = f.settle(Outcome::Accepted);
        assert!(!s.remove && s.save.is_none(), "on its way: nothing settled yet");
        let s = f.finish(true);
        assert!(s.remove && s.save.is_some());

        // refused again: never saved, and the box says so
        let mut f = Form::default();
        f.submit(&d, "alice", "typo".into(), true).expect("a plan");
        f.finish(true);
        f.observe(false);
        f.observe(true);
        assert_eq!(f.phase(), Phase::Refused);
        assert!(f.settle(Outcome::Accepted).save.is_none(), "a refused login is never saved for the site");

        // the Core refused to take it, Cancel, a failure: never saved
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), true).expect("a plan");
        assert!(f.finish(false).save.is_none());
        assert!(f.settle(Outcome::Accepted).save.is_none());
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), true).expect("a plan");
        f.finish(true);
        f.cancel();
        assert!(f.settle(Outcome::Accepted).save.is_none());
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), true).expect("a plan");
        f.finish(true);
        let s = f.settle(Outcome::Ended);
        assert!(s.remove && s.save.is_none());
        // only Downloading and Completed say the site took it
        assert_eq!(Outcome::of(DownloadState::Downloading), Some(Outcome::Accepted));
        assert_eq!(Outcome::of(DownloadState::Completed), Some(Outcome::Accepted));
        assert_eq!(Outcome::of(DownloadState::Failed), Some(Outcome::Ended));
        assert_eq!(Outcome::of(DownloadState::Cancelled), Some(Outcome::Ended));
        for s in [DownloadState::Queued, DownloadState::Probing, DownloadState::Paused, DownloadState::Verifying] {
            assert_eq!(Outcome::of(s), None, "{s:?}");
        }
    }

    fn progress(id: u64, state: &str) -> UiEvent {
        UiEvent::Core(CoreEvent::DownloadProgress(
            serde_json::from_value(serde_json::json!({
                "id": id, "state": state, "downloaded_bytes": 4096, "total_bytes": 65536, "speed_bps": 1024,
                "eta_seconds": 60, "multi_link_active": false, "per_interface": []
            }))
            .expect("a progress event"),
        ))
    }

    fn changed(id: u64, state: DownloadState) -> UiEvent {
        UiEvent::Core(CoreEvent::DownloadStateChanged { id: DownloadId(id), state, reason: None })
    }

    /// Batch 3 review: an HTTP download goes Probing, then progress events in
    /// Downloading, then Completed, with no state change to Downloading. The
    /// first progress event in Downloading saves the site's login, so the
    /// site's other downloads wake while this one transfers, and a later
    /// failure or cancel no longer loses it.
    #[test]
    fn a_progress_event_in_downloading_saves_the_sites_login_at_once() {
        let d = site();
        let mut forms = HashMap::new();
        forms.entry(d.id.0).or_insert_with(Form::default).submit(&d, "alice", SECRET.into(), true).expect("a plan");
        assert!(forms.get_mut(&d.id.0).unwrap().finish(true).save.is_none());
        // it goes again with the login: probing says nothing of the site yet
        assert!(apply(&mut forms, &[changed(d.id.0, DownloadState::Probing), progress(d.id.0, "probing")]).is_empty());
        assert_eq!(forms[&d.id.0].phase(), Phase::Sent { left: true });
        // another download's progress is not this one's
        assert!(apply(&mut forms, &[progress(d.id.0 + 1, "downloading")]).is_empty());
        let saves = apply(&mut forms, &[progress(d.id.0, "downloading"), progress(d.id.0, "downloading")]);
        assert_eq!(saves.len(), 1, "saved once, on the first progress event in Downloading");
        assert_eq!((saves[0].url.as_str(), saves[0].login.username.as_str()), (d.url.as_str(), "alice"));
        assert!(!forms.contains_key(&d.id.0), "the form, and the password it held, are gone");
        // a later failure has nothing left to drop
        assert!(apply(&mut forms, &[changed(d.id.0, DownloadState::Failed)]).is_empty());

        // a progress event before the Core's answer: saved with the answer, as a state change is
        let mut forms = HashMap::new();
        forms.entry(d.id.0).or_insert_with(Form::default).submit(&d, "alice", SECRET.into(), true).expect("a plan");
        assert!(apply(&mut forms, &[progress(d.id.0, "downloading")]).is_empty(), "on its way: nothing settled yet");
        assert!(forms.get_mut(&d.id.0).unwrap().finish(true).save.is_some());

        // refused again (it waits once more): a stray progress event saves nothing
        let mut forms = HashMap::new();
        let f = forms.entry(d.id.0).or_insert_with(Form::default);
        f.submit(&d, "alice", "typo".into(), true).expect("a plan");
        f.finish(true);
        f.observe(false);
        f.observe(true);
        assert!(apply(&mut forms, &[progress(d.id.0, "downloading")]).is_empty());

        // removed: the form goes with it
        let mut forms = HashMap::new();
        forms.entry(d.id.0).or_insert_with(Form::default).submit(&d, "alice", SECRET.into(), true).expect("a plan");
        assert!(apply(&mut forms, &[UiEvent::Core(CoreEvent::DownloadRemoved { id: d.id })]).is_empty());
        assert!(forms.is_empty());

        // what each event says
        assert_eq!(seen_in(&progress(7, "downloading")), Some((7, Seen::Went(Some(Outcome::Accepted)))));
        for s in ["queued", "probing", "paused", "verifying"] {
            assert_eq!(seen_in(&progress(7, s)), None, "{s}");
        }
        assert_eq!(seen_in(&changed(7, DownloadState::Queued)), None, "back in the wait is not going");
        assert_eq!(seen_in(&changed(7, DownloadState::Probing)), Some((7, Seen::Went(None))));
        assert_eq!(seen_in(&changed(7, DownloadState::Completed)), Some((7, Seen::Went(Some(Outcome::Accepted)))));
        assert_eq!(seen_in(&changed(7, DownloadState::Cancelled)), Some((7, Seen::Went(Some(Outcome::Ended)))));
        assert_eq!(seen_in(&UiEvent::Desync), None);
    }

    /// Batch 2 review: Cancel is never stuck. While the Core holds a login
    /// it took and the download has not been seen going (`Sent{left:false}`),
    /// the fields wait but Cancel works; only while the login is on its way
    /// is it disabled (it cannot be called back).
    #[test]
    fn cancel_is_reachable_whenever_the_login_is_not_on_its_way() {
        let t = I18n::new("en");
        let d = site();
        let w = wait_of(&d);
        assert!(view(w.as_ref(), Phase::Ready, &t).can_cancel);
        assert!(!view(w.as_ref(), Phase::Busy { left: false }, &t).can_cancel);
        assert!(!view(w.as_ref(), Phase::Busy { left: true }, &t).can_cancel);
        let stuck = view(w.as_ref(), Phase::Sent { left: false }, &t);
        assert!(stuck.busy && stuck.can_cancel, "stuck on a login the Core took: Cancel frees the box");
        assert!(view(w.as_ref(), Phase::Refused, &t).can_cancel);
        let proxy = waiting("proxy_auth_rejected", "https://files.example.com/a.zip");
        assert!(!view(wait_of(&proxy).as_ref(), Phase::Ready, &t).can_cancel, "the proxy's box has no Cancel");
        // both windows enable Cancel by it, not by busy
        for (file, src) in [("props.slint", include_str!("../ui/props.slint")), ("progress.slint", include_str!("../ui/progress.slint"))] {
            assert!(src.contains("in property <bool> login-can-cancel;"), "{file}");
            assert!(src.contains("enabled: root.login-can-cancel;"), "{file}");
        }
    }

    /// Batch 2 review: a form is dropped once its download went on or ended,
    /// so none is kept per login ever given, and a later wait of the same
    /// download is not called "refused too".
    #[test]
    fn a_form_is_dropped_once_its_download_went_on_or_ended() {
        for outcome in [Outcome::Accepted, Outcome::Ended] {
            let d = site();
            let mut f = Form::default();
            f.submit(&d, "alice", SECRET.into(), false).expect("a plan");
            f.finish(true);
            f.went();
            assert!(f.settle(outcome).remove, "{outcome:?}");
        }
        // still on its way: kept until the Core answers
        let d = site();
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), false).expect("a plan");
        assert!(!f.settle(Outcome::Ended).remove);
        assert!(f.finish(true).remove, "settled with the answer");
        assert!(f.finish(false).save.is_none());
    }

    #[test]
    fn a_refused_login_comes_back_to_the_box_with_a_clear_message() {
        let t = I18n::new("en");
        let d = site();
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), false).expect("a plan");
        assert!(view(wait_of(&d).as_ref(), f.phase(), &t).busy, "the box waits for the Core");
        f.finish(true);
        // the store has not caught up yet: still the old summary, nothing refused
        f.observe(true);
        assert_eq!(f.phase(), Phase::Sent { left: false });
        assert!(view(wait_of(&d).as_ref(), f.phase(), &t).busy);
        // it goes again…
        f.observe(false);
        assert_eq!(f.phase(), Phase::Sent { left: true });
        // …and the site refuses it too: it waits again, and the box says so
        f.observe(true);
        assert_eq!(f.phase(), Phase::Refused);
        let v = view(wait_of(&d).as_ref(), f.phase(), &t);
        assert!(v.shown && !v.busy);
        assert_eq!(v.note, t.s("props.login.refused"));
        assert!(!v.note.is_empty() && v.note != "props.login.refused");
        // another try from the refused box
        assert!(f.submit(&d, "alice", SECRET.into(), false).is_some());
    }

    #[test]
    fn a_refusal_faster_than_the_list_is_still_seen() {
        // the download went and waited again before the Core's answer came back:
        // its state events say it went, though every summary read says "waiting"
        let d = site();
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), false).expect("a plan");
        f.went();
        f.finish(true);
        assert_eq!(f.phase(), Phase::Sent { left: true });
        f.observe(true);
        assert_eq!(f.phase(), Phase::Refused);
    }

    #[test]
    fn a_core_refusal_or_cancel_leaves_it_waiting_and_the_box_ready() {
        let d = site();
        let mut f = Form::default();
        f.submit(&d, "alice", SECRET.into(), false).expect("a plan");
        f.finish(false);
        assert_eq!(f.phase(), Phase::Ready);
        f.submit(&d, "alice", SECRET.into(), false).expect("a plan");
        f.cancel();
        assert_eq!(f.phase(), Phase::Busy { left: false }, "on its way: Cancel cannot call it back");
        f.finish(true);
        f.cancel();
        assert_eq!(f.phase(), Phase::Ready, "a box stuck on a login already taken can be used again");
        // the download went on and finished: the box is gone
        f.submit(&d, "alice", SECRET.into(), false).expect("a plan");
        f.finish(true);
        f.observe(false);
        f.observe(false);
        assert_eq!(f.phase(), Phase::Sent { left: true });
        assert!(!view(None, f.phase(), &I18n::new("en")).shown);
    }

    #[test]
    fn the_password_never_reaches_a_label_a_message_or_a_debug_line() {
        let d = site();
        for lang in ["en", "ar", "fa", "de"] {
            let t = I18n::new(lang);
            let mut f = Form::default();
            let plan = f.submit(&d, "alice", SECRET.into(), true).expect("a plan");
            // the form holds the login to save for the site: its Debug redacts it too
            let dbg = format!("{plan:?} {f:?} {:?}", plan.login);
            assert!(!dbg.contains(SECRET), "{lang}: {dbg}");
            assert!(dbg.contains("alice"));
            for phase in [Phase::Ready, Phase::Busy { left: false }, Phase::Sent { left: true }, Phase::Refused] {
                let v = view(wait_of(&d).as_ref(), phase, &t);
                let all = format!("{v:?}");
                assert!(!all.contains(SECRET), "{lang} {phase:?}: {all}");
            }
        }
        // this module neither logs nor prints anything (the toast of a refusal is the Core's words)
        let src = include_str!("login.rs");
        let code = src.split("#[cfg(test)]").next().expect("the module's code");
        for banned in ["tracing::", "log::", "println!", "eprintln!", "dbg!", "format!(\"{plan"] {
            assert!(!code.contains(banned), "login.rs must not use {banned}");
        }
    }

    /// Batch 2 review: a refusal goes through `tools::command_failed`, which
    /// logs the Core's message. Run through it with a capturing subscriber:
    /// what the Core says of a refused login is logged as given.
    ///
    /// This test only shows the logging path adds nothing of its own; the
    /// message fed in here never held the password, so it cannot prove the
    /// password stays out (batch 3 review). That guarantee is the app-api
    /// test `a_login_the_core_refuses_is_never_repeated_in_its_answer`, which
    /// sends real passwords to both calls (`set_download_login`,
    /// `set_site_login`) and checks every refusal they answer.
    #[test]
    fn a_refusal_logged_by_command_failed_never_carries_the_password() {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let writer = sink.clone();
        let sub = tracing_subscriber::fmt().with_writer(move || writer.clone()).with_ansi(false).finish();
        // the Core's refusal of a login with a line break in its password, as set_download_login and set_site_login answer
        let refused = voltget_app_api::CoreApiError::InvalidRequest("a password must not contain a line break".into());
        tracing::subscriber::with_default(sub, || crate::tools::log_refusal(&refused.into()));
        let logged = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("command refused") && logged.contains("line break"), "{logged}");
        assert!(!logged.contains(SECRET), "{logged}");
    }

    #[test]
    fn the_box_speaks_every_language_and_isolates_the_site() {
        let d = site();
        for lang in crate::i18n::SUPPORTED.iter().copied() {
            let t = I18n::new(lang);
            for key in ["props.login.title", "props.login.help", "props.login.user", "props.login.password", "props.login.forSite", "props.login.submit", "props.login.refused"] {
                assert!(t.has(key), "{lang}: {key}");
                assert_ne!(t.s(key), key, "{lang}: {key}");
            }
            let v = view(wait_of(&d).as_ref(), Phase::Refused, &t);
            assert!(v.site.contains("files.example.com"), "{lang}: {}", v.site);
            if t.rtl() {
                assert!(v.site.contains("\u{2066}files.example.com\u{2069}"), "{lang}: the host reads left to right");
            }
        }
    }

    #[test]
    fn both_windows_hand_the_password_over_and_clear_it_at_once() {
        for (file, src) in [("props.rs", include_str!("props.rs")), ("progress.rs", include_str!("progress.rs"))] {
            let at = src.find("get_login_pass()").unwrap_or_else(|| panic!("{file} reads the password box"));
            // a user name of spaces is refused first: the typed password stays in its box (batch 2 review)
            let check = src.find("crate::login::user_ok(").unwrap_or_else(|| panic!("{file} checks the user name"));
            assert!(check < at, "{file}: the user name is checked before the password leaves its box");
            let after = &src[at..];
            let clear = after.find("set_login_pass(").unwrap_or_else(|| panic!("{file} clears the password box"));
            let hand = after.find("crate::login::submit(").unwrap_or_else(|| panic!("{file} hands it to the Core"));
            assert!(clear < hand, "{file}: the box is cleared before the login goes to the Core");
        }
        for (file, src) in [("props.slint", include_str!("../ui/props.slint")), ("progress.slint", include_str!("../ui/progress.slint"))] {
            assert!(src.contains("text <=> root.login-pass;") && src.contains("input-type: InputType.password;"), "{file}: the password box is masked");
        }
        // a masked box tells assistive technology nothing of what is in it
        let w = include_str!("../ui/widgets.slint");
        assert!(w.contains("accessible-value: root.input-type == InputType.password ? \"\" : ti.text;"), "Field hides a password's value");
    }
}
