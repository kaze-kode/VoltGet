// SPDX-License-Identifier: AGPL-3.0-only
//! E11: the download list's columns (model/columns.tsx, DownloadTable.tsx):
//! which are shown, in what order and how wide, kept across launches in
//! `table-layout.json` beside the window state (the WebView2 build keeps the
//! same layout in its own storage, `voltget.table.v1`).
//!
//! View › Columns and the header's menu show or hide a column (`col-<id>`;
//! the name always stays), Auto-size columns fits each shown column to its
//! title and its first 2000 values, Reset columns goes back to the default.
//! The name is the flexible column: it takes what the others leave, and while
//! the table is too narrow the columns that step aside first (`yields`) leave
//! the view, never the layout.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use voltget_app_api::{DownloadSummary, Priority};

use crate::i18n::I18n;

pub struct ColDef {
    pub id: &'static str,
    pub title: &'static str,
    /// The menu's label (`c.tip ?? c.title`).
    pub label: &'static str,
    pub width: f32,
    pub min: f32,
    pub max: f32,
    pub numeric: bool,
    pub default_visible: bool,
    /// The order in which it steps aside while the table is too narrow.
    pub yields: Option<u8>,
    pub ltr: bool,
    /// A value's room besides its text (`pad`, else 20).
    pub pad: f32,
}

const fn col(id: &'static str, title: &'static str, width: f32, min: f32, numeric: bool, default_visible: bool, yields: Option<u8>) -> ColDef {
    // `col()`: an extra column (not shown by default) steps aside first
    let yields = if default_visible { yields } else { Some(0) };
    ColDef { id, title, label: title, width, min, max: 1200.0, numeric, default_visible, yields, ltr: false, pad: 20.0 }
}

/// `COLUMNS`, in their order.
pub const COLUMNS: [ColDef; 20] = [
    ColDef { pad: 48.0, ..col("name", "column.name", 224.0, 140.0, false, true, None) },
    col("size", "column.size", 84.0, 80.0, true, true, Some(2)),
    col("progress", "column.progress", 130.0, 128.0, false, true, None),
    ColDef { pad: 34.0, ..col("status", "column.status", 138.0, 116.0, false, true, None) },
    // Three decimals always (I18n::rate3): the widest value, "1,023.999 MB/s", fits the default and
    // "1,023.999 KB/s" the minimum, in every language's digits, beside the cell's 12 px a side.
    col("speed", "column.speed", 124.0, 120.0, true, true, None),
    col("eta", "column.eta", 104.0, 80.0, true, true, Some(3)),
    ColDef { label: "column.connectionsFull", ..col("connections", "column.connections", 56.0, 46.0, true, false, None) },
    col("queue", "column.queue", 62.0, 58.0, false, false, None),
    col("source", "column.source", 192.0, 90.0, false, true, Some(1)),
    col("added", "column.added", 128.0, 90.0, false, false, None),
    col("downloaded", "column.downloaded", 96.0, 64.0, true, false, None),
    col("category", "column.category", 100.0, 64.0, false, false, None),
    col("network", "column.network", 140.0, 80.0, false, false, None),
    col("protocol", "column.protocol", 72.0, 52.0, false, false, None),
    ColDef { ltr: true, ..col("destination", "column.destination", 240.0, 100.0, false, false, None) },
    col("fileType", "column.fileType", 64.0, 48.0, false, false, None),
    col("priority", "priority.label", 76.0, 56.0, false, false, None),
    col("seeds", "column.peersSeen", 64.0, 44.0, true, false, None),
    col("peers", "column.peers", 64.0, 44.0, true, false, None),
    col("ratio", "column.ratio", 64.0, 44.0, true, false, None),
];

pub fn def(id: &str) -> Option<&'static ColDef> {
    COLUMNS.iter().find(|c| c.id == id)
}

