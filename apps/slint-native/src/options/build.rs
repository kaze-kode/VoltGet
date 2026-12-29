// SPDX-License-Identifier: AGPL-3.0-only
//! A page as rows (ui/options.slint): the blocks of OptionsPanels.tsx in
//! order, each with the space above it that desktop.css gives it — 6 px
//! (--stack-gap) inside a section, 12 px and a line between sections
//! (`.opt-section + .opt-section`), 2 px in a radio group, 8 px in a .subform.

use std::rc::Rc;

use slint::{Model, ModelRc, SharedString, VecModel};

use crate::{OptCtl, OptRow};

pub const STACK: f32 = 6.0;
pub const PAGE_GAP: f32 = 12.0;

pub fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

pub fn ctls(v: Vec<OptCtl>) -> ModelRc<OptCtl> {
    ModelRc::new(VecModel::from(v))
}

// ── controls ────────────────────────────────────────────────────────────────

fn ctl(kind: i32, id: &str) -> OptCtl {
    OptCtl { kind, id: id.into(), enabled: true, ..Default::default() }
}

/// A run of text on a line.
pub fn text(s: impl Into<String>) -> OptCtl {
    OptCtl { text: s.into().into(), ..ctl(0, "") }
}
/// `<select class="input">`, as wide as the rest of the line.
pub fn select(id: &str, label: &str, options: Vec<String>, current: usize) -> OptCtl {
    OptCtl { options: strings(options), current: current as i32, label: label.into(), grow: true, ..ctl(1, id) }
}
/// `<input class="input">`, as wide as the rest of the line.
pub fn input(id: &str, label: &str, value: &str) -> OptCtl {
    OptCtl { value: value.into(), label: label.into(), grow: true, ..ctl(2, id) }
}
pub fn area(id: &str, label: &str, value: &str, rows: i32) -> OptCtl {
    OptCtl { value: value.into(), label: label.into(), rows, grow: true, ltr: true, ..ctl(3, id) }
}
/// `.btn` (bkind 0), `.btn-primary` (1), `.btn-ghost` (2).
pub fn button(id: &str, label: &str) -> OptCtl {
    OptCtl { text: label.into(), ..ctl(4, id) }
}
/// A small square ghost button with only an icon (`.btn-sm.btn-ghost.icon-only`).
pub fn icon_button(id: &str, icon: &str, label: &str) -> OptCtl {
    OptCtl { icon: icon.into(), label: label.into(), small: true, bkind: 2, ..ctl(4, id) }
}
pub fn checkbox(id: &str, label: &str, on: bool) -> OptCtl {
    OptCtl { text: label.into(), checked: on, ..ctl(5, id) }
}
pub fn radio_ctl(id: &str, value: &str, label: &str, on: bool) -> OptCtl {
    OptCtl { text: label.into(), value: value.into(), checked: on, ..ctl(10, id) }
}
/// `<input type="color">` in a .tag-list: the colour `#rrggbb`.
pub fn swatch(id: &str, color: &str, label: &str) -> OptCtl {
    OptCtl { value: color.into(), swatch: hex_color(color), label: label.into(), ..ctl(6, id) }
}

