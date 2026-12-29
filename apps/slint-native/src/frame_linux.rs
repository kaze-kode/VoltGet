// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's own window frame on Linux (`frame.rs` is Windows').
//!
//! The windows have no system title bar on either system: the caption is
//! drawn by VoltGet. Windows is told which part of the window is caption,
//! border or the maximise button and does the rest itself; an X11 window
//! manager or a Wayland compositor is asked to start a move or a resize when
//! the pointer goes down there (`drag_window`, `drag_resize_window`), which
//! is how every client-decorated Linux window works. The same rule decides
//! what is caption ([`caption_hit`]): the strip at the top, less the caption
//! buttons at its end and the hole at its start.
//!
//! What Linux has no counterpart for: Windows 11's snap layouts over the
//! maximise button, the DWM dark title bar and corner preference (there is no
//! system title bar to colour; corners and shadows are the compositor's).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::winit_030::winit;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::window::{CursorIcon, ResizeDirection};

/// As `frame.rs`: the two must stay the same shape (every window names all
/// the fields, so one that differs does not compile).
#[derive(Clone, Copy, Debug)]
pub struct FrameSpec {
    pub caption: f32,
    pub buttons: u32,
    pub max_index: Option<u32>,
    pub resizable: bool,
    pub start_hole: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameState {
    pub max_hot: bool,
    pub max_down: bool,
    pub active: bool,
    pub maximized: bool,
    pub minimized: bool,
}

/// What a point of the caption strip is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    /// VoltGet's own controls: a caption button, the start hole.
    Client,
    /// The maximise button.
    Max,
    /// The part that moves the window.
    Caption,
}

/// `frame.rs`'s `caption_hit`, with names for Windows' hit-test codes.
fn caption_hit(x: f32, w: f32, k: f32, spec: &FrameSpec, rtl: bool) -> Hit {
    let bw = 46.0 * k;
    let from_end = if rtl { x } else { w - x } / bw;
    if from_end >= 0.0 && from_end < spec.buttons as f32 {
        let i = from_end as u32;
        return if Some(i) == spec.max_index { Hit::Max } else { Hit::Client };
    }
    let from_start = if rtl { w - x } else { x };
    if from_start < spec.start_hole * k {
        return Hit::Client;
    }
    Hit::Caption
}

/// The border a pointer at (`x`, `y`) would resize, as `frame.rs` decides it:
/// a 6-pixel edge (4 at the top, so the caption buttons keep their height),
/// 16-pixel corners.
fn resize_hit(x: f32, y: f32, w: f32, h: f32, k: f32) -> Option<ResizeDirection> {
    let e = (6.0 * k).round();
    let corner = (16.0 * k).floor();
    let (l, r, t, b) = (x < e, x >= w - e, y < e.min((4.0 * k).floor() + 1.0), y >= h - e);
    Some(if (t && x < corner) || (l && y < corner) {
        ResizeDirection::NorthWest
    } else if (t && x >= w - corner) || (r && y < corner) {
        ResizeDirection::NorthEast
    } else if (b && x < corner) || (l && y >= h - corner) {
        ResizeDirection::SouthWest
    } else if (b && x >= w - corner) || (r && y >= h - corner) {
        ResizeDirection::SouthEast
    } else if t {
        ResizeDirection::North
    } else if b {
        ResizeDirection::South
    } else if l {
        ResizeDirection::West
    } else if r {
        ResizeDirection::East
    } else {
        return None;
    })
}

fn cursor_for(d: ResizeDirection) -> CursorIcon {
    match d {
        ResizeDirection::North => CursorIcon::NResize,
        ResizeDirection::South => CursorIcon::SResize,
        ResizeDirection::East => CursorIcon::EResize,
        ResizeDirection::West => CursorIcon::WResize,
        ResizeDirection::NorthEast => CursorIcon::NeResize,
        ResizeDirection::NorthWest => CursorIcon::NwResize,
        ResizeDirection::SouthEast => CursorIcon::SeResize,
        ResizeDirection::SouthWest => CursorIcon::SwResize,
    }
}

/// Two presses are a double click: within the usual half second and a few
/// pixels of each other.
fn double_click(last: Option<(Instant, (f64, f64))>, now: Instant, at: (f64, f64), k: f32) -> bool {
    last.is_some_and(|(t, p)| now.duration_since(t) <= Duration::from_millis(500) && (p.0 - at.0).abs() <= 4.0 * k as f64 && (p.1 - at.1).abs() <= 4.0 * k as f64)
}

/// A second listener for a window's events (the main window's dropped files
/// and pointer). Slint keeps one filter per window, and on Linux the frame is
/// that filter, so it hands every event on to this one.
type Extra = Box<dyn FnMut(&slint::Window, &WindowEvent) -> EventResult>;

thread_local! {
    static EXTRA: RefCell<HashMap<usize, Rc<RefCell<Extra>>>> = RefCell::new(HashMap::new());
}

