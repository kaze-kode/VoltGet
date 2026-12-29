// SPDX-License-Identifier: AGPL-3.0-only
//! E3: Refresh Download Address (main/RefreshAddressDialog.tsx, GUI-120,
//! ENG-045), in the main window. A download whose link expired continues
//! from a new link for the same file, keeping what is already downloaded.
//!
//! The Core decides, never this dialog: `check_refresh` asks the new link as
//! the download would and judges whether it is the same file; only a link
//! shown to be the same file continues (`apply_refresh`), one that cannot be
//! shown to be can only start over, and only when the user says so; one that
//! is a different file changes nothing. Whichever way the dialog closes
//! without using its link, the Core forgets the checked link
//! (`cancel_refresh`).
//!
//! The link is pasted, or taken from one the clipboard monitor offered a
//! moment ago, as in the reference; or the second way in, "Get It from the
//! Browser" (ENG-045): the bridge waits for the next link the browser sends
//! from this download's sites, and the page its link came from opens in the
//! browser for the user to click it again. That link, with what the browser
//! sent with it, is filled in and checked at once (`captured`). The button
//! is offered only while this copy listens for browsers (bridge.rs
//! `serving`): a button waiting for a link that cannot come would do nothing.

use std::cell::RefCell;

use voltget_app_api::sources::Compatibility;
use voltget_app_api::{DownloadId, DownloadSummary, ProbeContext};
use voltget_browser_bridge::ReviewLink;

use crate::app;
use crate::error::UiError;
use crate::i18n::I18n;

/// `ADDRESS`: `^(https?|ftps?|ftpes):\/\/\S+$`, case-insensitive.
pub fn is_address(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    ["http://", "https://", "ftp://", "ftps://", "ftpes://"].iter().any(|p| {
        lower.starts_with(p) && {
            let rest = &s[p.len()..];
            !rest.is_empty() && !rest.chars().any(char::is_whitespace)
        }
    })
}

/// `why`: what is wrong with the typed link, as a message key; nothing while
/// the box is empty.
pub fn why(url: &str, old: &str) -> Option<&'static str> {
    let u = url.trim();
    if u.is_empty() {
        None
    } else if u == old {
        Some("refresh.sameAddress")
    } else if !is_address(u) {
        Some("refresh.notAddress")
    } else {
        None
    }
}

/// `valid`: Check Link is offered.
pub fn valid(url: &str, old: &str) -> bool {
    let u = url.trim();
    is_address(u) && u != old
}

/// What a verdict lets the user do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Next {
    Continue,
    StartOver,
    None,
}

/// `VERDICT`: how a verdict is said, and what it lets the user do.
pub fn verdict(c: Compatibility) -> (&'static str, Next) {
    match c {
        Compatibility::SameByChecksum => ("refresh.same.checksum", Next::Continue),
        Compatibility::SameByValidator => ("refresh.same.validator", Next::Continue),
        Compatibility::SameByFingerprint => ("refresh.same.fingerprint", Next::Continue),
        Compatibility::SameBySizeAndDateConfirmed => ("refresh.same.confirmed", Next::Continue),
        Compatibility::Unproven => ("refresh.unproven", Next::StartOver),
        Compatibility::Unknown => ("refresh.unknown", Next::StartOver),
        Compatibility::Different => ("refresh.different", Next::None),
    }
}

