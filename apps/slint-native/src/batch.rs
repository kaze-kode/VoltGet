// SPDX-License-Identifier: AGPL-3.0-only
//! Add Batch Download (BatchWindow.tsx): the Core previews the pasted lines
//! (patterns expanded on request) and adds them in one call.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use voltget_app_api::batch::{BatchBrowserLink, BatchItem, BatchOutcome, BatchRequest, MAX_BROWSER_LINKS};
use voltget_browser_bridge::ReviewLink;

use crate::app;
use crate::frame::FrameSpec;
use crate::{BatchLine, BatchWindow};

struct Ctl {
    win: BatchWindow,
    debounce: slint::Timer,
    queue_ids: RefCell<Vec<Option<voltget_app_api::QueueId>>>,
    category_ids: RefCell<Vec<Option<String>>>,
    /// What the browser sent with each of its links ("Download all links", ENG-085).
    browser: RefCell<Vec<BatchBrowserLink>>,
    /// The number of the last preview asked for (round 98, A7).
    preview_seq: std::cell::Cell<u64>,
}

thread_local! {
    static OPEN: RefCell<Option<Rc<Ctl>>> = const { RefCell::new(None) };
}

fn verdict(i: &BatchItem) -> (String, bool) {
    let t = app::lang();
    match &i.outcome {
        BatchOutcome::Added { .. } => (t.s("batch.verdict.ok"), true),
        BatchOutcome::DuplicateLine { .. } => (t.s("batch.verdict.repeat"), false),
        BatchOutcome::AlreadyAdded { .. } => (t.s("batch.verdict.existing"), false),
        BatchOutcome::Invalid { .. } => (t.s("batch.verdict.invalid"), false),
        BatchOutcome::Failed { message } => (message.clone(), false),
    }
}

fn outcome(i: &BatchItem) -> (String, bool) {
    let t = app::lang();
    match &i.outcome {
        BatchOutcome::Added { .. } => (t.s("batch.outcome.added"), true),
        BatchOutcome::DuplicateLine { .. } => (t.s("batch.outcome.duplicateLine"), false),
        BatchOutcome::AlreadyAdded { .. } => (t.s("batch.outcome.alreadyAdded"), false),
        BatchOutcome::Invalid { .. } => (t.s("batch.verdict.invalid"), false),
        BatchOutcome::Failed { .. } => (t.s("batch.outcome.failed"), false),
    }
}

fn lines(items: &[BatchItem], f: fn(&BatchItem) -> (String, bool)) -> ModelRc<BatchLine> {
    ModelRc::new(VecModel::from(
        items
            .iter()
            .map(|i| {
                let (v, ok) = f(i);
                BatchLine { line: i.line.to_string().into(), url: i.url.clone().into(), verdict: v.into(), ok }
            })
            .collect::<Vec<_>>(),
    ))
}

/// A text file's words: UTF-8 (with or without its mark), or UTF-16 with
/// its mark (round 98, A13). `None` for anything else.
pub fn text_of(bytes: &[u8]) -> Option<String> {
    let utf16 = |b: &[u8], le: bool| -> Option<String> {
        if b.len() % 2 != 0 {
            return None;
        }
        let units: Vec<u16> = b.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16(&units).ok()
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => std::str::from_utf8(rest).ok().map(str::to_string),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        _ => std::str::from_utf8(bytes).ok().map(str::to_string),
    }
}

/// Add More: an empty list again, nothing a browser sent kept.
fn start_over(c: &Ctl) {
    c.win.set_done(false);
    c.win.set_text("".into());
    c.browser.borrow_mut().clear();
    c.win.set_note("".into());
    c.win.set_lines(ModelRc::default());
    c.win.set_summary("".into());
    c.win.set_count(0);
}

