// SPDX-License-Identifier: AGPL-3.0-only
//! Round 94: the Progress window drawn off screen, state by state, at several
//! sizes, scales and languages, through the same `update` the app runs, with
//! Slint's software renderer (the renderer the app ships). Only on request:
//!
//!   VOLTGET_GALLERY=<dir> cargo test gallery -- --ignored --test-threads 1
//!
//! Each picture is `<dir>/<lang>-<theme>-<state>-<w>x<h>@<scale>.png`.

use super::*;
use slint::platform::software_renderer::{LineBufferProvider, MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{PhysicalSize, Rgb8Pixel};

const MIB: u64 = 1024 * 1024;

/// One window adapter for each window made, the last one kept to draw it.
struct Gallery {
    last: RefCell<Option<Rc<MinimalSoftwareWindow>>>,
}

impl Platform for Gallery {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        *self.last.borrow_mut() = Some(w.clone());
        Ok(w)
    }
}

thread_local! {
    static ADAPTERS: RefCell<Option<Rc<Gallery>>> = const { RefCell::new(None) };
}

struct Shared(Rc<Gallery>);
impl Platform for Shared {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        self.0.create_window_adapter()
    }
}

fn gallery() -> Rc<Gallery> {
    ADAPTERS.with(|a| {
        a.borrow_mut()
            .get_or_insert_with(|| {
                let g = Rc::new(Gallery { last: RefCell::new(None) });
                slint::platform::set_platform(Box::new(Shared(g.clone()))).expect("the gallery's platform");
                g
            })
            .clone()
    })
}

/// The window last made, at `w` × `h` logical pixels and `scale`, as a PNG.
fn draw(adapter: &MinimalSoftwareWindow, w: f32, h: f32, scale: f32, path: &std::path::Path) {
    adapter.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    let (pw, ph) = ((w * scale).round() as u32, (h * scale).round() as u32);
    adapter.set_size(PhysicalSize::new(pw, ph));
    let mut buf = vec![Rgb8Pixel::default(); (pw * ph) as usize];
    // twice: the first pass lays out; what the shell reads from the layout (the
    // plot's size, the wings' boxes) is set from it before the second
    adapter.request_redraw();
    adapter.draw_if_needed(|r| {
        r.render(&mut buf, pw as usize);
    });
    adapter.request_redraw();
    adapter.draw_if_needed(|r| {
        r.render(&mut buf, pw as usize);
    });
    let f = std::fs::File::create(path).expect("the picture's file");
    let mut e = png::Encoder::new(std::io::BufWriter::new(f), pw, ph);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = buf.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    e.write_header().expect("PNG header").write_image_data(&bytes).expect("PNG data");
}

fn summary(state: &str, speed: u64, eta: Option<u64>, extra: serde_json::Value) -> DownloadSummary {
    let mut v = serde_json::json!({
        "id": 7, "url": "https://peskfree.com/files/PowerBIReportServer.exe",
        "file_name": "Microsoft Power BI Report Server September 2026 v15.0.1120.113 [peskfree.com].exe",
        "destination": "C:\\Users\\me\\Downloads\\Microsoft Power BI Report Server September 2026 v15.0.1120.113 [peskfree.com].exe",
        "state": state, "total_bytes": 632 * MIB, "downloaded_bytes": 276 * MIB, "speed_bps": speed, "eta_seconds": eta,
        "created_at_unix": 0, "error": null,
    });
    if let (Some(o), Some(x)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in x {
            o.insert(k.clone(), val.clone());
        }
    }
    serde_json::from_value(v).expect("a download summary")
}

fn new_pw(id: u64) -> (Rc<Pw>, Rc<MinimalSoftwareWindow>) {
    let g = gallery();
    let win = ProgressWindow::new().expect("a Progress window");
    crate::globals!(win);
    let adapter = g.last.borrow().clone().expect("its adapter");
    let pw = Rc::new(Pw {
        id,
        win,
        on_top: Cell::new(false),
        samples: RefCell::new(VecDeque::new()),
        points: Cell::new(0),
        axis: RefCell::new(Axis::default()),
        net_speeds: RefCell::new(HashMap::new()),
        graph_key: RefCell::new(None),
        wings_key: RefCell::new(None),
        nets: RefCell::new(Vec::new()),
        boost: RefCell::new(None),
        connections: RefCell::new(0),
        rail: RefCell::new(RailPick::default()),
        seeds: RefCell::new(SeedsPoll::default()),
        seeds_timer: slint::Timer::default(),
        seeding: Cell::new(false),
        finishing: RefCell::new(None),
        vb: RefCell::new(None),
        details: RefCell::new(Details::default()),
        core_details: RefCell::new(None),
        details_timer: slint::Timer::default(),
    });
    (pw, adapter)
}

/// A minute of history like the owner's: two bursts with a pause between,
/// the networks' own shares under the total.
fn history(pw: &Pw, end: f64, running_now: bool) {
    let mut s = pw.samples.borrow_mut();
    s.clear();
    for i in 0..60 {
        let at = end - 59.0 + i as f64;
        // 8..20 s and 34..60 s carry bytes (to the end only while it runs)
        let on = (8..20).contains(&i) || (34..if running_now { 60 } else { 52 }).contains(&i);
        if !on {
            continue;
        }
        let v = (18.0 + 6.0 * ((i as f64) * 0.7).sin()) * MIB as f64;
        s.push_back(Sample { at, speed: v, up: None, nets: vec![(1, v * 0.62), (2, v * 0.38)] });
    }
    pw.points.set(pw.points.get() + 60);
}

fn nets_running() -> Vec<Net> {
    let n = |id: u32, name: &str, kind: &str, speed: u64, c: usize| Net {
        id,
        name: name.into(),
        kind: kind.into(),
        speed,
        bytes: 0,
        connections: Some(c),
        state: "healthy".into(),
        failure: None,
        source: None,
        ip: Some(format!("192.168.0.{}", 10 + id)),
    };
    vec![n(1, "Ethernet", "ethernet", 12 * MIB, 5), n(2, "Wi-Fi", "wifi", 7 * MIB, 3)]
}

/// The download a state of the window shows, as the gallery draws it.
fn state_summary(pw: &Pw, state: &str) -> DownloadSummary {
    let end = now();
    match state {
        "connecting" => summary("probing", 0, None, serde_json::json!({ "downloaded_bytes": 0 })),
        "downloading" | "cancel-armed" | "details" => {
            history(pw, end, true);
            *pw.nets.borrow_mut() = nets_running();
            *pw.connections.borrow_mut() = 8;
            *pw.boost.borrow_mut() = Some(VoltBoostState::Active);
            summary("downloading", 19 * MIB, Some(19), serde_json::json!({}))
        }
        "paused" | "paused-armed" => {
            history(pw, end, false);
            summary("paused", 0, None, serde_json::json!({}))
        }
        "failed" => {
            history(pw, end, false);
            summary("failed", 0, None, serde_json::json!({ "error": { "kind": "network", "code": "unspecified", "message": "connection reset", "retryable": true } }))
        }
        "finishing-media" => summary("verifying", 0, None, serde_json::json!({ "downloaded_bytes": 632 * MIB, "media": "stream" })),
        "recording" | "recording-armed" => live_summary(pw, "downloading", serde_json::json!({ "captured_secs": 754.0, "segments": 126 })),
        _ => {
            // a torrent seeding
            let mut d = summary("completed", 0, None, serde_json::json!({ "downloaded_bytes": 632 * MIB, "url": "magnet:?xt=urn:btih:abc" }));
            d.torrent = Some(serde_json::from_value(serde_json::json!({ "phase": "seeding", "info_hash": "abc", "uploaded_bytes": 120 * MIB, "upload_bps": 900_000, "peers_connected": 6, "peers_known": 40, "seeded_secs": 380, "seed_waiting": false })).expect("a torrent"));
            d
        }
    }
}

/// Lay the window out as the app shows it: drawn (twice: the first pass lays
/// out, and what it decides, such as which buttons show their words, is drawn
/// by the second). Undrawn, a button's words and icon (each behind an `if` on
/// `icon-only`) are not made yet, and the row would measure without them.
/// Drawn line by line with no line ever painted: the renderer still walks
/// every element (which makes them), but fills no pixels, so this is cheap.
fn settle(adapter: &MinimalSoftwareWindow) {
    struct NoPixels;
    impl LineBufferProvider for NoPixels {
        type TargetPixel = Rgb8Pixel;
        fn process_line(&mut self, _line: usize, _range: core::ops::Range<usize>, _render_fn: impl FnOnce(&mut [Rgb8Pixel])) {}
    }
    for _ in 0..2 {
        adapter.request_redraw();
        adapter.draw_if_needed(|r| {
            r.render_by_line(NoPixels);
        });
    }
}

