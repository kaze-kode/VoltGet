// SPDX-License-Identifier: AGPL-3.0-only
//! Round 98: windows drawn off screen with Slint's software renderer (as
//! progress_gallery.rs does for the Progress window), to measure what the
//! on-screen tour showed wrong: content that pushed a window's buttons out of
//! it, a table that kept the width of a wider window.

use slint::platform::software_renderer::{LineBufferProvider, MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, ModelRc, PhysicalSize, Rgb8Pixel, VecModel};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

thread_local! {
    static LAST: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
    static SET: Cell<bool> = const { Cell::new(false) };
}

struct OffScreen;
impl Platform for OffScreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        LAST.with(|l| *l.borrow_mut() = Some(w.clone()));
        Ok(w)
    }
}

/// This thread's off-screen platform: before anything else touches Slint (the
/// fonts a language brings would start the real backend).
pub fn platform() {
    if !SET.with(|s| s.replace(true)) {
        slint::platform::set_platform(Box::new(OffScreen)).expect("the off-screen platform");
    }
}

/// A window made on this thread's off-screen platform, with its adapter.
pub fn make<W>(new: impl FnOnce() -> W) -> (W, Rc<MinimalSoftwareWindow>) {
    platform();
    let w = new();
    (w, LAST.with(|l| l.borrow().clone()).expect("the window's adapter"))
}

/// The window at `w` x `h` logical pixels, laid out with every element made
/// (drawn line by line with no line painted: `if` children exist only once drawn).
pub fn size(adapter: &MinimalSoftwareWindow, w: u32, h: u32) {
    struct NoPixels;
    impl LineBufferProvider for NoPixels {
        type TargetPixel = Rgb8Pixel;
        fn process_line(&mut self, _line: usize, _range: core::ops::Range<usize>, _render_fn: impl FnOnce(&mut [Rgb8Pixel])) {}
    }
    adapter.set_size(PhysicalSize::new(w, h));
    for _ in 0..4 {
        adapter.request_redraw();
        adapter.draw_if_needed(|r| {
            r.render_by_line(NoPixels);
        });
        // what the markup does when a measured size changes (`changed`), as the event loop would
        slint::platform::update_timers_and_animations();
    }
}

/// A1: with links in the box the preview list was a fixed 160 px more, the form
/// below it kept its place in the column, and Add All / Close were pushed under
/// the window's bottom edge (at the window's own first size, and more so at its
/// least). Whatever is in the window, its buttons end inside it and the body
/// asks for no more room than it has.
#[test]
fn batch_keeps_its_buttons_inside_the_window() {
    platform();
    for locale in ["en", "ar", "de", "ru"] {
        crate::app::set_look_for_test(locale, true);
        let (w, a) = make(|| crate::BatchWindow::new().expect("a Batch window"));
        crate::globals!(w);
        for (n, error) in [(0usize, false), (1, false), (8, false), (8, true), (40, true)] {
            let lines: Vec<crate::BatchLine> = (0..n)
                .map(|i| crate::BatchLine { line: format!("https://example.com/files/part-{i}.bin").into(), url: format!("https://example.com/files/part-{i}.bin").into(), verdict: "".into(), ok: true })
                .collect();
            w.set_text(lines.iter().map(|l| l.line.to_string()).collect::<Vec<_>>().join("\n").into());
            w.set_lines(ModelRc::new(VecModel::from(lines)));
            w.set_count(n as i32);
            w.set_summary(if n > 0 { format!("{n} links") } else { String::new() }.into());
            w.set_note(if n > 0 { "Paused or waiting downloads start when their queue does.".into() } else { "".into() });
            w.set_error(if error { "The download could not be added.".into() } else { "".into() });
            w.set_error_detail(if error { "refused: the destination folder is not writable (C:\\Users\\me\\Downloads\\a long folder name\\another)".into() } else { "".into() });
            for (ww, hh) in [(680u32, 518u32), (560, 434), (900, 760)] {
                size(&a, ww, hh);
                let at = format!("{locale}, {n} links, error {error}, {ww}x{hh}");
                assert!(w.get_buttons_end() <= hh as f32 + 0.5, "{at}: the buttons end at {} px in a window {hh} px tall", w.get_buttons_end());
                // all of it shows; only with a refusal's box in a window too short for it does the body scroll
                let fits = w.get_body_need() <= w.get_body_room() + 0.5;
                assert!(fits || (error && w.get_body_scrolls()), "{at}: the body needs {} px, has {} and does not scroll", w.get_body_need(), w.get_body_room());
                assert!(!(fits && w.get_body_scrolls()), "{at}: a scroll bar with nothing to scroll");
            }
        }
    }
}