pub fn open(urls: Vec<String>) {
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        if !urls.is_empty() {
            // round 97 (G7): a window showing the results of links it already added starts
            // over for the new ones, as Add More does; they were appended to the added links
            // with no Add button (only Add More, which erased them, and Close)
            if c.win.get_done() {
                start_over(&c);
            }
            let cur = c.win.get_text().to_string();
            c.win.set_text(if cur.trim().is_empty() { urls.join("\n") } else { format!("{}\n{}", cur.trim_end(), urls.join("\n")) }.into());
            preview(&c);
        }
        let _ = c.win.show();
        crate::windows::bring_forward(c.win.window());
        return;
    }
    let win = BatchWindow::new().expect("the Batch window");
    crate::globals!(win);
    let c = Rc::new(Ctl { win, debounce: slint::Timer::default(), queue_ids: RefCell::new(vec![]), category_ids: RefCell::new(vec![]), browser: RefCell::new(vec![]), preview_seq: std::cell::Cell::new(0) });
    choices(&c);
    if !urls.is_empty() {
        c.win.set_text(urls.join("\n").into());
    }
    let me = Rc::downgrade(&c);
    c.win.on_edited({
        let me = me.clone();
        move || {
            if let Some(c) = me.upgrade() {
                let m = Rc::downgrade(&c);
                c.debounce.start(slint::TimerMode::SingleShot, Duration::from_millis(250), move || {
                    if let Some(c) = m.upgrade() {
                        preview(&c);
                    }
                });
            }
        }
    });
    c.win.on_close_request(close);
    c.win.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    let w = c.win.as_weak();
    c.win.on_minimize(move || {
        if let Some(w) = w.upgrade() {
            w.window().set_minimized(true);
        }
    });
    let w = c.win.as_weak();
    c.win.on_toggle_maximize(move || {
        if let Some(w) = w.upgrade() {
            let m = w.window().is_maximized();
            w.window().set_maximized(!m);
        }
    });
    let w = c.win.as_weak();
    c.win.on_import(move || {
        let Some(w) = w.upgrade() else { return };
        let on = w.as_weak();
        crate::aside::pick(w.window(), rfd::FileDialog::new().add_filter("Text", &["txt", "lst", "csv"]), crate::aside::Ask::File, move |p| {
            // round 98 (A13): a list saved as UTF-16 (Windows PowerShell's `>`, Notepad's "UTF-16") is read
            // too; a file that cannot be read says so (nothing happened, with no message)
            crate::aside::run(move || std::fs::read(p).ok().and_then(|b| text_of(&b)), move |read| {
                let Some(w) = on.upgrade() else { return };
                match read {
                    Some(s) => {
                        let cur = w.get_text().to_string();
                        w.set_text(if cur.trim().is_empty() { s } else { format!("{}\n{s}", cur.trim_end()) }.into());
                        w.set_error("".into());
                        w.set_error_detail("".into());
                        w.invoke_edited();
                    }
                    None => {
                        w.set_error(app::lang().s("error.command.io").into());
                        w.set_error_detail("".into());
                    }
                }
            });
        });
    });
    let w = c.win.as_weak();
    c.win.on_browse(move || {
        let Some(w) = w.upgrade() else { return };
        let on = w.as_weak();
        crate::aside::pick(w.window(), rfd::FileDialog::new(), crate::aside::Ask::Folder, move |p| {
            if let Some(w) = on.upgrade() {
                w.set_save_to(p.to_string_lossy().to_string().into());
            }
        });
    });
    c.win.on_submit({
        let me = me.clone();
        move |start| {
            if let Some(c) = me.upgrade() {
                submit(&c, start);
            }
        }
    });
    c.win.on_add_more({
        let me = me.clone();
        move || {
            if let Some(c) = me.upgrade() {
                start_over(&c);
            }
        }
    });
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(c.win.window(), m.win.window(), (680.0, 518.0));
    }
    let _ = c.win.show();
    let w = c.win.as_weak();
    crate::frame::attach(&c.win, FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = w.upgrade() {
            w.set_inactive(!s.active);
            w.set_is_max(s.maximized);
            w.set_max_hot(s.max_hot);
            w.set_max_down(s.max_down);
        }
    });
    preview(&c);
    let win = c.win.as_weak();
    slint::Timer::single_shot(Duration::from_millis(0), move || {
        if let Some(win) = win.upgrade() {
            win.invoke_focus_links();
        }
    });
    OPEN.with(|o| *o.borrow_mut() = Some(c));
}