/// Round 97 (the owner's screenshot: Resume cut at the window's right edge):
/// the real window, drawn by Slint in every language the app ships, in each
/// state whose buttons differ, in the short and the roomy size class, at the
/// scales Windows offers. Widths: the window's least, each size class's edges,
/// and two pixels either side of every width at which the hidden copy drops
/// words (all, then Advanced Settings', Open Folder's, More Details'), where a
/// copy that measures wrong would leave the row too wide. At each: the row's
/// least width is never more than the window's, and whenever the copy says
/// every word fits, the row with every word is exactly what the copy measured.
#[test]
fn the_button_row_fits_every_language_width_and_scale() {
    gallery();
    let mut over: Vec<String> = Vec::new();
    // the hidden copy that decides when words go must measure exactly the row as shown with every word
    // (round 94's copy had no spacer, so it was one gap short of the row it stood for)
    let mut off: Vec<String> = Vec::new();
    let mut checked = 0usize;
    let mut at_edge = 0usize;
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, li % 2 == 0);
        for (si, state) in ["paused", "paused-armed", "downloading", "cancel-armed", "details", "failed", "seeding", "recording", "recording-armed"].iter().enumerate() {
            let (pw, adapter) = new_pw(5000 + (li * 100 + si) as u64);
            let d = state_summary(&pw, state);
            // the seeds poll as already running: its first read would ask the Core, which tests have not started
            pw.seeds.borrow_mut().on = true;
            pw.win.show().expect("shown");
            for scale in [1.0f32, 1.5, 2.0] {
                for h in [384.0f32, 620.0] {
                    let size = |w: f32| PhysicalSize::new((w * scale).round() as u32, (h * scale).round() as u32);
                    adapter.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
                    adapter.set_size(size(724.0));
                    update(&pw, &d);
                    pw.win.set_cancel_armed(state.ends_with("armed"));
                    pw.win.set_details_open(*state == "details");
                    let mut widths: std::collections::BTreeSet<u32> = [708, 709, 810, 811, 919, 920, 1000, 1280, 1600].into_iter().collect();
                    // each size class's steps, read where that class holds
                    for rep in [708.0f32, 860.0, 1000.0] {
                        adapter.set_size(size(rep));
                        settle(&adapter);
                        let full = pw.win.get_measure_w();
                        let steps = [full, full - pw.win.get_measure_adv_w(), full - pw.win.get_measure_adv_w() - pw.win.get_measure_open_w(),
                            full - pw.win.get_measure_adv_w() - pw.win.get_measure_open_w() - pw.win.get_measure_details_w()];
                        for t in steps {
                            for dw in -2i32..=2 {
                                let w = t.floor() as i32 + dw;
                                if (708..=1600).contains(&w) {
                                    widths.insert(w as u32);
                                }
                            }
                        }
                    }
                    for &w in &widths {
                        adapter.set_size(size(w as f32));
                        settle(&adapter);
                        let (need, have, measured) = (pw.win.get_buttons_min_w(), pw.win.get_win_w(), pw.win.get_measure_w());
                        checked += 1;
                        if need > have + 0.01 {
                            over.push(format!("{locale} {state} @{scale} {have:.0}x{h}: the row needs {need:.1}"));
                        }
                        if measured <= have {
                            if (measured - have).abs() < 3.0 {
                                at_edge += 1;
                            }
                            if (measured - need).abs() > 0.5 {
                                off.push(format!("{locale} {state} @{scale} {have:.0}x{h}: the copy measures {measured:.1}, the row with every word needs {need:.1}"));
                            }
                        }
                    }
                }
            }
            pw.win.hide().ok();
        }
    }
    assert!(checked > 25 * 9 * 3 * 2 * 9, "{checked}");
    // the widths at which the copy only just lets every word stay were reached (where a short copy overflows)
    assert!(at_edge > 100, "{at_edge}");
    assert!(over.is_empty(), "{} of {checked} layouts overflow, e.g.:\n{}", over.len(), over.iter().take(40).cloned().collect::<Vec<_>>().join("\n"));
    assert!(off.is_empty(), "{} of {checked} layouts measured wrong, e.g.:\n{}", off.len(), off.iter().take(40).cloned().collect::<Vec<_>>().join("\n"));
}

#[test]
#[ignore = "draws pictures on request (VOLTGET_GALLERY)"]
fn gallery_of_the_progress_window() {
    let Ok(dir) = std::env::var("VOLTGET_GALLERY") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("the gallery folder");
    // the platform first: anything that touches Slint (the fonts' collection) would make the default one
    gallery();
    // (state, sizes) for each language and theme
    let sizes_all: &[(f32, f32, f32)] = &[(724.0, 384.0, 1.0), (708.0, 368.0, 1.0), (780.0, 384.0, 1.0), (1000.0, 620.0, 1.0), (724.0, 384.0, 1.25), (724.0, 384.0, 1.5)];
    let sizes_few: &[(f32, f32, f32)] = &[(724.0, 384.0, 1.0), (708.0, 368.0, 1.0)];
    let looks: &[(&'static str, bool)] = &[("en", true), ("en", false), ("ar", true), ("fa", false)];
    for (li, (locale, dark)) in looks.iter().enumerate() {
        crate::app::set_look_for_test(locale, *dark);
        let states: &[&str] = if li == 0 { &["connecting", "downloading", "paused", "failed", "finishing-media", "cancel-armed", "details"] } else { &["downloading", "paused", "failed"] };
        for (si, state) in states.iter().enumerate() {
            let sizes = if li == 0 && matches!(*state, "paused" | "downloading") { sizes_all } else { sizes_few };
            for &(w, h, scale) in sizes {
                let (pw, adapter) = new_pw(1000 + (li * 100 + si) as u64);
                let end = now();
                let d = match *state {
                    "connecting" => summary("probing", 0, None, serde_json::json!({ "downloaded_bytes": 0 })),
                    "downloading" | "cancel-armed" | "details" => {
                        history(&pw, end, true);
                        *pw.nets.borrow_mut() = nets_running();
                        *pw.connections.borrow_mut() = 8;
                        *pw.boost.borrow_mut() = Some(VoltBoostState::Active);
                        summary("downloading", 19 * MIB, Some(19), serde_json::json!({}))
                    }
                    "paused" => {
                        history(&pw, end, false);
                        summary("paused", 0, None, serde_json::json!({}))
                    }
                    "failed" => {
                        history(&pw, end, false);
                        summary("failed", 0, None, serde_json::json!({ "error": { "kind": "network", "code": "unspecified", "message": "connection reset", "retryable": true } }))
                    }
                    "finishing-media" => summary("verifying", 0, None, serde_json::json!({ "downloaded_bytes": 632 * MIB, "media": "stream" })),
                    _ => {
                        // a torrent seeding
                        let mut d = summary("completed", 0, None, serde_json::json!({ "downloaded_bytes": 632 * MIB, "url": "magnet:?xt=urn:btih:abc" }));
                        d.torrent = Some(serde_json::from_value(serde_json::json!({ "phase": "seeding", "info_hash": "abc", "uploaded_bytes": 120 * MIB, "upload_bps": 900_000, "peers_connected": 6, "peers_known": 40, "seeded_secs": 380, "seed_waiting": false })).expect("a torrent"));
                        d
                    }
                };
                pw.win.show().expect("shown");
                // lay out once at this size, then fill it as the app does (twice: the wings read the laid-out boxes)
                adapter.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
                adapter.set_size(PhysicalSize::new((w * scale).round() as u32, (h * scale).round() as u32));
                update(&pw, &d);
                if *state == "cancel-armed" {
                    pw.win.set_cancel_armed(true);
                }
                if *state == "details" {
                    pw.win.set_details_open(true);
                    pw.win.set_base_h(h);
                }
                update(&pw, &d);
                wings(&pw);
                let name = format!("{locale}-{}-{state}-{}x{}@{scale}.png", if *dark { "dark" } else { "light" }, w as u32, h as u32);
                draw(&adapter, w, if *state == "details" { h + 300.0 } else { h }, scale, &dir.join(name));
                pw.win.hide().ok();
            }
        }
        // done: the completion window the Progress window turns into
        for scale in [1.0f32, 1.5] {
            let g = gallery();
            let cw = CompletionWindow::new().expect("a completion window");
            crate::globals!(cw);
            let adapter = g.last.borrow().clone().expect("its adapter");
            let t = app::lang();
            cw.set_name("Microsoft Power BI Report Server September 2026 v15.0.1120.113 [peskfree.com].exe".into());
            cw.set_origin("peskfree.com".into());
            cw.set_health(t.s("source.health.verified").into());
            cw.set_facts_size(t.ltr(&t.bytes(632 * MIB)).into());
            cw.set_facts_took(t.t("props.log.completedIn", &[("time", t.duration(41).into())]).into());
            cw.set_scan(t.s("scan.clean").into());
            cw.set_scan_tone(3);
            cw.set_path_head("C:\\Users\\me\\Downloads".into());
            cw.set_path_tail("\\Microsoft Power BI Report Server September 2026.exe".into());
            cw.show().expect("shown");
            let name = format!("{locale}-{}-done-508x330@{scale}.png", if *dark { "dark" } else { "light" });
            draw(&adapter, 508.0, 330.0, scale, &dir.join(name));
            cw.hide().ok();
        }
    }
}

// ── round 98: the completion window and Properties, measured as laid out and driven by the keyboard ──

/// A key pressed and let go, as the window gets it from Windows.
fn press(adapter: &MinimalSoftwareWindow, key: impl Into<slint::SharedString>) {
    let text: slint::SharedString = key.into();
    adapter.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    adapter.dispatch_event(WindowEvent::KeyReleased { text });
}

fn sized(adapter: &MinimalSoftwareWindow, w: f32, h: f32, scale: f32) {
    adapter.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    adapter.set_size(PhysicalSize::new((w * scale).round() as u32, (h * scale).round() as u32));
}

/// A completion window as `completion` fills it, in the language set.
fn new_cw(countdown: bool) -> (CompletionWindow, Rc<MinimalSoftwareWindow>) {
    let g = gallery();
    let cw = CompletionWindow::new().expect("a completion window");
    crate::globals!(cw);
    let adapter = g.last.borrow().clone().expect("its adapter");
    let t = app::lang();
    cw.set_name("Microsoft Power BI Report Server September 2026 v15.0.1120.113 [peskfree.com].exe".into());
    cw.set_origin("peskfree.com".into());
    cw.set_health(t.s("source.health.verified").into());
    cw.set_facts_size(t.ltr(&t.bytes(632 * MIB)).into());
    cw.set_facts_took(t.t("props.log.completedIn", &[("time", t.duration(41).into())]).into());
    cw.set_scan(t.s("scan.clean").into());
    cw.set_scan_tone(3);
    cw.set_path_head(t.ltr("C:\\Users\\me\\Downloads").into());
    cw.set_path_tail(t.ltr("\\Microsoft Power BI Report Server September 2026.exe").into());
    if countdown {
        // the longest it gets: Options allows up to 60 seconds
        cw.set_countdown(t.t("progress.closesIn", &[("count", 60i64.into())]).into());
    }
    (cw, adapter)
}

/// The completion window comes in front by itself: an Enter meant for what was
/// there a moment before opens nothing (its Open File is held, `progress::hold`).
#[test]
fn a_completion_window_opens_nothing_at_first() {
    use slint::platform::WindowEvent;
    gallery();
    crate::app::set_look_for_test("en", true);
    let (cw, adapter) = new_cw(false);
    sized(&adapter, 508.0, 330.0, 1.0);
    cw.show().expect("shown");
    adapter.dispatch_event(WindowEvent::WindowActiveChanged(true));
    settle(&adapter);
    let opened = Rc::new(Cell::new(0));
    cw.on_open_file({
        let opened = opened.clone();
        move || opened.set(opened.get() + 1)
    });
    cw.set_can_open(true);
    for (ready, count) in [(false, 0), (true, 1)] {
        cw.set_ready(ready);
        settle(&adapter);
        adapter.dispatch_event(WindowEvent::KeyPressed { text: "\n".into() });
        adapter.dispatch_event(WindowEvent::KeyReleased { text: "\n".into() });
        assert_eq!(opened.get(), count, "ready: {ready}");
    }
}

/// Round 98 (R2): the completion window's four buttons in every language the
/// app ships, with and without the countdown of "close by itself", at the
/// scales Windows offers: drawn by Slint at the size the window asks for, the
/// row's least width is never more than the window's (Open File, the last
/// and the primary one, was cut at the edge: the countdown was the Close
/// button's words in a window fixed at 508 px), and the content's least
/// height never more than its height (the countdown has a line of its own).
#[test]
fn the_completion_window_holds_its_buttons_in_every_language() {
    gallery();
    let mut over: Vec<String> = Vec::new();
    let mut wide: Vec<String> = Vec::new();
    let (mut checked, mut snug, mut tall) = (0usize, 0usize, 0f32);
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, li % 2 == 0);
        for countdown in [false, true] {
            for scale in [1.0f32, 1.25, 1.5, 2.0] {
                let (cw, adapter) = new_cw(countdown);
                sized(&adapter, 508.0, 330.0, scale);
                cw.show().expect("shown");
                settle(&adapter);
                // the size it asks for is the size it gets (the windowing system's part when it shows)
                let (w, h) = (cw.get_fit_w(), cw.get_fit_h());
                tall = tall.max(h);
                sized(&adapter, w, h, scale);
                settle(&adapter);
                let (need, need_h) = (cw.get_foot_min_w(), cw.get_lay_min_h());
                checked += 1;
                if need > w + 0.01 {
                    over.push(format!("{locale} countdown={countdown} @{scale}: the buttons need {need:.1} of {w:.1}"));
                }
                if need_h > h + 0.01 {
                    over.push(format!("{locale} countdown={countdown} @{scale}: the content needs {need_h:.1} of {h:.1} high"));
                }
                if w > 508.01 {
                    wide.push(format!("{locale} countdown={countdown} @{scale}: {w:.1}"));
                }
                if cw.get_foot_snug() {
                    snug += 1;
                }
                // English fits as it is: the window's own 508 px, its buttons at their full paddings
                if *locale == "en" {
                    assert!((w - 508.0).abs() < 0.01 && !cw.get_foot_snug(), "en countdown={countdown} @{scale}: {w} snug {}", cw.get_foot_snug());
                }
                cw.hide().ok();
            }
        }
    }
    eprintln!("completion window: {checked} layouts, {snug} snug, the tallest {tall:.1}, wider than 508: {wide:?}");
    assert_eq!(checked, 25 * 2 * 4);
    assert!(over.is_empty(), "{} of {checked} layouts overflow:\n{}", over.len(), over.join("\n"));
}