/// `progress`: "1.2 GB of 3.4 GB downloaded", or what has arrived when the
/// size is not known.
pub fn progress(t: &I18n, done: u64, total: Option<u64>) -> String {
    match total.filter(|n| *n > 0) {
        Some(total) => t.t("refresh.progress", &[("done", t.bytes(done).into()), ("total", t.bytes(total).into())]),
        None => t.t("refresh.progressUnknown", &[("done", t.bytes(done).into())]),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Enter,
    Checking,
    Verdict(Compatibility),
    Using(Compatibility),
}

struct Open {
    serial: u64,
    id: DownloadId,
    old: String,
    file: String,
    url: String,
    step: Step,
    reason: Option<String>,
    error: String,
    // the box is given the keyboard again (the enter step after a failure)
    focus: i32,
    /// Waiting for the browser's link: whether the page it came from was opened.
    waiting: Option<bool>,
    /// "Get It from the Browser" was pressed: the bridge waits, or is being
    /// told to wait, for a link for this download.
    arming: bool,
    /// What the browser sent with its link; a link typed here has none.
    context: Option<ProbeContext>,
    /// The browser's link itself, while it is the one in the box (round 98, R10): judged another file, it can
    /// still be a download ("Add as New Download"), with what the browser sent with it.
    sent: Option<ReviewLink>,
    /// A link the browser sent while the last one was being checked: checked
    /// next, once that answer is in (never two checks of one download at once).
    next: Option<ReviewLink>,
}

/// What becomes of a link the browser sent for a Refresh (`RefreshCaptured`).
/// The bridge has already told the browser VoltGet took it (and the browser
/// cancelled its own download), so it is never dropped (batch 3 review).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Take {
    /// The dialog for that download takes it now, and checks it.
    Check,
    /// That dialog is checking a link: this one is checked next.
    Next,
    /// No dialog takes it (closed, another download's, or using its verdict):
    /// it opens Add Download, for the user to see and confirm.
    Elsewhere,
}

/// Where a link the browser sent for download `id` goes, the dialog being
/// open for `open` (its download and step) or not at all.
fn take(open: Option<(u64, Step)>, id: u64) -> Take {
    match open {
        Some((o, step)) if o == id => match step {
            Step::Enter | Step::Verdict(_) => Take::Check,
            Step::Checking => Take::Next,
            Step::Using(_) => Take::Elsewhere,
        },
        _ => Take::Elsewhere,
    }
}

/// An arming of the bridge for download `id` that came back after its dialog
/// closed: undone, unless the dialog open now is for the same download and
/// has asked for the browser's link itself (batch 3 review: the arming used
/// to stay for its three minutes, taking the site's next browser download).
fn stale_arm_undone(open: Option<(u64, bool)>, id: u64) -> bool {
    !matches!(open, Some((o, arming)) if o == id && arming)
}