pub fn hex_color(s: &str) -> slint::Color {
    let h = s.trim_start_matches('#');
    match u32::from_str_radix(h, 16) {
        Ok(v) if h.len() == 6 => slint::Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8),
        _ => slint::Color::from_rgb_u8(0x6b, 0x72, 0x80),
    }
}
/// `.quota-bar` and its line; `suffix` (" · Only warn me") continues the line's inline run. For the
/// view's line breaking: `sub2` its first word (" ·"), `value` the rest, `label` the suffix unspaced.
pub fn meter(fraction: f64, line: String, suffix: String, spent: bool) -> OptCtl {
    let (head, rest) = match suffix.trim_start().split_once(' ') {
        Some((first, rest)) => (format!(" {first}"), rest.trim_start().to_string()),
        None => (suffix.clone(), String::new()),
    };
    OptCtl {
        fraction: fraction as f32,
        text: line.into(),
        sub: suffix.clone().into(),
        sub2: head.into(),
        value: rest.into(),
        label: suffix.trim_start().into(),
        tone: if spent { 4 } else { 0 },
        sub_tone: if spent { 4 } else { 1 },
        ..ctl(7, "")
    }
}
pub fn link(id: &str, label: &str) -> OptCtl {
    OptCtl { text: label.into(), small: true, ..ctl(8, id) }
}
/// Text with up to two small lines under it (`.lt-state`).
pub fn stack(text: String, sub: String, sub_tone: i32, sub2: String) -> OptCtl {
    OptCtl { text: text.into(), sub: sub.into(), sub_tone, sub2: sub2.into(), ..ctl(9, "") }
}

/// Builder-style changes to a control.
pub trait CtlExt: Sized {
    fn get(self) -> OptCtl;
    fn gap(self, g: f32) -> OptCtl {
        OptCtl { gap: g, ..self.get() }
    }
    fn fr(self, fr: f32) -> OptCtl {
        OptCtl { fr, grow: false, ..self.get() }
    }
    fn fr_min(self, fr: f32, min: f32) -> OptCtl {
        OptCtl { fr, min_w: min, grow: false, ..self.get() }
    }
    fn width(self, w: f32) -> OptCtl {
        OptCtl { w, grow: false, ..self.get() }
    }
    fn narrow(self) -> OptCtl {
        OptCtl { narrow: true, grow: false, ..self.get() }
    }
    /// The rest of the line (`flex: 1`).
    fn grow(self) -> OptCtl {
        OptCtl { grow: true, ..self.get() }
    }
    /// As wide as it is (a select with `.fit-select`, a button).
    fn natural(self) -> OptCtl {
        OptCtl { grow: false, ..self.get() }
    }
    fn ltr(self) -> OptCtl {
        OptCtl { ltr: true, ..self.get() }
    }
    fn mono(self) -> OptCtl {
        OptCtl { mono: true, ..self.get() }
    }
    fn secret(self) -> OptCtl {
        OptCtl { secret: true, ..self.get() }
    }
    fn invalid(self, bad: bool) -> OptCtl {
        OptCtl { invalid: bad, ..self.get() }
    }
    fn on(self, enabled: bool) -> OptCtl {
        OptCtl { enabled, ..self.get() }
    }
    fn primary(self) -> OptCtl {
        OptCtl { bkind: 1, ..self.get() }
    }
    fn ghost(self) -> OptCtl {
        OptCtl { bkind: 2, ..self.get() }
    }
    fn danger(self) -> OptCtl {
        OptCtl { bkind: 3, ..self.get() }
    }
    fn small(self) -> OptCtl {
        OptCtl { small: true, ..self.get() }
    }
    fn icon(self, name: &str) -> OptCtl {
        OptCtl { icon: name.into(), ..self.get() }
    }
    fn tone(self, t: i32) -> OptCtl {
        OptCtl { tone: t, ..self.get() }
    }
    fn weight(self, w: i32) -> OptCtl {
        OptCtl { weight: w, ..self.get() }
    }
    fn truncate(self) -> OptCtl {
        OptCtl { truncate: true, ..self.get() }
    }
    fn placeholder(self, p: &str) -> OptCtl {
        OptCtl { placeholder: p.into(), ..self.get() }
    }
    fn sub(self, s: String, tone: i32) -> OptCtl {
        OptCtl { sub: s.into(), sub_tone: tone, ..self.get() }
    }
    fn label(self, l: &str) -> OptCtl {
        OptCtl { label: l.into(), ..self.get() }
    }
    fn help(self, h: &str) -> OptCtl {
        OptCtl { help: h.into(), ..self.get() }
    }
    fn rows(self, n: i32) -> OptCtl {
        OptCtl { rows: n, ..self.get() }
    }
    fn prose(self) -> OptCtl {
        OptCtl { ltr: false, ..self.get() }
    }
    /// `readOnly`: shown as a box, not edited.
    fn readonly(self) -> OptCtl {
        OptCtl { readonly: true, ..self.get() }
    }
}
impl CtlExt for OptCtl {
    fn get(self) -> OptCtl {
        self
    }
}