/// Round 98 (V5, seen on screen: "...Dow...   \p98-done-en.bin"): the saved
/// path is cut once, in its folders, and the file's own name stays whole
/// while it fits (`.pw-path-head` shrinks to 3ch, `.pw-path-tail` does not
/// shrink); the two fill the field with no gap between them. Left to right
/// in an Arabic or Farsi window too.
#[test]
fn the_saved_path_keeps_the_file_name_whole_and_cuts_only_the_folders() {
    gallery();
    for (locale, dark) in [("en", true), ("ar", false), ("fa", true)] {
        crate::app::set_look_for_test(locale, dark);
        let t = app::lang();
        let (cw, adapter) = new_cw(false);
        sized(&adapter, 508.0, 330.0, 1.0);
        cw.show().expect("shown");
        let read = |cw: &CompletionWindow| (cw.get_path_box_w(), cw.get_path_head_w(), cw.get_path_head_need(), cw.get_path_tail_w(), cw.get_path_tail_need());
        // long folders, a name that fits
        cw.set_path_head(t.ltr("C:\\Users\\someone\\Downloads\\VoltGet-experiment-results\\98-ui-popup-review\\onscreen").into());
        cw.set_path_tail(t.ltr("\\p98-done-en.bin").into());
        settle(&adapter);
        let (field, head, head_need, tail, tail_need) = read(&cw);
        let room = field - 20.0;
        assert!(room > 300.0 && tail_need + 22.0 < room && head_need + tail_need > room, "{locale}: the case is a name that fits beside folders that do not: {field} {head_need} {tail_need}");
        assert!((tail - tail_need).abs() < 0.5, "{locale}: the file's name is whole: {tail:.1} of {tail_need:.1}");
        assert!(head < head_need - 1.0 && head >= 21.5, "{locale}: the folders are the part that is cut: {head:.1} of {head_need:.1}");
        assert!((head + tail - room).abs() < 0.5, "{locale}: the two fill the field, no gap before the name: {head:.1} + {tail:.1} of {room:.1}");
        // a short path: nothing is cut
        cw.set_path_head(t.ltr("C:\\run").into());
        cw.set_path_tail(t.ltr("\\a.bin").into());
        settle(&adapter);
        let (_, head, head_need, tail, tail_need) = read(&cw);
        assert!((head - head_need).abs() < 0.5 && (tail - tail_need).abs() < 0.5, "{locale}: a short path is whole: {head:.1}/{head_need:.1} {tail:.1}/{tail_need:.1}");
        // a name longer than the field: the name is cut at its end, the folders keep their 3ch
        cw.set_path_head(t.ltr("C:\\Users\\someone\\Downloads").into());
        cw.set_path_tail(t.ltr(&format!("\\{}.bin", "a-very-long-file-name-".repeat(8))).into());
        settle(&adapter);
        let (field, head, _, tail, tail_need) = read(&cw);
        assert!(tail_need > field, "{locale}: the case is a name longer than the field");
        assert!((head - 22.0).abs() < 0.5 && (head + tail - (field - 20.0)).abs() < 0.5, "{locale}: {head:.1} + {tail:.1} of {:.1}", field - 20.0);
        cw.hide().ok();
    }
}

/// Round 98 (R4): the completion window answers the keyboard as soon as it
/// shows, as the reference's (`Frame.tsx`): Escape closes it, Enter opens the
/// file when it may be opened; Tab reaches every control, the folder button
/// in the path field among them, and Space presses it. It had no key handler
/// and nothing focused.
#[test]
fn the_completion_window_answers_escape_and_enter() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (cw, adapter) = new_cw(false);
    let count = || Rc::new(Cell::new(0u32));
    let (closed, opened, revealed, details) = (count(), count(), count(), count());
    let c = closed.clone();
    cw.on_close_request(move || c.set(c.get() + 1));
    let c = opened.clone();
    cw.on_open_file(move || c.set(c.get() + 1));
    let c = revealed.clone();
    cw.on_show_in_folder(move || c.set(c.get() + 1));
    let c = details.clone();
    cw.on_details(move || c.set(c.get() + 1));
    sized(&adapter, 508.0, 330.0, 1.0);
    cw.show().expect("shown");
    settle(&adapter);
    press(&adapter, slint::platform::Key::Return);
    assert_eq!((opened.get(), closed.get()), (1, 0), "Enter opens the file");
    press(&adapter, slint::platform::Key::Escape);
    assert_eq!((opened.get(), closed.get()), (1, 1), "Escape closes the window");
    // a file still being scanned, or a threat: Enter opens nothing
    cw.set_can_open(false);
    settle(&adapter);
    press(&adapter, slint::platform::Key::Return);
    assert_eq!(opened.get(), 1, "Enter opens nothing while the file may not be opened");
    cw.set_can_open(true);
    settle(&adapter);
    // Tab walks the controls; Space presses the one that has the keyboard
    for _ in 0..8 {
        press(&adapter, slint::platform::Key::Tab);
        press(&adapter, " ");
    }
    assert!(revealed.get() >= 1, "the folder button in the path field is reached by Tab and pressed by Space");
    assert!(details.get() >= 1, "Details is reached by Tab");
    cw.hide().ok();
}

/// Round 98 (R8): a download removed from the list takes its completion
/// window with it. The window stayed, saying "Download complete" with Open
/// File and Details for a download that no longer exists.
#[test]
fn a_removed_download_takes_its_completion_window_with_it() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (win, _adapter) = new_cw(false);
    let id = 98_008u64;
    DONE.with(|m| m.borrow_mut().insert(id, Rc::new(Cw { win, timer: slint::Timer::default(), on_top: Cell::new(false), held: Rc::default() })));
    on_events(&[UiEvent::Core(CoreEvent::DownloadRemoved { id: DownloadId(id) })]);
    let still = DONE.with(|m| m.borrow_mut().remove(&id)).is_some();
    assert!(!still, "the completion window of a removed download is closed");
}

/// A Properties window with three sections, as `props::open` makes it.
fn new_props() -> (crate::PropsWindow, Rc<MinimalSoftwareWindow>) {
    let g = gallery();
    let win = crate::PropsWindow::new().expect("a Properties window");
    crate::globals!(win);
    let adapter = g.last.borrow().clone().expect("its adapter");
    sized(&adapter, 640.0, 518.0, 1.0);
    let tab = |id: &str, icon: i32| crate::PropTab { id: id.into(), label: id.into(), icon };
    win.set_tabs(slint::ModelRc::new(slint::VecModel::from(vec![tab("general", 0), tab("files", 2), tab("trackers", 4)])));
    win.set_current(0);
    win.set_section("general".into());
    win.set_name("a.bin".into());
    (win, adapter)
}