fn key_of(w: &slint::Window) -> usize {
    w as *const slint::Window as usize
}

/// Listen to a window's events beside its frame. Before or after [`attach`].
pub fn also(w: &slint::Window, f: impl FnMut(&slint::Window, &WindowEvent) -> EventResult + 'static) {
    EXTRA.with(|m| m.borrow_mut().insert(key_of(w), Rc::new(RefCell::new(Box::new(f)))));
}

/// The theme changed: nothing of the frame is the system's to recolour here.
pub fn restyle(_w: &slint::Window, _dark: bool) {}

struct Data {
    spec: FrameSpec,
    state: Cell<FrameState>,
    report: Box<dyn Fn(FrameState)>,
    at: Cell<(f64, f64)>,
    /// The resize cursor is showing (put back once, when the pointer leaves the border).
    edge: Cell<bool>,
    last_press: Cell<Option<(Instant, (f64, f64))>>,
}

impl Data {
    fn set(&self, f: impl FnOnce(&mut FrameState)) {
        let mut s = self.state.get();
        let before = s;
        f(&mut s);
        if s != before {
            self.state.set(s);
            (self.report)(s);
        }
    }
}

fn toggle_maximize(w: &slint::Window) {
    w.with_winit_window(|ww| ww.set_maximized(!ww.is_maximized()));
}

fn on_event(d: &Data, w: &slint::Window, ev: &WindowEvent) -> EventResult {
    let k = w.scale_factor();
    let size = w.size();
    let (width, height) = (size.width as f32, size.height as f32);
    let maximized = || w.with_winit_window(|ww| ww.is_maximized()).unwrap_or(false);
    // What the point under the pointer is: a border, or a part of the caption.
    let zone = |at: (f64, f64)| -> (Option<ResizeDirection>, Option<Hit>) {
        let (x, y) = (at.0 as f32, at.1 as f32);
        let border = if d.spec.resizable && !maximized() { resize_hit(x, y, width, height, k) } else { None };
        let caption = (border.is_none() && y < d.spec.caption * k).then(|| caption_hit(x, width, k, &d.spec, crate::app::lang().rtl()));
        (border, caption)
    };
    match ev {
        WindowEvent::Focused(active) => d.set(|s| s.active = *active),
        WindowEvent::Resized(_) => {
            let (max, min) = w.with_winit_window(|ww| (ww.is_maximized(), ww.is_minimized().unwrap_or(false))).unwrap_or((false, false));
            d.set(|s| {
                s.maximized = max;
                s.minimized = min;
            });
        }
        WindowEvent::CursorMoved { position, .. } => {
            d.at.set((position.x, position.y));
            let (border, caption) = zone((position.x, position.y));
            match border {
                Some(dir) => {
                    d.edge.set(true);
                    w.with_winit_window(|ww| ww.set_cursor(cursor_for(dir)));
                }
                None if d.edge.replace(false) => {
                    w.with_winit_window(|ww| ww.set_cursor(CursorIcon::Default));
                }
                None => {}
            }
            let over = caption == Some(Hit::Max);
            d.set(|s| {
                s.max_hot = over;
                if !over {
                    s.max_down = false;
                }
            });
        }
        WindowEvent::CursorLeft { .. } => d.set(|s| {
            s.max_hot = false;
            s.max_down = false;
        }),
        WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
            let at = d.at.get();
            match zone(at) {
                (Some(dir), _) => {
                    w.with_winit_window(|ww| ww.drag_resize_window(dir));
                    return EventResult::PreventDefault;
                }
                (None, Some(Hit::Max)) => {
                    d.set(|s| s.max_down = true);
                    return EventResult::PreventDefault;
                }
                (None, Some(Hit::Caption)) => {
                    let now = Instant::now();
                    if double_click(d.last_press.take(), now, at, k) {
                        // as a double click on a title bar: a window that can be maximised is
                        if d.spec.max_index.is_some() {
                            toggle_maximize(w);
                        }
                    } else {
                        d.last_press.set(Some((now, at)));
                        w.with_winit_window(|ww| ww.drag_window());
                    }
                    return EventResult::PreventDefault;
                }
                _ => {}
            }
        }
        WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } if d.state.get().max_down => {
            d.set(|s| s.max_down = false);
            if zone(d.at.get()).1 == Some(Hit::Max) {
                toggle_maximize(w);
            }
            return EventResult::PreventDefault;
        }
        _ => {}
    }
    EventResult::Propagate
}