// ── rows ────────────────────────────────────────────────────────────────────

fn row(kind: i32) -> OptRow {
    OptRow { kind, enabled: true, ..Default::default() }
}

/// A page being built: its rows, and what the next row's gap is.
pub struct Page {
    pub rows: Vec<OptRow>,
    /// Whether the last block at the page's level was an `.opt-section`.
    prev_section: bool,
    next_gap: Option<f32>,
    /// Added to the next row's gap: the bottom margin of the one before (a plain `<p>`'s 13 px).
    extra_next: f32,
    /// Where the open .subform / .list-table started.
    sub_from: Option<usize>,
    tab_from: Option<usize>,
    grp_from: Option<usize>,
    /// Each section's title and rows (for a search's reveal).
    pub sections: Vec<(String, usize, usize)>,
}

impl Page {
    pub fn new() -> Self {
        Page { rows: Vec::new(), prev_section: false, next_gap: None, extra_next: 0.0, sub_from: None, tab_from: None, grp_from: None, sections: Vec::new() }
    }

    /// The space above the next row (else 6 px, or 8 px in a subform, 0 in a table).
    pub fn g(&mut self, gap: f32) -> &mut Self {
        self.next_gap = Some(gap);
        self
    }

    fn default_gap(&self) -> f32 {
        if self.rows.is_empty() {
            0.0
        } else if self.tab_from.is_some_and(|f| f < self.rows.len()) {
            0.0
        } else if self.grp_from.is_some_and(|f| f < self.rows.len()) || self.sub_from.is_some_and(|f| f < self.rows.len()) {
            8.0
        } else {
            STACK
        }
    }

    pub fn push(&mut self, mut r: OptRow) -> &mut Self {
        let default = self.default_gap();
        r.gap = self.next_gap.take().unwrap_or(default) + std::mem::take(&mut self.extra_next);
        self.rows.push(r);
        self
    }

    /// `<section class="opt-section">`: its title and help. After another
    /// section, 12 px, a line, and 12 px; after another block, the page's 12 px.
    pub fn section(&mut self, title: &str, help: &str) -> &mut Self {
        self.close_section();
        if self.prev_section {
            self.g(PAGE_GAP).push(OptRow { key: "rule".into(), ..row(6) });
            self.next_gap = Some(PAGE_GAP);
        } else if !self.rows.is_empty() && self.next_gap.is_none() {
            self.next_gap = Some(PAGE_GAP);
        }
        self.sections.push((title.to_string(), self.rows.len(), usize::MAX));
        let after_rule = self.rows.last().is_some_and(|r| r.kind == 6);
        self.push(OptRow { text: title.into(), key: format!("title:{title}").into(), after_rule, ..row(0) });
        if !help.is_empty() {
            self.push(OptRow { text: help.into(), ..row(1) });
        }
        self.prev_section = true;
        self
    }

    /// A block at the page's level that is not a section (`.restore-defaults`,
    /// a notice, `details.opt-more`): 12 px after what is above it, plus `extra`.
    pub fn block(&mut self, extra: f32) -> &mut Self {
        self.close_section();
        self.prev_section = false;
        if !self.rows.is_empty() {
            self.next_gap = Some(PAGE_GAP + extra);
        }
        self
    }

    /// Sections that follow do not draw a line above the first of them (a new
    /// container: `.opt-more-body`).
    pub fn fresh(&mut self) -> &mut Self {
        self.prev_section = false;
        self
    }