/// Round 98 (R5): Properties closes on Escape as soon as it opens. Nothing
/// had the keyboard until a tab, a select or the header was clicked, so the
/// key went nowhere.
#[test]
fn properties_closes_on_escape_as_soon_as_it_opens() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (win, adapter) = new_props();
    let closes = Rc::new(Cell::new(0u32));
    let c = closes.clone();
    win.on_close_request(move || c.set(c.get() + 1));
    win.show().expect("shown");
    settle(&adapter);
    press(&adapter, slint::platform::Key::Escape);
    assert_eq!(closes.get(), 1, "Escape closes a Properties window nobody has clicked in yet");
    win.hide().ok();
}

/// Round 98 (R1): the question Properties asks (Move data, Copy with private
/// trackers) takes the keyboard: its Cancel first, Escape cancels the
/// question and not the window, Tab stays between its two buttons, and the
/// arrows do not change the section behind it. Its Cancel never got the
/// keyboard (`focus-req` was 1 from the start, so its handler never ran):
/// with the keyboard on a section's tab, Escape closed the whole window.
#[test]
fn the_properties_question_takes_the_keyboard() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (win, adapter) = new_props();
    let answers = Rc::new(RefCell::new(Vec::<String>::new()));
    let (closes, tabs) = (Rc::new(Cell::new(0u32)), Rc::new(Cell::new(0u32)));
    let c = closes.clone();
    win.on_close_request(move || c.set(c.get() + 1));
    let c = tabs.clone();
    win.on_tab_chosen(move |_| c.set(c.get() + 1));
    // as the shell: the question goes when it is answered
    let (a, w) = (answers.clone(), win.as_weak());
    win.on_dialog_answer(move |x| {
        a.borrow_mut().push(x.to_string());
        if let Some(w) = w.upgrade() {
            w.set_dialog(crate::Dialog::default());
        }
    });
    win.show().expect("shown");
    settle(&adapter);
    // the audit's scenario: the keyboard is on a section's tab when the question comes up
    press(&adapter, slint::platform::Key::Tab);
    let ask = || {
        win.set_dialog(crate::Dialog { shown: true, kind: 0, title: "Move the data?".into(), body: "To this folder.".into(), ok: "Move".into(), ok_kind: 1, cancel: "Cancel".into(), ..Default::default() });
        settle(&adapter);
    };
    let last = || answers.borrow().last().cloned().unwrap_or_default();
    ask();
    press(&adapter, slint::platform::Key::Escape);
    assert_eq!(closes.get(), 0, "Escape is the question's, not the window's");
    assert_eq!(*answers.borrow(), ["cancel"], "Escape cancels the question");
    // Cancel has the keyboard first: Enter presses it
    ask();
    press(&adapter, slint::platform::Key::Return);
    assert_eq!((answers.borrow().len(), last().as_str()), (2, "cancel"), "Cancel has the keyboard when the question shows");
    // Tab goes to the approving button, and back: never to the window behind
    ask();
    press(&adapter, slint::platform::Key::Tab);
    press(&adapter, slint::platform::Key::Return);
    assert_eq!((answers.borrow().len(), last().as_str()), (3, "ok"), "Tab moves to the approving button");
    ask();
    press(&adapter, slint::platform::Key::Tab);
    press(&adapter, slint::platform::Key::Tab);
    press(&adapter, slint::platform::Key::Return);
    assert_eq!((answers.borrow().len(), last().as_str()), (4, "cancel"), "a second Tab is back on Cancel");
    ask();
    for _ in 0..5 {
        press(&adapter, slint::platform::Key::Tab);
    }
    press(&adapter, slint::platform::Key::Return);
    assert_eq!((answers.borrow().len(), last().as_str()), (5, "ok"), "Tab never leaves the question");
    // the arrows are not the sections' while it shows
    ask();
    press(&adapter, slint::platform::Key::DownArrow);
    press(&adapter, slint::platform::Key::UpArrow);
    assert_eq!(tabs.get(), 0, "the section behind the question does not change");
    press(&adapter, slint::platform::Key::Escape);
    assert_eq!((answers.borrow().len(), closes.get()), (6, 0));
    // answered: the window has the keyboard again
    settle(&adapter);
    press(&adapter, slint::platform::Key::Escape);
    assert_eq!(closes.get(), 1, "with the question gone, Escape is the window's again");
    win.hide().ok();
}

/// Round 98 (R7): the pencil beside a torrent's file puts the keyboard in
/// the name's box, and Escape ends the rename, not the window. The box was
/// never focused (its `focus-req: 1` was its first value), so typing went
/// nowhere and Escape closed Properties.
#[test]
fn the_rename_box_takes_the_keyboard_and_escape_ends_only_the_rename() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (win, adapter) = new_props();
    win.set_current(1);
    win.set_section("files".into());
    win.set_native(true);
    win.set_files_editable(true);
    let file = |editing: bool| crate::TorFile { index: 0, name: "folder/a.bin".into(), tip: "".into(), pct: "50%".into(), size: "1 MB".into(), selected: true, prio: 1, editing };
    let files = Rc::new(slint::VecModel::from(vec![file(false)]));
    win.set_files(slint::ModelRc::from(files.clone()));
    win.set_file_prios(slint::ModelRc::new(slint::VecModel::from(vec![slint::SharedString::from("Low"), "Normal".into(), "High".into(), "Highest".into()])));
    let (closes, cancels) = (Rc::new(Cell::new(0u32)), Rc::new(Cell::new(0u32)));
    let c = closes.clone();
    win.on_close_request(move || c.set(c.get() + 1));
    // as the shell: the row is no longer being renamed
    let (c, f) = (cancels.clone(), files.clone());
    win.on_rename_cancel(move || {
        c.set(c.get() + 1);
        slint::Model::set_row_data(&*f, 0, file(false));
    });
    win.show().expect("shown");
    settle(&adapter);
    // the keyboard is on a section's tab, and the pencil is pressed
    press(&adapter, slint::platform::Key::Tab);
    win.set_rename_draft("folder/a.bin".into());
    slint::Model::set_row_data(&*files, 0, file(true));
    settle(&adapter);
    press(&adapter, "x");
    assert!(win.get_rename_draft().contains('x'), "typing goes into the name's box: {:?}", win.get_rename_draft());
    press(&adapter, slint::platform::Key::Escape);
    assert_eq!((cancels.get(), closes.get()), (1, 0), "Escape ends the rename, not the window");
    // the rename over, the window has the keyboard again
    settle(&adapter);
    press(&adapter, slint::platform::Key::Escape);
    assert_eq!(closes.get(), 1, "with the rename over, Escape is the window's again");
    win.hide().ok();
}

/// Round 98 (R2): the countdown of "close by itself" counts down to closing,
/// is a line of the window (not the Close button's words, which made the row
/// too wide), and holds while the scan reports a threat (the reference's
/// `auto`: a threat is not closed on its own before it is read).
#[test]
fn the_countdown_is_its_own_line_closes_at_zero_and_never_under_a_threat() {
    assert_eq!(auto_close_step(10, false), AutoClose::Show(9));
    assert_eq!(auto_close_step(2, false), AutoClose::Show(1));
    assert_eq!(auto_close_step(1, false), AutoClose::Close);
    assert_eq!(auto_close_step(0, false), AutoClose::Close);
    for left in [0, 1, 5, 60] {
        assert_eq!(auto_close_step(left, true), AutoClose::Hold, "{left}");
    }
    let ui = include_str!("../ui/progress.slint").replace("\r\n", "\n");
    let cw = &ui[ui.find("export component CompletionWindow").expect("the completion window")..];
    assert!(cw.contains("tone: 1; text: I18n.t(\"common.close\"); has-icon: false;"), "Close says Close");
    assert!(!cw.contains("root.countdown : I18n.t(\"common.close\")"), "the countdown is not a button's words");
    assert!(cw.contains("if root.countdown != \"\": HRow {"), "the countdown has its line");
    assert!(cw.contains("width: root.fit-w;") && cw.contains("out property <length> fit-w: max(508px, lay.min-width);"), "the window is as wide as its buttons need, 508 px at least");
}

/// Round 98 (R9): what Properties has to say (a copy done, a refusal, where a
/// torrent file was exported) is said in Properties: it was put in the main
/// window only, which is in the notification area by default when Properties
/// is opened from a completion window, or behind this one.
#[test]
fn what_properties_says_is_said_in_properties() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (win, adapter) = new_props();
    let timer = slint::Timer::default();
    let dismissed = Rc::new(Cell::new(0u32));
    let c = dismissed.clone();
    win.on_toast_dismiss(move || c.set(c.get() + 1));
    win.show().expect("shown");
    settle(&adapter);
    assert!(!win.get_toast().shown);
    crate::props::say_in(&win, &timer, "Torrent file exported.".into(), "C:\\Users\\me\\a.torrent".into(), crate::notice::NoticeKind::Success);
    let said = win.get_toast();
    assert!(said.shown && said.kind == 0 && said.text == "Torrent file exported." && said.detail.ends_with("a.torrent") && !said.dismiss.is_empty(), "{said:?}");
    crate::props::say_in(&win, &timer, "That is not possible for this download right now.".into(), String::new(), crate::notice::NoticeKind::Warn);
    assert!(win.get_toast().shown && win.get_toast().kind == 2 && win.get_toast().detail.is_empty());
    // its Dismiss is drawn and reached by the keyboard
    settle(&adapter);
    for _ in 0..24 {
        if dismissed.get() > 0 {
            break;
        }
        press(&adapter, slint::platform::Key::Tab);
        press(&adapter, " ");
    }
    assert_eq!(dismissed.get(), 1, "Tab reaches Dismiss, Space presses it");
    win.hide().ok();
    // nothing Properties says goes to the main window alone: one fallback (a move that ended with no window open)
    let src = include_str!("props.rs").replace("\r\n", "\n");
    assert_eq!(src.matches("crate::windows::in_app_toast(").count(), 1, "only the fallback of `say`");
    assert_eq!(src.matches("crate::tools::command_failed(").count(), 0, "a refusal is said by `failed`, in the window");
}

