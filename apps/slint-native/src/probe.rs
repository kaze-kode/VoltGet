// SPDX-License-Identifier: AGPL-3.0-only
//! Round 99 (tests only): what a window shows, read from Slint's own item
//! tree once the window is drawn off screen. Every element is where the
//! layout put it, whatever sits behind an `if` or a `for`, with no property
//! of the markup made for a test: each visible text with its box and the
//! width its words need (its own `layout_info`, as the layouts measure it),
//! each button (`accessible-role: button`) with its label and whether it can
//! be pressed, and each 2 px ring (the keyboard's focus ring).
//!
//! Draw the window first (`render_by_line` with no pixels is enough): an
//! element behind an `if` exists only once the window has been drawn.

use i_slint_core::accessibility::AccessibleStringProperty;
use i_slint_core::item_tree::{ItemRc, ParentItemTraversalMode};
use i_slint_core::items::{AccessibleRole, BasicBorderRectangle, BorderRectangle, ComplexText, SimpleText, TextHorizontalAlignment, TextOverflow, TextWrap};
use i_slint_core::layout::Orientation;
use i_slint_core::window::WindowInner;
use std::ops::ControlFlow;

/// A box in the window's logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    /// How far the two overlap across and down (both > 0: they overlap).
    pub fn overlap(&self, o: &Rect) -> (f32, f32) {
        (self.right().min(o.right()) - self.x.max(o.x), self.bottom().min(o.bottom()) - self.y.max(o.y))
    }
    /// The part of it inside `o` (empty when none).
    pub fn intersect(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let (r, b) = (self.right().min(o.right()), self.bottom().min(o.bottom()));
        if r <= x || b <= y {
            return Rect { x, y, w: 0.0, h: 0.0 };
        }
        Rect { x, y, w: r - x, h: b - y }
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }
    /// Inside `o`, give or take `tol` px.
    pub fn inside(&self, o: &Rect, tol: f32) -> bool {
        self.x >= o.x - tol && self.y >= o.y - tol && self.right() <= o.right() + tol && self.bottom() <= o.bottom() + tol
    }
}

impl std::fmt::Display for Rect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{:.1},{:.1} {:.1}x{:.1}]", self.x, self.y, self.w, self.h)
    }
}

/// A visible text.
#[derive(Clone, Debug)]
pub struct TextSeen {
    pub text: String,
    /// its element's box
    pub boxr: Rect,
    /// what its words cover across (by its alignment in the box), its box's height
    pub drawn: Rect,
    /// the width its words need on one line
    pub need: f32,
    /// it ends in "…" where its box is narrower than its words
    pub elide: bool,
    pub wrap: bool,
    /// the label of the button it is in, if any
    pub button: Option<String>,
    /// how much of its words a clipping pane hides across (its words run past
    /// the pane's side; a pane scrolled down hides whole lines, not this)
    pub hidden_across: f32,
}

impl TextSeen {
    /// Narrower than its words: cut ("…" or past its box).
    pub fn cut(&self) -> f32 {
        if self.wrap {
            0.0
        } else {
            (self.need - self.boxr.w).max(0.0)
        }
    }
}