/// Several links from the browser (BrowserPrompts.tsx `reviewLinks`): Add
/// Batch, to choose which; what the browser sent with each link goes with it.
pub fn open_from_browser(links: Vec<ReviewLink>) {
    open(links.iter().map(|l| l.url.clone()).collect());
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        let mut held = c.browser.borrow_mut();
        for l in links {
            if held.len() >= MAX_BROWSER_LINKS {
                break;
            }
            held.push(BatchBrowserLink { url: l.url, referrer: l.referrer, cookie: l.cookie, user_agent: l.user_agent, browser: l.browser, private: l.private });
        }
        c.win.set_note(app::lang().s("batch.fromBrowser").into());
    }
}

fn choices(c: &Ctl) {
    let t = app::lang();
    let (cats, queues, dir) = crate::windows::main().and_then(|m| m.snapshot_view()).unwrap_or_default();
    let mut cn: Vec<SharedString> = vec![t.s("add.categoryAuto").into()];
    let mut ci = vec![None];
    for (id, name) in cats {
        cn.push(name.into());
        ci.push(Some(id));
    }
    // BatchWindow.tsx: the queues alone (no "Automatic"), the main queue chosen
    let mut qn: Vec<SharedString> = vec![];
    let mut qi = vec![];
    for (id, name) in queues {
        qn.push(name.into());
        qi.push(Some(id));
    }
    let main = qi.iter().position(|q| *q == Some(voltget_app_api::QueueId::MAIN)).unwrap_or(0);
    c.win.set_categories(ModelRc::new(VecModel::from(cn)));
    c.win.set_queues(ModelRc::new(VecModel::from(qn)));
    c.win.set_queue(main as i32);
    c.win.set_save_to_placeholder(dir.into());
    *c.category_ids.borrow_mut() = ci;
    *c.queue_ids.borrow_mut() = qi;
}

fn preview(c: &Rc<Ctl>) {
    // round 98 (A7): the results stay as they are (a preview replaced them and left no Add button), and only
    // the last preview asked for is shown (an earlier one could land after it, or after the results)
    if c.win.get_done() {
        return;
    }
    let seq = c.preview_seq.get() + 1;
    c.preview_seq.set(seq);
    let text = c.win.get_text().to_string();
    let patterns = c.win.get_patterns();
    let w = c.win.as_weak();
    let me = Rc::downgrade(c);
    app::spawn(async move { app::core().preview_batch(&text, patterns).await }, move |p| {
        let Some(w) = w.upgrade() else { return };
        if w.get_done() || me.upgrade().map_or(true, |c| c.preview_seq.get() != seq) {
            return;
        }
        let t = app::lang();
        w.set_lines(lines(&p.items, verdict));
        w.set_count(p.new as i32);
        let total = p.items.len();
        w.set_summary(if total == 0 {
            String::new()
        } else if patterns {
            t.t("batch.patternsSummary", &[("count", p.new.into()), ("duplicates", p.duplicates.into()), ("invalid", p.invalid.into())])
        } else {
            t.t("batch.previewSummary", &[("count", p.new.into()), ("total", total.into())])
        }
        .into());
    });
}

fn submit(c: &Rc<Ctl>, start: bool) {
    // a preview still on its way (an edit within the last 250 ms) is not shown over the results
    c.debounce.stop();
    c.preview_seq.set(c.preview_seq.get() + 1);
    c.win.set_busy(true);
    let req = BatchRequest {
        text: c.win.get_text().to_string(),
        destination_dir: c.win.get_save_to().to_string(),
        queue: c.queue_ids.borrow().get(c.win.get_queue().max(0) as usize).cloned().flatten(),
        category: c.category_ids.borrow().get(c.win.get_category().max(0) as usize).cloned().flatten(),
        start,
        stream_lines: vec![],
        patterns: c.win.get_patterns(),
        browser: c.browser.borrow().clone(),
        policy: None,
    };
    let w = c.win.as_weak();
    app::spawn(async move { app::core().create_batch(req).await }, move |r| {
        let Some(w) = w.upgrade() else { return };
        w.set_busy(false);
        match r {
            Ok(res) => {
                let t = app::lang();
                let added = res.items.iter().filter(|i| matches!(i.outcome, BatchOutcome::Added { .. })).count();
                w.set_lines(lines(&res.items, outcome));
                w.set_summary(t.t("batch.resultSummary", &[("added", added.into()), ("total", res.items.len().into())]).into());
                w.set_done(true);
                w.set_error("".into());
                w.set_error_detail("".into());
            }
            Err(e) => {
                // round 98 (A4): in the user's language, the Core's own sentence as its detail
                let e = crate::error::UiError::from(e);
                crate::tools::log_refusal(&e);
                w.set_error(app::lang().s(crate::tools::command_error_key(e.kind)).into());
                w.set_error_detail(e.message.into());
            }
        }
    });
}