    pub fn title(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), ..row(0) })
    }
    /// `p.opt-help` (--text-2, small).
    pub fn help(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), ..row(1) })
    }
    /// `p.opt-help` in another colour (`.warn`, `.muted`).
    pub fn help_tone(&mut self, s: &str, tone: i32) -> &mut Self {
        self.push(OptRow { text: s.into(), tone, ..row(1) })
    }
    /// A paragraph: `small` for `.small` / `.field-help`, `tone` 1 for `.muted`.
    pub fn para(&mut self, s: &str, tone: i32, small: bool) -> &mut Self {
        self.push(OptRow { text: s.into(), tone, small, ..row(2) })
    }
    /// A plain `<p>` (no class but a colour): the browser's 13 px margins above and below it.
    pub fn p_plain(&mut self, s: &str, tone: i32) -> &mut Self {
        let gap = self.next_gap.take().unwrap_or(self.default_gap());
        self.g(gap + 13.0).push(OptRow { text: s.into(), tone, ..row(2) });
        self.extra_next = 13.0;
        self
    }
    /// The bottom margin of the block just added (`details.cloud-details`' 8 px): added to the space above the next row.
    pub fn margin(&mut self, px: f32) -> &mut Self {
        self.extra_next += px;
        self
    }
    /// `p.field-help`: 2 px above it (its own margin), and the browser's 1 em (12 px) below.
    pub fn p_field_help(&mut self, s: &str) -> &mut Self {
        let gap = self.next_gap.take().unwrap_or(self.default_gap());
        self.g(gap + 2.0).push(OptRow { text: s.into(), tone: 2, small: true, ..row(2) });
        self.extra_next = 12.0;
        self
    }
    /// `p.opt-help` followed by controls (its lines --help-lh).
    /// A link among them (`sub`: its words joined by no-break spaces) follows the words inline.
    pub fn help_with(&mut self, s: &str, tone: i32, c: Vec<OptCtl>) -> &mut Self {
        let c = c.into_iter().map(|x| if x.kind == 8 { OptCtl { sub: x.text.replace(' ', "\u{A0}").into(), ..x } } else { x }).collect();
        self.push(OptRow { text: s.into(), tone, small: true, opt_help: true, ctls: ctls(c), ..row(2) })
    }

    /// `label.check-row`: a checkbox, its label and its small lines.
    pub fn check(&mut self, key: &str, label: &str, help: &str, on: bool, enabled: bool) -> &mut Self {
        self.push(OptRow { key: key.into(), text: label.into(), help: help.into(), checked: on, enabled, ..row(3) })
    }
    pub fn check2(&mut self, key: &str, label: &str, help: &str, help2: (&str, i32), on: bool, enabled: bool) -> &mut Self {
        self.push(OptRow { key: key.into(), text: label.into(), help: help.into(), help2: help2.0.into(), help2_tone: help2.1, checked: on, enabled, ..row(3) })
    }
    /// `label.check-row` with a radio button.
    pub fn radio(&mut self, key: &str, label: &str, on: bool, enabled: bool) -> &mut Self {
        self.push(OptRow { key: key.into(), text: label.into(), checked: on, enabled, radio: true, ..row(3) })
    }
    /// `.level-row`: the level's name in bold, then " — " and its help, muted.
    pub fn radio_bold(&mut self, key: &str, bold: &str, rest: &str, on: bool) -> &mut Self {
        self.push(OptRow { key: key.into(), bold: bold.into(), text: rest.into(), checked: on, radio: true, ..row(3) })
    }
    /// A check row whose label holds a control (`.inline-control`).
    pub fn check_inline(&mut self, key: &str, radio: bool, on: bool, enabled: bool, c: Vec<OptCtl>) -> &mut Self {
        self.push(OptRow { key: key.into(), checked: on, enabled, radio, ctls: ctls(c), ..row(3) })
    }
    /// The last row's accessible name (an inline-control row's `aria-label`, or its label's words with the
    /// control's value, as Chromium names a label that holds a select).
    pub fn named(&mut self, s: &str) -> &mut Self {
        if let Some(r) = self.rows.last_mut() {
            r.text = s.into();
        }
        self
    }
    /// The last row's start inset (`.indent`: 26 px).
    pub fn indent(&mut self, by: f32) -> &mut Self {
        if let Some(r) = self.rows.last_mut() {
            r.indent = by;
        }
        self
    }
    /// The last row's small line in another colour.
    pub fn help_colour(&mut self, tone: i32) -> &mut Self {
        if let Some(r) = self.rows.last_mut() {
            r.help_tone = tone;
        }
        self
    }

    /// `.field`: the label, the control's line, its help and error.
    pub fn field(&mut self, label: &str, c: Vec<OptCtl>, help: &str, error: &str) -> &mut Self {
        self.push(OptRow { text: label.into(), ctls: ctls(c), help: help.into(), error: error.into(), ..row(4) })
    }
    /// `.field` whose control's column has a second line under the first (a
    /// refusal given as the field's child, the buttons of a group), at `align`.
    pub fn field_lines(&mut self, label: &str, c: Vec<OptCtl>, c2: Vec<OptCtl>, align: i32, help: &str) -> &mut Self {
        self.push(OptRow { text: label.into(), ctls: ctls(c), ctls_b: ctls(c2), align, help: help.into(), ..row(4) })
    }
    /// `.field` with a refusal said under its box, before its help.
    pub fn field2(&mut self, label: &str, c: Vec<OptCtl>, under: Vec<OptCtl>, help: &str) -> &mut Self {
        self.field_lines(label, c, under, 0, help)
    }
    /// `.field-pair`: two fields side by side; `b` None leaves the second column empty.
    pub fn pair(&mut self, a: (&str, Vec<OptCtl>, &str, &str), b: Option<(&str, Vec<OptCtl>, &str, &str)>) -> &mut Self {
        let mut r = OptRow { pair: true, text: a.0.into(), ctls: ctls(a.1), help: a.2.into(), error: a.3.into(), ..row(4) };
        if let Some(b) = b {
            r.text_b = b.0.into();
            r.ctls_b = ctls(b.1);
            r.help_b = b.2.into();
            r.error_b = b.3.into();
        }
        self.push(r)
    }
    /// A line of controls: `.section-actions` (end; `start`), `.input-row` (stretch).
    pub fn line(&mut self, c: Vec<OptCtl>, align: i32) -> &mut Self {
        self.push(OptRow { ctls: ctls(c), align, ..row(5) })
    }
    /// `.section-actions`: buttons 8 px apart at the end of the line.
    pub fn actions(&mut self, c: Vec<OptCtl>) -> &mut Self {
        self.line(spaced(c, 8.0), 1)
    }
    /// `.section-actions.start`.
    pub fn actions_start(&mut self, c: Vec<OptCtl>) -> &mut Self {
        self.line(spaced(c, 8.0), 0)
    }
    /// `.input-row`: controls 8 px apart across the line.
    pub fn input_row(&mut self, c: Vec<OptCtl>) -> &mut Self {
        self.line(spaced(c, 8.0), 2)
    }
    pub fn legend(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), ..row(7) })
    }
    /// `fieldset.plain > legend`: bold, --text, 4 px below.
    pub fn legend_bold(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), tone: 0, small: true, ..row(7) })
    }
    pub fn notice(&mut self, s: &str, tone: i32) -> &mut Self {
        self.push(OptRow { text: s.into(), tone, ..row(8) })
    }
    /// `pre.code-sample`: its lines, each a text of its own (Slint has no line height to set).
    pub fn pre(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), ctls: ctls(s.lines().map(text).collect()), ..row(9) })
    }
    /// A `.kv-table` row; `first` draws no line above it.
    pub fn kv(&mut self, th: &str, c: Vec<OptCtl>, first: bool) -> &mut Self {
        self.push(OptRow { text: th.into(), ctls: ctls(c), tab: if first { 0 } else { 2 }, ..row(10) })
    }
    /// `<summary>` of a `<details>`; `small` and tone 6 for `.opt-more`.
    pub fn summary(&mut self, key: &str, s: &str, open: bool, small: bool, tone: i32) -> &mut Self {
        self.push(OptRow { key: key.into(), text: s.into(), open, small, tone, ..row(11) })
    }
    pub fn li(&mut self, s: &str, tone: i32) -> &mut Self {
        self.push(OptRow { text: s.into(), tone, ..row(12) })
    }
    /// `ul.event-list li`: 3 px above and below, a line above every one but the first.
    pub fn event_item(&mut self, sep: bool, s: &str, tone: i32, c: Vec<OptCtl>) -> &mut Self {
        self.push(OptRow { text: s.into(), tone, ctls: ctls(c), head: true, tab: if sep { 2 } else { 0 }, ..row(12) })
    }
    pub fn li_with(&mut self, c: Vec<OptCtl>) -> &mut Self {
        self.push(OptRow { ctls: ctls(c), ..row(12) })
    }
    /// Cards two to a line (.cloud-cards at the window's width).
    pub fn cards(&mut self, c: Vec<crate::OptCard>) -> &mut Self {
        self.push(OptRow { cards: ModelRc::new(VecModel::from(c)), ..row(15) })
    }
    /// An `<h2>` in the browser's own style (.subform-title).
    pub fn h2(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), ..row(16) })
    }
    /// An `<ol>` / `<ul>` item with its marker.
    pub fn marked(&mut self, marker: &str, s: &str) -> &mut Self {
        // an <ol>'s "1." reads left to right in a right-to-left page too
        let marker = if marker.starts_with(|c: char| c.is_ascii_digit()) { format!("\u{200E}{marker}") } else { marker.to_string() };
        self.push(OptRow { text: s.into(), marker: marker.into(), ..row(17) })
    }
    pub fn group_head(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), ..row(14) })
    }

    /// `.subform`: what is pushed until `sub_end` is inside its box, 8 px apart.
    pub fn sub_begin(&mut self) -> &mut Self {
        self.sub_from = Some(self.rows.len());
        self
    }
    pub fn sub_end(&mut self) -> &mut Self {
        if let Some(from) = self.sub_from.take() {
            slice(&mut self.rows[from..], |r, s| r.sub = s);
        }
        self
    }
    /// `.list-table`: its rows, a head row first when there is one.
    pub fn table_begin(&mut self) -> &mut Self {
        self.tab_from = Some(self.rows.len());
        self
    }
    pub fn table_head(&mut self, c: Vec<OptCtl>) -> &mut Self {
        self.push(OptRow { ctls: ctls(c), head: true, align: 2, ..row(5) })
    }
    pub fn table_row(&mut self, c: Vec<OptCtl>, dim: bool) -> &mut Self {
        self.push(OptRow { ctls: ctls(c), dim, align: 2, ..row(5) })
    }
    pub fn table_empty(&mut self, s: &str) -> &mut Self {
        self.push(OptRow { text: s.into(), ..row(13) })
    }
    /// `fieldset.rule-parts`: a bordered group (its rows inside, 8 px apart).
    pub fn group_begin(&mut self) -> &mut Self {
        self.grp_from = Some(self.rows.len());
        self
    }
    pub fn group_end(&mut self) -> &mut Self {
        if let Some(from) = self.grp_from.take() {
            slice(&mut self.rows[from..], |r, s| r.grp = s);
        }
        self
    }
    pub fn table_end(&mut self) -> &mut Self {
        if let Some(from) = self.tab_from.take() {
            slice(&mut self.rows[from..], |r, s| r.tab = s);
        }
        self
    }

    /// Mark the section titled `title` for a search's outline; returns its first row.
    pub fn mark_hit(&mut self, title: &str) -> Option<usize> {
        self.close_section();
        let (_, from, end) = self.sections.iter().find(|(t, _, _)| t == title).cloned()?;
        slice(&mut self.rows[from..end], |r, s| r.hit = s);
        Some(from)
    }

    fn close_section(&mut self) {
        let n = self.rows.len();
        if let Some(last) = self.sections.last_mut() {
            if last.2 == usize::MAX {
                last.2 = n;
            }
        }
    }
}