thread_local! {
    static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
    static SERIAL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The primary button once a link is judged: 2 Continue, 3 Start Over; for another file, 4 Add as New Download
/// when the browser sent the link, else none (0). Round 98 (R10): the browser was already told VoltGet took the
/// link and cancelled its own download, and the only button was Close, so the file was lost
/// (RefreshAddressDialog.tsx `addNew`).
pub fn judged_button(next: Next, from_browser: bool) -> i32 {
    match next {
        Next::Continue => 2,
        Next::StartOver => 3,
        Next::None if from_browser => 4,
        Next::None => 0,
    }
}

/// The dialog's primary button: 0 none, 1 Check Link, 2 Continue, 3 Start Over, 4 Add as New Download.
fn view(o: &Open) -> crate::RefreshView {
    let t = app::lang();
    let busy = matches!(o.step, Step::Checking | Step::Using(_));
    let shown = match o.step {
        Step::Verdict(c) | Step::Using(c) => Some(verdict(c)),
        _ => None,
    };
    let problem = if !o.error.is_empty() { o.error.clone() } else { why(&o.url, &o.old).map(|k| t.s(k)).unwrap_or_default() };
    let primary = match o.step {
        Step::Enter | Step::Checking => 1,
        Step::Verdict(_) | Step::Using(_) => shown.map_or(0, |v| judged_button(v.1, o.sent.is_some())),
    };
    crate::RefreshView {
        shown: true,
        title: t.s("refresh.title").into(),
        file: o.file.clone().into(),
        help: t.s("refresh.help").into(),
        label: t.s("refresh.newLink").into(),
        url: o.url.clone().into(),
        editable: !busy && !matches!(o.step, Step::Verdict(_)),
        focus: o.focus,
        old: format!("{} \u{2066}{}\u{2069}", t.s("refresh.oldLink"), o.old).into(),
        problem: problem.into(),
        checking: if o.step == Step::Checking { t.s("refresh.checking").into() } else { "".into() },
        verdict: shown.map(|v| t.s(v.0)).unwrap_or_default().into(),
        verdict_kind: match shown.map(|v| v.1) {
            Some(Next::Continue) => 0,
            Some(Next::StartOver) => 1,
            _ => 2,
        },
        reason: if matches!(o.step, Step::Verdict(_)) { o.reason.clone().unwrap_or_default().into() } else { "".into() },
        busy,
        cancel: t.s(if primary == 0 && shown.is_some() { "common.close" } else { "common.cancel" }).into(),
        primary,
        primary_text: match primary {
            1 => t.s("refresh.check"),
            2 => t.s("refresh.continue"),
            3 => t.s("refresh.startOver"),
            4 => t.s("refresh.addNew"),
            _ => String::new(),
        }
        .into(),
        can_primary: !busy && (primary != 1 || valid(&o.url, &o.old)),
        browser: if o.step == Step::Enter && crate::bridge::serving() { t.s("refresh.fromBrowser") } else { String::new() }.into(),
        waiting: match (o.step, o.waiting) {
            (Step::Enter, Some(true)) => t.s("refresh.waitingBrowser"),
            (Step::Enter, Some(false)) => t.s("refresh.waitingNoPage"),
            _ => String::new(),
        }
        .into(),
        captured: if o.context.is_some() && o.step != Step::Enter { t.s("refresh.captured") } else { String::new() }.into(),
    }
}

fn render(o: &Open) {
    if let Some(m) = crate::windows::main() {
        m.win.set_refresh(view(o));
    }
}

/// Opens the dialog for `d` over the main window. The box starts with a link
/// the clipboard monitor offered a moment ago, unless it is the old one.
pub fn open(d: &DownloadSummary) {
    let t = app::lang();
    let serial = SERIAL.with(|s| {
        s.set(s.get() + 1);
        s.get()
    });
    let url = crate::clipboard::take_recent().filter(|u| *u != d.url).unwrap_or_default();
    let name = &d.file_name;
    let o = Open {
        serial,
        id: d.id,
        old: d.url.clone(),
        // <bdi>{name}</bdi> · {progress}: the name keeps its own direction
        file: format!("\u{2068}{name}\u{2069} · {}", progress(&t, d.downloaded_bytes, d.total_bytes)),
        url,
        step: Step::Enter,
        reason: None,
        error: String::new(),
        focus: 0,
        waiting: None,
        arming: false,
        context: None,
        sent: None,
        next: None,
    };
    render(&o);
    OPEN.with(|x| *x.borrow_mut() = Some(o));
}

fn with(f: impl FnOnce(&mut Open)) {
    OPEN.with(|x| {
        if let Some(o) = x.borrow_mut().as_mut() {
            f(o);
            render(o);
        }
    });
}

/// The box changed: a link typed here is the user's own.
pub fn edited(text: &str) {
    with(|o| {
        o.error.clear();
        // a link typed here is the user's own: nothing the browser sent goes with it
        if o.url != text {
            o.context = None;
            o.sent = None;
        }
        o.url = text.to_string();
    });
}

/// "Get It from the Browser": the bridge takes the next link the browser
/// sends from this download's sites as its new link, and the page the link
/// came from opens in the browser, when VoltGet knows it.
fn from_browser() {
    let Some(b) = crate::bridge::service() else { return };
    let mut go = None;
    with(|o| {
        if o.step == Step::Enter {
            o.error.clear();
            o.arming = true;
            go = Some((o.serial, o.id));
        }
    });
    let Some((serial, id)) = go else { return };
    let core = app::core();
    let bridge = b.clone();
    app::spawn(
        async move {
            b.arm_refresh(id.0).await?;
            Ok::<_, voltget_app_api::CoreApiError>(core.refresh_page(id).await)
        },
        move |r| {
            let mut gone = true;
            with(|o| {
                if o.serial != serial {
                    return;
                }
                gone = false;
                match r {
                    Ok(page) => {
                        o.waiting = Some(page.as_deref().is_some_and(crate::shellops::open_web_page));
                    }
                    Err(e) => {
                        o.arming = false;
                        o.error = failed(&UiError::from(e));
                    }
                }
            });
            // the dialog closed while the bridge was being told to wait: it waits for nothing
            if gone && stale_arm_undone(OPEN.with(|x| x.borrow().as_ref().map(|o| (o.id.0, o.arming))), id.0) {
                bridge.disarm_refresh(id.0);
            }
        },
    );
}

/// The link the browser sent for download `id` (`RefreshCaptured`): filled
/// in, with what the browser sent with it, and checked at once (after the
/// link being checked, when one is). A link no dialog waits for opens Add
/// Download instead: the browser has already left it to VoltGet.
pub fn captured(id: u64, link: ReviewLink) {
    match take(OPEN.with(|x| x.borrow().as_ref().map(|o| (o.id.0, o.step))), id) {
        Take::Check => {
            fill(link);
            check();
        }
        Take::Next => with(|o| o.next = Some(link)),
        Take::Elsewhere => {
            tracing::info!(id, "a browser link came for a Refresh Download Address that is not waiting for it; it goes to Add Download");
            crate::windows::show_main();
            crate::add::open_from_browser(link);
        }
    }
}

/// The browser's link in the box, with what the browser sent with it.
fn fill(link: ReviewLink) {
    with(|o| {
        o.url = link.url.clone();
        o.context = Some(crate::bridge::context_of(&link));
        o.sent = Some(link.clone());
        o.waiting = None;
        o.step = Step::Enter;
        o.error.clear();
    });
}

fn close(o: Open, cancel: bool) {
    if let Some(m) = crate::windows::main() {
        m.win.set_refresh(Default::default());
    }
    if cancel {
        app::core().cancel_refresh(o.id);
    }
    // the browser's links are new downloads again: always (the bridge forgets
    // only its own download's wait), as RefreshAddressDialog.tsx does, so an
    // arming still on its way when the dialog closed is not left behind
    if let Some(b) = crate::bridge::service() {
        b.disarm_refresh(o.id.0);
    }
    // a link the browser sent while one was being checked is not lost
    if let Some(link) = o.next {
        crate::windows::show_main();
        crate::add::open_from_browser(link);
    }
}

fn check() {
    let mut go = None;
    with(|o| {
        if o.step == Step::Enter && valid(&o.url, &o.old) {
            o.error.clear();
            o.step = Step::Checking;
            o.waiting = None;
            go = Some((o.serial, o.id, o.url.trim().to_string(), o.context.clone()));
        }
    });
    let Some((serial, id, url, context)) = go else { return };
    app::spawn(async move { app::core().check_refresh(id, &url, context).await }, move |r| {
        let mut next = None;
        with(|o| {
            if o.serial != serial {
                return;
            }
            match r {
                Ok(c) => {
                    o.step = Step::Verdict(c.compatibility);
                    o.reason = c.reason;
                }
                Err(e) => {
                    o.error = failed(&UiError::from(e));
                    o.step = Step::Enter;
                    o.focus += 1;
                }
            }
            next = o.next.take();
        });
        // the browser sent another link meanwhile: that one is checked now
        if let Some(link) = next {
            fill(link);
            check();
        }
    });
}

/// `commandError(e, t).text`: the refusal in the user's language.
fn failed(e: &UiError) -> String {
    tracing::warn!(kind = e.kind, error = %e.message, "refresh refused");
    app::lang().s(crate::tools::command_error_key(e.kind))
}

fn use_link(restart: bool) {
    let mut go = None;
    with(|o| {
        if let Step::Verdict(c) = o.step {
            o.step = Step::Using(c);
            go = Some((o.serial, o.id, c));
        }
    });
    let Some((serial, id, c)) = go else { return };
    app::spawn(async move { app::core().apply_refresh(id, restart).await }, move |r| match r {
        Ok(()) => {
            let o = OPEN.with(|x| x.borrow_mut().take_if(|o| o.serial == serial));
            if let Some(o) = o {
                close(o, false);
            }
            let t = app::lang();
            crate::windows::in_app_toast(t.s(if restart { "refresh.doneOver" } else { "refresh.doneKept" }), String::new(), crate::notice::NoticeKind::Success, None, |_| {});
        }
        Err(e) => with(|o| {
            if o.serial == serial {
                o.error = failed(&UiError::from(e));
                o.step = Step::Verdict(c);
            }
        }),
    });
}

/// "Add as New Download": the browser's link, judged another file, goes to Add Download with what the browser
/// sent with it, and this dialog closes (the download's own address is not changed).
fn add_new() {
    let Some(o) = OPEN.with(|x| x.borrow_mut().take_if(|o| o.sent.is_some())) else { return };
    let link = o.sent.clone();
    close(o, true);
    if let Some(link) = link {
        crate::windows::show_main();
        crate::add::open_from_browser(link);
    }
}

/// "check" (the button, Enter in the box), "use" (the verdict's button),
/// "cancel" (the button, Escape, the backdrop). Nothing closes the dialog
/// while it is checking or using a link.
pub fn answer(a: &str) {
    let step = OPEN.with(|x| x.borrow().as_ref().map(|o| o.step));
    let Some(step) = step else { return };
    match a {
        "check" => check(),
        "browser" => from_browser(),
        "use" => {
            if let Step::Verdict(c) = step {
                match verdict(c).1 {
                    Next::Continue => use_link(false),
                    Next::StartOver => use_link(true),
                    Next::None => add_new(),
                }
            }
        }
        _ => {
            if matches!(step, Step::Checking | Step::Using(_)) {
                return;
            }
            if let Some(o) = OPEN.with(|x| x.borrow_mut().take()) {
                close(o, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_http_or_ftp_link_with_no_space_is_an_address() {
        for ok in ["http://a.b/x", "HTTPS://a.b/x?y=1", "ftp://h/f", "ftps://h/f", "FTPES://h/f"] {
            assert!(is_address(ok), "{ok}");
        }
        for bad in ["abc", "https://", "https://a b", "file:///c:/x", "magnet:?xt=urn", "sftp://h/f", " http://a"] {
            assert!(!is_address(bad), "{bad}");
        }
    }

    #[test]
    fn the_box_says_what_is_wrong_and_check_needs_a_new_address() {
        let old = "http://192.168.0.27:1/sample-file.zip";
        assert_eq!(why("", old), None);
        assert_eq!(why("   ", old), None);
        assert_eq!(why("abc", old), Some("refresh.notAddress"));
        assert_eq!(why(&format!(" {old} "), old), Some("refresh.sameAddress"));
        assert_eq!(why("http://192.168.0.27:1/other.zip", old), None);
        assert!(!valid("", old) && !valid("abc", old) && !valid(old, old));
        assert!(valid(" http://192.168.0.27:1/other.zip ", old));
    }

    #[test]
    fn only_the_same_file_continues_and_a_different_one_changes_nothing() {
        for c in [Compatibility::SameByChecksum, Compatibility::SameByValidator, Compatibility::SameByFingerprint, Compatibility::SameBySizeAndDateConfirmed] {
            assert_eq!(verdict(c).1, Next::Continue, "{c:?}");
            assert!(c.can_resume(), "the Core resumes {c:?} too");
        }
        assert_eq!(verdict(Compatibility::Unproven).1, Next::StartOver);
        assert_eq!(verdict(Compatibility::Unknown).1, Next::StartOver);
        assert_eq!(verdict(Compatibility::Different).1, Next::None);
        // every verdict is said in every shipped language
        for loc in ["en", "ar", "fa"] {
            let t = I18n::new(loc);
            for c in [Compatibility::SameByChecksum, Compatibility::SameByValidator, Compatibility::SameByFingerprint, Compatibility::SameBySizeAndDateConfirmed, Compatibility::Unproven, Compatibility::Unknown, Compatibility::Different] {
                assert!(t.has(verdict(c).0), "{loc} {c:?}");
            }
            for k in ["refresh.title", "refresh.help", "refresh.newLink", "refresh.oldLink", "refresh.checking", "refresh.check", "refresh.continue", "refresh.startOver", "refresh.doneKept", "refresh.doneOver", "refresh.sameAddress", "refresh.notAddress", "refresh.fromBrowser", "refresh.waitingBrowser", "refresh.waitingNoPage", "refresh.captured"] {
                assert!(t.has(k), "{loc} {k}");
            }
        }
    }

    /// Batch 3 review: a link the browser sent for a Refresh is never
    /// dropped (the browser already left it to VoltGet): the waiting dialog
    /// checks it, one checking checks it next, and with no dialog for it it
    /// opens Add Download.
    #[test]
    fn a_link_the_browser_sent_for_a_refresh_is_never_dropped() {
        let c = Compatibility::SameByValidator;
        assert_eq!(take(Some((4, Step::Enter)), 4), Take::Check);
        assert_eq!(take(Some((4, Step::Verdict(c))), 4), Take::Check, "a new link replaces the verdict, as in the reference");
        assert_eq!(take(Some((4, Step::Checking)), 4), Take::Next, "never two checks of one download at once");
        assert_eq!(take(Some((4, Step::Using(c))), 4), Take::Elsewhere);
        assert_eq!(take(Some((5, Step::Enter)), 4), Take::Elsewhere, "another download's dialog");
        assert_eq!(take(None, 4), Take::Elsewhere, "closed");
        // an arming that came back after its dialog closed is undone…
        assert!(stale_arm_undone(None, 4));
        assert!(stale_arm_undone(Some((5, true)), 4));
        assert!(stale_arm_undone(Some((4, false)), 4), "the dialog open now did not ask for the browser");
        // …unless the dialog open now, for the same download, asked for it too
        assert!(!stale_arm_undone(Some((4, true)), 4));
        // close always disarms; the dialog keeps no flag that could skip it
        let src = include_str!("refresh.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        let close = &code[code.find("fn close(").unwrap()..];
        let close = &close[..close.find("\n}\n").unwrap()];
        assert!(close.contains("b.disarm_refresh(o.id.0);") && !close.contains("if o.arm"), "{close}");
        // an arming that comes back after close() is undone where it lands
        let fb = &code[code.find("fn from_browser() {").unwrap()..];
        let fb = &fb[..fb.find("\n}\n").unwrap()];
        let armed = fb.find("b.arm_refresh(id.0).await?;").expect("the bridge is armed");
        let undone = fb
            .find("if gone && stale_arm_undone(OPEN.with(|x| x.borrow().as_ref().map(|o| (o.id.0, o.arming))), id.0) {\n                bridge.disarm_refresh(id.0);")
            .expect("a stale arming is undone");
        assert!(armed < undone, "{fb}");
        // a link queued during a check is checked when that check ends
        let ck = &code[code.find("fn check() {").unwrap()..];
        let ck = &ck[..ck.find("\n}\n").unwrap()];
        let taken = ck.find("            next = o.next.take();\n").expect("the queued link is taken");
        let checked = ck.find("        if let Some(link) = next {\n            fill(link);\n            check();").expect("and checked");
        assert!(taken < checked, "{ck}");
        // a link no dialog waits for goes to Add Download; no branch drops it
        let cap = &code[code.find("pub fn captured(").unwrap()..];
        let cap = &cap[..cap.find("\n}\n").unwrap()];
        let elsewhere = &cap[cap.find("Take::Elsewhere => {").expect("the third case")..];
        assert!(elsewhere.contains("crate::add::open_from_browser(link);"), "{cap}");
        assert!(cap.contains("Take::Next => with(|o| o.next = Some(link)),") && !cap.contains("return"), "{cap}");
    }

    #[test]
    fn the_file_line_says_how_much_has_arrived() {
        let t = I18n::new("en");
        assert_eq!(progress(&t, 0, None), "0 B downloaded");
        assert_eq!(progress(&t, 0, Some(0)), "0 B downloaded");
        assert!(progress(&t, 1024 * 1024, Some(3 * 1024 * 1024)).contains(" of "));
    }

    /// Round 98 (R10): a browser's link that is another file can still be a download; a typed one cannot.
    #[test]
    fn a_browser_link_that_is_another_file_can_be_added_as_new() {
        assert_eq!((judged_button(Next::None, true), judged_button(Next::None, false)), (4, 0));
        assert_eq!((judged_button(Next::Continue, true), judged_button(Next::StartOver, true), judged_button(Next::Continue, false), judged_button(Next::StartOver, false)), (2, 3, 2, 3));
        for loc in ["en", "ar", "fa", "de"] {
            assert!(I18n::new(loc).has("refresh.addNew"), "{loc}");
        }
        let src = include_str!("refresh.rs").replace("\r\n", "\n");
        let code = &src[..src.find("\nmod tests {").unwrap()];
        // the link is kept only while it is the one in the box, and "use" hands it to Add Download
        assert!(code.contains("o.sent = Some(link.clone());") && code.contains("            o.context = None;\n            o.sent = None;"));
        assert!(code.contains("Next::None => add_new(),"));
        let f = &code[code.find("\nfn add_new() {").expect("add_new")..];
        let f = &f[..f.find("\n}\n").unwrap()];
        assert!(f.contains("close(o, true);") && f.contains("crate::add::open_from_browser(link);"));
        // the dialog's button is the primary kind and answers "use" (main.slint)
        let ui = include_str!("../ui/main.slint").replace("\r\n", "\n");
        assert!(ui.contains(r#"clicked => { root.refresh-answer(refresh.primary == 1 ? "check" : "use"); }"#));
    }
}