/// The name's width below which the other columns give up room for it first.
pub const NAME_COMFORT: f32 = 172.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub order: Vec<String>,
    pub hidden: Vec<String>,
    #[serde(default)]
    pub widths: BTreeMap<String, f32>,
    #[serde(default)]
    pub known: Vec<String>,
}

pub fn default_layout() -> Layout {
    Layout {
        order: COLUMNS.iter().map(|c| c.id.to_string()).collect(),
        hidden: COLUMNS.iter().filter(|c| !c.default_visible).map(|c| c.id.to_string()).collect(),
        widths: BTreeMap::new(),
        known: COLUMNS.iter().map(|c| c.id.to_string()).collect(),
    }
}

/// `loadLayout`'s repair: unknown columns dropped, missing ones appended, a
/// column this layout has never seen at its default visibility, the name
/// always shown, widths within each column's bounds.
pub fn repaired(stored: Option<Layout>) -> Layout {
    let base = default_layout();
    let Some(stored) = stored else { return base };
    let valid = |c: &String| def(c).is_some();
    let known: Vec<&String> = stored.known.iter().filter(|c| valid(c)).collect();
    let mut order: Vec<String> = Vec::new();
    for c in stored.order.iter().filter(|c| valid(c)) {
        if !order.contains(c) {
            order.push(c.clone());
        }
    }
    for c in &base.order {
        if !order.contains(c) {
            order.push(c.clone());
        }
    }
    let mut hidden: Vec<String> = stored.hidden.iter().filter(|c| valid(c)).cloned().collect();
    for c in &base.order {
        if !known.contains(&c) && base.hidden.contains(c) && !hidden.contains(c) {
            hidden.push(c.clone());
        }
    }
    hidden.retain(|c| c != "name");
    let widths = stored
        .widths
        .iter()
        .filter_map(|(k, v)| def(k).filter(|_| v.is_finite()).map(|d| (k.clone(), v.round().clamp(d.min, d.max))))
        .collect();
    Layout { order, hidden, widths, known: base.order }
}

fn path(dir: &Path) -> PathBuf {
    dir.join("table-layout.json")
}

pub fn load(dir: &Path) -> Layout {
    repaired(std::fs::read(path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()))
}

/// Kept for the next launch; a write that fails leaves it for this session.
/// Written beside and moved over, so a crash leaves the last layout, not half
/// of one.
pub fn save(dir: &Path, l: &Layout) {
    if let Ok(b) = serde_json::to_vec_pretty(l) {
        let new = dir.join("table-layout.json.new");
        if let Err(e) = std::fs::write(&new, b).and_then(|()| std::fs::rename(&new, path(dir))) {
            tracing::warn!(error = %e, "the table layout could not be saved");
        }
    }
}

/// `visibleColumns`.
pub fn visible(l: &Layout) -> Vec<&'static ColDef> {
    l.order.iter().filter(|c| !l.hidden.contains(c)).filter_map(|c| def(c)).collect()
}

pub fn width_of(l: &Layout, c: &ColDef) -> f32 {
    l.widths.get(c.id).copied().unwrap_or(c.width)
}

/// A column shown or hidden (`col-<id>`); the name never leaves.
pub fn toggled(l: &Layout, id: &str) -> Layout {
    let mut n = l.clone();
    if id == "name" || def(id).is_none() {
        return n;
    }
    if let Some(i) = n.hidden.iter().position(|h| h == id) {
        n.hidden.remove(i);
    } else {
        n.hidden.push(id.to_string());
    }
    n
}

/// A column moved: before `before`, or to the end. The name moves too.
pub fn moved(l: &Layout, id: &str, before: Option<&str>) -> Layout {
    let mut n = l.clone();
    if Some(id) == before || !n.order.iter().any(|c| c == id) {
        return n;
    }
    n.order.retain(|c| c != id);
    let at = before.and_then(|b| n.order.iter().position(|c| c == b)).unwrap_or(n.order.len());
    n.order.insert(at, id.to_string());
    n
}