/// A1, the Torrent window: a torrent of many files made the list 260 px and the
/// form under it pushed Add Torrent / Cancel out of the window at its least size.
#[test]
fn torrent_keeps_its_buttons_inside_the_window() {
    platform();
    for locale in ["en", "ar", "de", "ru"] {
        crate::app::set_look_for_test(locale, true);
        let (w, a) = make(|| crate::TorrentWindow::new().expect("a Torrent window"));
        crate::globals!(w);
        for (mode, n, error) in [(0, 0usize, false), (2, 1, false), (2, 40, false), (2, 40, true), (3, 0, true)] {
            let rows: Vec<crate::TorRow> = (0..n).map(|i| crate::TorRow { name: format!("Season 1/Episode {i:02}.mkv").into(), size: "1.4 GB".into(), depth: 0, folder: false, open: false, mark: 1 }).collect();
            w.set_mode(mode);
            w.set_rows(ModelRc::new(VecModel::from(rows)));
            w.set_name(if mode == 2 { "A.Long.Torrent.Name.2026.2160p.WEB-DL.DDP5.1.H.265".into() } else { "".into() });
            w.set_chosen_text(if mode == 2 { format!("{n} of {n} files, 56 GB") } else { String::new() }.into());
            w.set_magnet(if mode == 3 { "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=name".into() } else { "".into() });
            w.set_waiting(if n > 1 { "1 more torrent waiting".into() } else { "".into() });
            w.set_error(if error { "The torrent could not be added.".into() } else { "".into() });
            w.set_error_detail(if error { "refused: the destination folder is not writable (C:\\Users\\me\\Downloads\\a long folder name\\another)".into() } else { "".into() });
            for (ww, hh) in [(680u32, 558u32), (560, 454), (900, 760)] {
                size(&a, ww, hh);
                let at = format!("{locale}, mode {mode}, {n} files, error {error}, {ww}x{hh}");
                assert!(w.get_buttons_end() <= hh as f32 + 0.5, "{at}: the buttons end at {} px in a window {hh} px tall", w.get_buttons_end());
                // all of it shows; only with a refusal's box in a window too short for it does the body scroll
                let fits = w.get_body_need() <= w.get_body_room() + 0.5;
                assert!(fits || (error && w.get_body_scrolls()), "{at}: the body needs {} px, has {} and does not scroll", w.get_body_need(), w.get_body_room());
                assert!(!(fits && w.get_body_scrolls()), "{at}: a scroll bar with nothing to scroll");
            }
        }
    }
}

/// V1 (seen on screen): the main window made narrower, or restored from
/// maximized, kept the table at the old width (its columns' sum was its least
/// width) and Speed / Time left / Source were cut at the window's edge. The
/// table is as wide as its place in the window, whatever its columns add up to.
#[test]
fn the_main_table_follows_a_narrower_window() {
    platform();
    crate::app::set_look_for_test("en", true);
    let (w, a) = make(|| crate::MainWindow::new().expect("the main window"));
    crate::globals!(w);
    let cols: Vec<crate::TCol> = (0..9).map(|i| crate::TCol { id: format!("c{i}").into(), title: format!("Column {i}").into(), width: 180.0, ..Default::default() }).collect();
    w.set_cols(ModelRc::new(VecModel::from(cols)));
    size(&a, 1500, 800);
    let wide = w.get_table_w();
    size(&a, 960, 560);
    let narrow = w.get_table_w();
    assert!(wide > 960.0 && wide <= 1500.0, "at 1500 px the table is {wide} px");
    assert!(narrow <= 960.0, "at 960 px the table is still {narrow} px wide (it was {wide} at 1500)");
}