/// Round 98 (R11): Properties' button rows (Trackers: the share buttons and
/// Edit / Use the torrent's own / Announce now; Seeding) in every language,
/// at the window's least and default sizes: the buttons wrap, so no button is
/// narrower than its words and no line runs past the panel. They were single
/// rows whose buttons shrank and cut their words ("Копировать magnet-ссы…").
#[test]
fn properties_button_rows_wrap_and_cut_no_word_in_any_language() {
    gallery();
    let mut bad: Vec<String> = Vec::new();
    let (mut checked, mut wrapped) = (0usize, 0usize);
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, li % 2 == 0);
        for (w, h) in [(540.0f32, 434.0f32), (640.0, 518.0)] {
            let (win, adapter) = new_props();
            sized(&adapter, w, h, 1.0);
            win.set_current(2);
            win.set_section("trackers".into());
            win.set_native(true);
            win.set_has_v1(true);
            win.set_has_v2(true);
            win.set_custom_trackers(true);
            win.set_can_announce(true);
            win.show().expect("shown");
            settle(&adapter);
            settle(&adapter);
            let share = (win.get_t_share_cut(), win.get_t_share_over(), win.get_t_share_lines());
            let row = (win.get_t_row_cut(), win.get_t_row_over(), win.get_t_row_lines());
            win.set_section("seeding".into());
            win.set_can_stop_seeding(true);
            settle(&adapter);
            settle(&adapter);
            let seed = (win.get_t_row_cut(), win.get_t_row_over(), win.get_t_row_lines());
            for (name, (cut, over, lines), least) in [("share", share, 2), ("trackers", row, 1), ("seeding", seed, 1)] {
                checked += 1;
                // drawn and measured: the two share rows are two lines at least, the others one
                if lines < least {
                    bad.push(format!("{locale} {w}x{h} {name}: {lines} lines, not drawn"));
                }
                if cut > 0.01 || over > 0.01 {
                    bad.push(format!("{locale} {w}x{h} {name}: {cut:.1} px of a button's words cut, {over:.1} px past the panel"));
                }
                if lines > least {
                    wrapped += 1;
                }
            }
            win.hide().ok();
        }
    }
    eprintln!("properties rows: {checked} checked, {wrapped} wrapped");
    assert_eq!(checked, 25 * 2 * 3);
    assert!(wrapped > 0, "some language's row is longer than the panel: the case is covered");
    assert!(bad.is_empty(), "{} of {checked}:\n{}", bad.len(), bad.join("\n"));
}

/// Round 98 (R12): General's and Peers' selects (priority, speed limit, the
/// upload limit) hold their longest choice in every language. At a fixed
/// 110 px Russian's "Unlimited" read "Без огр…".
#[test]
fn properties_selects_hold_their_longest_choice_in_every_language() {
    gallery();
    let strs = |v: Vec<String>| slint::ModelRc::new(slint::VecModel::from(v.into_iter().map(slint::SharedString::from).collect::<Vec<_>>()));
    let row = |k: String, kind: i32| crate::PropRow { k: k.into(), v: "".into(), kind, lead: "".into(), detail: "".into() };
    let mut bad: Vec<String> = Vec::new();
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, li % 2 == 0);
        let t = app::lang();
        let (win, adapter) = new_props();
        win.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![row(t.s("priority.label"), 3), row(t.s("props.speedLimit"), 4), row(t.s("torrent.uploadLimit"), 6)])));
        win.set_priorities(strs(vec![t.s("priority.high"), t.s("priority.normal"), t.s("priority.low")]));
        win.set_limits(strs(vec![t.s("speed.unlimited"), t.limit_speed(512 * 1024), t.limit_speed(10 * MIB)]));
        win.set_uploads(strs(vec![t.s("torrent.uploadFollowsGlobal"), t.limit_speed(512 * 1024)]));
        win.show().expect("shown");
        settle(&adapter);
        settle(&adapter);
        let cut = win.get_t_sel_cut();
        if cut > 0.01 {
            bad.push(format!("{locale}: {cut:.1} px of a select's longest choice does not fit"));
        }
        // the measure is live: a choice longer than the panel is cut, and says so
        if li == 0 {
            win.set_limits(strs(vec!["an absurdly long choice ".repeat(12)]));
            settle(&adapter);
            settle(&adapter);
            assert!(win.get_t_sel_cut() > 100.0, "the measure reads the choices: {}", win.get_t_sel_cut());
        }
        win.hide().ok();
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ── round 99: the Progress window in every state, read from Slint's own item tree (`crate::probe`) ──

use crate::probe::{self, Rect, Scene, TextSeen};

/// A site's name as long as real ones are (GitHub's release downloads come from it).
const LONG_SITE: &str = "githubusercontent.com";

/// Every state the window shows a download in: starting (Probing), downloading, a Pause under way, paused (and
/// with Cancel armed), Cancel armed while it runs, starting again after Resume (Probing with bytes), queued,
/// finishing (Verifying), failed, cancelled, More Details open, a torrent seeding. Completed is the completion
/// window (its own test below).
const STATES: &[&str] = &["starting", "downloading", "pausing", "paused", "paused-armed", "cancel-armed", "resuming", "queued", "verifying", "failed", "cancelled", "details", "seeding"];

/// Windows' display scales, 100 % to 250 %.
const SCALES: &[f32] = &[1.0, 1.25, 1.5, 1.75, 2.0, 2.5];

/// The download a state shows, as the app has it then (the list's summary: a Pause under way has no speed and
/// no time left, `mainwin.rs`), from a site with a long name.
fn matrix_summary(pw: &Pw, state: &str) -> DownloadSummary {
    let end = now();
    let mut d = match state {
        "starting" => summary("probing", 0, None, serde_json::json!({ "downloaded_bytes": 0 })),
        "resuming" => summary("probing", 0, None, serde_json::json!({})),
        "queued" => {
            history(pw, end, false);
            summary("queued", 0, None, serde_json::json!({}))
        }
        "pausing" => {
            history(pw, end, true);
            let d = summary("downloading", 0, None, serde_json::json!({}));
            // Pause pressed: the mark the status reads (`crate::pausing`), on the download's own id
            crate::pausing::ask(d.id.0);
            d
        }
        "cancelled" => {
            history(pw, end, false);
            summary("cancelled", 0, None, serde_json::json!({}))
        }
        "verifying" => state_summary(pw, "finishing-media"),
        other => state_summary(pw, other),
    };
    if d.torrent.is_none() {
        let health = match state {
            "starting" | "resuming" => "resolving",
            "failed" => "unavailable",
            _ => "verified",
        };
        d.source = serde_json::from_value(serde_json::json!({ "label": LONG_SITE, "origin": "site", "health": health })).expect("a source");
    }
    d
}

/// The window in `state` at `w` x `h` (More Details: 300 px more under it) and `scale`, filled as the app fills
/// it and drawn; its box in logical pixels.
fn lay_out(pw: &Pw, adapter: &MinimalSoftwareWindow, d: &DownloadSummary, state: &str, w: f32, h: f32, scale: f32) -> Rect {
    let details = state == "details";
    let total_h = if details { h + 300.0 } else { h };
    adapter.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    adapter.set_size(PhysicalSize::new((w * scale).round() as u32, (total_h * scale).round() as u32));
    pw.details.borrow_mut().want(details);
    pw.win.set_base_h(h);
    update(pw, d);
    pw.win.set_cancel_armed(state.ends_with("armed"));
    pw.win.set_details_open(details);
    settle(adapter);
    let k = pw.win.window().scale_factor();
    let size = pw.win.window().size();
    Rect { x: 0.0, y: 0.0, w: size.width as f32 / k, h: size.height as f32 / k }
}

/// The buttons of the row at the window's foot (five; six while a live stream is recorded), from its start edge to its
/// end edge as the reader reads them (right to left in Arabic and Persian).
fn row_buttons(s: &Scene, win: Rect, rtl: bool) -> Vec<probe::ButtonSeen> {
    let mut row: Vec<_> = s.buttons.iter().filter(|b| b.r.y > win.h - 75.0).cloned().collect();
    row.sort_by(|a, b| a.r.x.total_cmp(&b.r.x));
    if rtl {
        row.reverse();
    }
    row
}