/// Mark rows as the first, middle and last of a box (4: the only one).
fn slice(rows: &mut [OptRow], mut set: impl FnMut(&mut OptRow, i32)) {
    let n = rows.len();
    for (i, r) in rows.iter_mut().enumerate() {
        set(r, if n == 1 { 4 } else if i == 0 { 1 } else if i + 1 == n { 3 } else { 2 });
    }
}

/// The controls of a line `gap` apart (the first at the line's start).
pub fn spaced(c: Vec<OptCtl>, gap: f32) -> Vec<OptCtl> {
    c.into_iter().enumerate().map(|(i, c)| if i == 0 || c.gap > 0.0 { c } else { OptCtl { gap, ..c } }).collect()
}

/// A table's cells: 12 px apart (the grid's gap), action buttons 4 px apart.
/// CSS grid's "find the size of an fr" (css-grid-1 §12.7.1) for a line's
/// `minmax(min, fr)` tracks, given as (fr, min) pairs (fr 0: not a share), and
/// `free`, the line's width less its other tracks and its gaps: the hypothetical
/// fr size; a track whose minimum is more than its share is treated as
/// inflexible at its minimum, and the size is found again. 0 when no share has
/// a minimum: the line then shares out its room as the layout does.
pub fn fr_unit(tracks: impl Iterator<Item = (f32, f32)>, free: f32) -> f32 {
    let mut flex: Vec<(f32, f32)> = tracks.filter(|(fr, _)| *fr > 0.0).collect();
    if !flex.iter().any(|(_, min)| *min > 0.0) {
        return 0.0;
    }
    let mut left = free;
    loop {
        let sum: f32 = flex.iter().map(|(fr, _)| fr).sum();
        if sum <= 0.0 {
            return 0.0;
        }
        let unit = (left / sum.max(1.0)).max(0.0);
        let before = flex.len();
        flex.retain(|(fr, min)| {
            let fixed = *min > fr * unit;
            if fixed {
                left -= min;
            }
            !fixed
        });
        if flex.len() == before {
            return unit;
        }
    }
}