/// A column moved one place up (-1) or down (1) in the menu's list.
pub fn nudged(l: &Layout, id: &str, by: i32) -> Layout {
    let mut n = l.clone();
    if let Some(i) = n.order.iter().position(|c| c == id) {
        let to = i as i32 + by;
        if to >= 0 && (to as usize) < n.order.len() {
            n.order.swap(i, to as usize);
        }
    }
    n
}

/// A column given a width by hand: within its own bounds, and no wider than
/// leaves the other drawn columns (`drawn`, at `widths`) in the table: the
/// flexible name down to its minimum, the rest as they are.
pub fn resized(l: &Layout, id: &str, want: f32, drawn: &[&str], widths: &[f32], table_w: f32) -> Layout {
    let mut n = l.clone();
    let Some(d) = def(id) else { return n };
    let others: f32 = drawn
        .iter()
        .zip(widths)
        .filter(|(c, _)| **c != id)
        .map(|(c, w)| if *c == "name" && !l.widths.contains_key("name") { def("name").map(|d| d.min).unwrap_or(*w) } else { *w })
        .sum();
    let most = d.max.min(table_w - others).max(d.min);
    n.widths.insert(id.to_string(), want.clamp(d.min, most).round());
    n
}

/// `layoutWidths`: what each visible column is drawn at, for a table this
/// wide. `floor` is a column's own header width in the language in use.
pub fn layout_widths(cols: &[&ColDef], l: &Layout, table_w: f32, floor: &dyn Fn(&ColDef) -> f32) -> Vec<f32> {
    let mut w: Vec<f32> = cols
        .iter()
        .map(|c| if l.widths.contains_key(c.id) || c.id == "name" { width_of(l, c) } else { c.width.max(c.max.min(floor(c).ceil())) })
        .collect();
    let Some(flex) = cols.iter().position(|c| c.id == "name") else { return w };
    if l.widths.contains_key("name") {
        return w;
    }
    let name_min = def("name").map(|d| d.min).unwrap_or(140.0);
    let rest = |w: &[f32]| w.iter().sum::<f32>() - w[flex];
    let want = name_min.max(NAME_COMFORT);
    let short = want - (table_w - rest(&w));
    let floor_of = |c: &ColDef| c.min.max(c.max.min(floor(c).ceil()));
    if short > 0.0 {
        let room: Vec<f32> = cols.iter().enumerate().map(|(i, c)| if i != flex && !l.widths.contains_key(c.id) { (w[i] - floor_of(c)).max(0.0) } else { 0.0 }).collect();
        let total: f32 = room.iter().sum();
        if total > 0.0 {
            let f = (short / total).min(1.0);
            for (i, r) in room.iter().enumerate() {
                if *r > 0.0 {
                    w[i] = floor_of(cols[i]).max((w[i] - r * f).floor());
                }
            }
        }
    }
    w[flex] = name_min.max(table_w - rest(&w));
    w
}

/// `fittedColumns`: the columns drawn at this width, less those that step
/// aside first while the table is too narrow for all of them.
pub fn fitted<'a>(cols: &[&'a ColDef], l: &Layout, table_w: f32, floor: &dyn Fn(&ColDef) -> f32) -> Vec<&'a ColDef> {
    let room = |c: &ColDef| -> f32 {
        if c.id == "name" {
            l.widths.get("name").copied().unwrap_or(NAME_COMFORT)
        } else {
            l.widths.get(c.id).copied().unwrap_or(((c.width + c.min) / 2.0).max(c.max.min(floor(c))))
        }
    };
    let need = |list: &[&ColDef]| list.iter().map(|c| room(c)).sum::<f32>();
    let mut list: Vec<&'a ColDef> = cols.to_vec();
    let mut order: Vec<&'a ColDef> = cols.iter().copied().filter(|c| c.yields.is_some() && !l.widths.contains_key(c.id)).collect();
    order.sort_by_key(|c| c.yields);
    // Those sized by hand (or by Auto-size) go last, but they too leave rather
    // than be cut off at the window's edge.
    let mut sized: Vec<&'a ColDef> = cols.iter().copied().filter(|c| c.yields.is_some() && l.widths.contains_key(c.id)).collect();
    sized.sort_by_key(|c| c.yields);
    for c in order.into_iter().chain(sized) {
        if need(&list) <= table_w {
            break;
        }
        list.retain(|x| x.id != c.id);
    }
    list
}