/// The two icons over the table have no words of their own: the pointer resting
/// on one names it, in the reader's language, inside the window.
#[test]
fn the_view_and_columns_icons_say_what_they_are() {
    use slint::platform::WindowEvent;
    platform();
    for (locale, xs) in [("en", [1118.0f32, 1150.0]), ("ar", [62.0, 30.0])] {
        crate::app::set_look_for_test(locale, true);
        let (w, a) = make(|| crate::MainWindow::new().expect("the main window"));
        crate::globals!(w);
        a.dispatch_event(WindowEvent::WindowActiveChanged(true));
        size(&a, 1180, 690);
        for (x, word) in xs.into_iter().zip(["menu.density", "menu.columns"]) {
            a.dispatch_event(WindowEvent::PointerMoved { position: slint::LogicalPosition::new(x, 170.0) });
            size(&a, 1180, 690);
            assert!(!w.get_tip_on(), "{locale}: not at once");
            std::thread::sleep(std::time::Duration::from_millis(600));
            size(&a, 1180, 690);
            let said = crate::app::lang().s(word);
            assert!(w.get_tip_on() && w.get_tip().starts_with(said.as_str()), "{locale} {word}: {} {:?}", w.get_tip_on(), w.get_tip());
            a.dispatch_event(WindowEvent::PointerMoved { position: slint::LogicalPosition::new(600.0, 400.0) });
            size(&a, 1180, 690);
            assert!(!w.get_tip_on(), "{locale} {word}: gone with the pointer");
        }
    }
}

/// One key, pressed and released, then what the markup does about it (`changed`).
fn key(adapter: &MinimalSoftwareWindow, k: impl Into<slint::SharedString>) {
    use slint::platform::WindowEvent;
    let text: slint::SharedString = k.into();
    adapter.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    adapter.dispatch_event(WindowEvent::KeyReleased { text });
    for _ in 0..4 {
        slint::platform::update_timers_and_animations();
    }
}

/// M2: Tab is the whole window's walk in Slint, so from a question's last button
/// it went on into the window behind it: Escape and Enter no longer answered the
/// question, the search box took what was typed, Pause and Properties ran under
/// the dialog. However often Tab or Shift+Tab is pressed, the keyboard is still
/// in the question (Escape answers it), and the walk goes round its buttons.
#[test]
fn tab_stays_in_a_question() {
    use slint::platform::{Key, WindowEvent};
    platform();
    crate::app::set_look_for_test("en", true);
    let (w, a) = make(|| crate::MainWindow::new().expect("the main window"));
    crate::globals!(w);
    let got: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    w.on_dialog_answer({
        let got = got.clone();
        move |x| got.borrow_mut().push(x.to_string())
    });
    w.on_focus_step({
        let ww = w.as_weak();
        move |forward| {
            if let Some(w) = ww.upgrade() {
                crate::app::focus_step(w.window(), forward);
            }
        }
    });
    a.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let ask = || {
        got.borrow_mut().clear();
        w.set_dialog(crate::Dialog { shown: true, kind: 2, title: "Delete the downloaded file?".into(), body: "This cannot be undone.".into(), detail: "".into(), ok: "Remove and Delete".into(), ok_kind: 3, cancel: "Cancel".into(), extra: "".into() });
        w.set_dialog_ok_ready(true);
        w.set_dialog_focus(w.get_dialog_focus() + 1);
        size(&a, 1180, 690);
        // more than a quarter second apart: the walk's own guard against going round for ever
        std::thread::sleep(std::time::Duration::from_millis(300));
    };
    let done = || {
        w.set_dialog(crate::Dialog::default());
        size(&a, 1180, 690);
    };
    // Escape answers the question wherever Tab has been
    for (tabs, back) in [(0, false), (1, false), (2, false), (3, false), (7, false), (1, true), (2, true), (5, true)] {
        ask();
        for _ in 0..tabs {
            key(&a, if back { Key::Backtab } else { Key::Tab });
        }
        key(&a, Key::Escape);
        assert_eq!(*got.borrow(), ["cancel"], "after {tabs} {}: Escape answers the question", if back { "Shift+Tab" } else { "Tab" });
        done();
    }
    // the walk: Cancel (it has the keyboard first), the approving button, Cancel again
    for (tabs, back, button) in [(0, false, "cancel"), (1, false, "ok"), (2, false, "cancel"), (3, false, "ok"), (1, true, "ok"), (2, true, "cancel")] {
        ask();
        for _ in 0..tabs {
            key(&a, if back { Key::Backtab } else { Key::Tab });
        }
        key(&a, "\n");
        assert_eq!(*got.borrow(), [button], "after {tabs} {}: Enter presses {button}", if back { "Shift+Tab" } else { "Tab" });
        done();
    }
}