pub fn cells(c: Vec<OptCtl>) -> Vec<OptCtl> {
    let mut out = Vec::with_capacity(c.len());
    let mut prev_button = false;
    for (i, c) in c.into_iter().enumerate() {
        let button = c.kind == 4 && c.fr == 0.0;
        let gap = if i == 0 { 0.0 } else if button && prev_button { 4.0 } else { 12.0 };
        prev_button = button;
        out.push(if c.gap > 0.0 { c } else { OptCtl { gap, ..c } });
    }
    out
}

// ── keeping the shown rows ─────────────────────────────────────────────────

fn same_ctl(a: &OptCtl, b: &OptCtl) -> bool {
    a.kind == b.kind
        && a.id == b.id
        && a.text == b.text
        && a.sub == b.sub
        && a.sub2 == b.sub2
        && a.value == b.value
        && a.current == b.current
        && a.checked == b.checked
        && a.enabled == b.enabled
        && a.placeholder == b.placeholder
        && a.ltr == b.ltr
        && a.mono == b.mono
        && a.secret == b.secret
        && a.invalid == b.invalid
        && a.narrow == b.narrow
        && a.grow == b.grow
        && a.w == b.w
        && a.fr == b.fr
        && a.min_w == b.min_w
        && a.gap == b.gap
        && a.bkind == b.bkind
        && a.small == b.small
        && a.icon == b.icon
        && a.tone == b.tone
        && a.sub_tone == b.sub_tone
        && a.weight == b.weight
        && a.rows == b.rows
        && a.fraction == b.fraction
        && a.truncate == b.truncate
        && a.label == b.label
        && a.readonly == b.readonly
        && a.swatch == b.swatch
        && a.options.row_count() == b.options.row_count()
        && a.options.iter().zip(b.options.iter()).all(|(x, y)| x == y)
}