/// The columns that never step aside, sized by hand for a wider table: they
/// give up width (the name first, none under its minimum), not their end.
pub fn squeezed(cols: &[&ColDef], mut w: Vec<f32>, table_w: f32) -> Vec<f32> {
    let mut over = w.iter().sum::<f32>() - table_w;
    let mut by: Vec<usize> = (0..w.len()).collect();
    by.sort_by_key(|i| cols[*i].id != "name");
    for i in by {
        if over <= 0.0 {
            break;
        }
        let give = (w[i] - cols[i].min).clamp(0.0, over);
        w[i] -= give;
        over -= give;
    }
    w
}

/// `fittedWidth` for each shown column but the name (`autoSizeAll`), or for
/// `only` that one: its title and its first 2000 values, measured in the
/// list's font.
pub fn auto_sized(l: &Layout, only: Option<&str>, title_w: &dyn Fn(&ColDef) -> f32, value_w: &dyn Fn(&ColDef, usize) -> Option<f32>) -> Layout {
    let mut n = l.clone();
    for c in visible(l).into_iter().filter(|c| only.map_or(c.id != "name", |o| o == c.id)) {
        let mut max = title_w(c) + 28.0;
        for i in 0..2000 {
            match value_w(c, i) {
                Some(w) => max = max.max(w + c.pad),
                None => break,
            }
        }
        if c.id == "progress" {
            max = max.max(c.width);
        }
        n.widths.insert(c.id.to_string(), max.min(900.0).max(c.min).round());
    }
    n
}

// ── what a cell says ──

/// What a running download's transfer has said lately (its last progress
/// event): connections open, and the links carrying it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Live {
    pub connections: usize,
    pub links: Vec<(String, u64)>,
}

pub struct Ctx<'a> {
    pub t: &'a I18n,
    pub queues: &'a [(String, String)],
    pub categories: &'a [(String, String)],
    pub live: Option<&'a Live>,
}

pub fn is_running(d: &DownloadSummary) -> bool {
    crate::commands::is_running(d)
}

/// `protocolFor`: how a download reaches its source.
pub fn protocol_id(d: &DownloadSummary) -> &'static str {
    if d.torrent.is_some() {
        return "bittorrent";
    }
    if d.media.is_some() {
        return "media";
    }
    let u = d.url.to_ascii_lowercase();
    if u.starts_with("https:") {
        "https"
    } else if u.starts_with("ftp") {
        "ftp"
    } else if u.starts_with("magnet:") {
        "bittorrent"
    } else {
        "http"
    }
}

/// `fileType`: the extension, upper case, when it is a short word.
pub fn file_type(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) if (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) => ext.to_ascii_uppercase(),
        _ => String::new(),
    }
}

/// `shareRatio`.
pub fn share_ratio(d: &DownloadSummary) -> f64 {
    let sent = d.torrent.as_ref().map(|t| t.uploaded_bytes).unwrap_or(0);
    if d.downloaded_bytes > 0 {
        sent as f64 / d.downloaded_bytes as f64
    } else {
        0.0
    }
}

fn queue_key(d: &DownloadSummary) -> String {
    serde_json::to_value(&d.queue_id).ok().and_then(|v| v.as_str().map(str::to_string).or_else(|| Some(v.to_string()))).unwrap_or_default()
}