/// The keyboard's ring on a primary button: the accent's own colour, so a second ring inside it in the
/// button's text colour (both kinds of button).
#[test]
fn a_primary_button_shows_where_the_keyboard_is() {
    for (name, src, when) in [
        ("widgets.slint", include_str!("../ui/widgets.slint"), "if fs.has-focus && fs.enabled && kind == 1: Rectangle {"),
        ("progress.slint", include_str!("../ui/progress.slint"), "if fs.has-focus && fs.enabled && primary: Rectangle {"),
    ] {
        let src = src.replace("\r\n", "\n");
        let at = src.find(when).unwrap_or_else(|| panic!("{name}: no inner ring"));
        let ring = &src[at..at + src[at..].find("\n    }\n").unwrap()];
        assert!(ring.contains("border-color: Theme.on-accent;") && ring.contains("x: 2px;"), "{name}: {ring}");
    }
}

/// The window at `w` x `h` logical pixels as `<VOLTGET_GALLERY>/<name>.png`,
/// when that folder is given: to look at, nothing is compared.
fn picture(adapter: &MinimalSoftwareWindow, w: u32, h: u32, name: &str) {
    let Some(dir) = std::env::var_os("VOLTGET_GALLERY") else { return };
    let mut buf = vec![Rgb8Pixel::default(); (w * h) as usize];
    adapter.set_size(PhysicalSize::new(w, h));
    for _ in 0..2 {
        adapter.request_redraw();
        adapter.draw_if_needed(|r| {
            r.render(&mut buf, w as usize);
        });
    }
    let f = std::fs::File::create(std::path::Path::new(&dir).join(format!("{name}.png"))).expect("the picture's file");
    let mut e = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = buf.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    e.write_header().expect("PNG header").write_image_data(&bytes).expect("PNG data");
}

/// About is as tall as what it says, the dedication in both languages with
/// it, in every direction of writing and theme, and fits a small screen.
#[test]
fn about_shows_all_of_it_in_both_directions() {
    platform();
    for (locale, dark) in [("en", true), ("en", false), ("ar", true), ("ar", false), ("de", false)] {
        crate::app::set_look_for_test(locale, dark);
        let (w, a) = make(|| crate::AboutWindow::new().expect("an About window"));
        crate::globals!(w);
        crate::about::fill(&w, &crate::app::lang(), "1.0.0", Some("1a2b3c4d"));
        for legal in [false, true] {
            w.set_legal(legal);
            size(&a, 420, 640);
            size(&a, 420, w.get_want_h().ceil() as u32);
            let h = w.get_want_h().ceil() as u32;
            assert!((440..=700).contains(&h), "{locale}, legal {legal}: {h} px tall");
            picture(&a, 420, h, &format!("about-{locale}-{}{}", if dark { "dark" } else { "light" }, if legal { "-legal" } else { "" }));
        }
    }
}

/// N2: Add Download with its details open has the checksum's field, and what
/// is wrong with it is said inside the window.
#[test]
fn add_download_says_what_is_wrong_with_a_checksum() {
    platform();
    for (locale, dark) in [("en", true), ("en", false), ("ar", false), ("de", false)] {
        crate::app::set_look_for_test(locale, dark);
        let (w, a) = make(|| crate::AddWindow::new().expect("an Add window"));
        crate::globals!(w);
        w.set_url("https://example.com/files/setup.exe".into());
        w.set_details(true);
        let mut last = 0;
        for (sum, bad) in [("", false), ("0123abc", true)] {
            w.set_checksum(sum.into());
            w.set_checksum_error(if bad { crate::app::lang().s("add.sha256Invalid") } else { String::new() }.into());
            size(&a, 544, 700);
            let h = w.get_want_h().ceil() as u32;
            size(&a, 544, h);
            assert!(h > last && h <= 720, "{locale}: {h} px tall with '{sum}'");
            last = h;
            picture(&a, 544, h, &format!("add-{locale}-{}{}", if dark { "dark" } else { "light" }, if bad { "-wrong" } else { "" }));
        }
    }
}