/// What a state must say and offer, by the window's own rules (`model::Status`, as the list and the Core
/// have them): checked once a language and state, at the default size.
fn state_facts(pw: &Pw, d: &DownloadSummary, state: &str, s: &Scene, win: Rect, locale: &str) -> Vec<String> {
    let t = app::lang();
    let rtl = t.rtl();
    let st = model::status_of(d, None);
    let mut bad = Vec::new();
    let mut want = |ok: bool, what: String| {
        if !ok {
            bad.push(format!("{locale} {state}: {what}"));
        }
    };
    // the state's word, in its place: the title's end (its start in a right-to-left window)
    let status = pw.win.get_status().to_string();
    want(status == t.s(st.def().label), format!("status \"{status}\", the state is {:?}", st));
    if let Some(at) = s.texts.iter().find(|x| x.text == status) {
        let at_end = if rtl { at.drawn.x < win.w / 2.0 } else { at.drawn.right() > win.w / 2.0 };
        want(at_end, format!("the state's word at {} is not at the title's end", at.drawn));
    } else {
        want(false, format!("the state's word \"{status}\" is not drawn"));
    }
    // the row: More Details, Advanced Settings, Open Folder, then Cancel (or Stop Seeding), the primary button last
    let row = row_buttons(s, win, rtl);
    let labels: Vec<&str> = row.iter().map(|b| b.label.as_str()).collect();
    let seeding = state == "seeding";
    let more = if state == "details" { t.s("progress.lessDetails") } else { t.s("progress.moreDetails") };
    let (fourth, primary) = if seeding {
        (t.s("menu.stopSeeding"), t.s("menu.open"))
    } else {
        (if state.ends_with("armed") { t.s("progress.cancelAgain") } else { t.s("menu.cancel") }, if st.can_resume() { t.s("progress.resume") } else { t.s("toolbar.pause") })
    };
    let expected = [more, t.s("progress.advancedSettings"), t.s("menu.openFolder"), fourth, primary];
    want(labels == expected.iter().map(String::as_str).collect::<Vec<_>>(), format!("the row reads {labels:?}, not {expected:?}"));
    if row.len() == 5 {
        // only what can be done now can be pressed: as the list offers it (and the Core accepts it)
        let (cancel_ok, primary_ok) = if seeding { (pw.win.get_can_stop_seeding(), true) } else { (st.can_cancel(), st.can_resume() || st.can_pause()) };
        want(row[3].enabled == cancel_ok, format!("\"{}\" can{} be pressed while {:?}", row[3].label, if row[3].enabled { "" } else { "not" }, st));
        want(row[4].enabled == primary_ok, format!("\"{}\" can{} be pressed while {:?}", row[4].label, if row[4].enabled { "" } else { "not" }, st));
        want(row[0].enabled && row[1].enabled && row[2].enabled, "More Details, Advanced Settings and Open Folder can always be pressed".into());
    }
    // the figures: a speed only while bytes move (never a frozen one), the same figure as the legend's total
    let moving = matches!(state, "downloading" | "cancel-armed" | "details");
    let start = pw.win.get_start_value().to_string();
    let legend: Vec<String> = pw.win.get_legend_rows().iter().flat_map(|r| r.items.iter().map(|i| i.text.to_string()).collect::<Vec<_>>()).collect();
    if seeding {
        want(pw.win.get_start_kind() == Fig::Upload as i32 && start == t.ltr(&t.rate(900_000)), format!("seeding: UPLOAD reads \"{start}\""));
    } else if moving {
        let speed = t.ltr(&t.speed(d.speed_bps));
        want(start == speed, format!("DOWNLOAD reads \"{start}\", the speed is \"{speed}\""));
        want(legend.first().is_some_and(|l| l.contains(&t.ltr(&t.rate(d.speed_bps)))), format!("the legend's total {legend:?} is not the speed \"{speed}\""));
        want(pw.win.get_end_value() == t.ltr(&t.num(8.0, 0)), format!("CONNECTIONS reads \"{}\"", pw.win.get_end_value()));
    } else {
        want(start == "—", format!("DOWNLOAD reads \"{start}\" while nothing moves"));
        want(pw.win.get_end_value() == "—", format!("CONNECTIONS reads \"{}\" while nothing moves", pw.win.get_end_value()));
        want(legend.first().is_some_and(|l| *l == t.s("progress.legend.total")), format!("the legend {legend:?} names a speed while nothing moves"));
    }
    // how far: the percentage, done of the total (sizes left to right in a right-to-left window)
    let frac = model::fraction(d);
    let pct = pw.win.get_percent().to_string();
    want(pct == frac.filter(|_| d.total_bytes.is_some()).map_or("—".to_string(), |f| t.percent(f)), format!("the percentage reads \"{pct}\""));
    let of = pw.win.get_of_line().to_string();
    if !seeding {
        let (done, total) = (t.ltr(&t.bytes(d.downloaded_bytes)), t.ltr(&t.bytes(d.total_bytes.unwrap_or(0))));
        want(of.contains(&done) && of.contains(&total), format!("the sizes read \"{of}\", not {done} of {total}"));
        want(!rtl || of.contains('\u{2066}'), format!("the sizes \"{of}\" are not isolated left to right"));
    }
    // the line under them: the time left while it moves, why it failed, else what it is doing
    let left = pw.win.get_left_line().to_string();
    let expect_left = match state {
        "downloading" | "cancel-armed" | "details" => t.t("progress.timeLeftValue", &[("time", t.duration(19).into())]),
        "starting" | "resuming" => t.s("progress.calculating"),
        "failed" => t.s(crate::props::download_error_key(d.error.as_ref().expect("an error"))),
        _ => t.s(st.def().label),
    };
    if !seeding {
        want(left == expect_left, format!("the line under the sizes reads \"{left}\", not \"{expect_left}\""));
    }
    bad
}

/// Round 99: the Progress window in every state it shows a download in (`STATES`), in every language the app
/// ships, at every display scale Windows offers (100 % to 250 %), at its least size, its own size and a roomy
/// one: laid out and drawn by Slint, then read from Slint's own item tree. At each layout nothing is cut or
/// out of place: every button wholly in the window and none over another, every word of a button, the state,
/// the figures, the sizes and the time left whole (only a file's or a site's name, a failure's sentence, the
/// path, a network's name and Volt Boost's line may end in "…"), every text inside the window and over no
/// other text or button. At the default size, in each language and state, the window says and offers what the
/// state is: its word, the five buttons in their order (mirrored in Arabic and Persian), Cancel and
/// Pause / Resume enabled exactly as the list (and the Core) allows them, a speed only while bytes move (the
/// same as the legend's), the percentage, done of the total, the time left or what it is doing or why it failed.
#[test]
fn every_state_of_the_progress_window_holds_in_every_language_and_scale() {
    gallery();
    let mut layouts = 0usize;
    let mut defects: Vec<String> = Vec::new();
    let mut kinds: std::collections::BTreeMap<String, (usize, Vec<String>)> = std::collections::BTreeMap::new();
    let mut facts: Vec<String> = Vec::new();
    let mut widest: Vec<(f32, &str)> = Vec::new();
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, li % 2 == 0);
        let t = app::lang();
        for (si, state) in STATES.iter().enumerate() {
            let (pw, adapter) = new_pw(9900 + (li * 100 + si) as u64);
            let d = matrix_summary(&pw, state);
            pw.seeds.borrow_mut().on = true;
            pw.win.show().expect("shown");
            // what may end in "…": the file's name, the site's, a failure's sentence, the path, networks' names, Volt Boost's line
            let mut may: Vec<String> = vec![d.file_name.clone(), LONG_SITE.into(), t.ltr(&d.destination), pw.win.get_rail_title().to_string()];
            if let Some(e) = &d.error {
                may.push(t.s(crate::props::download_error_key(e)));
            }
            for n in pw.nets.borrow().iter() {
                may.push(n.name.clone());
                may.extend(n.ip.clone());
            }
            let mut sizes: Vec<(f32, f32, f32)> = SCALES.iter().flat_map(|&k| [(708.0, 368.0, k), (724.0, 384.0, k)]).collect();
            sizes.push((1000.0, 620.0, 1.0));
            for (w, h, scale) in sizes {
                let win = lay_out(&pw, &adapter, &d, state, w, h, scale);
                let s = probe::scene(pw.win.window(), t.rtl());
                let may_cut = |x: &TextSeen| may.iter().any(|m| *m == x.text) || pw.win.get_rail_title() == x.text.as_str();
                layouts += 1;
                for f in probe::defects(&s, win, &may_cut) {
                    let kind: String = f.split('"').enumerate().filter(|(i, _)| i % 2 == 0).map(|(_, p)| p.split(['[', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9']).next().unwrap_or("")).collect::<Vec<_>>().join("…");
                    let line = format!("{locale} {state} {w}x{h}@{scale}: {f}");
                    if matches!(*locale, "en" | "el") && (w, h, scale) == (724.0, 384.0, 1.0) {
                        eprintln!("  · {line}");
                    }
                    let k = kinds.entry(format!("{state}: {kind}")).or_default();
                    k.0 += 1;
                    if k.1.len() < 4 {
                        k.1.push(line.clone());
                    }
                    defects.push(line);
                }
                if (w, h, scale) == (724.0, 384.0, 1.0) {
                    facts.extend(state_facts(&pw, &d, state, &s, win, locale));
                    if *state == "paused-armed" {
                        widest.push((pw.win.get_measure_w(), locale));
                    }
                }
            }
            crate::pausing::forget(d.id.0);
            pw.win.hide().ok();
        }
    }
    widest.sort_by(|a, b| b.0.total_cmp(&a.0));
    eprintln!("progress window: {layouts} layouts; the widest rows (paused, Cancel armed, every word): {:?}", &widest[..6.min(widest.len())]);
    for (k, (n, examples)) in &kinds {
        eprintln!("  {n:5}  {k}");
        for e in examples {
            eprintln!("           {e}");
        }
    }
    assert_eq!(layouts, 25 * STATES.len() * (SCALES.len() * 2 + 1));
    assert!(facts.is_empty(), "{} wrong:\n{}", facts.len(), facts.join("\n"));
    assert!(defects.is_empty(), "{} defects in {layouts} layouts, e.g.:\n{}", defects.len(), defects.iter().take(80).cloned().collect::<Vec<_>>().join("\n"));
}

/// The owner's report that started rounds 94 to 99, as it was: `100mb (1).bin` from rabisu.com, paused at 56 %,
/// in a 780 x 384 window. Resume was cut at the window's edge, the row was wider than the window, Stop stood
/// beside Resume, the graph's axis read "20.000 MB/s" and its legend "Total (0.000 KB/s)". Here in every
/// language, at every scale, at that size and at the least one: the five buttons a paused download has, each
/// wholly in the window, Resume last, with its word, and pressable; a round axis; no speed of nothing; and the
/// state, 56 % and the sizes said. DOWNLOAD and CONNECTIONS say "—" on purpose: nothing is known to move (RC2
/// issue 03). Draws the same layouts with `VOLTGET_GALLERY` set.
#[test]
fn the_owners_download_paused_at_56_percent_is_whole_and_offers_resume() {
    gallery();
    let pictures = std::env::var("VOLTGET_GALLERY").ok().map(std::path::PathBuf::from);
    if let Some(dir) = &pictures {
        std::fs::create_dir_all(dir).expect("the gallery folder");
    }
    let mut bad: Vec<String> = Vec::new();
    let mut layouts = 0usize;
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, true);
        let t = app::lang();
        let (pw, adapter) = new_pw(15_600 + li as u64);
        history(&pw, now(), false);
        let mut d = summary("paused", 0, None, serde_json::json!({
            "url": "https://rabisu.com/100mb.bin", "file_name": "100mb (1).bin", "destination": "C:\\Users\\me\\Downloads\\100mb (1).bin",
            "total_bytes": 100 * MIB, "downloaded_bytes": 56 * MIB,
        }));
        d.source = serde_json::from_value(serde_json::json!({ "label": "rabisu.com", "origin": "site", "health": "verified" })).expect("a source");
        pw.seeds.borrow_mut().on = true;
        pw.win.show().expect("shown");
        for &(w, h) in &[(780.0f32, 384.0f32), (708.0, 368.0)] {
            for &scale in SCALES {
                let win = lay_out(&pw, &adapter, &d, "paused", w, h, scale);
                let s = probe::scene(pw.win.window(), t.rtl());
                layouts += 1;
                let at = format!("{locale} {w}x{h}@{scale}");
                bad.extend(probe::defects(&s, win, &|x: &TextSeen| x.text == d.file_name).into_iter().map(|f| format!("{at}: {f}")));
                bad.extend(state_facts(&pw, &d, "paused", &s, win, &at));
                let row = row_buttons(&s, win, t.rtl());
                let resume = row.last().expect("a button row");
                let inside = resume.r.x >= 0.0 && resume.r.right() <= win.w && resume.r.y >= 0.0 && resume.r.y + resume.r.h <= win.h;
                if resume.label != t.s("progress.resume") || !resume.enabled || !inside {
                    bad.push(format!("{at}: Resume is \"{}\" enabled {} at {}", resume.label, resume.enabled, resume.r));
                }
                if !s.texts.iter().any(|x| x.text == t.s("progress.resume")) {
                    bad.push(format!("{at}: Resume's word is not drawn"));
                }
                if pw.win.get_percent() != t.percent(0.56).as_str() {
                    bad.push(format!("{at}: \"{}\" is not 56 %", pw.win.get_percent()));
                }
                // the axis's foot in the language's digits, as its top is
                let foot = t.num(0.0, 0);
                if !s.texts.iter().any(|x| x.text == foot) || (foot != "0" && s.texts.iter().any(|x| x.text == "0")) {
                    bad.push(format!("{at}: the axis's zero is not \"{foot}\""));
                }
                // neither a speed of 0 nor an axis with three decimals anywhere in the window
                let (zero, axis) = (t.rate(0), t.rate(20 * MIB));
                for x in &s.texts {
                    if x.text.contains(&zero) || x.text.contains(&axis) {
                        bad.push(format!("{at}: \"{}\" is shown while nothing moves", x.text));
                    }
                }
                if let Some(dir) = pictures.as_ref().filter(|_| matches!(*locale, "en" | "de" | "el" | "ar" | "fa") && (scale <= 1.5 || scale == 2.0)) {
                    wings(&pw);
                    draw(&adapter, w, h, scale, &dir.join(format!("owner-56-{locale}-{w}x{h}@{scale}.png")));
                }
            }
        }
        pw.win.hide().ok();
    }
    assert_eq!(layouts, 25 * 2 * SCALES.len());
    assert!(bad.is_empty(), "{} wrong in {layouts} layouts:\n{}", bad.len(), bad.iter().take(60).cloned().collect::<Vec<_>>().join("\n"));
}