fn has_priority(d: &DownloadSummary) -> bool {
    crate::commands::allows(d, "setPriority")
}

/// `cellText` for the columns drawn as plain text (every column but the
/// name, progress, status and source, which the row draws itself).
pub fn text(d: &DownloadSummary, id: &str, c: &Ctx) -> String {
    let t = c.t;
    let running = is_running(d);
    match id {
        "size" => d.total_bytes.filter(|n| *n > 0).map(|n| t.bytes(n)).unwrap_or_else(|| "—".into()),
        "speed" => {
            if running && d.speed_bps > 0 {
                t.speed(d.speed_bps)
            } else {
                "—".into()
            }
        }
        "eta" => {
            let e = crate::model::eta_text(d, t, crate::model::status_of(d, None));
            if e.is_empty() {
                "—".into()
            } else {
                e
            }
        }
        "connections" => c.live.filter(|_| running).map(|l| l.connections.to_string()).unwrap_or_default(),
        "queue" => {
            let k = queue_key(d);
            c.queues.iter().find(|(id, _)| *id == k).map(|(_, n)| n.clone()).unwrap_or_default()
        }
        "added" => crate::dates::date_time(d.created_at_unix as i64 * 1000, t.locale),
        "downloaded" => {
            if d.downloaded_bytes > 0 {
                t.bytes(d.downloaded_bytes)
            } else {
                String::new()
            }
        }
        "category" => c.categories.iter().find(|(id, _)| *id == d.category).map(|(_, n)| n.clone()).unwrap_or_default(),
        "network" => c.live.filter(|_| running).map(|l| l.links.iter().filter(|x| x.1 > 0).map(|x| x.0.clone()).collect::<Vec<_>>().join(" + ")).unwrap_or_default(),
        "protocol" => t.s(&format!("protocol.{}", protocol_id(d))),
        "destination" => t.ltr(&d.destination),
        "fileType" => file_type(&d.file_name),
        "priority" => {
            if has_priority(d) {
                t.s(match d.priority {
                    Priority::High => "priority.high",
                    Priority::Low => "priority.low",
                    _ => "priority.normal",
                })
            } else {
                String::new()
            }
        }
        "seeds" => d.torrent.as_ref().map(|x| x.peers_known.to_string()).unwrap_or_default(),
        "peers" => d.torrent.as_ref().map(|x| x.peers_connected.to_string()).unwrap_or_default(),
        "ratio" => d.torrent.as_ref().map(|_| t.num(share_ratio(d), 2)).unwrap_or_default(),
        _ => String::new(),
    }
}

/// How a column sorts: a number, or a text.
#[derive(Clone, Debug, PartialEq, PartialOrd)]
pub enum SortVal {
    N(f64),
    S(String),
}