fn same_row_but_ctls(a: &OptRow, b: &OptRow) -> bool {
    OptRow { ctls: Default::default(), ctls_b: Default::default(), ..a.clone() } == OptRow { ctls: Default::default(), ctls_b: Default::default(), ..b.clone() }
}

/// Put `new` into the model `old` holds, changing only the controls that
/// differ: a line keeps its controls (and the keyboard stays in a box being
/// typed in) unless the number of them changes.
fn merge_ctls(old: &ModelRc<OptCtl>, new: &ModelRc<OptCtl>) -> (ModelRc<OptCtl>, bool) {
    let Some(vm) = old.as_any().downcast_ref::<VecModel<OptCtl>>() else { return (new.clone(), true) };
    if vm.row_count() != new.row_count() {
        return (new.clone(), true);
    }
    let mut changed = false;
    for (i, n) in new.iter().enumerate() {
        if !same_ctl(&vm.row_data(i).unwrap_or_default(), &n) {
            vm.set_row_data(i, n);
            changed = true;
        }
    }
    (old.clone(), changed)
}

/// Make the shown rows `new`, touching only what changed.
pub fn apply(model: &Rc<VecModel<OptRow>>, new: Vec<OptRow>) {
    let old_n = model.row_count();
    // rows that stay in place: the same kind at the same index
    let keep = old_n.min(new.len());
    let mut rest = new.into_iter();
    for i in 0..keep {
        let mut n = rest.next().unwrap();
        let o = model.row_data(i).unwrap();
        if o.kind != n.kind || o.key != n.key {
            model.set_row_data(i, n);
            continue;
        }
        // ModelRc compares by the model it holds: a kept line is the same one
        let (c, _) = merge_ctls(&o.ctls, &n.ctls);
        let (cb, _) = merge_ctls(&o.ctls_b, &n.ctls_b);
        let replaced = c != o.ctls || cb != o.ctls_b;
        n.ctls = c;
        n.ctls_b = cb;
        if replaced || !same_row_but_ctls(&o, &n) {
            model.set_row_data(i, n);
        }
    }
    if old_n > keep {
        for _ in keep..old_n {
            model.remove(keep);
        }
    }
    for r in rest {
        model.push(r);
    }
}