fn close() {
    if let Some(c) = OPEN.with(|o| o.borrow_mut().take()) {
        let _ = c.win.hide();
    }
}

pub fn refresh_look() {
    OPEN.with(|o| {
        if let Some(c) = &*o.borrow() {
            crate::globals!(c.win);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A13: Import read the file as UTF-8 or not at all, without a word. A list saved by Notepad as
    /// "Unicode" (UTF-16 with a byte-order mark) is read; a file that is no text says so.
    #[test]
    fn a_list_file_is_read_in_the_encodings_notepad_saves() {
        let s = "https://a.example/1.zip\r\nhttps://b.example/\u{0645}\u{0644}\u{0641}.zip\r\n";
        assert_eq!(text_of(s.as_bytes()).as_deref(), Some(s));
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(s.as_bytes());
        assert_eq!(text_of(&bom).as_deref(), Some(s), "UTF-8 with a byte-order mark, without the mark");
        let mut le = vec![0xFF, 0xFE];
        le.extend(s.encode_utf16().flat_map(|u| u.to_le_bytes()));
        assert_eq!(text_of(&le).as_deref(), Some(s), "UTF-16 little-endian");
        let mut be = vec![0xFE, 0xFF];
        be.extend(s.encode_utf16().flat_map(|u| u.to_be_bytes()));
        assert_eq!(text_of(&be).as_deref(), Some(s), "UTF-16 big-endian");
        assert_eq!(text_of(&[b'a', 0xE9, b'b']), None, "not UTF-8: told, not shown as an empty list");
        assert_eq!(text_of(&[0xFF, 0xFE, 0x41]), None, "half a UTF-16 unit");
        let src = include_str!("batch.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("error.command.io"), "a file that cannot be read says so");
    }

    /// A7: after Add All the lines were still live: typing started a new preview that replaced the results
    /// while Add More was showing, and a preview that came back late did the same.
    #[test]
    fn the_results_are_not_replaced_by_a_late_preview() {
        let src = include_str!("batch.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let f = &code[code.find("fn preview(c: &Rc<Ctl>)").expect("preview")..];
        let f = &f[..f.find("\n}\n").unwrap()];
        assert!(f.contains("get_done()"), "no preview once the results show");
        assert!(f.contains("preview_seq"), "an answer to an older question is dropped");
        let ui = include_str!("../ui/batch.slint").replace("\r\n", "\n");
        assert!(ui.contains("read-only: root.done;"), "the lines are the results' lines");
        assert!(ui.matches("enabled: !root.done && !root.busy").count() >= 2, "Import and the patterns box wait too");
    }

    /// A4, A5, A14: the refusal in the user's language; Escape closes; the folder reads left to right.
    #[test]
    fn the_window_speaks_the_users_language_and_closes_on_escape() {
        let src = include_str!("batch.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("command_error_key("), "the refusal's own sentence, translated");
        let ui = include_str!("../ui/batch.slint").replace("\r\n", "\n");
        assert!(ui.contains("wfs := FocusScope") && ui.contains("Key.Escape"));
        assert!(ui.contains("ltr: true"), "a path is left to right in every language");
        assert!(ui.contains("bodybox := Rectangle") && ui.contains("clip: true"));
    }
}