/// `sort` of the columns drawn as plain text that the list did not already sort by.
pub fn sort_value(d: &DownloadSummary, id: &str, c: &Ctx) -> SortVal {
    match id {
        "connections" => SortVal::N(c.live.map(|l| l.connections as f64).unwrap_or(0.0)),
        "added" => SortVal::N(d.id.0 as f64),
        "downloaded" => SortVal::N(d.downloaded_bytes as f64),
        "network" => SortVal::N(c.live.map(|l| l.links.iter().filter(|x| x.1 > 0).count() as f64).unwrap_or(0.0)),
        "protocol" => SortVal::S(protocol_id(d).into()),
        "destination" => SortVal::S(d.destination.clone()),
        "priority" => SortVal::N(match d.priority {
            Priority::High => 3.0,
            Priority::Low => 1.0,
            _ => 2.0,
        }),
        "seeds" => SortVal::N(d.torrent.as_ref().map(|x| x.peers_known as f64).unwrap_or(0.0)),
        "peers" => SortVal::N(d.torrent.as_ref().map(|x| x.peers_connected as f64).unwrap_or(0.0)),
        "ratio" => SortVal::N(share_ratio(d)),
        _ => SortVal::S(text(d, id, c)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn floor(_: &ColDef) -> f32 {
        0.0
    }

    #[test]
    fn the_default_shows_the_approved_seven_in_order() {
        let l = default_layout();
        let ids: Vec<&str> = visible(&l).iter().map(|c| c.id).collect();
        assert_eq!(ids, ["name", "size", "progress", "status", "speed", "eta", "source"]);
        // the default widths fill the default table (1180 - 206 - 12) exactly: the name takes what the
        // others leave, over its comfort width (RC2 issue 09: speed is 124 px for three decimals)
        let cols = visible(&l);
        let w = layout_widths(&cols, &l, 962.0, &floor);
        assert_eq!(w, [190.0, 84.0, 130.0, 138.0, 124.0, 104.0, 192.0]);
        assert!(w[0] >= NAME_COMFORT);
    }

    #[test]
    fn a_column_is_shown_or_hidden_but_the_name_always_stays() {
        let l = default_layout();
        let l2 = toggled(&l, "queue");
        assert!(visible(&l2).iter().any(|c| c.id == "queue"));
        assert!(!visible(&toggled(&l2, "queue")).iter().any(|c| c.id == "queue"));
        assert!(!toggled(&l, "size").hidden.is_empty() && toggled(&l, "size").hidden.contains(&"size".to_string()));
        assert_eq!(toggled(&l, "name"), l);
        assert_eq!(toggled(&l, "nope"), l);
    }

    #[test]
    fn a_stored_layout_is_repaired() {
        let stored = Layout {
            order: vec!["size".into(), "bogus".into(), "name".into(), "size".into()],
            hidden: vec!["name".into(), "eta".into(), "bogus".into()],
            widths: [("size".to_string(), 10.0), ("speed".to_string(), 5000.0), ("bogus".to_string(), 3.0)].into_iter().collect(),
            known: vec!["size".into(), "name".into()],
        };
        let r = repaired(Some(stored));
        assert_eq!(&r.order[..3], ["size", "name", "progress"]);
        assert_eq!(r.order.len(), 20);
        assert!(!r.hidden.contains(&"name".to_string()) && r.hidden.contains(&"eta".to_string()));
        // a column never seen takes its default visibility: queue hidden, status shown
        assert!(r.hidden.contains(&"queue".to_string()) && !r.hidden.contains(&"status".to_string()));
        assert_eq!(r.widths.get("size"), Some(&80.0));
        assert_eq!(r.widths.get("speed"), Some(&1200.0));
        assert!(!r.widths.contains_key("bogus"));
        assert_eq!(repaired(None), default_layout());
    }

    #[test]
    fn the_name_flexes_and_the_others_give_way_first_when_narrow() {
        let l = default_layout();
        let cols = visible(&l);
        // wider: the name takes the room
        assert_eq!(layout_widths(&cols, &l, 1062.0, &floor)[0], 290.0);
        // narrower: the others give up room down to their minimums before the name drops under 172
        let w = layout_widths(&cols, &l, 800.0, &floor);
        assert!(w[0] >= NAME_COMFORT - 1.0, "{w:?}");
        assert!(w.iter().zip(&cols).all(|(x, c)| *x >= c.min));
        // too narrow: source, then size, then time left step aside; name, progress, status, speed stay
        let f: Vec<&str> = fitted(&cols, &l, 560.0, &floor).iter().map(|c| c.id).collect();
        assert_eq!(f, ["name", "progress", "status", "speed"]);
        let f: Vec<&str> = fitted(&cols, &l, 962.0, &floor).iter().map(|c| c.id).collect();
        assert_eq!(f.len(), 7);
        // a width the user chose stays
        let mut sized = l.clone();
        sized.widths.insert("name".into(), 300.0);
        assert_eq!(layout_widths(&cols, &sized, 962.0, &floor)[0], 300.0);
    }

    #[test]
    fn auto_size_fits_titles_and_values_but_never_the_name() {
        let l = default_layout();
        let a = auto_sized(&l, None, &|c| if c.id == "size" { 40.0 } else { 10.0 }, &|c, i| if i < 3 && c.id == "size" { Some(100.0 + i as f32) } else { None });
        assert_eq!(a.widths.get("size"), Some(&122.0));
        assert_eq!(a.widths.get("progress"), Some(&130.0));
        assert_eq!(a.widths.get("speed"), Some(&120.0), "never under its minimum");
        assert!(!a.widths.contains_key("name") && !a.widths.contains_key("queue"));
        let one = auto_sized(&l, Some("name"), &|_| 10.0, &|_, i| (i == 0).then_some(300.0));
        assert_eq!(one.widths.iter().collect::<Vec<_>>(), [(&"name".to_string(), &348.0)], "a double click fits that one only, the name too");
    }

    #[test]
    fn a_column_is_sized_by_hand_within_what_the_table_holds() {
        let l = default_layout();
        let cols = visible(&l);
        let ids: Vec<&str> = cols.iter().map(|c| c.id).collect();
        let w = layout_widths(&cols, &l, 962.0, &floor);
        let to = |id: &str, want: f32| resized(&l, id, want, &ids, &w, 962.0).widths[id];
        assert_eq!(to("size", 90.4), 90.0);
        assert_eq!(to("size", 5.0), 80.0, "its minimum");
        assert_eq!(to("size", 4000.0), 962.0 - 140.0 - 688.0, "what the name's minimum leaves");
        // the widest it can be: everything still fits, nothing steps aside
        let l2 = resized(&l, "size", 4000.0, &ids, &w, 962.0);
        assert!(layout_widths(&cols, &l2, 962.0, &floor).iter().sum::<f32>() <= 962.0);
        // a smaller window later: sized columns step aside too, then the rest give up width
        let all = auto_sized(&l, None, &|_| 150.0, &|_, _| None);
        let f = fitted(&cols, &all, 700.0, &floor);
        assert!(!f.iter().any(|c| c.id == "source") && f.iter().any(|c| c.id == "status"));
        let mut wide = l.clone();
        wide.widths.insert("name".into(), 900.0);
        let f = fitted(&cols, &wide, 700.0, &floor);
        let w = squeezed(&f, layout_widths(&f, &wide, 700.0, &floor), 700.0);
        assert!(w.iter().sum::<f32>() <= 700.0 && w[0] >= 140.0, "{w:?}");
    }

    #[test]
    fn a_column_moves_and_the_layout_outlives_a_half_written_file() {
        let l = default_layout();
        let m = moved(&l, "source", Some("size"));
        assert_eq!(&m.order[..3], ["name", "source", "size"]);
        assert_eq!(moved(&l, "name", None).order.last().unwrap(), "name");
        assert_eq!((moved(&l, "size", Some("size")), moved(&l, "nope", None)), (l.clone(), l.clone()));
        assert_eq!(&nudged(&l, "size", 1).order[..3], ["name", "progress", "size"]);
        assert_eq!(nudged(&l, "name", -1), l);
        let dir = std::env::temp_dir().join(format!("voltget-columns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        save(&dir, &m);
        std::fs::write(dir.join("table-layout.json.new"), b"{\"ord").unwrap();
        assert_eq!(load(&dir), m);
        save(&dir, &l);
        assert_eq!(load(&dir), l);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A text's width in the list's font at 13 px (Theme.fs), from the fonts' own advance widths
    /// (hmtx, weight 400): Inter Variable for Latin digits, separators and units; Segoe UI for the
    /// Arabic-Indic and Persian digits and separators (fonts.rs). Arabic and Farsi draw their Latin
    /// in Segoe UI Variable, narrower than Inter, so Inter's widths over-count there, never under.
    /// A character not in the table fails the test rather than being guessed.
    fn list_text_width(s: &str) -> f32 {
        s.chars()
            .map(|c| match c {
                '0' => 8.20,
                '1' => 5.29,
                '2' => 7.93,
                '3' => 8.03,
                '4' => 8.40,
                '5' => 7.71,
                '6' | '9' => 8.06,
                '7' => 7.36,
                '8' => 8.04,
                '٠' | '۰' => 5.42,
                '١' | '۱' => 3.26,
                '٢' | '٤' | '٥' | '٦' | '٩' | '۲' | '۴' | '۶' | '۹' => 6.51,
                '٣' | '٧' | '٨' | '۳' | '۵' | '۷' | '۸' => 7.60,
                '٫' | '٬' => 3.26,
                ',' | '.' => 3.75,
                ' ' | '\u{a0}' | '\u{202f}' => 3.66,
                'K' => 8.73,
                'M' => 11.74,
                'G' => 9.70,
                'B' => 8.51,
                '/' => 4.68,
                's' => 6.86,
                '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => 0.0,
                other => panic!("no width known for {other:?} in {s:?}"),
            })
            .sum()
    }

    /// RC2 issue 09 (review): a three-decimal speed is not cut short in the list. The cell keeps 12 px
    /// a side; the minimum fits every KB/s value, the default every value up to 1,023.999 MB/s.
    /// Measured over the widest values each language can show, not one sample (batch 2 review):
    /// every four-digit whole part a speed can have (1,000 to 1,023) with each digit repeated in
    /// the decimals, so the widest digit glyph of the locale's own digits is in every place it
    /// can take (the widths add up glyph by glyph).
    #[test]
    fn the_speed_column_fits_any_three_decimal_speed_in_every_language() {
        let c = def("speed").unwrap();
        for &loc in crate::i18n::SUPPORTED {
            let t = I18n::new(loc);
            for (unit, name, room) in [(1024.0, "KB/s", c.min), (1_048_576.0, "MB/s", c.width)] {
                let (mut widest, mut at) = (0.0f32, String::new());
                for whole in 1000..=1023u32 {
                    for d in 0..=9u32 {
                        let value = whole as f64 + (d * 111) as f64 / 1000.0;
                        // a tenth of the last decimal above, so the rounding shows exactly `value`
                        let s = t.rate3(value * unit + unit * 0.0001);
                        assert!(s.ends_with(name) && s.chars().filter(|c| c.is_numeric()).count() == 7, "{loc}: {value} reads {s:?}");
                        if list_text_width(&s) > widest {
                            (widest, at) = (list_text_width(&s), s);
                        }
                    }
                }
                assert!(widest + 24.0 <= room, "{loc}: {at:?} is {widest} px, the column has {room} px");
            }
        }
        // a stored narrower width (the old 90 px default) is raised to the minimum; a wider one stays
        let stored = Layout { widths: [("speed".to_string(), 90.0)].into_iter().collect(), ..default_layout() };
        assert_eq!(repaired(Some(stored)).widths.get("speed"), Some(&c.min));
        let stored = Layout { widths: [("speed".to_string(), 150.0)].into_iter().collect(), ..default_layout() };
        assert_eq!(repaired(Some(stored)).widths.get("speed"), Some(&150.0));
    }

    #[test]
    fn plain_cells_say_what_the_reference_says() {
        assert_eq!(file_type("ubuntu.iso"), "ISO");
        assert_eq!(file_type("archive.tar.gz"), "GZ");
        assert_eq!(file_type("noext"), "");
        assert_eq!(file_type("x.verylongext"), "");
        let t = I18n::new("en");
        for c in &COLUMNS {
            assert!(t.has(c.title) && t.has(c.label), "{}", c.id);
        }
        for p in ["http", "https", "ftp", "media", "bittorrent"] {
            assert!(t.has(&format!("protocol.{p}")), "{p}");
        }
    }
}