/// Round 99: a Pause under way (Pausing: the Core still saves what it has, on a slow disk or with many
/// connections for seconds; round 97 saw more than 5 s on screen) can still be given up: the Core's cancel
/// outranks a pause that has not ended (`VoltGetCore::pause` / `cancel`), and the list offers Cancel then
/// (`Status::can_cancel`). The Progress window's Cancel Download could not be pressed meanwhile.
#[test]
fn cancel_download_stays_offered_while_a_pause_is_under_way() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (pw, adapter) = new_pw(9_801);
    let d = matrix_summary(&pw, "pausing");
    pw.win.show().expect("shown");
    assert_eq!(model::status_of(&d, None), model::Status::Pausing, "the case is a Pause under way");
    let win = lay_out(&pw, &adapter, &d, "pausing", 724.0, 384.0, 1.0);
    let row = row_buttons(&probe::scene(pw.win.window(), false), win, false);
    crate::pausing::forget(d.id.0);
    assert_eq!(row.len(), 5);
    assert_eq!(row[3].label, "Cancel Download");
    assert!(row[3].enabled && pw.win.get_can_stop(), "Cancel Download can be pressed while the pause is under way");
    assert!(!row[4].enabled, "a second Pause cannot be pressed meanwhile, nor Resume yet: {:?}", row[4]);
    pw.win.hide().ok();
}

/// A live stream's download as the app has it while it is recorded: no size to reach, and what the capture holds.
fn live_summary(pw: &Pw, state: &str, capture: serde_json::Value) -> DownloadSummary {
    let running = state == "downloading";
    history(pw, now(), running);
    let mut d = summary(state, if running { MIB } else { 0 }, None, serde_json::json!({ "total_bytes": null, "media": "stream", "capture": capture }));
    d.source = serde_json::from_value(serde_json::json!({ "label": LONG_SITE, "origin": "site", "health": "verified" })).expect("a source");
    d
}

/// A-03: a live recording can be ended and kept from its own window: Stop and Keep stands beside Cancel and Pause,
/// which stay what they are; in every language, at every scale, at the window's least size and its own, wholly in
/// the window (with Cancel armed too). No other download's window has it, nor a recording that is not running.
#[test]
fn a_live_recording_offers_stop_and_keep_beside_cancel_and_pause() {
    gallery();
    let recording = serde_json::json!({ "captured_secs": 754.0, "segments": 126 });
    let ended = serde_json::json!({ "captured_secs": 754.0, "segments": 126, "end": "stopped" });
    let mut bad: Vec<String> = Vec::new();
    let mut layouts = 0usize;
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, li % 2 == 0);
        let t = app::lang();
        for (si, state) in ["recording", "recording-armed"].iter().enumerate() {
            let (pw, adapter) = new_pw(17_000 + (li * 10 + si) as u64);
            let d = live_summary(&pw, "downloading", recording.clone());
            pw.seeds.borrow_mut().on = true;
            pw.win.show().expect("shown");
            let cancel = if state.ends_with("armed") { t.s("progress.cancelAgain") } else { t.s("menu.cancel") };
            let expected = [t.s("progress.moreDetails"), t.s("progress.advancedSettings"), t.s("menu.openFolder"), t.s("progress.stopKeep"), cancel, t.s("toolbar.pause")];
            for &(w, h) in &[(708.0f32, 368.0f32), (724.0, 384.0)] {
                for &scale in SCALES {
                    let win = lay_out(&pw, &adapter, &d, state, w, h, scale);
                    let s = probe::scene(pw.win.window(), t.rtl());
                    layouts += 1;
                    let at = format!("{locale} {state} {w}x{h}@{scale}");
                    let row = row_buttons(&s, win, t.rtl());
                    let labels: Vec<&str> = row.iter().map(|b| b.label.as_str()).collect();
                    if labels != expected.iter().map(String::as_str).collect::<Vec<_>>() {
                        bad.push(format!("{at}: the row reads {labels:?}, not {expected:?}"));
                    }
                    if let Some(b) = row.iter().find(|b| !b.enabled) {
                        bad.push(format!("{at}: \"{}\" cannot be pressed", b.label));
                    }
                    let may_cut = |x: &TextSeen| x.text == d.file_name || x.text == LONG_SITE || pw.win.get_rail_title() == x.text.as_str();
                    bad.extend(probe::defects(&s, win, &may_cut).into_iter().map(|f| format!("{at}: {f}")));
                }
            }
            pw.win.hide().ok();
        }
    }
    assert_eq!(layouts, 25 * 2 * 2 * SCALES.len());
    assert!(bad.is_empty(), "{} wrong in {layouts} layouts:\n{}", bad.len(), bad.iter().take(60).cloned().collect::<Vec<_>>().join("\n"));
    crate::app::set_look_for_test("en", true);
    for (what, state, capture) in [
        ("an ordinary download", "downloading", serde_json::Value::Null),
        ("a recording with nothing stored yet", "downloading", serde_json::json!({ "captured_secs": 0.0, "segments": 0 })),
        ("a recording just stopped", "downloading", ended.clone()),
        ("a recording being finished", "verifying", ended),
        ("a paused recording", "paused", recording),
    ] {
        let (pw, adapter) = new_pw(17_900);
        let d = live_summary(&pw, state, capture);
        pw.win.show().expect("shown");
        let win = lay_out(&pw, &adapter, &d, state, 724.0, 384.0, 1.0);
        let labels: Vec<String> = row_buttons(&probe::scene(pw.win.window(), false), win, false).into_iter().map(|b| b.label).collect();
        assert_eq!(labels.len(), 5, "{what}: {labels:?}");
        assert!(!labels.iter().any(|l| *l == app::lang().s("progress.stopKeep")), "{what}: {labels:?}");
        pw.win.hide().ok();
    }
}

/// A-03: Tab reaches Stop and Keep between Open Folder and Cancel, and Space presses that alone.
#[test]
fn the_keyboard_presses_stop_and_keep_and_not_cancel_beside_it() {
    gallery();
    for locale in ["en", "ar"] {
        crate::app::set_look_for_test(locale, true);
        let t = app::lang();
        let (pw, adapter) = new_pw(17_950);
        let pressed: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let log = |name: &'static str| {
            let p = pressed.clone();
            move || p.borrow_mut().push(name)
        };
        pw.win.on_stop_keep(log("keep"));
        pw.win.on_cancel_download(log("cancel"));
        pw.win.on_pause_resume(log("primary"));
        let d = state_summary(&pw, "recording");
        pw.win.show().expect("shown");
        adapter.dispatch_event(WindowEvent::WindowActiveChanged(true));
        lay_out(&pw, &adapter, &d, "recording", 724.0, 384.0, 1.0);
        for _ in 0..4 {
            press(&adapter, slint::platform::Key::Tab);
        }
        settle(&adapter);
        assert_eq!(probe::scene(pw.win.window(), t.rtl()).focused, Some(t.s("progress.stopKeep")), "{locale}");
        press(&adapter, " ");
        assert_eq!(*pressed.borrow(), ["keep"], "{locale}");
        pw.win.hide().ok();
    }
}