#[cfg(test)]
mod grid_tests {
    /// The reference's .grid-quotas line at 516 px (WebView2, 2026-10-28): 492 px inside the
    /// 12 px paddings, four 12 px gaps, the two 26 px icon buttons 4 px apart.
    #[test]
    fn fr_unit_matches_chromium_grid() {
        let quota = [(1.0, 80.0), (1.2, 100.0), (1.4, 110.0), (1.0, 90.0), (0.0, 0.0)];
        // data rows: 492 − 48 gaps − 56 actions = 388 → 82.5, 100, 115.5, 90
        let u = super::fr_unit(quota.iter().copied(), 388.0);
        assert!((u - 82.5).abs() < 0.01, "{u}");
        let w: Vec<f32> = quota[..4].iter().map(|(fr, min)| min.max(fr * u)).collect();
        assert!((w[0] - 82.5).abs() < 0.01 && (w[1] - 100.0).abs() < 0.01 && (w[2] - 115.5).abs() < 0.01 && (w[3] - 90.0).abs() < 0.01, "{w:?}");
        // the head row, its last cell empty: 492 − 48 = 444 → 96.52 a fr, every track above its minimum
        let h = super::fr_unit(quota.iter().copied(), 444.0);
        assert!((h - 96.52).abs() < 0.01, "{h}");
        // shares without minimums are left to the layout
        assert_eq!(super::fr_unit([(1.3, 0.0), (1.0, 0.0)].into_iter(), 300.0), 0.0);
    }
}