/// VoltGet's frame on a window: the caption moves it, its borders resize it,
/// the maximise button's state and the window's (active, maximised) are
/// reported, as on Windows. Waits for the window to exist, as `frame.rs`.
pub fn attach<C: slint::ComponentHandle + 'static>(c: &C, spec: FrameSpec, dark: bool, report: impl Fn(FrameState) + Clone + 'static) {
    let w = c.window();
    if !w.has_winit_window() {
        let weak = c.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1), move || {
            if let Some(c) = weak.upgrade() {
                attach(&c, spec, dark, report);
            }
        });
        return;
    }
    w.with_winit_window(crate::brand::apply);
    // Reported after the event has been handled, never inside it (as
    // `frame.rs` reports outside the window procedure).
    let deferred = move |s: FrameState| {
        let r = report.clone();
        slint::Timer::single_shot(Duration::ZERO, move || r(s));
    };
    let data = Data {
        spec,
        state: Cell::new(FrameState { active: true, ..Default::default() }),
        report: Box::new(deferred),
        at: Cell::new((-1.0, -1.0)),
        edge: Cell::new(false),
        last_press: Cell::new(None),
    };
    let key = key_of(w);
    w.on_winit_window_event(move |w, ev| {
        let mine = on_event(&data, w, ev);
        // The window's other listener sees every event the frame did not take.
        let extra = EXTRA.with(|m| m.borrow().get(&key).cloned());
        let theirs = match (&mine, extra) {
            (EventResult::Propagate, Some(f)) => (f.borrow_mut())(w, ev),
            _ => EventResult::Propagate,
        };
        match (mine, theirs) {
            (EventResult::Propagate, EventResult::Propagate) => EventResult::Propagate,
            _ => EventResult::PreventDefault,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_buttons_follow_the_reading_direction() {
        let spec = FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 };
        assert_eq!(caption_hit(1170.0, 1180.0, 1.0, &spec, false), Hit::Client); // close
        assert_eq!(caption_hit(1110.0, 1180.0, 1.0, &spec, false), Hit::Max);
        assert_eq!(caption_hit(60.0, 1180.0, 1.0, &spec, false), Hit::Caption);
        assert_eq!(caption_hit(10.0, 1180.0, 1.0, &spec, true), Hit::Client);
        assert_eq!(caption_hit(70.0, 1180.0, 1.0, &spec, true), Hit::Max);
        assert_eq!(caption_hit(1110.0, 1180.0, 1.0, &spec, true), Hit::Caption);
        assert_eq!(caption_hit(100.0, 1770.0, 1.5, &spec, true), Hit::Max);
        let hole = FrameSpec { start_hole: 40.0, ..spec };
        assert_eq!(caption_hit(20.0, 1180.0, 1.0, &hole, false), Hit::Client);
        assert_eq!(caption_hit(1160.0, 1180.0, 1.0, &hole, true), Hit::Client);
        assert_eq!(caption_hit(600.0, 1180.0, 1.0, &hole, true), Hit::Caption);
    }

    #[test]
    fn borders_and_corners_resize_and_the_rest_does_not() {
        let (w, h) = (1000.0, 700.0);
        assert_eq!(resize_hit(2.0, 2.0, w, h, 1.0), Some(ResizeDirection::NorthWest));
        assert_eq!(resize_hit(500.0, 2.0, w, h, 1.0), Some(ResizeDirection::North));
        assert_eq!(resize_hit(998.0, 10.0, w, h, 1.0), Some(ResizeDirection::NorthEast));
        assert_eq!(resize_hit(998.0, 350.0, w, h, 1.0), Some(ResizeDirection::East));
        assert_eq!(resize_hit(990.0, 698.0, w, h, 1.0), Some(ResizeDirection::SouthEast));
        assert_eq!(resize_hit(500.0, 698.0, w, h, 1.0), Some(ResizeDirection::South));
        assert_eq!(resize_hit(3.0, 690.0, w, h, 1.0), Some(ResizeDirection::SouthWest));
        assert_eq!(resize_hit(3.0, 350.0, w, h, 1.0), Some(ResizeDirection::West));
        // the caption just under the top border, and the middle of the window
        assert_eq!(resize_hit(500.0, 6.0, w, h, 1.0), None);
        assert_eq!(resize_hit(500.0, 350.0, w, h, 1.0), None);
        // at 150 % the border is 9 pixels
        assert_eq!(resize_hit(8.0, 350.0, w, h, 1.5), Some(ResizeDirection::West));
        assert_eq!(resize_hit(9.0, 350.0, w, h, 1.5), None);
    }

    #[test]
    fn a_double_click_is_two_presses_close_in_time_and_place() {
        let t = Instant::now();
        assert!(!double_click(None, t, (10.0, 10.0), 1.0));
        assert!(double_click(Some((t, (10.0, 10.0))), t + Duration::from_millis(200), (12.0, 9.0), 1.0));
        assert!(!double_click(Some((t, (10.0, 10.0))), t + Duration::from_millis(700), (10.0, 10.0), 1.0));
        assert!(!double_click(Some((t, (10.0, 10.0))), t + Duration::from_millis(200), (30.0, 10.0), 1.0));
    }
}