/// A visible button.
#[derive(Clone, Debug)]
pub struct ButtonSeen {
    pub label: String,
    pub r: Rect,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Scene {
    pub texts: Vec<TextSeen>,
    pub buttons: Vec<ButtonSeen>,
    /// the 2 px rings drawn (the keyboard's focus ring)
    pub rings: Vec<Rect>,
    /// the button that has the keyboard, if any
    pub focused: Option<String>,
}

fn rect_of(item: &ItemRc) -> Rect {
    let g = item.geometry();
    let o = item.map_to_window(g.origin);
    Rect { x: o.x, y: o.y, w: g.size.width, h: g.size.height }
}

/// The part of the window an item can show in: its clipping ancestors' boxes
/// (a `clip: true` rectangle, a Flickable, a ScrollView's viewport) cut
/// together. What lies outside is not drawn, so it is not what the window shows.
fn clip_of(item: &ItemRc) -> Rect {
    let mut c = Rect { x: -1.0e6, y: -1.0e6, w: 2.0e6, h: 2.0e6 };
    let mut at = item.parent_item(ParentItemTraversalMode::StopAtPopups);
    while let Some(a) = at {
        if a.borrow().as_ref().clips_children() {
            c = c.intersect(&rect_of(&a));
        }
        at = a.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    c
}

/// The button an item is in (itself included).
fn button_of(item: &ItemRc) -> Option<ItemRc> {
    let mut at = Some(item.clone());
    while let Some(i) = at {
        if i.accessible_role() == AccessibleRole::Button {
            return Some(i);
        }
        at = i.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    None
}

fn label_of(item: &ItemRc) -> String {
    item.accessible_string_property(AccessibleStringProperty::Label).map(|s| s.to_string()).unwrap_or_default()
}

/// Everything visible in the window as it was last drawn. `rtl`: the
/// window's direction (where a text aligned to its start begins).
pub fn scene(win: &slint::Window, rtl: bool) -> Scene {
    let inner = WindowInner::from_pub(win);
    let wa = inner.window_adapter();
    let root = ItemRc::new_root(inner.component());
    let mut s = Scene::default();
    root.visit_descendants(|item| {
        if !item.is_visible() {
            return ControlFlow::<()>::Continue(());
        }
        let clip = clip_of(item);
        let full = rect_of(item);
        // the part drawn (a text or button scrolled out of its pane is not shown)
        let r = full.intersect(&clip);
        if r.is_empty() {
            return ControlFlow::Continue(());
        }
        let words = if let Some(t) = item.downcast::<ComplexText>() {
            let t = t.as_pin_ref();
            Some((t.text().to_string(), t.horizontal_alignment(), t.overflow() == TextOverflow::Elide, t.wrap() != TextWrap::NoWrap))
        } else {
            item.downcast::<SimpleText>().map(|t| {
                let t = t.as_pin_ref();
                (t.text().to_string(), t.horizontal_alignment(), false, false)
            })
        };
        if let Some((text, align, elide, wrap)) = words {
            if !text.trim().is_empty() {
                let need = item.borrow().as_ref().layout_info(Orientation::Horizontal, -1.0, &wa, item).preferred;
                let b = full;
                let w = if elide || wrap { need.min(b.w) } else { need };
                let start_left = !rtl;
                let x = match align {
                    TextHorizontalAlignment::Left => b.x,
                    TextHorizontalAlignment::Right => b.right() - w,
                    TextHorizontalAlignment::Center => b.x + (b.w - w) / 2.0,
                    TextHorizontalAlignment::Start if start_left => b.x,
                    TextHorizontalAlignment::End if !start_left => b.x,
                    _ => b.right() - w,
                };
                let words_at = Rect { x, y: b.y, w, h: b.h };
                let drawn = words_at.intersect(&clip);
                if !drawn.is_empty() {
                    let button = button_of(item).map(|b| label_of(&b));
                    let hidden_across = words_at.w - drawn.w;
                    s.texts.push(TextSeen { text, boxr: b, drawn, need, elide, wrap, button, hidden_across });
                }
            }
        }
        if item.accessible_role() == AccessibleRole::Button {
            let enabled = item.accessible_string_property(AccessibleStringProperty::Enabled).is_none_or(|x| x == "true");
            s.buttons.push(ButtonSeen { label: label_of(item), r, enabled });
        }
        let ring = if let Some(b) = item.downcast::<BorderRectangle>() {
            let b = b.as_pin_ref();
            b.border_width().get() >= 2.0 && !b.border_color().is_transparent()
        } else if let Some(b) = item.downcast::<BasicBorderRectangle>() {
            let b = b.as_pin_ref();
            b.border_width().get() >= 2.0 && !b.border_color().is_transparent()
        } else {
            false
        };
        if ring {
            s.rings.push(r);
        }
        ControlFlow::Continue(())
    });
    s.focused = inner.focus_item.borrow().upgrade().and_then(|f| button_of(&f)).map(|b| label_of(&b));
    s
}

/// The window's own limits, as the windowing system is given them (the winit
/// backend reads the same `layout_info` of the window's root): (least,
/// preferred, most) across, then down, in logical pixels.
pub fn window_limits(win: &slint::Window) -> ((f32, f32, f32), (f32, f32, f32)) {
    let c = WindowInner::from_pub(win).component();
    let c = i_slint_core::item_tree::ItemTreeRc::borrow_pin(&c);
    let h = c.as_ref().layout_info(Orientation::Horizontal);
    let v = c.as_ref().layout_info(Orientation::Vertical);
    ((h.min, h.preferred, h.max), (v.min, v.preferred, v.max))
}

/// What is wrong with what a window shows in a `win` box: a button not
/// wholly in the window, two buttons over each other, a text that does not
/// end in "…" but is narrower than its words, a text outside the window, two
/// texts over each other. `may_cut`: texts allowed to end in "…" (a file's
/// name, a site's, a sentence that may be long). Each line says what and where.
pub fn defects(s: &Scene, win: Rect, may_cut: &dyn Fn(&TextSeen) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for b in &s.buttons {
        if !b.r.inside(&win, 0.5) {
            out.push(format!("button \"{}\" {} not inside the window {}", b.label, b.r, win));
        }
    }
    for (i, a) in s.buttons.iter().enumerate() {
        for b in &s.buttons[i + 1..] {
            let (dx, dy) = a.r.overlap(&b.r);
            if dx > 0.5 && dy > 0.5 {
                out.push(format!("buttons \"{}\" {} and \"{}\" {} overlap", a.label, a.r, b.label, b.r));
            }
        }
    }
    for t in &s.texts {
        let cut = t.cut();
        if cut > 1.0 {
            if !t.elide {
                out.push(format!("text \"{}\" needs {:.1} px, its box is {} (not elided: it runs past its box)", t.text, t.need, t.boxr));
            } else if !may_cut(t) {
                out.push(format!("text \"{}\" is cut to \"…\": needs {:.1} px, its box is {}", t.text, t.need, t.boxr));
            }
        }
        if t.hidden_across > 1.0 && !may_cut(t) {
            out.push(format!("text \"{}\" {} has {:.1} px of its words hidden past the side of its pane", t.text, t.drawn, t.hidden_across));
        }
        if !t.drawn.inside(&win, 0.5) {
            out.push(format!("text \"{}\" {} not inside the window {}", t.text, t.drawn, win));
        }
    }
    for (i, a) in s.texts.iter().enumerate() {
        for b in &s.texts[i + 1..] {
            let (dx, dy) = a.drawn.overlap(&b.drawn);
            if dx > 1.0 && dy > 1.0 {
                out.push(format!("texts \"{}\" {} and \"{}\" {} overlap by {dx:.1} x {dy:.1}", a.text, a.drawn, b.text, b.drawn));
            }
        }
        // a text over a button it is not part of
        for b in s.buttons.iter().filter(|b| a.button.as_deref() != Some(b.label.as_str())) {
            let (dx, dy) = a.drawn.overlap(&b.r);
            if dx > 1.0 && dy > 1.0 {
                out.push(format!("text \"{}\" {} runs over the button \"{}\" {} by {dx:.1} x {dy:.1}", a.text, a.drawn, b.label, b.r));
            }
        }
    }
    out
}