/// Round 99: Escape closes the Progress window, as it closes every tool window (`Frame.tsx`: `cancellable`,
/// which ProgressWindow.tsx leaves on) and, since round 98, the completion window. The window had no key
/// handler: Escape did nothing, wherever the keyboard was in it.
#[test]
fn escape_closes_the_progress_window_wherever_the_keyboard_is() {
    gallery();
    for (locale, rtl) in [("en", false), ("ar", true)] {
        crate::app::set_look_for_test(locale, true);
        let (pw, adapter) = new_pw(9_802);
        let closes = Rc::new(Cell::new(0u32));
        let c = closes.clone();
        pw.win.on_close_request(move || c.set(c.get() + 1));
        let d = matrix_summary(&pw, "paused");
        pw.win.show().expect("shown");
        adapter.dispatch_event(WindowEvent::WindowActiveChanged(true));
        lay_out(&pw, &adapter, &d, "paused", 724.0, 384.0, 1.0);
        press(&adapter, slint::platform::Key::Escape);
        assert_eq!(closes.get(), 1, "{locale}: Escape closes the window as it opens (rtl {rtl})");
        // and with the keyboard on a button
        for tabs in 1..=5 {
            for _ in 0..tabs {
                press(&adapter, slint::platform::Key::Tab);
            }
            press(&adapter, slint::platform::Key::Escape);
        }
        assert_eq!(closes.get(), 6, "{locale}: Escape closes the window from each of the five buttons");
        pw.win.hide().ok();
    }
}

/// Round 99: the keyboard reaches every button of the row with Tab, in its order, and nothing it cannot
/// press; the button that has it shows the 2 px ring; Space and Enter press it. In English and Arabic, while
/// paused (every button can be pressed) and cancelled (Cancel and the primary one cannot).
#[test]
fn tab_walks_the_row_and_space_or_enter_press_the_button_with_the_ring() {
    gallery();
    for locale in ["en", "ar"] {
        crate::app::set_look_for_test(locale, false);
        let t = app::lang();
        for state in ["paused", "cancelled"] {
            let (pw, adapter) = new_pw(9_803);
            let pressed: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
            let log = |name: &'static str| {
                let p = pressed.clone();
                move || p.borrow_mut().push(name)
            };
            pw.win.on_more_details(log("more"));
            pw.win.on_advanced(log("advanced"));
            pw.win.on_open_folder(log("folder"));
            pw.win.on_cancel_download(log("cancel"));
            pw.win.on_pause_resume(log("primary"));
            let d = matrix_summary(&pw, state);
            pw.win.show().expect("shown");
            adapter.dispatch_event(WindowEvent::WindowActiveChanged(true));
            let win = lay_out(&pw, &adapter, &d, state, 724.0, 384.0, 1.0);
            let row = row_buttons(&probe::scene(pw.win.window(), t.rtl()), win, t.rtl());
            let can: Vec<String> = row.iter().filter(|b| b.enabled).map(|b| b.label.clone()).collect();
            assert_eq!(can.len(), if state == "paused" { 5 } else { 3 }, "{locale} {state}: {row:?}");
            // the walk, once round
            let mut walk: Vec<String> = Vec::new();
            for _ in 0..can.len() {
                press(&adapter, slint::platform::Key::Tab);
                settle(&adapter);
                let s = probe::scene(pw.win.window(), t.rtl());
                let f = s.focused.clone().unwrap_or_default();
                let b = s.buttons.iter().find(|b| b.label == f).unwrap_or_else(|| panic!("{locale} {state}: the keyboard is on no button ({f:?})"));
                assert!(s.rings.iter().any(|r| (r.x - b.r.x).abs() < 0.5 && (r.w - b.r.w).abs() < 0.5 && (r.y - b.r.y).abs() < 0.5), "{locale} {state}: \"{f}\" has the keyboard and no ring");
                walk.push(f);
            }
            assert_eq!(walk, can, "{locale} {state}: Tab reaches each button that can be pressed, in the row's order");
            // Space and Enter press the button with the keyboard (the walk is back at the first one)
            press(&adapter, slint::platform::Key::Tab);
            press(&adapter, " ");
            press(&adapter, "\n");
            assert_eq!(*pressed.borrow(), ["more", "more"], "{locale} {state}: Space, then Enter, press More Details");
            pw.win.hide().ok();
        }
    }
}

/// Round 99: the window's limits, as the windowing system is given them: it can be made as small as
/// 708 x 368 and no smaller (the size every layout above is checked at), opens at 724 x 384, and has no most.
#[test]
fn the_progress_window_resizes_down_to_its_least_size_and_no_further() {
    gallery();
    crate::app::set_look_for_test("en", true);
    let (pw, _adapter) = new_pw(9_804);
    pw.win.show().expect("shown");
    let ((min_w, pref_w, max_w), (min_h, pref_h, max_h)) = probe::window_limits(pw.win.window());
    assert_eq!((min_w, min_h), (708.0, 368.0));
    assert_eq!((pref_w, pref_h), (724.0, 384.0));
    assert!(max_w > 10_000.0 && max_h > 10_000.0, "no most: {max_w} x {max_h}");
    pw.win.hide().ok();
}

/// Round 99: the completion window (the Progress window's Completed state) read as the Progress window is:
/// every language, with and without the countdown, at every scale; at the size it asks for nothing is cut
/// or out of place (only the file's and site's names, the path's folders and the file's name when the path is
/// longer than the field may end in "…").
#[test]
fn the_completion_window_holds_in_every_language_and_scale() {
    gallery();
    let mut defects: Vec<String> = Vec::new();
    let mut n = 0usize;
    for (li, locale) in crate::i18n::SUPPORTED.iter().enumerate() {
        crate::app::set_look_for_test(locale, li % 2 == 1);
        let t = app::lang();
        for countdown in [false, true] {
            for &scale in SCALES {
                let (cw, adapter) = new_cw(countdown);
                cw.set_origin(LONG_SITE.into());
                sized(&adapter, 508.0, 330.0, scale);
                cw.show().expect("shown");
                settle(&adapter);
                let (w, h) = (cw.get_fit_w(), cw.get_fit_h());
                sized(&adapter, w, h, scale);
                settle(&adapter);
                let s = probe::scene(cw.window(), t.rtl());
                let may = [cw.get_name().to_string(), LONG_SITE.to_string(), cw.get_path_head().to_string(), cw.get_path_tail().to_string()];
                n += 1;
                for f in probe::defects(&s, Rect { x: 0.0, y: 0.0, w, h }, &|x: &TextSeen| may.contains(&x.text)) {
                    defects.push(format!("{locale} countdown={countdown} @{scale}: {f}"));
                }
                cw.hide().ok();
            }
        }
    }
    assert_eq!(n, 25 * 2 * SCALES.len());
    assert!(defects.is_empty(), "{} defects in {n} layouts:\n{}", defects.len(), defects.iter().take(60).cloned().collect::<Vec<_>>().join("\n"));
}

/// Round 99: the matrix's pictures, on request: every state in English, the two languages with the widest
/// rows, Arabic and Persian, at 100 % and 200 % and at the least size; the widest states at every scale.
///
///   VOLTGET_GALLERY=<dir> cargo test matrix_pictures -- --ignored --test-threads 1
#[test]
#[ignore = "draws pictures on request (VOLTGET_GALLERY)"]
fn matrix_pictures_of_the_progress_window() {
    let Ok(dir) = std::env::var("VOLTGET_GALLERY") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("the gallery folder");
    gallery();
    // the two languages whose row is widest (paused, Cancel armed, every word)
    let mut widest: Vec<(f32, &'static str)> = Vec::new();
    for locale in crate::i18n::SUPPORTED {
        crate::app::set_look_for_test(locale, true);
        let (pw, adapter) = new_pw(9_900);
        let d = matrix_summary(&pw, "paused-armed");
        pw.win.show().expect("shown");
        lay_out(&pw, &adapter, &d, "paused-armed", 724.0, 384.0, 1.0);
        widest.push((pw.win.get_measure_w(), locale));
        pw.win.hide().ok();
    }
    widest.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut looks: Vec<(&str, bool)> = vec![("en", true)];
    looks.extend(widest.iter().filter(|(_, l)| !matches!(*l, "en" | "ar" | "fa")).take(2).map(|(_, l)| (*l, false)));
    looks.extend([("ar", true), ("fa", false)]);
    let mut list = String::new();
    for (locale, dark) in looks {
        crate::app::set_look_for_test(locale, dark);
        for state in STATES {
            let mut sizes: Vec<(f32, f32, f32)> = vec![(724.0, 384.0, 1.0), (724.0, 384.0, 2.0), (708.0, 368.0, 1.0)];
            if matches!(*state, "paused-armed" | "cancel-armed" | "failed") {
                sizes.extend([(708.0, 368.0, 1.25), (708.0, 368.0, 1.5), (708.0, 368.0, 1.75), (708.0, 368.0, 2.5)]);
            }
            for (w, h, scale) in sizes {
                let (pw, adapter) = new_pw(9_901);
                let d = matrix_summary(&pw, state);
                pw.seeds.borrow_mut().on = true;
                pw.win.show().expect("shown");
                lay_out(&pw, &adapter, &d, state, w, h, scale);
                wings(&pw);
                let total_h = if *state == "details" { h + 300.0 } else { h };
                let name = format!("{locale}-{}-{state}-{}x{}@{scale}.png", if dark { "dark" } else { "light" }, w as u32, total_h as u32);
                draw(&adapter, w, total_h, scale, &dir.join(&name));
                list.push_str(&name);
                list.push('\n');
                crate::pausing::forget(d.id.0);
                pw.win.hide().ok();
            }
        }
    }
    std::fs::write(dir.join("list.txt"), list).expect("the list");
}
