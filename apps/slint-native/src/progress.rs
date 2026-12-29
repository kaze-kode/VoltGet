// SPDX-License-Identifier: AGPL-3.0-only
//! A download's Progress window and the completion window it becomes
//! (ProgressWindow.tsx, ProgressTelemetry.tsx, CompletionView): one per
//! download, fed from the same Core events as the list, never polled.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use voltget_app_api::{CoreEvent, DownloadDetails, DownloadId, DownloadProgress, DownloadState, DownloadSummary, InterfaceContribution, ThroughputPoint, TorrentPhase, TorrentSummary, VoltBoostChange, VoltBoostState, VoltBoostTelemetry, VoltBoostTransport};

use crate::app::{self, UiEvent};
use crate::frame::FrameSpec;
use crate::i18n::I18n;
use crate::model::{self, Bucket};
use crate::modelsync::sync;
use crate::{CompletionWindow, CtxItem, DetailRow, GraphLine, LegendItem, LegendRow, NetRow, ProgressWindow, RailNet, RailShare, WingPath};

pub const RANGE_SEGMENTS: usize = 120;
const HISTORY_SECONDS: f64 = 60.0;
const GAP_SECONDS: f64 = 2.5;
const BAR_COUNT: usize = 20;
/// The graph takes one point a second (RC2 issue 11): the figure's value
/// then, never the 4 Hz steps of an average already taken over seconds.
const POINT_SECONDS: f64 = 1.0;
/// The axis's top while nothing has been measured: 1 MB/s.
const AXIS_FLOOR: f64 = 1024.0 * 1024.0;
/// Room above the highest point on the graph.
const AXIS_HEADROOM: f64 = 1.15;
/// How long the line must have kept to the lower half before the axis comes
/// down, and again before each further step down (seconds).
const AXIS_HOLD: f64 = 8.0;
/// The graph's right gutter, where the axis labels sit (`gutter` in
/// ui/progress.slint): room for the widest three-decimal speed, "1,023.999 KB/s",
/// at 11 px after the 10 px gap.
const GRAPH_GUTTER: f64 = 94.0;

/// Network lines the graph draws before it keeps only the strongest (`MAX_NETWORKS_SHOWN`).
const MAX_NETWORKS_SHOWN: usize = 4;
/// Networks the rail names; the other carrying ones are counted (`RAIL_NETWORKS`).
const RAIL_NETWORKS: usize = 2;
/// How much faster a network the rail does not name must be than the slower named one…
const RAIL_SWAP_MARGIN: f64 = 1.25;
/// …and for how long (seconds), before it takes that one's place (`RAIL_SWAP_HOLD_MS`).
const RAIL_SWAP_HOLD: f64 = 3.0;

/// How often a shown torrent's connected seeds are read (`SEEDS_POLL_MS`).
const SEEDS_POLL: Duration = Duration::from_secs(2);
/// A read still out after this many ticks is given up, so a lost answer never stops the poll.
const SEEDS_GIVE_UP_TICKS: u8 = 3;
/// How long a finished torrent's window waits for the Core's seeding decision
/// (it seeds, waits for a seeding slot, or stops) before it becomes the
/// completion window. The Core says "seeding" after it has saved the job.
const SEED_DECISION: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct Sample {
    at: f64,
    /// The download's useful speed (the DOWNLOAD line).
    speed: f64,
    /// A torrent's upload speed (its UPLOAD figure, and the line while it
    /// seeds); `None` for anything else, and for a point of the Core's
    /// history, which keeps no upload (telemetry contract E-2).
    up: Option<f64>,
    /// Each network's own useful speed at this moment, by interface id (`Sample.nets`).
    nets: Vec<(u32, f64)>,
}

/// One network of this download as the window shows it (store.ts `SourceLink`),
/// keyed by the engine's interface id. `speed` is that network's OWN useful
/// bytes a second, never the download's total.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Net {
    pub(crate) id: u32,
    pub(crate) name: String,
    /// `ethernet`, `wifi`, `mobile`, …; empty when the event did not say (a torrent's).
    pub(crate) kind: String,
    pub(crate) speed: u64,
    pub(crate) bytes: u64,
    /// Requests in flight on this network; `None` where the engine counts none (a torrent).
    pub(crate) connections: Option<usize>,
    /// `warming`, `healthy`, `degraded`, `offline`, `recovering`, `excluded`; empty for a torrent.
    pub(crate) state: String,
    pub(crate) failure: Option<String>,
    pub(crate) source: Option<String>,
    /// The adapter's local address, when the event says it (an HTTP download's).
    pub(crate) ip: Option<String>,
}

/// The networks in a progress event: Volt Boost's per-adapter telemetry for an
/// HTTP download, else the verified-byte attribution (`per_interface`, a
/// torrent's) without a connection count (store.ts `withProgress`).
fn nets_of(p: &DownloadProgress) -> Vec<Net> {
    nets_from(p.volt_boost.as_ref(), &p.per_interface)
}

/// [`nets_of`] from the parts a progress event and the Core's details share
/// (Properties › Network reads them from either).
pub(crate) fn nets_from(vb: Option<&VoltBoostTelemetry>, per_interface: &[InterfaceContribution]) -> Vec<Net> {
    match vb {
        Some(b) => b
            .interfaces
            .iter()
            .map(|i| Net {
                id: i.interface_id,
                name: i.name.clone(),
                kind: i.kind.clone(),
                speed: i.useful_bps,
                bytes: per_interface.iter().find(|c| c.interface_id == i.interface_id).map_or(i.bytes, |c| c.bytes),
                connections: Some(i.connections),
                state: i.state.clone(),
                failure: i.failure.clone(),
                source: i.source.clone(),
                ip: i.local_ip.clone(),
            })
            .collect(),
        None => per_interface
            .iter()
            .map(|c| Net { id: c.interface_id, name: c.interface_name.clone(), speed: c.speed_bps, bytes: c.bytes, ..Default::default() })
            .collect(),
    }
}

/// `NetIcon`: 0 wired, 1 Wi-Fi, 2 mobile, by the adapter's kind; nothing guessed from a name.
fn kind_icon(kind: &str) -> i32 {
    let k = kind.to_ascii_lowercase();
    if k.contains("wifi") || k.contains("wireless") || k.contains("wlan") {
        1
    } else if k.contains("mobile") || k.contains("cell") || k.contains("wwan") {
        2
    } else {
        0
    }
}

/// `linkProblem`: why a network the download was given carries nothing, or
/// `None` while it carries bytes or simply stands by. The mapped reason, never
/// the engine's raw `last_error` text.
fn link_problem(n: &Net, t: &I18n) -> Option<String> {
    let key = match (n.source.as_deref(), n.state.as_str()) {
        (Some("refreshing"), _) => "progress.link.refreshing",
        (Some("verifying"), _) => "progress.link.verifying",
        (_, "recovering") => "progress.link.reconnecting",
        (_, "excluded") => "progress.link.excluded",
        (_, "offline") => match n.failure.as_deref() {
            Some("refused") => "progress.link.refused",
            Some("connection_failed") => "progress.link.connectionFailed",
            Some("no_ranges") => "progress.link.noRanges",
            Some("source_mismatch") => "progress.link.sourceMismatch",
            Some("source_unavailable") => "progress.link.sourceUnavailable",
            _ => "progress.link.unavailable",
        },
        _ => return None,
    };
    Some(t.s(key))
}

/// `NetTone`: carrying bytes, standing by, busy getting ready, or out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Active = 0,
    Idle = 1,
    Busy = 2,
    Out = 3,
}

/// `netState`: a network's state word and tone, and the line that says why
/// when it is not carrying.
fn net_state(n: &Net, t: &I18n) -> (String, Tone, Option<String>) {
    let problem = link_problem(n, t);
    let (word, tone) = match (n.source.as_deref(), n.state.as_str()) {
        (Some("refreshing"), _) => ("progress.net.refreshing", Tone::Busy),
        (Some("verifying"), _) => ("progress.net.verifying", Tone::Busy),
        (_, "recovering") => ("progress.net.reconnecting", Tone::Busy),
        (_, "excluded") => ("progress.net.excluded", Tone::Out),
        _ if problem.is_some() => ("progress.net.unavailable", Tone::Out),
        (_, "warming") if n.speed == 0 => ("progress.net.joining", Tone::Busy),
        _ if n.speed > 0 => ("progress.net.active", Tone::Active),
        _ => ("progress.net.idle", Tone::Idle),
    };
    (t.s(word), tone, problem)
}

/// `participating`: the networks taking part while the download runs: moving
/// bytes, holding connections for it, or out with a reason; never one merely
/// present, and none at all when it is not running.
fn participating(running: bool, nets: &[Net], t: &I18n) -> Vec<Net> {
    if !running {
        return Vec::new();
    }
    nets.iter().filter(|n| n.speed > 0 || n.connections.unwrap_or(0) > 0 || n.bytes > 0 || link_problem(n, t).is_some()).cloned().collect()
}

/// `RailPick`: the carrying networks the rail names, and a faster one waiting
/// to replace one of them since `since` (seconds).
#[derive(Clone, Debug, Default, PartialEq)]
struct RailPick {
    ids: Vec<u32>,
    challenger: Option<u32>,
    since: f64,
}

/// `pickRail`: the strongest [`RAIL_NETWORKS`] carrying networks, kept while
/// they still carry; one not named takes the slower named one's place only
/// after it has been [`RAIL_SWAP_MARGIN`] faster for [`RAIL_SWAP_HOLD`].
fn pick_rail(carrying: &[Net], prev: &RailPick, now: f64) -> RailPick {
    let speed = |id: u32| carrying.iter().find(|n| n.id == id).map(|n| n.speed);
    let mut ids: Vec<u32> = prev.ids.iter().copied().filter(|id| speed(*id).is_some()).collect();
    let mut by_rate: Vec<&Net> = carrying.iter().collect();
    by_rate.sort_by(|a, b| b.speed.cmp(&a.speed));
    for n in &by_rate {
        if ids.len() < RAIL_NETWORKS && !ids.contains(&n.id) {
            ids.push(n.id);
        }
    }
    let best = by_rate.iter().find(|n| !ids.contains(&n.id));
    let Some(best) = best.filter(|_| ids.len() >= RAIL_NETWORKS) else {
        return RailPick { ids, challenger: None, since: now };
    };
    let weakest = ids.iter().copied().reduce(|w, id| if speed(id) < speed(w) { id } else { w }).unwrap_or_default();
    if best.speed as f64 <= speed(weakest).unwrap_or(0) as f64 * RAIL_SWAP_MARGIN {
        return RailPick { ids, challenger: None, since: now };
    }
    let since = if prev.challenger == Some(best.id) { prev.since } else { now };
    if now - since < RAIL_SWAP_HOLD {
        return RailPick { ids, challenger: Some(best.id), since };
    }
    let ids = ids.into_iter().map(|id| if id == weakest { best.id } else { id }).collect();
    RailPick { ids, challenger: None, since: now }
}

/// `boostLine`: "Volt Boost · 2 networks active", from the Core's telemetry
/// and the networks carrying bytes now; Volt Boost's state is said when it is
/// not Active or when no network carries anything. `None` without Volt Boost
/// (a torrent's) or while the download does not run.
fn boost_line(state: Option<VoltBoostState>, running: bool, carrying: usize, t: &I18n) -> Option<String> {
    let state = state.filter(|_| running)?;
    let mut parts = vec![t.s("progress.voltBoost")];
    if state != VoltBoostState::Active || carrying == 0 {
        parts.push(t.s(match state {
            VoltBoostState::Active => "progress.boost.active",
            VoltBoostState::Standby => "progress.boost.standby",
            VoltBoostState::SingleConnection => "progress.boost.single",
            VoltBoostState::Unavailable => "progress.boost.unavailable",
        }));
    }
    if carrying > 0 {
        parts.push(t.t("progress.networksActive", &[("count", carrying.into())]));
    }
    Some(parts.join(" · "))
}

/// One named network on the rail.
#[derive(Clone, Debug, PartialEq)]
struct RailItem {
    id: u32,
    kind: i32,
    name: String,
    /// Its OWN speed while it carries bytes, else its state word.
    value: String,
    tone: Tone,
    /// What a screen reader reads: name, speed or state and why, and for an
    /// HTTP download the requests in flight on it.
    a11y: String,
}

/// What the rail shows (`VoltRail`).
#[derive(Clone, Debug, Default, PartialEq)]
struct RailView {
    title: String,
    /// `.is-boost`: two networks or more carry bytes now.
    boost: bool,
    items: Vec<RailItem>,
    /// "+N" (it opens More Details at its networks), and its spoken form.
    more: String,
    more_a11y: String,
    /// Each carrying network's share of what they carry together (lead first), while two or more carry.
    shares: Vec<(u32, f64)>,
    shares_a11y: String,
}

/// `VoltRail` over the participating networks; `pick` keeps the named two
/// between events (the hysteresis).
fn rail_view(nets: &[Net], boost: Option<VoltBoostState>, running: bool, pick: &mut RailPick, now: f64, t: &I18n) -> RailView {
    let carrying: Vec<Net> = nets.iter().filter(|n| n.speed > 0).cloned().collect();
    *pick = pick_rail(&carrying, pick, now);
    let sum: u64 = carrying.iter().map(|n| n.speed).sum();
    let combined = carrying.len() >= 2;
    // the named carrying networks in the Core's order, then those with something to say, then the idle
    let lead: Vec<&Net> = carrying.iter().filter(|n| pick.ids.contains(&n.id)).collect();
    let more: Vec<&Net> = carrying.iter().filter(|n| !pick.ids.contains(&n.id)).collect();
    let troubled = nets.iter().filter(|n| n.speed == 0 && link_problem(n, t).is_some());
    let idle = nets.iter().filter(|n| n.speed == 0 && link_problem(n, t).is_none());
    let named: Vec<&Net> = lead.iter().copied().chain(troubled).chain(idle).take(RAIL_NETWORKS).collect();
    let title = boost_line(boost, running, carrying.len(), t)
        .or_else(|| combined.then(|| format!("{} · {}", t.s("progress.voltBoost"), t.t("progress.networksActive", &[("count", carrying.len().into())]))))
        .unwrap_or_default();
    let items = named
        .iter()
        .map(|n| {
            let (word, tone, why) = net_state(n, t);
            let value = if tone == Tone::Active { t.ltr(&t.rate(n.speed)) } else { word };
            let mut said = vec![n.name.clone(), value.clone()];
            said.extend(why);
            if let Some(c) = n.connections {
                said.push(t.t("inspector.connections", &[("count", c.into())]));
            }
            RailItem { id: n.id, kind: kind_icon(&n.kind), name: n.name.clone(), value, tone, a11y: said.join(" · ") }
        })
        .collect();
    let (more_text, more_a11y) = if more.is_empty() {
        (String::new(), String::new())
    } else {
        let list = more.iter().map(|n| format!("{} {}", n.name, t.ltr(&t.rate(n.speed)))).collect::<Vec<_>>().join(", ");
        (t.ltr(&format!("+{}", t.num(more.len() as f64, 0))), format!("{} · {list}", t.t("progress.moreNetworks", &[("count", more.len().into())])))
    };
    let (shares, shares_a11y) = if combined && sum > 0 {
        let s: Vec<(u32, f64)> = lead.iter().chain(more.iter()).map(|n| (n.id, n.speed as f64 / sum as f64)).collect();
        let said = lead.iter().chain(more.iter()).zip(&s).map(|(n, (_, f))| format!("{} {}", n.name, t.ltr(&t.percent(*f)))).collect::<Vec<_>>().join(", ");
        (s, said)
    } else {
        (Vec::new(), String::new())
    };
    RailView { title, boost: combined, items, more: more_text, more_a11y, shares, shares_a11y }
}

/// `graphedNetworks`: every network up to four, past that the strongest three.
fn graphed(nets: &[Net]) -> Vec<Net> {
    if nets.len() <= MAX_NETWORKS_SHOWN {
        return nets.to_vec();
    }
    let mut v = nets.to_vec();
    v.sort_by(|a, b| b.speed.cmp(&a.speed));
    v.truncate(3);
    v
}

/// `GraphLegend`: "Total (x)" with the download's speed, then each graphed
/// network with ITS OWN speed. The total and one network share a line; with
/// more (`.is-many`) each item has its own line, so the legend keeps to its
/// column beside the centred percentage. `-1` marks the total's item, else the
/// network's line style (`n0`…`n3`).
fn legend(lines: &[Net], total_bps: u64, t: &I18n) -> Vec<Vec<(i32, String)>> {
    let item = |name: String, bps: u64| legend_item(name, bps, t);
    let mut all = vec![(-1, item(t.s("progress.legend.total"), total_bps))];
    all.extend(lines.iter().enumerate().map(|(k, n)| ((k % 4) as i32, item(n.name.clone(), n.speed))));
    if all.len() <= 2 {
        vec![all]
    } else {
        all.into_iter().map(|i| vec![i]).collect()
    }
}

/// A legend item: "Name (speed)" while it carries bytes, else the name alone
/// (round 94: a paused window read "Total (0.000 KB/s)").
fn legend_item(name: String, bps: u64, t: &I18n) -> String {
    if bps == 0 {
        return name;
    }
    t.t("progress.legend.item", &[("name", name.into()), ("speed", t.ltr(&t.rate(bps)).into())])
}

// ── RC2 issue 03: the torrent and seeding variant (ProgressWindow.tsx) ──

/// `isSeeding` (downloads.ts): finished, and seeding or waiting for a seeding
/// slot. Its Progress window stays open as the seeding window (`phaseOf`).
fn is_seeding(state: DownloadState, torrent: Option<&TorrentSummary>) -> bool {
    state == DownloadState::Completed && torrent.is_some_and(|t| t.phase == TorrentPhase::Seeding || t.seed_waiting)
}

/// `isRunning` as the window uses it: the status table's Active bucket.
fn is_running(d: &DownloadSummary) -> bool {
    model::status_of(d, None).def().bucket == Bucket::Active
}

/// Running and moving bytes: not finishing (RC2 issue 11). A Verifying
/// download has every byte (a file's final save to disk, its checks and its
/// publish; a media file's combining, converting and checking): nothing
/// transfers, so it has no speed, no networks carrying it and no time left,
/// never the last ones measured, frozen.
fn is_transferring(d: &DownloadSummary) -> bool {
    // nor stopping: a Pause under way moves nothing more it would show
    is_running(d) && d.state != DownloadState::Verifying && model::status_of(d, None) != model::Status::Pausing
}

/// The line under the bar: the time left while it transfers ("Calculating"
/// until the Core has one), else what it is doing (`label`): finishing has
/// no time left to calculate.
fn left_line(d: &DownloadSummary, transferring: bool, label: &str, t: &I18n) -> String {
    // round 94: a failed download says why (as Properties' Error row), not only "Failed", which the title says
    if d.state == DownloadState::Failed {
        if let Some(e) = &d.error {
            return t.s(crate::props::download_error_key(e));
        }
    }
    match (transferring, d.eta_seconds) {
        (true, Some(s)) => t.t("progress.timeLeftValue", &[("time", t.duration(s).into())]),
        (true, None) => t.s("progress.calculating"),
        _ => t.s(label),
    }
}

/// `torrentLive`: a torrent that runs (`running`, as the caller has it) or
/// seeds, the only one whose connected seeds are read.
fn torrent_live(d: &DownloadSummary, running: bool) -> bool {
    d.torrent.is_some() && (running || is_seeding(d.state, d.torrent.as_ref()))
}

/// The hero figure kinds (`FIGURE_ICON`), as ui/progress.slint draws them:
/// the icon and the label follow the kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fig {
    Download = 0,
    Upload = 1,
    Connections = 2,
    Ratio = 3,
}

/// The two hero figures: (kind, value) at the start and at the end.
#[derive(Clone, Debug, PartialEq)]
struct Figures {
    start: (Fig, String),
    end: (Fig, String),
}

/// The figures (ProgressWindow.tsx `startFigure`/`endFigure`): DOWNLOAD at the
/// start (a seeding torrent's UPLOAD instead); at the end what this transfer
/// has: a torrent's UPLOAD, an HTTP download's CONNECTIONS (Volt Boost's
/// requests in flight), a seeding torrent's SHARE RATIO. A value not known
/// now is a dash, never 0; the two directions are never added.
fn figures(d: &DownloadSummary, running: bool, connections: usize, t: &I18n) -> Figures {
    let dash = || "—".to_string();
    let rate = |bps: u64| t.ltr(&t.rate(bps));
    let down = if running && d.speed_bps > 0 { t.ltr(&t.speed(d.speed_bps)) } else { dash() };
    match d.torrent.as_ref() {
        Some(tor) if is_seeding(d.state, Some(tor)) => Figures { start: (Fig::Upload, rate(tor.upload_bps)), end: (Fig::Ratio, t.ltr(&t.num(crate::columns::share_ratio(d), 2))) },
        Some(tor) => Figures { start: (Fig::Download, down), end: (Fig::Upload, if running { rate(tor.upload_bps) } else { dash() }) },
        None => Figures {
            start: (Fig::Download, down),
            end: (Fig::Connections, if running && connections > 0 { t.ltr(&t.num(connections as f64, 0)) } else { dash() }),
        },
    }
}

/// The torrent context items' icons (`FIGURE_ICON`): uploaded, peers, seeds, seeding time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ctx {
    Uploaded = 0,
    Peers = 1,
    Seeds = 2,
    SeedingTime = 3,
}

/// A torrent's context line, in place of the source line (`contextLine`):
/// Uploaded (seeding only), Connected peers (`peers_connected`, while it runs
/// or seeds), Connected seeds (the Core's torrent health, read every 2 s;
/// `None` until the first answer), Seeded for (seeding, once it has).
/// Anything not known now is a dash, never 0. Empty for anything else.
fn torrent_context(d: &DownloadSummary, running: bool, seeds: Option<u32>, t: &I18n) -> Vec<(Ctx, String, String)> {
    let Some(tor) = d.torrent.as_ref() else { return Vec::new() };
    let seeding = is_seeding(d.state, Some(tor));
    let live = running || seeding;
    let count = |n: u32| t.ltr(&t.num(n as f64, 0));
    let mut out = Vec::with_capacity(4);
    if seeding {
        out.push((Ctx::Uploaded, t.s("torrent.uploaded"), t.ltr(&t.bytes(tor.uploaded_bytes))));
    }
    out.push((Ctx::Peers, t.s("progress.connectedPeers"), if live { count(tor.peers_connected) } else { "—".into() }));
    out.push((Ctx::Seeds, t.s("progress.connectedSeeds"), seeds.filter(|_| live).map(count).unwrap_or_else(|| "—".into())));
    if seeding && tor.seeded_secs > 0 {
        // words and numbers in the reader's direction, as the time left is: one
        // left-to-right isolate around it would put the seconds before the minutes in ar/fa
        out.push((Ctx::SeedingTime, t.s("torrent.seeded"), seeded_for(tor.seeded_secs, t)));
    }
    out
}

/// How long it has seeded, in the duration words; past the 99 hours the
/// time-left format stops at, still in hours and minutes.
fn seeded_for(secs: u64, t: &I18n) -> String {
    let d = t.duration(secs);
    if !d.is_empty() {
        return d;
    }
    t.t("duration.hm", &[("h", t.num((secs / 3600) as f64, 0).into()), ("m", t.num(((secs % 3600) / 60) as f64, 0).into())])
}

/// The legend while a torrent seeds (`GraphLegend upload`): its upload alone.
fn seeding_legend(upload_bps: u64, t: &I18n) -> Vec<Vec<(i32, String)>> {
    vec![vec![(-1, legend_item(t.s("progress.upload"), upload_bps, t))]]
}

/// The connected-seeds poll (`useConnectedSeeds`): one per open torrent
/// Progress window, every [`SEEDS_POLL`] while the torrent runs or seeds,
/// never while minimised, one read out at a time, stopped when the torrent
/// stops or the window closes. Its answer is `None` until the first, and
/// whenever the Core has none to give (shown as a dash, never 0).
#[derive(Debug, Default)]
struct SeedsPoll {
    on: bool,
    seeds: Option<u32>,
    /// A read is out (and for how many ticks).
    asking: Option<u8>,
    /// A new number at every start and stop, and at every read given up: an
    /// answer from an earlier run, or to a read given up, is dropped. Drawn
    /// from one counter for every window ([`next_seeds_run`]), so a reopened
    /// window never takes an answer meant for the one closed before it.
    run: u32,
}

/// Every seeds poll's run numbers, never reused in a session.
static SEEDS_RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn next_seeds_run() -> u32 {
    SEEDS_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_add(1)
}

impl SeedsPoll {
    /// Whether the poll should run for a torrent that is `live` now: `Some(true)`
    /// to start the timer, `Some(false)` to stop it, `None` for no change.
    fn want(&mut self, live: bool) -> Option<bool> {
        if live == self.on {
            return None;
        }
        self.on = live;
        self.run = next_seeds_run();
        self.asking = None;
        self.seeds = None;
        Some(live)
    }

    /// A tick (and the first read at start): the run to ask the Core for, or
    /// `None` when stopped, minimised, or while a read is out.
    fn ask(&mut self, minimized: bool) -> Option<u32> {
        if !self.on || minimized {
            return None;
        }
        if let Some(n) = self.asking {
            if n + 1 < SEEDS_GIVE_UP_TICKS {
                self.asking = Some(n + 1);
                return None;
            }
            // given up: its answer, should it still come, is not taken (one read out at a time)
            self.run = next_seeds_run();
        }
        self.asking = Some(0);
        Some(self.run)
    }

    /// The Core's answer to the read for `run`; `true` when what is shown changed.
    fn answer(&mut self, run: u32, seeds: Option<u32>) -> bool {
        if !self.on || run != self.run {
            return false;
        }
        self.asking = None;
        std::mem::replace(&mut self.seeds, seeds) != seeds
    }

    /// What the window shows: the last answer while it polls, else nothing.
    fn shown(&self) -> Option<u32> {
        self.seeds.filter(|_| self.on)
    }
}

// ── RC2 issues 06 and 10A: More Details, in the window (ProgressDetails.tsx) ──

/// At most this much more window for More Details (`DETAILS_MAX_PX`, logical
/// pixels); past it, the panel scrolls in place.
pub const DETAILS_MAX: f32 = 360.0;

thread_local! {
    /// More Details was left open: the next Progress window of this session opens with it.
    static DETAILS_OPEN: Cell<bool> = const { Cell::new(false) };
}

/// More Details' state (`useMoreDetailsGrowth`): open or not, and the height
/// the window had before it grew, which Less Details gives back.
#[derive(Debug, Default)]
struct Details {
    open: bool,
    before: Option<crate::windows::Height>,
}

/// What the window does with More Details when it leaves the maximised state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restore {
    /// Opened while maximised (it could not grow then): grow now.
    Grow,
    /// Closed while maximised: give back now the height it had before it grew.
    GiveBack(crate::windows::Height),
    Nothing,
}

impl Details {
    /// Asked to be `open` (the button toggles, "+N" opens): whether that changes anything.
    fn want(&mut self, open: bool) -> bool {
        std::mem::replace(&mut self.open, open) != open
    }

    /// The window grew for it, from `before`. `None` (maximised, or not
    /// measured) keeps a height still owed from an earlier opening.
    fn grew(&mut self, before: Option<crate::windows::Height>) {
        if self.open && before.is_some() {
            self.before = before;
        }
    }

    /// Closed: the height the window had before it grew, given back once.
    /// Not while maximised: it is kept for when the window is restored
    /// (batch 2 review: it used to be dropped, and the restored window stayed
    /// grown with the panel closed).
    fn give_back(&mut self, maximized: bool) -> Option<crate::windows::Height> {
        if self.open || maximized {
            None
        } else {
            self.before.take()
        }
    }

    /// The window was restored from maximised: open and never grown, it grows
    /// now (the panel would have no room); closed with a height still owed,
    /// it is given back now.
    fn restored(&mut self) -> Restore {
        match (self.open, self.before) {
            (true, None) => Restore::Grow,
            (false, Some(b)) => {
                self.before = None;
                Restore::GiveBack(b)
            }
            _ => Restore::Nothing,
        }
    }
}

/// `connectionLevel`: requests in flight against Volt Boost's target, as the
/// Core reports them; while the target is being lowered, "N closing".
pub(crate) fn connection_level(active: usize, target: usize, t: &I18n) -> String {
    let level = if target > 0 { target } else { active };
    let base = t.ltr(&format!("{} / {}", t.num(active as f64, 0), t.num(level as f64, 0)));
    if active > level {
        format!("{base} · {}", t.t("progress.connectionsClosing", &[("count", (active - level).into())]))
    } else {
        base
    }
}

/// Volt Boost's last level change: "4 → 6 · trying a level · 3 s ago".
fn last_change(c: &VoltBoostChange, t: &I18n) -> String {
    let reason = match c.reason.as_str() {
        "probe" => t.s("progress.reason.probe"),
        "no_gain" => t.s("progress.reason.noGain"),
        "loss" => t.s("progress.reason.loss"),
        "throttled" => t.s("progress.reason.throttled"),
        "errors" => t.s("progress.reason.errors"),
        "disk_pressure" => t.s("progress.reason.disk"),
        "little_remaining" => t.s("progress.reason.remaining"),
        "budget" => t.s("progress.reason.budget"),
        // a reason this build does not know: a word in the reader's language, never the engine's token
        _ => t.s("progress.reason.other"),
    };
    let s = (c.ago_ms as f64 / 1000.0).round() as u64;
    let ago = if s < 60 { t.t("progress.secondsAgo", &[("count", s.into())]) } else { t.t("progress.minutesAgo", &[("count", ((s as f64 / 60.0).round() as u64).into())]) };
    t.t("progress.lastChangeValue", &[("from", t.ltr(&t.num(c.from as f64, 0)).into()), ("to", t.ltr(&t.num(c.to as f64, 0)).into()), ("reason", reason.into()), ("ago", ago.into())])
}

/// The sockets under the requests (the transport's own count): "3", or
/// "3 · 1 idle" while some are kept warm.
fn sockets(tr: &VoltBoostTransport, t: &I18n) -> String {
    let open = t.ltr(&t.num(tr.open as f64, 0));
    if tr.warm > 0 {
        format!("{open} · {}", t.t("progress.socketsIdle", &[("count", tr.warm.into())]))
    } else {
        open
    }
}

/// The facts of More Details, in the reference's order (`MoreDetails`
/// transfer facts, then an HTTP download's `DetailsPanel`): what has arrived
/// and what is left; a torrent's upload, uploaded, connected peers and seeds;
/// an HTTP download's useful and wire speed, efficiency, redundant traffic,
/// requests in flight against Volt Boost's target (requests, not sockets:
/// over HTTP/2 several share one), byte ranges assigned, the sockets under
/// them, and the last level change. A value the Core has not given now is a
/// dash, never 0.
pub(crate) fn detail_rows(d: &DownloadSummary, running: bool, vb: Option<&VoltBoostTelemetry>, seeds: Option<u32>, t: &I18n) -> Vec<(String, String)> {
    let dash = || "—".to_string();
    let count = |n: f64| t.ltr(&t.num(n, 0));
    let mut rows = vec![
        (t.s("props.downloaded"), t.ltr(&t.bytes(d.downloaded_bytes))),
        (t.s("props.remaining"), d.total_bytes.map(|total| t.ltr(&t.bytes(total.saturating_sub(d.downloaded_bytes)))).unwrap_or_else(dash)),
    ];
    if let Some(tor) = d.torrent.as_ref() {
        let live = running || is_seeding(d.state, Some(tor));
        rows.push((t.s("progress.upload"), if live { t.ltr(&t.rate(tor.upload_bps)) } else { dash() }));
        rows.push((t.s("torrent.uploaded"), t.ltr(&t.bytes(tor.uploaded_bytes))));
        rows.push((t.s("progress.connectedPeers"), if live { count(tor.peers_connected as f64) } else { dash() }));
        rows.push((t.s("progress.connectedSeeds"), seeds.filter(|_| live).map(|n| count(n as f64)).unwrap_or_else(dash)));
        return rows;
    }
    // Volt Boost's figures are a running transfer's: none of a paused or finished one stays
    let b = vb.filter(|_| running);
    let share = |part: u64| b.filter(|b| b.wire.received_bytes > 0).map(|b| t.ltr(&t.percent(part as f64 / b.wire.received_bytes as f64)));
    rows.push((t.s("progress.usefulSpeed"), if running { t.ltr(&t.rate(d.speed_bps)) } else { dash() }));
    rows.push((t.s("progress.wireSpeed"), b.map(|b| t.ltr(&t.rate(b.wire_bps))).unwrap_or_else(dash)));
    rows.push((t.s("progress.efficiency"), b.and_then(|b| share(b.wire.useful_bytes)).unwrap_or_else(dash)));
    rows.push((t.s("progress.redundant"), b.and_then(|b| share(b.wire.redundant_bytes)).unwrap_or_else(dash)));
    rows.push((t.s("progress.requestsLevel"), b.map(|b| connection_level(b.active_connections, b.target_connections, t)).unwrap_or_else(dash)));
    rows.push((t.s("props.segments"), b.map(|b| count(b.active_segments as f64)).unwrap_or_else(dash)));
    rows.push((t.s("progress.socketsOpen"), b.and_then(|b| b.transport.as_ref()).map(|tr| sockets(tr, t)).unwrap_or_else(dash)));
    rows.push((t.s("progress.lastChange"), b.and_then(|b| b.last_change.as_ref()).map(|c| last_change(c, t)).unwrap_or_else(dash)));
    rows
}

/// More Details' facts as the window lists them (`MoreDetails`, then the
/// `DetailsPanel`): [`detail_rows`], the download's speed limit (read only;
/// it is changed in General, so there are not two editors) after the transfer
/// facts, and for an HTTP download whether it can resume (known once the
/// server has been asked: `final_url`) and how often it was retried.
/// `core` is the Core's last reading of the download's details.
pub(crate) fn panel_rows(d: &DownloadSummary, running: bool, vb: Option<&VoltBoostTelemetry>, seeds: Option<u32>, core: Option<&DownloadDetails>, t: &I18n) -> Vec<(String, String)> {
    let mut rows = detail_rows(d, running, vb, seeds, t);
    let limit = (t.s("props.speedLimit"), d.limit_bps.map(|b| t.ltr(&t.limit_speed(b))).unwrap_or_else(|| t.s("speed.unlimited")));
    if d.torrent.is_some() {
        rows.push(limit);
        return rows;
    }
    rows.insert(2.min(rows.len()), limit);
    let resume = if d.restarts_on_resume {
        t.s("progress.resumeRestarts")
    } else {
        match core.filter(|x| x.final_url.is_some()) {
            Some(x) if x.range_capable => t.s("progress.resumeYes"),
            Some(_) => t.s("progress.resumeNo"),
            None => "—".into(),
        }
    };
    rows.push((t.s("progress.resume"), resume));
    rows.push((t.s("progress.retries"), t.ltr(&t.num(d.retry.as_ref().map_or(0, |r| r.attempt.saturating_sub(1)) as f64, 0))));
    rows
}

/// More Details' Files (`MoreDetails` files, read only: they are edited in
/// Properties > Files): a torrent's files from the Core's details, else the
/// download's one file; each with its size and how much of it is in. The
/// count is said only for more than one. A torrent whose files are not known
/// yet lists none (`torrent.noFilesYet`).
pub(crate) fn file_rows(d: &DownloadSummary, core: Option<&DownloadDetails>, t: &I18n) -> (Vec<(String, String)>, String) {
    let part = |len: Option<u64>, done: u64| match len.filter(|l| *l > 0) {
        Some(l) => t.ltr(&format!("{} · {}", t.bytes(l), t.percent((done as f64 / l as f64).min(1.0)))),
        None => "—".to_string(),
    };
    let rows: Vec<(String, String)> = if d.torrent.is_some() {
        let own = core.and_then(|x| x.torrent.as_ref()).map(|x| x.files.as_slice()).unwrap_or_default();
        let files = if own.is_empty() { core.and_then(|x| x.debrid.as_ref()).map(|b| b.files.as_slice()).unwrap_or_default() } else { own };
        files.iter().map(|f| (f.path.clone(), part(Some(f.length), f.downloaded_bytes))).collect()
    } else {
        vec![(d.file_name.clone(), part(d.total_bytes, d.downloaded_bytes))]
    };
    let count = if rows.len() > 1 { t.ltr(&format!("({})", t.num(rows.len() as f64, 0))) } else { String::new() };
    (rows, count)
}

/// A network's kind in words (`netx.kind.*`); a dash when the event did not say.
pub(crate) fn kind_word(kind: &str, t: &I18n) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "" => "—".into(),
        k @ ("ethernet" | "wifi" | "mobile" | "vpn" | "virtual" | "tunnel" | "loopback" | "other") => t.s(&format!("netx.kind.{k}")),
        _ => t.s("netx.kind.other"),
    }
}

/// One row of More Details' networks table, as [`network_rows`] makes it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NetLine {
    pub(crate) name: String,
    pub(crate) ip: String,
    pub(crate) kind: String,
    pub(crate) state: String,
    pub(crate) tone: Tone,
    pub(crate) speed: String,
    pub(crate) share: String,
    pub(crate) requests: String,
}

/// `NetworkTable`: every network taking part, in the Core's order: its whole
/// name and local address, its kind, what it is doing (its state word while
/// it carries bytes, else why not), its OWN speed, its share of what they
/// carry together (only while it carries and they carry something), and for
/// an HTTP download the requests in flight on it (a torrent's networks have
/// no such count: a dash).
pub(crate) fn network_rows(nets: &[Net], t: &I18n) -> Vec<NetLine> {
    let total: u64 = nets.iter().map(|n| n.speed).sum();
    nets.iter()
        .map(|n| {
            let (word, tone, why) = net_state(n, t);
            NetLine {
                name: n.name.clone(),
                ip: n.ip.as_deref().map(|ip| t.ltr(ip)).unwrap_or_default(),
                kind: kind_word(&n.kind, t),
                state: if tone == Tone::Active { word } else { why.unwrap_or(word) },
                tone,
                speed: t.ltr(&t.rate(n.speed)),
                share: if total > 0 && n.speed > 0 { t.ltr(&t.percent(n.speed as f64 / total as f64)) } else { "—".into() },
                requests: n.connections.map(|c| t.ltr(&t.num(c as f64, 0))).unwrap_or_else(|| "—".into()),
            }
        })
        .collect()
}

// ── RC2 issues 04 and 11: the Core's record, not what a window saw ──

/// Unix milliseconds now, on the clock the Core stamps its points with.
pub(crate) fn unix_now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// `fromHistory`: the Core's throughput points (one a second over the last
/// two minutes the transfer ran; `DownloadDetails::throughput`) as this
/// window's samples, on its own clock (`now_at` is `now()` at `now_unix_ms`),
/// oldest first, up to half a second before its own first sample. Each
/// network keeps its own speed by interface id. A point has no upload (the
/// Core keeps none, contract E-2): a seeding line never draws one. Nothing
/// is made up between points: a gap stays a gap. The points are the Core's
/// own figure, its useful bytes over three seconds, not this window's
/// smoothed one: a stall in that history keeps the Core's steps (in and out
/// three seconds apart), while the points taken since the window opened do
/// not (batch 2 review, accepted: the Core keeps no bytes per second to
/// smooth them again from).
fn history_samples(points: &[ThroughputPoint], now_unix_ms: u64, now_at: f64, first_own: Option<f64>) -> Vec<Sample> {
    let mut v: Vec<Sample> = points
        .iter()
        .map(|p| Sample {
            at: now_at - now_unix_ms.saturating_sub(p.at_unix_ms) as f64 / 1000.0,
            speed: p.speed_bps as f64,
            up: None,
            nets: p.links.iter().map(|l| (l.interface_id, l.speed_bps as f64)).collect(),
        })
        .filter(|s| first_own.is_none_or(|f| s.at < f - 0.5))
        .collect();
    v.sort_by(|a, b| a.at.total_cmp(&b.at));
    v
}

/// A span of time as the windows write it: "0:24", "1:02:03"; past the 99
/// hours the clock stops at, in hours and minutes.
pub(crate) fn span(secs: u64, t: &I18n) -> String {
    let c = I18n::clock(secs);
    if !c.is_empty() {
        return c;
    }
    t.t("duration.hm", &[("h", t.num((secs / 3600) as f64, 0).into()), ("m", t.num(((secs % 3600) / 60) as f64, 0).into())])
}

/// [`span`] as it sits in a line that may be right to left: the clock form
/// left to right as a whole; past the 99 hours, the sentence in the reader's
/// direction with only its numbers left to right (batch 2 review: one
/// isolate around the sentence put the minutes before the hours in ar/fa).
pub(crate) fn span_ltr(secs: u64, t: &I18n) -> String {
    let c = I18n::clock(secs);
    if !c.is_empty() {
        return t.ltr(&c);
    }
    t.t("duration.hm", &[("h", t.ltr(&t.num((secs / 3600) as f64, 0)).into()), ("m", t.ltr(&t.num(((secs % 3600) / 60) as f64, 0)).into())])
}

/// Milliseconds the Core timed as whole seconds, the one rule for "Completed
/// in" and Properties' "Time transferring": rounded, and a time that ran at
/// all is at least a second (batch 2 review: 300 ms read 0:01 in one window
/// and 0:00 in the other).
pub(crate) fn whole_secs(ms: u64) -> u64 {
    if ms == 0 { 0 } else { ((ms + 500) / 1000).max(1) }
}

/// A finishing shorter than this is not mentioned beside the transfer time:
/// a second at least, so a fast disk's fraction of one adds no words.
pub(crate) const FINISHING_SHOWN_MS: u64 = 1000;

/// The finishing time worth naming beside the transfer's (RC2 issue 11): the
/// Core's `finishing_millis` when it measured one of a second or more.
pub(crate) fn finishing_shown(ms: Option<u64>) -> Option<u64> {
    ms.filter(|f| *f >= FINISHING_SHOWN_MS)
}

/// The completion window's "Completed in 0:24" (ProgressWindow.tsx `took`):
/// the Core's own time transferring, every run of this download
/// (`transfer_millis`), whole seconds and at least one. Never the time a
/// window was open, and never the finishing work after the last byte (the
/// final save to disk, the checks, the publish; a media file's combining and
/// converting): "Completed in 0:24, plus 0:11 finishing" when the Core timed
/// a second or more of it (RC2 issue 11; the reference shows no finishing
/// time). Nothing when the Core has no timing (a record from before it kept
/// one, or a run the app did not survive).
fn completed_in(details: Option<&DownloadDetails>, t: &I18n) -> Option<String> {
    let x = details?;
    let secs = whole_secs(x.transfer_millis?).max(1);
    let time = span_ltr(secs, t);
    Some(match finishing_shown(x.finishing_millis) {
        Some(f) => t.t("props.log.completedInFinishing", &[("time", time.into()), ("finishing", span_ltr(whole_secs(f), t).into())]),
        None => t.t("props.log.completedIn", &[("time", time.into())]),
    })
}

/// What the completion window's scan line says (`ScanLine`, `unscanned`).
#[derive(Clone, Debug, PartialEq)]
struct ScanLine {
    /// The verdict; empty: no line (the scan has not been queued yet).
    text: String,
    /// Why, or the threat's name (the scanner's own, left to right).
    sub: String,
    /// 0 neutral or busy, 1 warn, 2 threat, 3 clean (ui/progress.slint `scan-tone`).
    tone: i32,
    /// Open File is offered: never for a threat or while it is being scanned.
    can_open: bool,
}

/// The scan line from the download's own scan record: what the scanner said,
/// or that it is scanning, failed (and why), was stopped or had no scanner.
/// No record with scanning off (`scanning_on == Some(false)`): "Not scanned".
/// No record otherwise: no line, as the reference (the scan may be about to
/// start); a later event fills it in.
fn scan_line(d: &DownloadSummary, scanning_on: Option<bool>, t: &I18n) -> ScanLine {
    use crate::props::Tone as St;
    match crate::props::scan_view(d) {
        Some(v) => {
            let mut sub = Vec::new();
            if v.tone == St::Error {
                sub.extend(d.scan.as_ref().and_then(|s| s.threat.as_deref()).filter(|x| !x.is_empty()).map(|x| t.ltr(x)));
            }
            sub.extend(v.reason.map(|r| t.s(r)));
            let tone = match v.tone {
                St::Ok => 3,
                St::Warn => 1,
                St::Error => 2,
                St::Active | St::Neutral => 0,
            };
            ScanLine { text: t.s(v.label), sub: sub.join(" · "), tone, can_open: v.can_open }
        }
        None if d.scan.is_none() && scanning_on == Some(false) => ScanLine { text: t.s("scan.notScanned"), sub: String::new(), tone: 0, can_open: true },
        None => ScanLine { text: String::new(), sub: String::new(), tone: 0, can_open: true },
    }
}

/// A finished torrent's window waiting for the Core's seeding decision: where
/// its completion window would go.
struct Finishing {
    path: String,
}

struct Pw {
    id: u64,
    win: ProgressWindow,
    samples: RefCell<VecDeque<Sample>>,
    /// Points added to `samples` so far: the graph is drawn again only when it changes.
    points: Cell<u64>,
    axis: RefCell<Axis>,
    /// Each network's shown speed while an HTTP download runs (`crate::speed`).
    net_speeds: RefCell<HashMap<u32, crate::speed::Smoother>>,
    /// What the graph and the wings were last drawn for (RC2 issue 11).
    graph_key: RefCell<Option<GraphKey>>,
    wings_key: RefCell<Option<WingBoxes>>,
    /// Every network the last progress event named (participating or not).
    nets: RefCell<Vec<Net>>,
    /// Volt Boost's state in the last event; `None` without Volt Boost (a torrent).
    boost: RefCell<Option<VoltBoostState>>,
    connections: RefCell<usize>,
    rail: RefCell<RailPick>,
    /// A torrent's connected seeds, and the 2 s timer that reads them.
    seeds: RefCell<SeedsPoll>,
    seeds_timer: slint::Timer,
    /// It showed a seeding torrent at the last update.
    seeding: Cell<bool>,
    /// Finished, waiting to know whether it seeds (see [`SEED_DECISION`]).
    finishing: RefCell<Option<Finishing>>,
    /// Volt Boost's telemetry in the last event, while it runs and More
    /// Details is open (its figures); not kept, nor cloned, while it is closed.
    vb: RefCell<Option<VoltBoostTelemetry>>,
    /// More Details, open or not, and the height to give back.
    details: RefCell<Details>,
    /// The Core's last reading of the download's details (More Details'
    /// files and resume), and the 3 s timer that reads it again while the
    /// panel is open, the transfer moves and the window is not minimised.
    core_details: RefCell<Option<DownloadDetails>>,
    /// Kept in front of other programs, until the person minimises it.
    on_top: Cell<bool>,
    details_timer: slint::Timer,
}

struct Cw {
    win: CompletionWindow,
    timer: slint::Timer,
    /// In front of the other programs, until the person minimises it.
    on_top: Cell<bool>,
    /// How often it came in front by itself (`hold`).
    held: Rc<Cell<u32>>,
}

/// Completion windows up at once, not counting minimised ones.
const DONE_AT_ONCE: usize = 4;

thread_local! {
    static PROGRESS: RefCell<HashMap<u64, Rc<Pw>>> = RefCell::new(HashMap::new());
    static DONE: RefCell<HashMap<u64, Rc<Cw>>> = RefCell::new(HashMap::new());
}

/// The windows' one clock (the list's speeds use it too).
fn now() -> f64 {
    crate::speed::now()
}

/// `key` differs from what `slot` was last drawn for: it is kept, and the
/// caller draws (RC2 issue 11: nothing is drawn again for the same inputs).
fn due<K: PartialEq>(slot: &RefCell<Option<K>>, key: K) -> bool {
    let mut s = slot.borrow_mut();
    if s.as_ref() == Some(&key) {
        return false;
    }
    *s = Some(key);
    true
}

/// The measured boxes the wings are laid out on, and the direction: the
/// wings' only inputs, so they are made again only when one changes.
#[derive(Clone, Debug, Default, PartialEq)]
struct WingBoxes {
    hero: (f32, f32),
    /// The rail's left, right and bottom, while it is shown.
    rail: Option<(f32, f32, f32)>,
    /// The start figure's left, right, top, bottom; the end figure's left, right, bottom.
    sf: (f32, f32, f32, f32),
    ef: (f32, f32, f32),
    /// The V's left, top, width and height in the hero (round 94: the size
    /// class sets them; the wings no longer assume 86 × 71 hanging 4 px low).
    mark: (f32, f32, f32, f32),
    rtl: bool,
}

fn wing_boxes(w: &ProgressWindow) -> WingBoxes {
    WingBoxes {
        hero: (w.get_hero_w(), w.get_hero_h()),
        rail: w.get_rail_shown().then(|| (w.get_rail_left(), w.get_rail_right(), w.get_rail_bottom())),
        sf: (w.get_sf_left(), w.get_sf_right(), w.get_sf_top(), w.get_sf_bottom()),
        ef: (w.get_ef_left(), w.get_ef_right(), w.get_ef_bottom()),
        mark: (w.get_mark_x(), w.get_mark_y(), w.get_mark_w(), w.get_mark_h()),
        rtl: app::lang().rtl(),
    }
}

/// The wings, set only when their boxes or the direction changed: static
/// art, never made again on a progress event that moved nothing.
fn wings(pw: &Pw) {
    let b = wing_boxes(&pw.win);
    if due(&pw.wings_key, b.clone()) {
        pw.win.set_wing_paths(ModelRc::new(VecModel::from(wing_paths(&b))));
    }
}

/// `wingStreams` (ProgressTelemetry.tsx): nine curves on each side, from
/// the figure towards the Volt V, laid out on the window's measured boxes.
fn wing_paths(b: &WingBoxes) -> Vec<WingPath> {
    // WING_STYLE (yellow, opacity, width, back) and WOBBLE
    const S: [(bool, f32, f32, f64); 9] = [
        (false, 0.32, 0.75, 30.0),
        (true, 0.95, 1.3, 6.0),
        (false, 0.7, 1.05, 18.0),
        (true, 0.6, 0.95, 0.0),
        (false, 0.88, 1.2, 10.0),
        (true, 0.78, 1.1, 24.0),
        (false, 0.5, 0.9, 4.0),
        (true, 0.42, 0.85, 14.0),
        (false, 0.28, 0.7, 34.0),
    ];
    const WOBBLE: [f64; 9] = [-6.0, 4.0, -2.0, 6.0, -4.0, 3.0, -1.0, 5.0, 0.0];
    let hw = b.hero.0 as f64;
    let hh = b.hero.1 as f64;
    if hw < 100.0 || hh < 40.0 {
        return Vec::new();
    }
    let (mw, mh) = (b.mark.2 as f64, b.mark.3 as f64);
    if mw < 10.0 || mh < 10.0 {
        return Vec::new();
    }
    let mark = (b.mark.0 as f64, b.mark.1 as f64); // left, top
    let rail = b.rail.map(|r| (r.0 as f64, r.1 as f64, r.2 as f64));
    let under = rail.map(|r| r.2 + 4.0).unwrap_or(f64::NEG_INFINITY);
    let bez = |p0: (f64, f64), c1: (f64, f64), c2: (f64, f64), p1: (f64, f64), t: f64| {
        let u = 1.0 - t;
        let (a, b, c, e) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
        (a * p0.0 + b * c1.0 + c * c2.0 + e * p1.0, a * p0.1 + b * c1.1 + c * c2.1 + e * p1.1)
    };
    let mut out = Vec::with_capacity(18);
    // (left of the mark, the figure's inner edge, top, bottom): the start
    // figure is left of the mark in LTR and right of it under dir=rtl
    // (`leftOfMark = (side === 'start') === ltr`)
    let rtl = b.rtl;
    let sides = [
        (!rtl, (if rtl { b.sf.0 } else { b.sf.1 }) as f64, b.sf.2 as f64, b.sf.3 as f64),
        (rtl, (if rtl { b.ef.1 } else { b.ef.0 }) as f64, b.sf.2 as f64, b.ef.2 as f64),
    ];
    for (left, edge, ftop, fbot) in sides {
        let start_x = if left { edge + 10.0 } else { edge - 10.0 };
        let overlaps = rail.is_some_and(|r| if left { r.0 < start_x + 40.0 } else { r.1 > start_x - 40.0 });
        let top = (ftop + 2.0).max(if overlaps { under } else { f64::NEG_INFINITY });
        let bottom = (top + 36.0).max(fbot + 8.0).max(mark.1 + mh * 0.8);
        for (j, (st, wob)) in S.iter().zip(WOBBLE).enumerate() {
            let f = j as f64 / 8.0;
            let x0 = if left { start_x + st.3 } else { start_x - st.3 };
            let y0 = top + f * (bottom - top);
            let u = 0.06 + f * 0.36;
            let x1 = if left { mark.0 + u * 0.5 * mw - 1.0 } else { mark.0 + mw - u * 0.5 * mw + 1.0 };
            let y1 = mark.1 + u * mh;
            let dx = x1 - x0;
            let c1 = (x0 + dx * 0.5, under.max(y0 + wob));
            let c2 = (x1 - dx * 0.22, y1 - (y1 - y0) * 0.04);
            // the curve between t0 and t1, as its own cubic (de Casteljau)
            let piece = |t0: f64, t1: f64| {
                let p = [(x0, y0), c1, c2, (x1, y1)];
                let split = |p: [(f64, f64); 4], t: f64| {
                    let l = |a: (f64, f64), b: (f64, f64)| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
                    let (ab, bc, cd) = (l(p[0], p[1]), l(p[1], p[2]), l(p[2], p[3]));
                    let (abc, bcd) = (l(ab, bc), l(bc, cd));
                    let m = l(abc, bcd);
                    ([p[0], ab, abc, m], [m, bcd, cd, p[3]])
                };
                let (_, right) = split(p, t0);
                let (seg, _) = split(right, (t1 - t0) / (1.0 - t0));
                format!("M{:.1},{:.1} C{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}", seg[0].0, seg[0].1, seg[1].0, seg[1].1, seg[2].0, seg[2].1, seg[3].0, seg[3].1)
            };
            let mut dots = String::new();
            for (i, t) in [0.18 + 0.08 * (j % 3) as f64, 0.46 + 0.06 * (j % 2) as f64, 0.74 - 0.04 * (j % 3) as f64].into_iter().enumerate() {
                let (cx, cy) = bez((x0, y0), c1, c2, (x1, y1), t);
                let r = if i == 1 { 1.6 } else { 1.15 };
                dots += &format!("M{:.1},{cy:.1} a{r},{r} 0 1,0 {:.1},0 a{r},{r} 0 1,0 -{:.1},0 ", cx - r, 2.0 * r, 2.0 * r);
            }
            out.push(WingPath { d0: piece(0.0, 0.1).into(), d1: piece(0.1, 0.2).into(), d2: piece(0.2, 0.34).into(), d3: piece(0.34, 1.0).into(), dots: dots.into(), yellow: st.0, left, o: st.1, w: st.2 });
        }
    }
    out
}

/// How long a first click on Cancel waits for the second.
const CANCEL_ARMED_FOR: Duration = Duration::from_millis(4000);

/// Open (or bring forward) download `id`'s window, asked for in the list.
pub fn open(id: u64) {
    crate::present::opened(id);
    open_with(id, None, false);
}

/// The window of a download just added, in the place `centre` (physical
/// pixels) of the window that added it.
pub fn open_added(id: u64, centre: Option<(i32, i32)>) {
    crate::present::opened(id);
    open_with(id, centre, false);
    stay_on_top(id);
}

/// A started download's window (`crate::present` decides): on the monitor the
/// person is using, above what they do there, without taking the keyboard
/// from it, and without the main window. A step aside of those that are up.
pub fn open_by_itself(id: u64) {
    open_with(id, crate::windows::user_monitor_centre().map(|c| free_place(id, c)), true);
    stay_on_top(id);
}

/// The first place from `c` on, a step at a time, that no window that is up
/// has (their centres): counting them is not enough, as they close, move and
/// take each other's places.
fn free_place(id: u64, c: (i32, i32)) -> (i32, i32) {
    thread_local!(static GIVEN: RefCell<HashMap<u64, (i32, i32)>> = RefCell::new(HashMap::new()));
    let mut up: Vec<(u64, Option<(i32, i32)>)> = PROGRESS.with(|m| m.borrow().iter().filter(|(_, p)| !p.win.window().is_minimized()).map(|(k, p)| (*k, crate::windows::centre_of(p.win.window()))).collect());
    up.extend(DONE.with(|m| m.borrow().iter().filter(|(_, d)| !d.win.window().is_minimized()).map(|(k, d)| (*k, crate::windows::centre_of(d.win.window()))).collect::<Vec<_>>()));
    GIVEN.with(|g| {
        let mut g = g.borrow_mut();
        g.retain(|k, _| up.iter().any(|(u, _)| u == k));
        // one just opened may have no size yet: where it was put
        let taken: Vec<_> = up.iter().filter(|(k, _)| *k != id).filter_map(|(k, at)| at.or_else(|| g.get(k).copied())).collect();
        let at = first_free(c, &taken);
        g.insert(id, at);
        at
    })
}

fn first_free(c: (i32, i32), taken: &[(i32, i32)]) -> (i32, i32) {
    (0..32).map(|i| (c.0 + 32 * (i % 8) + 64 * (i / 8), c.1 + 32 * (i % 8))).find(|p| taken.iter().all(|t| (t.0 - p.0).abs().max((t.1 - p.1).abs()) >= 16)).unwrap_or(c)
}

fn stay_on_top(id: u64) {
    if let Some(p) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) {
        p.on_top.set(true);
        crate::windows::keep_on_top(p.win.window());
        crate::windows::front_changed();
    }
}

/// How many are up: open and not minimised.
pub fn up() -> usize {
    PROGRESS.with(|m| m.borrow().values().filter(|p| !p.win.window().is_minimized()).count())
}

pub fn each_on_top(mut f: impl FnMut(&slint::Window)) {
    let all: Vec<_> = PROGRESS.with(|m| m.borrow().values().filter(|p| p.on_top.get()).cloned().collect());
    all.iter().for_each(|p| f(p.win.window()));
    let done: Vec<_> = DONE.with(|m| m.borrow().values().filter(|c| c.on_top.get()).cloned().collect());
    done.iter().for_each(|c| f(c.win.window()));
}

thread_local! {
    /// Finished downloads whose completion window is about to open.
    static COMING: RefCell<std::collections::HashSet<u64>> = RefCell::default();
}

/// Whether finished download `id` gets a completion window, however it was
/// started and whether or not its Progress window is open: the person's
/// setting, and no more than [`DONE_AT_ONCE`] up. One that gets none is told
/// of in a notice. Its place is kept until the window opens.
pub fn claim_completion(id: u64) -> bool {
    if COMING.with(|c| c.borrow().contains(&id)) {
        return true;
    }
    let up = DONE.with(|m| m.borrow().iter().filter(|(k, c)| **k != id && !c.win.window().is_minimized()).count());
    let ok = completion_allowed(app::pref_bool("showCompletionWindow", true), up + COMING.with(|c| c.borrow().len()));
    if ok {
        COMING.with(|c| c.borrow_mut().insert(id));
    }
    ok
}

fn completion_allowed(wanted: bool, up: usize) -> bool {
    wanted && up < DONE_AT_ONCE
}

fn unclaim(id: u64) -> bool {
    COMING.with(|c| c.borrow_mut().remove(&id))
}

/// `showCompletionWindow` was changed, in Options or in a completion window:
/// the boxes of those open say what is stored.
pub fn completion_pref_changed() {
    let off = !app::pref_bool("showCompletionWindow", true);
    let open: Vec<_> = DONE.with(|m| m.borrow().values().cloned().collect());
    open.iter().for_each(|c| c.win.set_no_more(off));
}

/// Whether `h` is a Progress or a completion window.
#[cfg(windows)]
pub fn is_ours(h: windows_sys::Win32::Foundation::HWND) -> bool {
    let is = |w: &slint::Window| crate::frame::hwnd_of(w) == Some(h);
    PROGRESS.with(|m| m.borrow().values().any(|p| is(p.win.window()))) || DONE.with(|m| m.borrow().values().any(|c| is(c.win.window())))
}

fn open_with(id: u64, centre: Option<(i32, i32)>, quiet: bool) {
    if let Some(p) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) {
        let _ = p.win.show();
        if !quiet {
            crate::windows::bring_forward(p.win.window());
        }
        return;
    }
    let win = (if quiet { app::quietly(ProgressWindow::new) } else { ProgressWindow::new() }).expect("a Progress window");
    crate::globals!(win);
    let pw = Rc::new(Pw {
        id,
        win,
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
        on_top: Cell::new(false),
    });
    wire(&pw);
    if let Some(c) = centre {
        crate::windows::center_at(pw.win.window(), c, (724.0, 384.0));
    } else if let Some(m) = crate::windows::main() {
        crate::windows::center_on(pw.win.window(), m.win.window(), (724.0, 384.0));
    }
    let _ = pw.win.show();
    let w = pw.win.as_weak();
    let was_max = Cell::new(false);
    crate::frame::attach(&pw.win, FrameSpec { caption: 30.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = w.upgrade() {
            w.set_inactive(!s.active);
            w.set_is_max(s.maximized);
            w.set_max_hot(s.max_hot);
            w.set_max_down(s.max_down);
        }
        // minimised, by its button, the taskbar or the keyboard: the person's word, kept when it is restored
        if s.minimized {
            if let Some(p) = PROGRESS.with(|m| m.borrow().get(&id).cloned()).filter(|p| p.on_top.replace(false)) {
                crate::windows::leave_top(p.win.window());
            }
        }
        // restored from maximised: More Details takes the room it could not (once Windows has laid it out)
        if left_max(&was_max, s.maximized, s.minimized) {
            slint::Timer::single_shot(Duration::from_millis(60), move || left_maximised(id));
        }
    });
    PROGRESS.with(|m| m.borrow_mut().insert(id, pw.clone()));
    if let Some(d) = crate::windows::main().and_then(|m| m.download(id)) {
        update(&pw, &d);
    }
    // the Core's recent history first (`useSamples`): a window opened on a transfer that
    // ran, paused or finished before it shows that, not an empty graph (RC2 issue 04)
    let core = app::core();
    app::spawn(async move { core.get_download(DownloadId(id)).await }, move |x| {
        let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) else { return };
        let Some(x) = x else { return };
        let seeded = seed_history(&mut pw.samples.borrow_mut(), &x.throughput, unix_now_ms(), now());
        *pw.core_details.borrow_mut() = Some(x);
        if seeded {
            pw.points.set(pw.points.get() + 1);
        }
        if let Some(d) = crate::windows::main().and_then(|m| m.download(id)) {
            update(&pw, &d);
        }
    });
    // once laid out: the wings need the figures' measured boxes; More Details as this session left it
    slint::Timer::single_shot(std::time::Duration::from_millis(60), move || {
        let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) else { return };
        wings(&pw);
        if DETAILS_OPEN.with(Cell::get) {
            set_details(&pw, true);
        }
    });
}

fn wire(pw: &Rc<Pw>) {
    let id = pw.id;
    pw.win.on_close_request(move || close(id));
    pw.win.window().on_close_requested(move || {
        close(id);
        slint::CloseRequestResponse::HideWindow
    });
    let w = pw.win.as_weak();
    pw.win.on_minimize(move || {
        if let Some(w) = w.upgrade() {
            w.window().set_minimized(true);
        }
    });
    let w = pw.win.as_weak();
    pw.win.on_toggle_maximize(move || {
        if let Some(w) = w.upgrade() {
            let m = w.window().is_maximized();
            w.window().set_maximized(!m);
        }
    });
    pw.win.on_pause_resume(move || {
        let Some(d) = crate::windows::main().and_then(|m| m.download(id)) else { return };
        let st = model::status_of(&d, None);
        if st.can_resume() {
            // round 97: a queued download is started (the Core's resume refuses it)
            crate::pausing::resume(id, d.state);
        } else if st.can_pause() {
            // Pausing at once, the button with it: on a slow disk the pause takes seconds
            crate::pausing::pause(id);
        }
    });
    // round 94: no Stop. It paused and closed the window, which Pause and the
    // window's own Close already do; beside Cancel it read as a second way to
    // give the download up.
    // Cancel (round 93): the download is cancelled and what it downloaded is
    // discarded, as the list's Cancel Download does. The first click only
    // arms it (the button asks "Click again to cancel" for a few seconds), so
    // one stray click never throws a transfer away, and no dialog is needed:
    // the main window stays where it is.
    let w = pw.win.as_weak();
    pw.win.on_cancel_download(move || {
        let Some(w) = w.upgrade() else { return };
        if !w.get_cancel_armed() {
            w.set_cancel_armed(true);
            let again = w.as_weak();
            slint::Timer::single_shot(CANCEL_ARMED_FOR, move || {
                if let Some(w) = again.upgrade() {
                    w.set_cancel_armed(false);
                }
            });
            return;
        }
        w.set_cancel_armed(false);
        let core = app::core();
        app::run("cancel", async move { core.cancel(DownloadId(id)).await });
        close(id);
    });
    pw.win.on_open_folder(move || {
        if let Some(d) = crate::windows::main().and_then(|m| m.download(id)) {
            crate::shellops::show_in_folder(&d.destination);
        }
    });
    // seeding: Stop Seeding takes it out of the seeding line (the data stays),
    // Open goes through the Core's scan gate as every other Open
    pw.win.on_stop_seeding(move || {
        let core = app::core();
        app::run("stop seeding", async move { core.stop_seeding(DownloadId(id)).await });
    });
    pw.win.on_open_file(move || crate::shellops::open_download(id));
    // A-03: a live recording ends here and what it recorded is kept as the file; this window becomes the
    // completion window once the Core has finished it
    pw.win.on_stop_keep(move || {
        let core = app::core();
        app::run("stop and keep", async move { core.stop_capture(DownloadId(id)).await });
    });
    // More Details opens and closes in this window (RC2 issue 06); Advanced Settings is Properties
    pw.win.on_more_details(move || {
        if let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) {
            let open = !pw.details.borrow().open;
            set_details(&pw, open);
        }
    });
    pw.win.on_show_networks(move || {
        if let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) {
            set_details(&pw, true);
            // once the window has grown and laid the panel out
            let w = pw.win.as_weak();
            slint::Timer::single_shot(Duration::from_millis(120), move || {
                if let Some(w) = w.upgrade() {
                    w.invoke_reveal_networks();
                }
            });
        }
    });
    pw.win.on_advanced(move || crate::windows::open_tool("properties", Some(id)));
    // the login box (RC2 issue 07), as Properties': the password leaves the box as it goes to the Core
    let w = pw.win.as_weak();
    pw.win.on_login_submit(move || {
        let Some(win) = w.upgrade() else { return };
        // a user name of spaces only is refused before the password leaves its box
        if !crate::login::user_ok(win.get_login_user().as_str()) {
            win.set_login_user("".into());
            return;
        }
        let password = win.get_login_pass().to_string();
        win.set_login_pass("".into());
        let Some(d) = crate::windows::main().and_then(|m| m.download(id)) else { return };
        let ww = win.as_weak();
        crate::login::submit(&d, win.get_login_user().as_str(), password, win.get_login_for_site(), move || {
            if let Some(w) = ww.upgrade() {
                w.set_login_user("".into());
            }
        });
    });
    let w = pw.win.as_weak();
    pw.win.on_login_cancel(move || {
        if let Some(win) = w.upgrade() {
            win.set_login_pass("".into());
            win.set_login_user("".into());
            win.set_login_for_site(false);
        }
        crate::login::cancel(id);
    });
    pw.win.on_login_proxy_settings(|| crate::options::open(Some("proxy")));
}

/// The login box while the download waits for a login; gone, its boxes are
/// emptied: nothing typed stays in the window.
fn login_box(pw: &Pw, d: &DownloadSummary, t: &I18n) {
    let v = crate::login::current(d, t);
    if !v.shown {
        pw.win.set_login_pass("".into());
        pw.win.set_login_user("".into());
        pw.win.set_login_for_site(false);
    }
    pw.win.set_login_shown(v.shown);
    pw.win.set_login_proxy(v.proxy);
    pw.win.set_login_busy(v.busy);
    pw.win.set_login_can_cancel(v.can_cancel);
    pw.win.set_login_help(v.help.into());
    pw.win.set_login_site(v.site.into());
    pw.win.set_login_note(v.note.into());
}

/// Download `id`'s Progress window shows it again, if one is open (its login box).
pub fn rerender(id: u64) {
    if let (Some(pw), Some(d)) = (PROGRESS.with(|m| m.borrow().get(&id).cloned()), crate::windows::main().and_then(|m| m.download(id))) {
        update(&pw, &d);
    }
}

/// More Details opens (the window grows down by at most [`DETAILS_MAX`], its
/// top kept; not while maximised: it grows once restored) or closes (the
/// window gets back the height it had; once restored, when maximised). The
/// compact part above keeps the height it had.
fn set_details(pw: &Pw, open: bool) {
    if !pw.details.borrow_mut().want(open) {
        return;
    }
    DETAILS_OPEN.with(|c| c.set(open));
    let w = pw.win.window();
    if open {
        pw.win.set_base_h(w.size().height as f32 / w.scale_factor());
        if let Some(d) = crate::windows::main().and_then(|m| m.download(pw.id)) {
            refresh_details(pw, &d);
        }
        pw.win.set_details_open(true);
        let before = if w.is_maximized() { None } else { crate::windows::grow_keep_top(w, DETAILS_MAX) };
        pw.details.borrow_mut().grew(before);
        // the Core's details now, then every 3 s while it moves and is not minimised
        read_core_details(pw.id);
        let id = pw.id;
        pw.details_timer.start(slint::TimerMode::Repeated, Duration::from_secs(3), move || {
            let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) else { return };
            let moving = crate::windows::main().and_then(|m| m.download(id)).is_some_and(|d| is_running(&d) || is_seeding(d.state, d.torrent.as_ref()));
            if moving && !pw.win.window().is_minimized() {
                read_core_details(id);
            }
        });
    } else {
        pw.win.set_details_open(false);
        pw.details_timer.stop();
        let back = pw.details.borrow_mut().give_back(w.is_maximized());
        if let Some(b) = back {
            crate::windows::restore_height(w, b);
        }
    }
}

/// The frame reports `maximized`/`minimized`; `was_max` remembers the last
/// state the window was shown in. True when it went from maximised to a
/// normal window. A minimise is neither (Windows reports it as not
/// maximised, batch 3 review): the window is not shown, its height is about
/// 0, and it comes back maximised, so it is passed over, and maximised then
/// minimised then maximised again is no restore.
fn left_max(was_max: &Cell<bool>, maximized: bool, minimized: bool) -> bool {
    if minimized {
        return false;
    }
    was_max.replace(maximized) && !maximized
}

/// The window left the maximised state ([`Details::restored`]).
fn left_maximised(id: u64) {
    let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) else { return };
    let w = pw.win.window();
    // minimised meanwhile: its size is not the window's (the restore comes when it is shown again)
    if w.is_maximized() || w.is_minimized() {
        return;
    }
    let r = pw.details.borrow_mut().restored();
    match r {
        Restore::Grow => {
            pw.win.set_base_h(w.size().height as f32 / w.scale_factor());
            let before = crate::windows::grow_keep_top(w, DETAILS_MAX);
            pw.details.borrow_mut().grew(before);
        }
        Restore::GiveBack(b) => crate::windows::restore_height(w, b),
        Restore::Nothing => {}
    }
}

/// Read the download's details from the Core for More Details.
fn read_core_details(id: u64) {
    let core = app::core();
    app::spawn(async move { core.get_download(DownloadId(id)).await }, move |x| {
        let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) else { return };
        if x.is_some() {
            *pw.core_details.borrow_mut() = x;
        }
        if let Some(d) = crate::windows::main().and_then(|m| m.download(id)) {
            refresh_details(&pw, &d);
        }
    });
}

/// More Details' content for what the window shows now, while it is open.
fn refresh_details(pw: &Pw, d: &DownloadSummary) {
    let running = is_running(d);
    let nets = participating(running, &pw.nets.borrow(), &app::lang());
    details(pw, d, running, &nets);
}

fn details(pw: &Pw, d: &DownloadSummary, running: bool, nets: &[Net]) {
    if !pw.details.borrow().open {
        return;
    }
    let t = app::lang();
    let core = pw.core_details.borrow();
    let rows: Vec<DetailRow> = panel_rows(d, running, pw.vb.borrow().as_ref(), pw.seeds.borrow().shown(), core.as_ref(), &t)
        .into_iter()
        .map(|(label, value)| DetailRow { label: label.into(), value: value.into() })
        .collect();
    pw.win.set_details_dest(t.ltr(&d.destination).into());
    if let Some(m) = sync(&pw.win.get_detail_rows(), rows) {
        pw.win.set_detail_rows(m);
    }
    let (files, count) = file_rows(d, core.as_ref(), &t);
    pw.win.set_files_count(count.into());
    pw.win.set_files_note(if files.is_empty() { t.s("torrent.noFilesYet").into() } else { "".into() });
    let files: Vec<DetailRow> = files.into_iter().map(|(label, value)| DetailRow { label: label.into(), value: value.into() }).collect();
    if let Some(m) = sync(&pw.win.get_detail_files(), files) {
        pw.win.set_detail_files(m);
    }
    let nets: Vec<NetRow> = network_rows(nets, &t)
        .into_iter()
        .map(|n| NetRow { name: n.name.into(), ip: n.ip.into(), kind: n.kind.into(), state: n.state.into(), tone: n.tone as i32, speed: n.speed.into(), share: n.share.into(), requests: n.requests.into() })
        .collect();
    if let Some(m) = sync(&pw.win.get_net_rows(), nets) {
        pw.win.set_net_rows(m);
    }
}

pub fn close(id: u64) {
    if let Some(p) = PROGRESS.with(|m| m.borrow_mut().remove(&id)) {
        // no read of its seeds, nor of its details, outlives the window
        p.seeds_timer.stop();
        p.details_timer.stop();
        p.seeds.borrow_mut().want(false);
        let _ = p.win.hide();
    }
}

/// Start or stop the window's connected-seeds poll for what it shows now.
fn poll_seeds(pw: &Pw, live: bool) {
    let change = pw.seeds.borrow_mut().want(live);
    match change {
        Some(true) => {
            let id = pw.id;
            pw.seeds_timer.start(slint::TimerMode::Repeated, SEEDS_POLL, move || {
                if let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) {
                    ask_seeds(&pw);
                }
            });
            // the first read now, not one period later
            ask_seeds(pw);
        }
        Some(false) => pw.seeds_timer.stop(),
        None => {}
    }
}

/// One read of the torrent's health (no network request: libtorrent's own
/// state), when the poll allows one now.
fn ask_seeds(pw: &Pw) {
    let minimized = pw.win.window().is_minimized();
    let Some(run) = pw.seeds.borrow_mut().ask(minimized) else { return };
    let (core, id) = (app::core(), pw.id);
    app::spawn(async move { core.torrent_health(DownloadId(id)).await }, move |r| {
        let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()) else { return };
        let seeds = r.ok().flatten().map(|h| h.seeds_connected);
        let changed = pw.seeds.borrow_mut().answer(run, seeds);
        if changed {
            if let Some(d) = crate::windows::main().and_then(|m| m.download(id)) {
                context(&pw, &d, is_running(&d));
                refresh_details(&pw, &d);
            }
        }
    });
}

pub fn refresh_look() {
    PROGRESS.with(|m| {
        for p in m.borrow().values() {
            crate::globals!(p.win);
            crate::frame::restyle(p.win.window(), app::dark());
        }
    });
    DONE.with(|m| {
        for c in m.borrow().values() {
            crate::globals!(c.win);
        }
    });
}

/// Core events for the windows that are open.
pub fn on_events(batch: &[UiEvent]) {
    for ev in batch {
        let UiEvent::Core(e) = ev else { continue };
        match e {
            CoreEvent::DownloadProgress(p) => {
                if let Some(pw) = PROGRESS.with(|m| m.borrow().get(&p.id.0).cloned()) {
                    // the list has taken this event in first: its speed is the one shown (`crate::speed`)
                    let d = crate::windows::main().and_then(|m| m.download(p.id.0));
                    sample(&pw, p, d.as_ref().map_or(p.speed_bps, |d| d.speed_bps));
                    if let Some(d) = d {
                        update(&pw, &merged(d, p));
                    }
                }
                // a finished download's scan is announced as progress (the list has taken it in)
                if p.scan.is_some() && DONE.with(|m| m.borrow().contains_key(&p.id.0)) {
                    refresh_scans(Some(p.id.0));
                }
            }
            CoreEvent::DownloadStateChanged { id, .. } => {
                let id = id.0;
                // after the list has re-read the summary
                slint::Timer::single_shot(std::time::Duration::from_millis(120), move || {
                    if let (Some(pw), Some(d)) = (PROGRESS.with(|m| m.borrow().get(&id).cloned()), crate::windows::main().and_then(|m| m.download(id))) {
                        update(&pw, &d);
                    }
                });
            }
            CoreEvent::DownloadCompleted { id, path, .. } => {
                let id = id.0;
                // A finished torrent that goes on seeding stays in this window,
                // seeding (`phaseOf`): it waits for the Core's decision first.
                let torrent = crate::windows::main().and_then(|m| m.download(id)).is_some_and(|d| d.torrent.is_some());
                if let Some(pw) = PROGRESS.with(|m| m.borrow().get(&id).cloned()).filter(|_| torrent) {
                    *pw.finishing.borrow_mut() = Some(Finishing { path: path.clone() });
                    let path = path.clone();
                    slint::Timer::single_shot(SEED_DECISION, move || seeding_decided(id, path));
                    continue;
                }
                let pos = PROGRESS.with(|m| m.borrow().get(&id).and_then(|p| place_of(&p)));
                close(id);
                if claim_completion(id) {
                    let path = path.clone();
                    slint::Timer::single_shot(std::time::Duration::from_millis(150), move || completion(id, &path, pos));
                }
            }
            // its completion window too (round 98, R8): it went on saying "Download complete", with Open File
            // and Details for a download that was no longer there
            CoreEvent::DownloadRemoved { id } => {
                close(id.0);
                close_done(id.0);
                unclaim(id.0);
            }
            _ => {}
        }
    }
}

/// What a finished torrent's window does once the wait for its seeding
/// decision is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterSeedWait {
    /// It seeds (or waits for a slot): the window stays, as the seeding window.
    Stay,
    /// It becomes the completion window, in its place.
    Completion,
    /// The window was closed during the wait: a completion window opens as
    /// for any download that finished with no window open
    /// (`showCompletionWindow`), never for one that seeds.
    CompletionIfWanted,
    Nothing,
}

fn after_seed_wait(window_open: bool, waiting: bool, seeding: bool) -> AfterSeedWait {
    match (window_open, seeding) {
        (_, true) => AfterSeedWait::Stay,
        // the seeding window already left by itself (`update`): nothing more
        (true, false) if !waiting => AfterSeedWait::Nothing,
        (true, false) => AfterSeedWait::Completion,
        (false, false) => AfterSeedWait::CompletionIfWanted,
    }
}

/// The wait for a finished torrent's seeding decision is over: seeding (or
/// waiting for a slot), its window stays; otherwise it becomes the completion
/// window, as any finished download's does. Closed during the wait (batch 2
/// review), the completion window still comes as the preference says.
fn seeding_decided(id: u64, path: String) {
    let pw = PROGRESS.with(|m| m.borrow().get(&id).cloned());
    let finishing = pw.as_ref().and_then(|pw| pw.finishing.borrow_mut().take());
    let d = crate::windows::main().and_then(|m| m.download(id));
    let seeding = d.as_ref().is_some_and(|d| is_seeding(d.state, d.torrent.as_ref()));
    // claimed when it finished (`claim_completion`); one refused then has had its notice
    let coming = unclaim(id);
    match after_seed_wait(pw.is_some(), finishing.is_some(), seeding) {
        AfterSeedWait::Completion if !coming => close(id),
        AfterSeedWait::Completion => to_completion(id, finishing.map_or(path, |f| f.path)),
        AfterSeedWait::CompletionIfWanted if d.as_ref().is_some_and(|d| d.state == DownloadState::Completed) && coming => {
            slint::Timer::single_shot(Duration::from_millis(150), move || completion(id, &path, None));
        }
        _ => {}
    }
}

/// Where a Progress window is; nowhere while it is minimised.
fn place_of(p: &Pw) -> Option<(i32, i32)> {
    let w = p.win.window();
    if w.is_minimized() {
        return None;
    }
    crate::windows::centre_of(w)
}

/// This window becomes the completion window, in its place; without one
/// (`claim_completion`) it closes.
fn to_completion(id: u64, path: String) {
    let pos = PROGRESS.with(|m| m.borrow().get(&id).and_then(|p| place_of(p)));
    close(id);
    if !claim_completion(id) {
        return;
    }
    slint::Timer::single_shot(Duration::from_millis(150), move || completion(id, &path, pos));
}

/// The store's summary with what event `p` says. Its speed stays the
/// store's: the shown figure the list made from the same event (RC2 issue 11).
fn merged(mut d: DownloadSummary, p: &DownloadProgress) -> DownloadSummary {
    d.state = p.state;
    d.downloaded_bytes = p.downloaded_bytes;
    d.total_bytes = p.total_bytes.or(d.total_bytes);
    d.eta_seconds = p.eta_seconds;
    d.retrying = p.retrying;
    model::take_progress_source(&mut d, p);
    model::take_progress_capture(&mut d, p);
    if let Some(rm) = &p.range_map {
        d.range_map = Some(rm.clone());
    }
    d
}

/// Event `p` in the window: its networks (each with its own shown speed),
/// and a graph point of `shown`, the figure's speed, once a second.
fn sample(pw: &Pw, p: &DownloadProgress, shown: u64) {
    let at = now();
    // every network of this event, replacing the last event's: none left over
    let mut nets = nets_of(p);
    // each network of a running HTTP download averaged as the total is (`crate::speed`)
    {
        let mut avg = pw.net_speeds.borrow_mut();
        if crate::speed::averaged(p) {
            avg.retain(|id, _| nets.iter().any(|n| n.id == *id));
            for n in &mut nets {
                if let Some(v) = avg.entry(n.id).or_default().feed(at, n.bytes) {
                    n.speed = v;
                }
            }
        } else {
            avg.clear();
        }
    }
    // a torrent's networks come without a kind: the snapshot's adapter list says it (`kindOf`)
    for n in nets.iter_mut().filter(|n| n.kind.is_empty()) {
        if let Some(k) = crate::windows::main().and_then(|m| m.interface_kind(n.id)) {
            n.kind = k;
        }
    }
    *pw.connections.borrow_mut() = p.volt_boost.as_ref().map_or(0, |vb| vb.active_connections);
    *pw.boost.borrow_mut() = p.volt_boost.as_ref().map(|vb| vb.state);
    // the whole telemetry only for More Details, and only while it shows it
    *pw.vb.borrow_mut() = if pw.details.borrow().open { p.volt_boost.clone() } else { None };
    // a part never reads above the whole: a network just averaged from few
    // events (its smoother is the window's, the total's the list's) is held
    // to the download's own figure (batch 2 review)
    cap_nets(&mut nets, shown);
    let per: Vec<(u32, f64)> = nets.iter().map(|n| (n.id, n.speed as f64)).collect();
    *pw.nets.borrow_mut() = nets;
    point(pw, at, shown, p.torrent.as_ref().map(|t| t.upload_bps as f64), per);
}

/// The networks' shown speeds together at most the download's `total` (0:
/// nothing to hold them to, as before the list has a figure). Above it, each
/// is scaled down in proportion, so their shares stay as measured and their
/// sum is the total (batch 3 review: capping each alone let 30 + 30 read
/// above a total of 40).
fn cap_nets(nets: &mut [Net], total: u64) {
    let sum: u128 = nets.iter().map(|n| n.speed as u128).sum();
    if total == 0 || sum <= total as u128 {
        return;
    }
    for n in nets {
        n.speed = (n.speed as u128 * total as u128 / sum) as u64;
    }
}

/// A graph point at `at`, once a second.
fn point(pw: &Pw, at: f64, shown: u64, up: Option<f64>, per: Vec<(u32, f64)>) {
    let mut s = pw.samples.borrow_mut();
    if !point_due(s.back().map(|b| b.at), at) {
        return;
    }
    s.push_back(Sample { at, speed: shown as f64, up, nets: per });
    while s.front().is_some_and(|f| at - f.at > HISTORY_SECONDS + 2.0) {
        s.pop_front();
    }
    pw.points.set(pw.points.get() + 1);
}

/// Downloads `ids` have gone quiet at `at` (`crate::speed::Smoother::at`:
/// the engine's single-stream path sends no event while its body stalls).
/// Their windows show the list's figure now, their networks fall with it,
/// and the graph keeps its point a second (RC2 issue 11).
pub fn quiet(ids: &std::collections::BTreeSet<u64>, at: f64) {
    let Some(m) = crate::windows::main() else { return };
    for id in ids {
        let Some(pw) = PROGRESS.with(|x| x.borrow().get(id).cloned()) else { continue };
        let Some(d) = m.download(*id) else { continue };
        quiet_nets(&pw.net_speeds.borrow(), &mut pw.nets.borrow_mut(), at);
        cap_nets(&mut pw.nets.borrow_mut(), d.speed_bps);
        let per: Vec<(u32, f64)> = pw.nets.borrow().iter().map(|n| (n.id, n.speed as f64)).collect();
        point(&pw, at, d.speed_bps, None, per);
        update(&pw, &d);
    }
}

/// Each network averaged in `avg` that has gone quiet at `at` takes the
/// figure the time gives it ([`crate::speed::Smoother::at`]).
fn quiet_nets(avg: &HashMap<u32, crate::speed::Smoother>, nets: &mut [Net], at: f64) {
    for n in nets {
        if let Some(v) = avg.get(&n.id).and_then(|s| s.at(at)) {
            n.speed = v;
        }
    }
}

/// The Core's history put in front of a window's samples when it opens
/// (`useSamples`): up to where its own begin. Whether any point was added
/// (the graph is drawn again then).
fn seed_history(samples: &mut VecDeque<Sample>, points: &[ThroughputPoint], now_unix_ms: u64, now_at: f64) -> bool {
    let past = history_samples(points, now_unix_ms, now_at, samples.front().map(|f| f.at));
    let added = !past.is_empty();
    for p in past.into_iter().rev() {
        samples.push_front(p);
    }
    added
}

/// A new graph point is due at `at` after the last one at `last`: one a
/// second (a little early is allowed, as events come every 250 ms).
fn point_due(last: Option<f64>, at: f64) -> bool {
    last.is_none_or(|l| at - l >= POINT_SECONDS - 0.05)
}

/// A round speed at or above `v` (bytes a second): 1 to 10 times a power of
/// ten of MB/s.
fn nice(v: f64) -> f64 {
    let unit: f64 = 1024.0 * 1024.0;
    let want = v / unit;
    let step = 10f64.powf(want.log10().floor());
    // a hair under a round value is that value, not the next one
    ((want / step) * (1.0 - 1e-9)).ceil() * step * unit
}

/// The graph's axis (RC2 issue 11): its top grows at once, to a round value
/// above the highest point; it comes down only after the line has kept to the
/// lower half for [`AXIS_HOLD`], and then one halving at a time with the same
/// wait between, never below what the line needs. A burst never leaves the
/// scale jumping, and a lull never stretches noise across the whole height.
#[derive(Clone, Debug, PartialEq)]
struct Axis {
    top: f64,
    /// Since when the line has kept to the lower half.
    low_since: Option<f64>,
}

impl Default for Axis {
    fn default() -> Self {
        Self { top: AXIS_FLOOR, low_since: None }
    }
}

impl Axis {
    /// The top for a graph whose highest point is `peak`, at `at` (seconds).
    fn next(&mut self, peak: f64, at: f64) -> f64 {
        if !(peak > 0.0) {
            // nothing measured: the scale stays where it is
            self.low_since = None;
            return self.top;
        }
        let need = nice(peak * AXIS_HEADROOM);
        if need > self.top {
            self.top = need;
            self.low_since = None;
        } else if peak * AXIS_HEADROOM <= self.top * 0.5 {
            let since = *self.low_since.get_or_insert(at);
            if at - since >= AXIS_HOLD {
                self.top = need.max(nice(self.top * 0.5));
                self.low_since = Some(at);
            }
        } else {
            self.low_since = None;
        }
        self.top
    }
}

/// The highest value a sample puts on the graph: its total (`value`), or a
/// graphed network's own speed above it (a network's figure is its own
/// average and can briefly read above the total's).
fn graph_peak(s: &Sample, value: fn(&Sample) -> f64, ids: &[u32]) -> f64 {
    s.nets.iter().filter(|(id, _)| ids.contains(id)).map(|(_, v)| *v).fold(value(s), f64::max)
}

/// An axis mark's words (round 94): the axis's values are round (see
/// [`nice`]), so they read with no decimals, or one for a half step
/// ("2.5 MB/s"); "30.000 MB/s" read as a measurement. The unit steps up at
/// 1024 as the live speeds' does; digits and separators are the language's.
fn axis_label(bps: f64, t: &I18n) -> String {
    const UNITS: [&str; 3] = ["KB/s", "MB/s", "GB/s"];
    let mut v = if bps.is_finite() && bps > 0.0 { bps / 1024.0 } else { 0.0 };
    let mut i = 0;
    while i < UNITS.len() - 1 && v >= 1024.0 - 0.05 {
        v /= 1024.0;
        i += 1;
    }
    let places = if (v - v.round()).abs() < 0.05 { 0 } else { 1 };
    t.ltr(&format!("{} {}", t.num(v, places), UNITS[i]))
}

/// A value's height on a plot `h` tall with `pad` above and below, for an
/// axis whose top is `max`: kept inside the plot.
fn plot_y(v: f64, max: f64, h: f64, pad: f64) -> f64 {
    let f = if max > 0.0 { (v / max).clamp(0.0, 1.0) } else { 0.0 };
    h - pad - f * (h - pad * 2.0)
}

/// The cubic pieces of the line through `points` (x growing): a monotone
/// cubic (Fritsch-Carlson). Each point's slope is 0 at a peak or a trough,
/// else the mean of its two neighbouring secants, limited to three times each
/// secant. So each piece's control points lie between its two ends, and the
/// piece, inside their hull, never goes above the higher or below the lower:
/// the line draws no speed that was not measured (no dip below 0, no peak
/// above the highest point), unlike the spline it replaces (RC2 issue 11).
fn curve_pieces(points: &[(f64, f64)]) -> Vec<[(f64, f64); 4]> {
    let n = points.len();
    if n < 2 {
        return Vec::new();
    }
    let secant = |i: usize| {
        let (dx, dy) = (points[i + 1].0 - points[i].0, points[i + 1].1 - points[i].1);
        if dx > 0.0 { dy / dx } else { 0.0 }
    };
    let d: Vec<f64> = (0..n - 1).map(secant).collect();
    let mut m: Vec<f64> = (0..n)
        .map(|i| match i {
            0 => d[0],
            i if i == n - 1 => d[n - 2],
            i if d[i - 1] * d[i] <= 0.0 => 0.0,
            i => (d[i - 1] + d[i]) / 2.0,
        })
        .collect();
    for i in 0..n - 1 {
        if d[i] == 0.0 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
            continue;
        }
        for k in [i, i + 1] {
            let r = m[k] / d[i];
            if r < 0.0 {
                m[k] = 0.0;
            } else if r > 3.0 {
                m[k] = 3.0 * d[i];
            }
        }
    }
    (0..n - 1)
        .map(|i| {
            let ((x0, y0), (x1, y1)) = (points[i], points[i + 1]);
            let h = (x1 - x0).max(0.0) / 3.0;
            [(x0, y0), (x0 + h, y0 + m[i] * h), (x1 - h, y1 - m[i + 1] * h), (x1, y1)]
        })
        .collect()
}

/// [`curve_pieces`] as path commands.
fn curve(points: &[(f64, f64)]) -> String {
    let pieces = curve_pieces(points);
    let Some(first) = pieces.first() else { return String::new() };
    let mut d = format!("M{:.1},{:.1}", first[0].0, first[0].1);
    for [_, c1, c2, e] in &pieces {
        d += &format!(" C{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}", c1.0, c1.1, c2.0, c2.1, e.0, e.1);
    }
    d
}

/// One network's own speeds in a run of samples, keyed by its interface id
/// (`NET(id)`): a sample that does not name it adds no point.
fn series(run: &[&Sample], id: u32) -> Vec<(f64, f64)> {
    run.iter().filter_map(|s| s.nets.iter().find(|(i, _)| *i == id).map(|(_, v)| (s.at, *v))).collect()
}

/// How far from a bar's second a point may be and still give it its value:
/// points come about a second apart, sometimes 1.25 s (one 250 ms event
/// late), so every second of a transfer that ran has one (batch 2 review:
/// rounding each point to its nearest second left false gaps that read as
/// stalls).
const BAR_REACH: f64 = 0.75;

/// A figure's activity bars (72 × 16): one per second, the last 20, of
/// `value` (`None`: not measured then); (normal, hot, empty) paths. Each bar
/// takes the nearest point within [`BAR_REACH`] of its second.
fn bars<'a>(points: impl Iterator<Item = &'a Sample>, last: f64, value: fn(&Sample) -> Option<f64>) -> (String, String, String) {
    let mut near: Vec<Option<(f64, f64)>> = vec![None; BAR_COUNT];
    for s in points {
        let Some(v) = value(s) else { continue };
        let ago = last - s.at;
        let k = ago.round();
        for k in [k - 1.0, k, k + 1.0] {
            let off = (ago - k).abs();
            if k < 0.0 || k >= BAR_COUNT as f64 || off > BAR_REACH {
                continue;
            }
            let slot = &mut near[k as usize];
            if slot.is_none_or(|(o, _)| off < o) {
                *slot = Some((off, v));
            }
        }
    }
    let values: Vec<Option<f64>> = near.into_iter().rev().map(|x| x.map(|(_, v)| v)).collect();
    let bmax = values.iter().flatten().fold(0.0, |a: f64, b| a.max(*b));
    let (mut normal, mut hot, mut empty) = (String::new(), String::new(), String::new());
    for (i, v) in values.iter().enumerate() {
        let xx = i as f64 * 3.6 + 1.1;
        match v {
            Some(v) if *v > 0.0 && bmax > 0.0 => {
                let bar = (v / bmax * 15.0).max(2.0);
                let seg = format!("M{xx:.1},16v-{bar:.1}");
                if *v >= bmax * 0.78 {
                    hot += &seg;
                } else {
                    normal += &seg;
                }
            }
            _ => empty += &format!("M{xx:.1},16v-1.5"),
        }
    }
    (normal, hot, empty)
}

/// What the graph was drawn for: it is drawn again only when a point was
/// added or its size, kind, lines or language changed (RC2 issue 11).
#[derive(Clone, Debug, PartialEq)]
struct GraphKey {
    points: u64,
    size: (i64, i64),
    seeding: bool,
    torrent: bool,
    lines: Vec<u32>,
    locale: &'static str,
}

/// The graph, its axis and the figures' bars. `seeding`: the line is the
/// torrent's upload (`primary = UP`); `torrent`: the end figure is its UPLOAD,
/// with its own bars.
fn graph(pw: &Pw, lines: &[Net], seeding: bool, torrent: bool) {
    let t = app::lang();
    let w = pw.win.get_plot_w() as f64;
    let h = pw.win.get_plot_h() as f64;
    if w < 60.0 || h < 20.0 {
        return;
    }
    let key = GraphKey { points: pw.points.get(), size: ((w * 10.0).round() as i64, (h * 10.0).round() as i64), seeding, torrent, lines: lines.iter().map(|n| n.id).collect(), locale: t.locale };
    if !due(&pw.graph_key, key) {
        return;
    }
    let value: fn(&Sample) -> f64 = if seeding { |s| s.up.unwrap_or(0.0) } else { |s| s.speed };
    let samples = pw.samples.borrow();
    let last = samples.back().map(|s| s.at).unwrap_or(0.0);
    // a seeding line only where an upload was measured (the Core's history has none)
    let visible: Vec<&Sample> = samples.iter().filter(|s| last - s.at <= HISTORY_SECONDS && (!seeding || s.up.is_some())).collect();
    // the axis holds every line drawn, each network's as well as the total's
    let ids: Vec<u32> = lines.iter().map(|n| n.id).collect();
    let peak = visible.iter().map(|s| graph_peak(s, value, &ids)).fold(0.0, f64::max);
    let max = pw.axis.borrow_mut().next(peak, last);
    let plot_w = w - GRAPH_GUTTER;
    let pad = 6.0;
    let x = |at: f64| plot_w - ((last - at) / HISTORY_SECONDS) * plot_w;
    // never above the plot's top nor below its floor, whatever a point says
    let y = |v: f64| plot_y(v, max, h, pad);
    // runs split at gaps
    let mut runs: Vec<Vec<&Sample>> = Vec::new();
    for s in visible.iter().copied() {
        match runs.last_mut() {
            Some(r) if s.at - r.last().unwrap().at <= GAP_SECONDS => r.push(s),
            _ => runs.push(vec![s]),
        }
    }
    let total: String = runs.iter().map(|r| curve(&r.iter().map(|s| (x(s.at), y(value(s)))).collect::<Vec<_>>())).collect::<Vec<_>>().join(" ");
    // one line per graphed network, each its own speeds by interface id, under the total
    let nets: Vec<GraphLine> = lines
        .iter()
        .enumerate()
        .map(|(k, n)| {
            let commands = runs.iter().map(|r| curve(&series(r, n.id).into_iter().map(|(at, v)| (x(at), y(v))).collect::<Vec<_>>())).collect::<Vec<_>>().join(" ");
            GraphLine { commands: commands.into(), k: (k % 4) as i32 }
        })
        .collect();
    let marks: String = visible.iter().filter(|s| (s.at.round() as i64) % 2 == 0).map(|s| format!("M{:.1},{:.1}h0.01", x(s.at), y(value(s)))).collect();
    pw.win.set_graph_total(total.into());
    if let Some(m) = sync(&pw.win.get_graph_nets(), nets) {
        pw.win.set_graph_nets(m);
    }
    pw.win.set_graph_marks(marks.into());
    // the one live-speed format, as every other speed in the window
    // round values ("20 MB/s", "512 KB/s", "2.5 MB/s"): not the live figures' three decimals
    pw.win.set_axis_top(axis_label(max, &t).into());
    pw.win.set_axis_mid(axis_label(max * 0.5, &t).into());
    pw.win.set_axis_zero(t.num(0.0, 0).into());
    // the start figure's bars (DOWNLOAD, a seeding torrent's UPLOAD), and a
    // downloading torrent's UPLOAD figure's
    let (normal, hot, empty) = if seeding { bars(visible.iter().copied(), last, |s| s.up) } else { bars(visible.iter().copied(), last, |s| Some(s.speed)) };
    pw.win.set_bars_normal(normal.into());
    pw.win.set_bars_hot(hot.into());
    pw.win.set_bars_empty(empty.into());
    // a downloading torrent's UPLOAD figure: only where an upload was measured
    let (normal, hot, empty) = if torrent && !seeding { bars(visible.iter().copied(), last, |s| s.up) } else { Default::default() };
    pw.win.set_end_bars_normal(normal.into());
    pw.win.set_end_bars_hot(hot.into());
    pw.win.set_end_bars_empty(empty.into());
}

fn update(pw: &Pw, d: &DownloadSummary) {
    let t = app::lang();
    let st = model::status_of(d, None);
    let def = st.def();
    let frac = model::fraction(d);
    let running = def.bucket == Bucket::Active;
    // finishing (Verifying) runs but moves nothing: no speed, networks or time left
    let transferring = is_transferring(d);
    let seeding = is_seeding(d.state, d.torrent.as_ref());
    let upload = d.torrent.as_ref().map_or(0, |x| x.upload_bps);
    // left seeding (Stop Seeding, or its rule met): a finished download's window
    // is the completion window (`phaseOf` 'completed')
    if pw.seeding.replace(seeding) && !seeding && d.state == DownloadState::Completed {
        let path = match pw.finishing.borrow_mut().take() {
            Some(f) => f.path,
            None => d.destination.clone(),
        };
        let id = pw.id;
        slint::Timer::single_shot(Duration::ZERO, move || to_completion(id, path));
    }
    let src = model::source_view(d, &t);
    pw.win.set_name(d.file_name.clone().into());
    pw.win.set_origin(src.name.clone().into());
    pw.win.set_status(t.s(def.label).into());
    pw.win.set_tone(def.tone as i32);
    pw.win.set_paused(st.can_resume());
    pw.win.set_can_pause(st.can_pause());
    // Round 99: what the list offers (`Status::can_cancel`): a Pause under way can still be given up, the
    // Core's cancel outranks it. `can_pause || can_resume` left Cancel Download dead while Pausing.
    pw.win.set_can_stop(st.can_cancel());
    pw.win.set_can_stop_keep(crate::commands::allows_status(d, st, "stopKeep"));
    pw.win.set_seeding(seeding);
    pw.win.set_can_stop_seeding(crate::commands::allows_status(d, st, "stopSeeding"));
    pw.win.set_live((transferring && d.speed_bps > 0) || (seeding && upload > 0));
    // the two figures: what this transfer has, by its kind
    let conns = *pw.connections.borrow();
    let figs = figures(d, transferring, conns, &t);
    pw.win.set_start_kind(figs.start.0 as i32);
    pw.win.set_start_value(figs.start.1.into());
    pw.win.set_end_kind(figs.end.0 as i32);
    pw.win.set_end_value(figs.end.1.into());
    // a torrent's seeds are read while it runs or seeds and this window is open
    poll_seeds(pw, torrent_live(d, running));
    context(pw, d, running);
    // the networks taking part, only while it transfers: nothing of a paused, finishing or
    // finished transfer stays
    if !transferring {
        pw.nets.borrow_mut().clear();
        *pw.rail.borrow_mut() = RailPick::default();
        *pw.vb.borrow_mut() = None;
    }
    let nets = participating(transferring, &pw.nets.borrow(), &t);
    let rail = rail_view(&nets, *pw.boost.borrow(), transferring, &mut pw.rail.borrow_mut(), now(), &t);
    pw.win.set_rail_title(rail.title.into());
    // .pw-rail.is-boost while two networks or more carry the download, else .is-state
    pw.win.set_rail_boost(rail.boost);
    let items: Vec<RailNet> = rail
        .items
        .into_iter()
        .map(|i| RailNet { kind: i.kind, name: i.name.into(), value: i.value.into(), tone: i.tone as i32, a11y: i.a11y.into() })
        .collect();
    if let Some(m) = sync(&pw.win.get_rail_nets(), items) {
        pw.win.set_rail_nets(m);
    }
    pw.win.set_rail_more(rail.more.into());
    pw.win.set_rail_more_a11y(rail.more_a11y.into());
    let shares: Vec<RailShare> = rail.shares.iter().enumerate().map(|(i, (_, f))| RailShare { share: *f as f32, lead: i == 0 }).collect();
    if let Some(m) = sync(&pw.win.get_rail_shares(), shares) {
        pw.win.set_rail_shares(m);
    }
    pw.win.set_rail_shares_a11y(rail.shares_a11y.into());
    pw.win.set_fraction(frac.unwrap_or(0.0) as f32);
    pw.win.set_percent((match frac {
        Some(f) if d.total_bytes.is_some() || d.state == DownloadState::Completed => t.percent(f),
        _ => "—".into(),
    })
    .into());
    pw.win.set_of_line(match d.total_bytes {
        // OfTotal: the sentence in the reader's direction, the sizes left to right
        Some(total) => t.t("progress.ofTotal", &[("done", t.ltr(&t.bytes(d.downloaded_bytes)).into()), ("total", t.ltr(&t.bytes(total)).into())]),
        None => t.bytes(d.downloaded_bytes),
    }
    .into());
    pw.win.set_left_line(left_line(d, transferring, def.label, &t).into());
    if let Some(m) = sync(&pw.win.get_fills(), model::segments(frac, d.range_map.as_deref(), RANGE_SEGMENTS)) {
        pw.win.set_fills(m);
    }
    // the graph's lines and the legend naming them: the total, then each network with its own speed;
    // a seeding torrent's upload alone
    let lines = graphed(&nets);
    let named = if seeding { seeding_legend(upload, &t) } else { legend(&lines, d.speed_bps, &t) };
    legend_rows(pw, named);
    graph(pw, &lines, seeding, d.torrent.is_some());
    wings(pw);
    details(pw, d, transferring, &nets);
    login_box(pw, d, &t);
}

/// The legend's rows, filled in place while their shape (rows, items in each)
/// stays: only a changed text is set.
fn legend_rows(pw: &Pw, named: Vec<Vec<(i32, String)>>) {
    let items = |r: Vec<(i32, String)>| r.into_iter().map(|(k, text)| LegendItem { k, text: text.into() }).collect::<Vec<_>>();
    let current = pw.win.get_legend_rows();
    let same_shape = current.row_count() == named.len() && named.iter().enumerate().all(|(i, r)| current.row_data(i).is_some_and(|row| row.items.row_count() == r.len()));
    if same_shape {
        for (i, r) in named.into_iter().enumerate() {
            if let Some(row) = current.row_data(i) {
                // the row's own model, always a VecModel made below
                let _ = sync(&row.items, items(r));
            }
        }
        return;
    }
    let rows: Vec<LegendRow> = named.into_iter().map(|r| LegendRow { items: ModelRc::new(VecModel::from(items(r))) }).collect();
    pw.win.set_legend_rows(ModelRc::new(VecModel::from(rows)));
}

/// The line under the range bar: a torrent's swarm, or where the download
/// comes from and how that source is doing.
fn context(pw: &Pw, d: &DownloadSummary, running: bool) {
    let t = app::lang();
    let items = torrent_context(d, running, pw.seeds.borrow().shown(), &t);
    pw.win.set_torrent(d.torrent.is_some());
    if d.torrent.is_none() {
        let src = model::source_view(d, &t);
        pw.win.set_context(src.name.into());
        pw.win.set_health(src.long.into());
        pw.win.set_health_tone(src.tone as i32);
        pw.win.set_health_icon(src.icon);
    }
    let items: Vec<CtxItem> = items.into_iter().map(|(icon, label, value)| CtxItem { icon: icon as i32, label: label.into(), value: value.into() }).collect();
    if let Some(m) = sync(&pw.win.get_ctx_items(), items) {
        pw.win.set_ctx_items(m);
    }
}

/// The completion window (it replaces the Progress window in its place).
fn completion(id: u64, path: &str, centre: Option<(i32, i32)>) {
    unclaim(id);
    let Some(d) = crate::windows::main().and_then(|m| m.download(id)) else { return };
    let t = app::lang();
    // in front of the other programs, without the keyboard (owner requirement, 2026-12-28)
    let win = app::quietly(CompletionWindow::new).expect("a completion window");
    crate::globals!(win);
    let src = model::source_view(&d, &t);
    win.set_name(d.file_name.clone().into());
    win.set_origin(src.name.into());
    win.set_health(src.long.into());
    win.set_health_tone(src.tone as i32);
    win.set_health_icon(src.icon);
    let size = d.total_bytes.map(|n| t.ltr(&t.bytes(n))).unwrap_or_default();
    win.set_facts_size(size.into());
    // "Completed in": the Core's own time transferring, read below; nothing until it answers
    win.set_facts_took("".into());
    show_scan(&win, &d);
    let p = if path.is_empty() { d.destination.clone() } else { path.to_string() };
    win.set_path(p.clone().into());
    // .pw-path-head / .pw-path-tail: the folders (they shrink) and the file's own name (it stays)
    let cut = p.rfind(['\\', '/']).unwrap_or(0);
    win.set_path_head(t.ltr(&p[..cut]).into());
    win.set_path_tail(t.ltr(&p[cut..]).into());
    win.set_kind(model::file_kind(&d.file_name, &d.category));
    win.set_no_more(!app::pref_bool("showCompletionWindow", true));
    win.on_no_more_toggled(|off| {
        crate::windows::set_pref("showCompletionWindow", (!off).into());
        crate::options::prefs_changed();
    });
    let cw = Rc::new(Cw { win, timer: slint::Timer::default(), on_top: Cell::new(true), held: Rc::default() });
    // The window goes once the file was opened (ProgressWindow.tsx `open`), or its folder shown. Round 98 (R3):
    // it closed in any case, so a file that was gone, still being scanned or refused left nothing on screen at all.
    let w = cw.win.as_weak();
    cw.win.on_open_file(move || {
        if !w.upgrade().is_some_and(|w| w.get_ready()) {
            return;
        }
        crate::shellops::open_download_then(id, move |opened| {
            if opened {
                close_done(id);
            }
        });
    });
    let (pp, w) = (p.clone(), cw.win.as_weak());
    cw.win.on_open_folder(move || {
        if !w.upgrade().is_some_and(|w| w.get_ready()) {
            return;
        }
        crate::shellops::reveal_then(&pp, move |shown| {
            if shown {
                close_done(id);
            }
        });
    });
    let pp = p.clone();
    cw.win.on_show_in_folder(move || crate::shellops::show_in_folder(&pp));
    cw.win.on_close_request(move || close_done(id));
    cw.win.on_details(move || crate::windows::open_tool("properties", Some(id)));
    let w = cw.win.as_weak();
    cw.win.on_minimize(move || {
        if let Some(w) = w.upgrade() {
            w.window().set_minimized(true);
        }
    });
    cw.win.window().on_close_requested(move || {
        close_done(id);
        slint::CloseRequestResponse::HideWindow
    });
    // Options › Notifications: close by itself after a few seconds. Its countdown is a line of the window from
    // the start (the reference's `left`), so the window is sized with it (round 98, R2); none for a threat.
    let auto = (app::pref_str("completionClose").as_deref() == Some("auto")).then(|| completion_close_seconds(app::prefs().get("completionCloseSeconds")));
    if let Some(secs) = auto.filter(|_| cw.win.get_scan_tone() != 2) {
        cw.win.set_countdown(t.t("progress.closesIn", &[("count", secs.into())]).into());
    }
    match centre {
        Some(c) => crate::windows::center_at(cw.win.window(), free_place(id, c), (508.0, 285.0)),
        None => {
            if let Some(c) = crate::windows::user_monitor_centre() {
                crate::windows::center_at(cw.win.window(), free_place(id, c), (508.0, 285.0));
            } else if let Some(m) = crate::windows::main() {
                crate::windows::center_on(cw.win.window(), m.win.window(), (508.0, 285.0));
            }
        }
    }
    hold(&cw);
    let _ = cw.win.show();
    let w = cw.win.as_weak();
    crate::frame::attach(&cw.win, FrameSpec { caption: 30.0, buttons: 2, max_index: None, resizable: false, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = w.upgrade() {
            w.set_inactive(!s.active);
        }
        // minimised by the person: an ordinary window from then on
        if s.minimized {
            if let Some(c) = DONE.with(|m| m.borrow().get(&id).cloned()).filter(|c| c.on_top.replace(false)) {
                crate::windows::leave_top(c.win.window());
            }
        }
    });
    if let Some(secs) = auto {
        let left = Rc::new(std::cell::Cell::new(secs));
        let w = cw.win.as_weak();
        cw.timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), move || {
            let Some(w) = w.upgrade() else { return };
            match auto_close_step(left.get(), w.get_scan_tone() == 2) {
                AutoClose::Hold => w.set_countdown("".into()),
                AutoClose::Close => close_done(id),
                AutoClose::Show(n) => {
                    left.set(n);
                    w.set_countdown(app::lang().t("progress.closesIn", &[("count", n.into())]).into());
                }
            }
        });
    }
    DONE.with(|m| m.borrow_mut().insert(id, cw.clone()));
    crate::windows::keep_on_top(cw.win.window());
    crate::windows::front_changed();
    // the Core sets its transfer time before it says Completed (RC2 issues 04, 11)
    let core = app::core();
    app::spawn(async move { core.get_download(DownloadId(id)).await }, move |x| {
        if let Some(c) = DONE.with(|m| m.borrow().get(&id).cloned()) {
            c.win.set_facts_took(completed_in(x.as_ref(), &app::lang()).unwrap_or_default().into());
        }
    });
}

/// The window has just come in front, by itself: a click or an Enter meant for
/// what was there must not open the file or its folder. As a question's OK is
/// (`bridge::OK_HOLD`), both are held a moment.
fn hold(cw: &Cw) {
    let turn = cw.held.get() + 1;
    cw.held.set(turn);
    cw.win.set_ready(false);
    let w = cw.win.as_weak();
    let held = cw.held.clone();
    slint::Timer::single_shot(crate::bridge::OK_HOLD, move || {
        if let Some(w) = w.upgrade().filter(|_| held.get() == turn) {
            w.set_ready(true);
        }
    });
}

/// The completion windows are above the other programs again, after one of
/// VoltGet's own had been over them (`windows::front_changed`).
#[cfg(windows)]
pub fn hold_raised() {
    let up: Vec<_> = DONE.with(|m| m.borrow().values().filter(|c| c.on_top.get()).cloned().collect());
    up.iter().for_each(|c| hold(c));
}

/// One second of the completion window's countdown to closing by itself
/// (`Completed`'s `auto`, ProgressWindow.tsx).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoClose {
    /// A threat is not something to close on its own before it is read: no
    /// countdown while the scan says so.
    Hold,
    /// This many seconds are left: the line says so.
    Show(i64),
    Close,
}

fn auto_close_step(left: i64, threat: bool) -> AutoClose {
    if threat {
        AutoClose::Hold
    } else if left <= 1 {
        AutoClose::Close
    } else {
        AutoClose::Show(left - 1)
    }
}

/// The completion window's scan line, from the download's scan record as the
/// store holds it now; Open File follows it (the Core's gate still decides).
fn show_scan(win: &CompletionWindow, d: &DownloadSummary) {
    let on = crate::windows::main().and_then(|m| m.scanning_on());
    let s = scan_line(d, on, &app::lang());
    win.set_scan(s.text.into());
    win.set_scan_sub(s.sub.into());
    win.set_scan_tone(s.tone);
    win.set_can_open(s.can_open);
}

/// The store has read the Core again (`MainCtl::reload`): every open Progress
/// window shows its download as the store has it now, and every completion
/// window its scan, rather than waiting for the next event.
pub fn refresh_all() {
    let Some(m) = crate::windows::main() else { return };
    let open: Vec<Rc<Pw>> = PROGRESS.with(|x| x.borrow().values().cloned().collect());
    for pw in open {
        if let Some(d) = m.download(pw.id) {
            update(&pw, &d);
        }
    }
    refresh_scans(None);
}

/// The completion windows' scan lines again (`only`: one download's).
fn refresh_scans(only: Option<u64>) {
    let Some(m) = crate::windows::main() else { return };
    let done: Vec<(u64, Rc<Cw>)> = DONE.with(|x| x.borrow().iter().filter(|(id, _)| only.is_none_or(|o| o == **id)).map(|(id, c)| (*id, c.clone())).collect());
    for (id, c) in done {
        if let Some(d) = m.download(id) {
            show_scan(&c.win, &d);
        }
    }
}

fn close_done(id: u64) {
    if let Some(c) = DONE.with(|m| m.borrow_mut().remove(&id)) {
        c.timer.stop();
        let _ = c.win.hide();
    }
}

pub fn any_open() -> bool {
    PROGRESS.with(|m| !m.borrow().is_empty()) || DONE.with(|m| !m.borrow().is_empty())
}

#[cfg(test)]
#[path = "progress_gallery.rs"]
mod gallery;

/// The seconds the Completion window stays before it closes by itself (Options > Downloads): what is stored, 3 to 60;
/// never set, the 5 Options shows in its box (round 98, O13: it was 10, so the window stayed twice as long as the
/// number on the page said until the number was edited).
pub fn completion_close_seconds(stored: Option<&serde_json::Value>) -> i64 {
    stored.and_then(|v| v.as_i64()).unwrap_or_else(|| crate::options::default_pref("completionCloseSeconds").as_i64().unwrap_or(5)).clamp(3, 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::I18n;

    #[test]
    fn the_axis_labels_are_round_speeds_and_fit_their_gutter() {
        // round 94: the axis's round values without the live figures' three decimals
        let en = I18n::new("en");
        let plain = |s: String| s.replace(['\u{2066}', '\u{2069}', '\u{200e}'], "");
        assert_eq!(plain(axis_label(30.0 * 1024.0 * 1024.0, &en)), "30 MB/s");
        assert_eq!(plain(axis_label(15.0 * 1024.0 * 1024.0, &en)), "15 MB/s");
        assert_eq!(plain(axis_label(2.5 * 1024.0 * 1024.0, &en)), "2.5 MB/s");
        // half of the 1 MB/s floor the graph starts from
        assert_eq!(plain(axis_label(0.5 * 1024.0 * 1024.0, &en)), "512 KB/s");
        assert_eq!(plain(axis_label(1024.0 * 1024.0 * 1024.0, &en)), "1 GB/s");
        // the language's digits and separators
        assert_eq!(plain(axis_label(2.5 * 1024.0 * 1024.0, &I18n::new("de"))), "2,5 MB/s");
        assert_eq!(plain(axis_label(5.0 * 1024.0 * 1024.0, &I18n::new("fa"))), "۵ MB/s");
        // every value the axis can take (`nice`, then halved) reads without three decimals
        for top in [1.0, 2.0, 3.0, 5.0, 7.0, 10.0, 20.0, 30.0, 90.0, 100.0, 300.0] {
            for v in [top, top * 0.5] {
                let l = plain(axis_label(v * 1024.0 * 1024.0, &en));
                assert!(!l.contains(".000") && l.len() <= 10, "{l}");
            }
        }
        // the plot leaves the same gutter as the .slint draws its labels in
        let src = include_str!("../ui/progress.slint");
        assert!(src.contains(&format!("property <float> gutter: {};", GRAPH_GUTTER as i64)), "GRAPH_GUTTER and progress.slint's gutter differ");
        assert!(src.contains("property <float> pw: self.width / 1px - self.gutter;"));
        assert!(src.contains("x: (graphbox.pw + 10) * 1px;"));
        // the widest label, "1,023.999 KB/s" (14 characters), at 11 px: room for 6 px a character
        let room = GRAPH_GUTTER - 10.0;
        assert!(room >= 14.0 * 6.0, "{room}");
    }

    /// Round 94: every stroked line of the window is a PlotPath (its box
    /// unscaled whatever its stroke), so the graph's glow, line and marks
    /// coincide and the wings and bars land where the shell laid them out.
    #[test]
    fn every_stroked_path_is_drawn_unscaled_on_its_box() {
        let ui = include_str!("../ui/progress.slint").replace("\r\n", "\n");
        assert!(ui.contains("component PlotPath inherits Path {"));
        assert!(ui.contains("width: root.box-w + self.stroke-width;") && ui.contains("x: root.at-x - self.stroke-width / 2;") && ui.contains("fit: fill;"));
        // a plain Path with a stroke: only the V's hairline edge, on the V's own 697 x 574 art
        let mut joined = ui.clone();
        joined = joined.replace("\n", " ");
        let plain: Vec<&str> = joined.match_indices(" Path {").filter(|(i, _)| !joined[..*i].ends_with("inherits")).map(|(i, _)| &joined[i..(i + 400).min(joined.len())]).filter(|p| p[..p.find('}').unwrap_or(p.len())].contains("stroke")).collect();
        assert_eq!(plain.len(), 1, "{plain:#?}");
        assert!(plain[0].contains("stroke-width: 0.75px"), "{}", plain[0]);
        let graph = &ui[ui.find("graphbox := Rectangle {").unwrap()..];
        let graph = &graph[..graph.find("Txt {").unwrap()];
        assert_eq!(graph.matches("PlotPath { box-w: graphbox.width; box-h: graphbox.height;").count(), 4, "{graph}");
    }

    /// Round 94: a paused window's legend has no "(0.000 KB/s)".
    #[test]
    fn the_legend_names_a_speed_only_while_there_is_one() {
        let t = I18n::new("en");
        assert_eq!(legend(&[], 0, &t), vec![vec![(-1, "Total".to_string())]]);
        let l = legend(&[], 3 * 1024 * 1024, &t);
        assert!(l[0][0].1.starts_with("Total (") && l[0][0].1.contains("3.000 MB/s"), "{l:?}");
        assert_eq!(seeding_legend(0, &t), vec![vec![(-1, t.s("progress.upload"))]]);
    }

    /// Round 94: a failed download's window says why, as Properties' Error row does.
    #[test]
    fn a_failed_download_says_why() {
        let t = I18n::new("en");
        let mut d = torrent_summary("failed", "downloading", 0, 0, 0, 0);
        d.torrent = None;
        d.error = Some(serde_json::from_value(serde_json::json!({ "kind": "network", "code": "unspecified", "message": "reset", "retryable": true })).expect("an error"));
        let why = left_line(&d, false, "status.failed", &t);
        assert_eq!(why, t.s(crate::props::download_error_key(d.error.as_ref().unwrap())));
        assert_ne!(why, t.s("status.failed"));
        // without a recorded error, the state's word as before
        d.error = None;
        assert_eq!(left_line(&d, false, "status.failed", &t), t.s("status.failed"));
    }

    /// Round 94: no Stop beside Cancel (it was Pause and Close); the row
    /// drops the secondary buttons' words before it runs past the window.
    #[test]
    fn the_button_row_has_one_way_to_give_up_and_never_overflows() {
        let ui = include_str!("../ui/progress.slint").replace("\r\n", "\n");
        assert!(!ui.contains("I18n.t(\"progress.stop\")") && !ui.contains("callback stop();"));
        let src = include_str!("progress.rs");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(!code.contains("on_stop("));
        assert!(ui.contains("has-icon: root.tightest; icon-only: root.tightest; icon: @image-url(\"icons/x-circle.svg\"); danger: root.cancel-armed;"));
        assert!(ui.contains("property <bool> tight: root.full-row-w > root.width;"));
        // round 97: measured as laid out (least widths, the spacer's gap); the real check is
        // progress::gallery::the_button_row_fits_every_language_width_and_scale
        assert!(ui.contains("property <length> full-row-w: measure.min-width;"));
        let m = &ui[ui.find("measure := HRow {").unwrap()..ui.find("buttons := HRow {").unwrap()];
        assert!(m.contains("Rectangle { }"), "{m}");
        assert!(ui.contains("icon-only: root.tight; text: I18n.t(\"progress.advancedSettings\")"));
        assert!(ui.contains("icon-only: root.tight-open; text: I18n.t(\"menu.openFolder\")"));
        assert!(ui.contains("icon-only: root.tighter; text: root.details-open"));
        // an icon-only button keeps its words as its accessible name
        assert!(ui.contains("accessible-label: text;"));
        // the buttons are reached by Tab and clicked by Space or Enter, with the focus ring
        let b = &ui[ui.find("component PwButton inherits Rectangle {").unwrap()..];
        let b = &b[..b.find("\n}\n").unwrap()];
        assert!(b.contains("forward-focus: fs;") && b.contains(r#"e.text == " " || e.text == "\n""#) && b.contains("border-color: Theme.focus;"), "{b}");
        // the hidden measuring copies never take focus
        let m = &ui[ui.find("measure := HRow {").unwrap()..ui.find("buttons := HRow {").unwrap()];
        assert_eq!(m.matches("PwButton {").count(), m.matches("PwButton { enabled: false;").count());
    }

    /// Round 94, found on screen: More Details opened from UI Automation (an
    /// expandable button offers Expand, never Invoke), and the source line's
    /// icon follows its health (never a fixed shield: one stood beside
    /// "Resolving…"); with it open, the compact part keeps its size class.
    #[test]
    fn more_details_expands_and_the_source_icon_follows_its_health() {
        let ui = include_str!("../ui/progress.slint").replace("\r\n", "\n");
        let b = &ui[ui.find("component PwButton inherits Rectangle {").unwrap()..];
        let b = &b[..b.find("\n}\n").unwrap()];
        assert!(b.contains("accessible-action-expand => { if (enabled && expandable && !expanded) { root.clicked(); } }"), "{b}");
        assert!(!ui.contains("icons/shield-check.svg"), "no hard-coded verified shield");
        assert_eq!(ui.matches("Icon { source: Icons.health(root.health-icon); size: 16px; tint: root.health-tone == 1 ? Theme.pw-shield : Icons.tone(root.health-tone); }").count(), 2);
        let src = include_str!("progress.rs");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        assert_eq!(code.matches(".set_health_icon(src.icon);").count(), 2);
        assert_eq!(code.matches(".set_health_tone(src.tone as i32);").count(), 2);
        // the size class follows the compact part's height, which More Details does not change
        assert!(ui.contains("property <length> class-h: root.height - root.details-h;"));
        assert!(ui.contains("property <bool> short: root.class-h <= 460px;") && ui.contains("root.width >= 920px && root.class-h >= 580px"));
    }

    // ── RC2 issue 01: every network with its own speed ──

    use voltget_app_api::{InterfaceContribution, VoltBoostInterface};

    const MIB: u64 = 1024 * 1024;

    fn iface(id: u32, name: &str, kind: &str, bps: u64, connections: usize, state: &str) -> VoltBoostInterface {
        VoltBoostInterface {
            interface_id: id,
            name: name.into(),
            kind: kind.into(),
            local_ip: Some(format!("192.168.{id}.2")),
            connections,
            useful_bps: bps,
            state: state.into(),
            target_connections: connections,
            bytes: bps * 10,
            errors: 0,
            failovers: 0,
            rejoins: 0,
            last_error: Some("HTTP 403 from server text".into()),
            failure: None,
            http_status: None,
            source: None,
        }
    }

    fn progress(state: VoltBoostState, total: u64, interfaces: Vec<VoltBoostInterface>) -> DownloadProgress {
        let mut p: DownloadProgress = serde_json::from_value(serde_json::json!({
            "id": 7, "state": "downloading", "downloaded_bytes": 0, "total_bytes": null, "speed_bps": total,
            "eta_seconds": null, "multi_link_active": interfaces.len() > 1, "per_interface": [],
            "volt_boost": { "mode": "automatic", "state": "active", "active_connections": 0, "active_segments": 0,
                "active_interfaces": 0, "useful_bps": total, "interfaces": [], "reason": null }
        }))
        .expect("a progress event");
        let vb = p.volt_boost.as_mut().expect("Volt Boost");
        vb.state = state;
        vb.active_connections = interfaces.iter().map(|i| i.connections).sum();
        vb.interfaces = interfaces;
        p
    }

    fn torrent(total: u64, links: &[(u32, &str, u64)]) -> DownloadProgress {
        let mut p = progress(VoltBoostState::Active, total, vec![]);
        p.volt_boost = None;
        p.per_interface = links.iter().map(|(id, name, bps)| InterfaceContribution { interface_id: *id, interface_name: (*name).into(), bytes: bps * 4, speed_bps: *bps, received_bytes: 0 }).collect();
        p
    }

    /// The rail, the legend and the lines as `update` builds them for a running download.
    fn view(p: &DownloadProgress, t: &I18n) -> (RailView, Vec<Vec<(i32, String)>>, Vec<Net>) {
        let nets = participating(true, &nets_of(p), t);
        let rail = rail_view(&nets, p.volt_boost.as_ref().map(|b| b.state), true, &mut RailPick::default(), 0.0, t);
        let lines = graphed(&nets);
        (rail, legend(&lines, p.speed_bps, t), lines)
    }

    #[test]
    fn each_network_is_named_with_its_own_speed_never_the_total() {
        let t = I18n::new("en");
        let p = progress(VoltBoostState::Active, 8 * MIB, vec![iface(1, "Ethernet", "ethernet", 6 * MIB, 5, "healthy"), iface(2, "Wi-Fi", "wifi", 2 * MIB, 3, "healthy")]);
        let (rail, legend, lines) = view(&p, &t);
        let total = t.rate(8 * MIB);
        assert_eq!(rail.title, "Volt Boost · 2 networks active");
        assert!(rail.boost);
        let named: Vec<(&str, &str, i32)> = rail.items.iter().map(|i| (i.name.as_str(), i.value.as_str(), i.kind)).collect();
        assert_eq!(named, vec![("Ethernet", "6.000 MB/s", 0), ("Wi-Fi", "2.000 MB/s", 1)]);
        // no network's name is ever paired with the download's total (the progress.rs:473/:499 defect)
        for i in &rail.items {
            assert_ne!(i.value, total, "{} shown with the total", i.name);
            assert!(!i.a11y.contains(&total), "{}", i.a11y);
        }
        // each named network says the requests in flight on it (HTTP), and its share is the bar's
        assert!(rail.items[0].a11y.contains("5 connections"), "{}", rail.items[0].a11y);
        let shares: Vec<f64> = rail.shares.iter().map(|s| s.1).collect();
        assert_eq!(shares, vec![0.75, 0.25]);
        assert!((shares.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        assert_eq!(rail.shares_a11y, "Ethernet 75%, Wi-Fi 25%");
        assert_eq!(rail.more, "");
        // the legend: the total under "Total", each network under its own speed
        // three items: each on its own line (`.is-many`)
        assert_eq!(legend, vec![vec![(-1, "Total (8.000 MB/s)".to_string())], vec![(0, "Ethernet (6.000 MB/s)".to_string())], vec![(1, "Wi-Fi (2.000 MB/s)".to_string())]]);
        for (k, text) in legend.iter().flatten() {
            assert!(*k == -1 || !text.contains(&total), "{text}");
        }
        assert_eq!(lines.iter().map(|n| n.id).collect::<Vec<_>>(), vec![1, 2]);
        // the raw engine error text is never what the window says
        assert!(rail.items.iter().all(|i| !i.a11y.contains("server text")));
    }

    #[test]
    fn a_network_standing_by_is_listed_but_not_counted_or_shared() {
        let t = I18n::new("en");
        let mut idle = iface(2, "Wi-Fi", "wifi", 0, 0, "healthy");
        idle.bytes = 4096; // it carried earlier in this attempt
        let present = iface(3, "Bluetooth PAN", "other", 0, 0, "healthy");
        let p = progress(VoltBoostState::Active, 5 * MIB, vec![iface(1, "Ethernet", "ethernet", 5 * MIB, 4, "healthy"), idle, present]);
        let (rail, legend, _) = view(&p, &t);
        // one carrying: the count agrees with the rows that show a speed
        assert_eq!(rail.title, "Volt Boost · 1 network active");
        assert!(!rail.boost);
        assert!(rail.shares.is_empty());
        let named: Vec<(&str, &str, Tone)> = rail.items.iter().map(|i| (i.name.as_str(), i.value.as_str(), i.tone)).collect();
        // merely present (nothing carried, no connection, no problem) is not taking part
        assert_eq!(named, vec![("Ethernet", "5.000 MB/s", Tone::Active), ("Wi-Fi", "Idle", Tone::Idle)]);
        assert_eq!(legend.concat().len(), 3, "total, Ethernet, Wi-Fi");
        // round 94: a network carrying nothing now is named without "(0.000 KB/s)"
        assert!(legend.concat().contains(&(1, "Wi-Fi".to_string())));
    }

    #[test]
    fn a_benched_or_joining_network_says_what_happens_to_it() {
        let t = I18n::new("en");
        let mut refused = iface(2, "Wi-Fi", "wifi", 0, 0, "offline");
        refused.failure = Some("refused".into());
        refused.bytes = 0;
        let p = progress(VoltBoostState::Active, 3 * MIB, vec![iface(1, "Ethernet", "ethernet", 3 * MIB, 2, "healthy"), refused]);
        let (rail, ..) = view(&p, &t);
        assert_eq!(rail.items[1].value, "Unavailable");
        assert_eq!(rail.items[1].tone, Tone::Out);
        assert!(rail.items[1].a11y.contains("Server refused requests from this network"), "{}", rail.items[1].a11y);
        // warming at 0 with a request out: joining
        let mut warming = iface(3, "USB 5G", "mobile", 0, 1, "warming");
        warming.bytes = 0;
        let (word, tone, why) = net_state(&nets_of(&progress(VoltBoostState::Active, 0, vec![warming]))[0], &t);
        assert_eq!((word.as_str(), tone, why), ("Joining…", Tone::Busy, None));
        // a network getting a link of its own says so, whatever its speed
        let mut verifying = iface(4, "Wi-Fi 2", "wifi", 0, 0, "healthy");
        verifying.source = Some("verifying".into());
        let n = &nets_of(&progress(VoltBoostState::Active, 0, vec![verifying]))[0];
        assert_eq!(net_state(n, &t).0, "Verifying");
        assert_eq!(kind_icon("mobile"), 2);
    }

    #[test]
    fn volt_boost_says_its_state_when_not_active() {
        let t = I18n::new("en");
        assert_eq!(boost_line(Some(VoltBoostState::Standby), true, 1, &t).as_deref(), Some("Volt Boost · Standby · 1 network active"));
        assert_eq!(boost_line(Some(VoltBoostState::Active), true, 0, &t).as_deref(), Some("Volt Boost · Active"));
        assert_eq!(boost_line(Some(VoltBoostState::Active), false, 2, &t), None);
        assert_eq!(boost_line(None, true, 2, &t), None);
    }

    #[test]
    fn nothing_is_shown_for_a_download_that_does_not_run() {
        let t = I18n::new("en");
        let p = progress(VoltBoostState::Active, 8 * MIB, vec![iface(1, "Ethernet", "ethernet", 6 * MIB, 5, "healthy"), iface(2, "Wi-Fi", "wifi", 2 * MIB, 3, "healthy")]);
        let nets = participating(false, &nets_of(&p), &t);
        assert!(nets.is_empty());
        let rail = rail_view(&nets, Some(VoltBoostState::Active), false, &mut RailPick::default(), 0.0, &t);
        assert_eq!(rail, RailView::default());
        // an event that names no network leaves none behind
        let mut empty = torrent(0, &[]);
        empty.per_interface.clear();
        assert!(nets_of(&empty).is_empty());
    }

    #[test]
    fn a_torrents_networks_have_no_connection_count() {
        let t = I18n::new("en");
        let p = torrent(3 * MIB, &[(1, "Ethernet", 2 * MIB), (2, "Wi-Fi", MIB)]);
        let nets = nets_of(&p);
        assert!(nets.iter().all(|n| n.connections.is_none()));
        let (rail, legend, _) = view(&p, &t);
        // no Volt Boost state for a torrent: while two carry, the same count
        assert_eq!(rail.title, "Volt Boost · 2 networks active");
        assert_eq!(rail.items.iter().map(|i| i.value.as_str()).collect::<Vec<_>>(), vec!["2.000 MB/s", "1.000 MB/s"]);
        assert!(rail.items.iter().all(|i| !i.a11y.contains("connection")), "{:?}", rail.items);
        assert_eq!(legend.concat()[2], (1, "Wi-Fi (1.000 MB/s)".to_string()));
        // one network carrying, nothing else to say: one quiet line, no title
        let (rail, ..) = view(&torrent(MIB, &[(1, "Ethernet", MIB)]), &t);
        assert_eq!(rail.title, "");
        assert_eq!(rail.items.len(), 1);
    }

    #[test]
    fn the_rail_keeps_its_two_through_a_burst_and_swaps_only_after_a_held_lead() {
        // fidelityPass.test.tsx "which two are named", in seconds
        let at = |speeds: &[u64]| -> Vec<Net> { speeds.iter().enumerate().filter(|(_, v)| **v > 0).map(|(i, v)| Net { id: i as u32 + 1, name: format!("N{}", i + 1), speed: *v, ..Default::default() }).collect() };
        let mut p = pick_rail(&at(&[6, 5, 1]), &RailPick::default(), 0.0);
        assert_eq!(p.ids, vec![1, 2]);
        // N3 bursts past N2 for a moment: nothing moves
        p = pick_rail(&at(&[6, 5, 9]), &p, 1.0);
        p = pick_rail(&at(&[6, 5, 1]), &p, 2.0);
        assert_eq!(p.ids, vec![1, 2]);
        assert_eq!(p.challenger, None);
        // only a little faster: never a reason to move
        p = pick_rail(&at(&[6, 5, 6]), &p, 3.0);
        p = pick_rail(&at(&[6, 5, 6]), &p, 3.0 + RAIL_SWAP_HOLD + 0.001);
        assert_eq!(p.ids, vec![1, 2]);
        // clearly faster, and held: it takes the slower named one's place
        p = pick_rail(&at(&[6, 5, 9]), &p, 10.0);
        assert_eq!(p.ids, vec![1, 2]);
        p = pick_rail(&at(&[6, 5, 9]), &p, 10.0 + RAIL_SWAP_HOLD);
        assert_eq!(p.ids, vec![1, 3]);
        // a named network that stops carrying gives its place at once
        p = pick_rail(&at(&[0, 5, 9]), &p, 14.0);
        assert_eq!(p.ids, vec![3, 2]);
    }

    #[test]
    fn past_two_the_strongest_are_named_and_the_rest_counted() {
        let t = I18n::new("en");
        let six: Vec<VoltBoostInterface> = (1..=6).map(|i| iface(i, &format!("Net {i}"), "ethernet", i as u64 * MIB, 1, "healthy")).collect();
        let p = progress(VoltBoostState::Active, 21 * MIB, six);
        let (rail, legend, lines) = view(&p, &t);
        // the two strongest, in the Core's order; "+4" plain; every carrying network in the share bar
        assert_eq!(rail.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["Net 5", "Net 6"]);
        assert_eq!(rail.more, "+4");
        assert!(rail.more_a11y.starts_with("+4 networks · Net 1 1.000 MB/s"), "{}", rail.more_a11y);
        assert_eq!(rail.title, "Volt Boost · 6 networks active");
        assert_eq!(rail.shares.len(), 6);
        assert!((rail.shares.iter().map(|s| s.1).sum::<f64>() - 1.0).abs() < 1e-9);
        // the graph: the strongest three, each item its own line
        assert_eq!(lines.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(), vec!["Net 6", "Net 5", "Net 4"]);
        assert_eq!(legend.len(), 4);
        assert_eq!(legend[3], vec![(2, "Net 4 (4.000 MB/s)".to_string())]);
    }

    #[test]
    fn each_networks_line_follows_its_own_id_not_the_fastest() {
        // the fastest adapter alternates between samples: two steady series, not one line hopping
        let s: Vec<Sample> = (0..6).map(|i| Sample { at: i as f64, speed: 9.0, up: None, nets: if i % 2 == 0 { vec![(1, 6.0), (2, 3.0)] } else { vec![(1, 3.0), (2, 6.0)] } }).collect();
        let run: Vec<&Sample> = s.iter().collect();
        assert_eq!(series(&run, 1).iter().map(|p| p.1).collect::<Vec<_>>(), vec![6.0, 3.0, 6.0, 3.0, 6.0, 3.0]);
        assert_eq!(series(&run, 2).iter().map(|p| p.1).collect::<Vec<_>>(), vec![3.0, 6.0, 3.0, 6.0, 3.0, 6.0]);
        // a sample that does not name a network adds no point for it (no invented zero)
        let gap = [Sample { at: 0.0, speed: 1.0, up: None, nets: vec![(1, 1.0)] }, Sample { at: 1.0, speed: 1.0, up: None, nets: vec![] }];
        assert_eq!(series(&gap.iter().collect::<Vec<_>>(), 1).len(), 1);
    }

    #[test]
    fn right_to_left_keeps_each_speed_and_share_left_to_right() {
        let t = I18n::new("ar");
        let p = progress(VoltBoostState::Active, 8 * MIB, vec![iface(1, "Ethernet", "ethernet", 6 * MIB, 5, "healthy"), iface(2, "Wi-Fi", "wifi", 2 * MIB, 3, "healthy")]);
        let (rail, legend, _) = view(&p, &t);
        for i in &rail.items {
            assert!(i.value.starts_with('\u{2066}') && i.value.ends_with('\u{2069}'), "{:?}", i.value);
        }
        assert!(rail.shares_a11y.contains(&t.ltr(&t.percent(0.75))), "{}", rail.shares_a11y);
        assert!(legend.concat().iter().all(|(_, s)| s.contains('\u{2066}')), "{legend:?}");
    }

    // ── RC2 issue 03: the torrent and seeding variant ──

    const KIB: u64 = 1024;

    /// A torrent's summary as the list holds it: `state`, the swarm's live numbers.
    fn torrent_summary(state: &str, phase: &str, peers: u32, upload_bps: u64, uploaded: u64, seeded_secs: u64) -> DownloadSummary {
        serde_json::from_value(serde_json::json!({
            "id": 9, "url": "magnet:?xt=urn:btih:abc", "file_name": "debian.iso", "destination": "C:\\x\\debian.iso",
            "state": state, "total_bytes": 4 * MIB, "downloaded_bytes": 2 * MIB, "speed_bps": 3 * MIB, "eta_seconds": 5,
            "created_at_unix": 0, "error": null,
            "torrent": { "phase": phase, "info_hash": "abc", "uploaded_bytes": uploaded, "upload_bps": upload_bps,
                "peers_connected": peers, "peers_known": peers + 10, "seeded_secs": seeded_secs, "seed_waiting": false }
        }))
        .expect("a torrent summary")
    }

    fn values(c: &[(Ctx, String, String)]) -> Vec<(Ctx, &str)> {
        c.iter().map(|(k, _, v)| (*k, v.as_str())).collect()
    }

    #[test]
    fn a_running_torrent_shows_its_upload_peers_and_seeds_not_connections() {
        let t = I18n::new("en");
        let d = torrent_summary("downloading", "downloading", 7, KIB, 0, 0);
        assert!(is_running(&d) && torrent_live(&d, is_running(&d)));
        let f = figures(&d, true, 0, &t);
        assert_eq!(f.start, (Fig::Download, t.rate(3 * MIB)));
        // the torrent's UPLOAD at the end, never Volt Boost's "Connections"
        assert_eq!(f.end, (Fig::Upload, "1.000 KB/s".to_string()));
        let c = torrent_context(&d, true, Some(3), &t);
        assert_eq!(values(&c), vec![(Ctx::Peers, "7"), (Ctx::Seeds, "3")]);
        assert_eq!(c[0].1, "Connected peers");
        assert_eq!(c[1].1, "Connected seeds");
        // seeds not answered yet: a dash, never 0
        let c = torrent_context(&d, true, None, &t);
        assert_eq!(values(&c), vec![(Ctx::Peers, "7"), (Ctx::Seeds, "—")]);
        // an upload measured at 0 while it runs is a real 0
        let quiet = torrent_summary("downloading", "downloading", 0, 0, 0, 0);
        assert_eq!(figures(&quiet, true, 0, &t).end.1, "0.000 KB/s");
        assert_eq!(values(&torrent_context(&quiet, true, Some(0), &t)), vec![(Ctx::Peers, "0"), (Ctx::Seeds, "0")]);
    }

    #[test]
    fn a_paused_torrent_shows_dashes_not_zeros() {
        let t = I18n::new("en");
        // the Core zeroes a stopped torrent's live numbers (lib.rs, on stop)
        let mut d = torrent_summary("paused", "downloading", 0, 0, 0, 0);
        d.speed_bps = 0;
        assert!(!is_running(&d) && !torrent_live(&d, is_running(&d)));
        let f = figures(&d, false, 0, &t);
        assert_eq!(f, Figures { start: (Fig::Download, "—".into()), end: (Fig::Upload, "—".into()) });
        // even with a stale answer at hand, nothing of a stopped swarm is shown
        assert_eq!(values(&torrent_context(&d, false, Some(4), &t)), vec![(Ctx::Peers, "—"), (Ctx::Seeds, "—")]);
    }

    #[test]
    fn a_seeding_torrent_shows_upload_ratio_uploaded_and_time() {
        let t = I18n::new("en");
        let mut d = torrent_summary("completed", "seeding", 5, 2 * KIB, 3 * MIB, 90);
        d.speed_bps = 0;
        assert!(is_seeding(d.state, d.torrent.as_ref()));
        assert!(!is_running(&d) && torrent_live(&d, is_running(&d)));
        let f = figures(&d, false, 0, &t);
        assert_eq!(f.start, (Fig::Upload, "2.000 KB/s".to_string()));
        // 3 MB sent for 2 MB received
        assert_eq!(f.end, (Fig::Ratio, "1.50".to_string()));
        let c = torrent_context(&d, false, Some(2), &t);
        assert_eq!(values(&c), vec![(Ctx::Uploaded, t.bytes(3 * MIB).as_str()), (Ctx::Peers, "5"), (Ctx::Seeds, "2"), (Ctx::SeedingTime, t.duration(90).as_str())]);
        assert_eq!(c[0].1, "Uploaded");
        assert_eq!(c[3].1, "Seeded for");
        // not yet seeded a second: no time item
        let fresh = torrent_summary("completed", "seeding", 5, 0, 0, 0);
        assert!(torrent_context(&fresh, false, None, &t).iter().all(|c| c.0 != Ctx::SeedingTime));
        // waiting for a seeding slot is the seeding window too
        let mut waiting = torrent_summary("completed", "complete", 0, 0, 0, 0);
        assert!(!is_seeding(waiting.state, waiting.torrent.as_ref()));
        waiting.torrent.as_mut().expect("torrent").seed_waiting = true;
        assert!(is_seeding(waiting.state, waiting.torrent.as_ref()));
        // past the time-left format's 99 hours, still said
        assert_eq!(seeded_for(100 * 3600 + 120, &t), t.t("duration.hm", &[("h", "100".into()), ("m", "2".into())]));
        // the legend names its upload alone
        assert_eq!(seeding_legend(2 * KIB, &t), vec![vec![(-1, "Upload (2.000 KB/s)".to_string())]]);
    }

    #[test]
    fn an_http_download_keeps_its_connections_figure_and_source_line() {
        let t = I18n::new("en");
        let mut d = torrent_summary("downloading", "downloading", 0, 0, 0, 0);
        d.torrent = None;
        d.url = "https://example.com/a.iso".into();
        let f = figures(&d, true, 6, &t);
        assert_eq!(f.end, (Fig::Connections, "6".to_string()));
        assert_eq!(figures(&d, true, 0, &t).end.1, "—");
        assert_eq!(figures(&d, false, 6, &t).end.1, "—");
        assert!(torrent_context(&d, true, Some(3), &t).is_empty());
        assert!(!torrent_live(&d, is_running(&d)));
    }

    #[test]
    fn right_to_left_keeps_the_swarms_numbers_left_to_right() {
        for lang in ["ar", "fa"] {
            let t = I18n::new(lang);
            let d = torrent_summary("completed", "seeding", 12, 2 * KIB, 3 * MIB, 90);
            let f = figures(&d, false, 0, &t);
            for v in [&f.start.1, &f.end.1] {
                assert!(v.starts_with('\u{2066}') && v.ends_with('\u{2069}'), "{lang}: {v:?}");
            }
            for (ctx, label, value) in torrent_context(&d, false, Some(3), &t) {
                if ctx == Ctx::SeedingTime {
                    // a duration is words and numbers in the reader's direction (as the time left):
                    // one left-to-right isolate around "1 د 30 ث" would read seconds before minutes
                    assert!(!value.contains('\u{2066}') && !value.contains('\u{2069}'), "{lang}: {value:?}");
                    assert!(crate::i18n::first_strong_rtl(&value), "{lang}: {value:?}");
                    assert_eq!(value, t.duration(90), "{lang}");
                    assert!(value.contains(&t.num(30.0, 0)) && value.contains(&t.num(1.0, 0)), "{lang}: {value:?}");
                } else {
                    assert!(value.starts_with('\u{2066}') && value.ends_with('\u{2069}'), "{lang}: {value:?}");
                }
                // the label is the catalog's, not the English text
                assert!(!label.is_ascii(), "{lang}: {label}");
            }
            assert!(torrent_context(&d, false, Some(3), &t).iter().any(|c| c.0 == Ctx::SeedingTime), "{lang}: the seeding time is shown");
            // past 99 hours as well
            let long = seeded_for(100 * 3600 + 120, &t);
            assert!(!long.contains('\u{2066}') && crate::i18n::first_strong_rtl(&long), "{lang}: {long:?}");
            assert!(torrent_context(&d, false, Some(3), &t)[1].2.contains(&t.num(12.0, 0)));
        }
    }

    #[test]
    fn a_network_whose_events_stop_falls_to_zero() {
        // RC2 issue 11 (review, batch 2): no event at all from 1 s (a stalled single-stream body)
        let mut s = crate::speed::Smoother::default();
        for i in 0..=4u64 {
            s.feed(i as f64 * 0.25, i * 256 * KIB);
        }
        let avg: HashMap<u32, crate::speed::Smoother> = [(7, s)].into_iter().collect();
        let mut nets = vec![Net { id: 7, name: "Ethernet".into(), speed: MIB, ..Default::default() }, Net { id: 9, name: "Wi-Fi".into(), speed: 5, ..Default::default() }];
        // events still coming: what the last one said stands
        quiet_nets(&avg, &mut nets, 1.25);
        assert_eq!((nets[0].speed, nets[1].speed), (MIB, 5));
        // two seconds without one: 0 (a dash), and a network not averaged keeps its figure
        quiet_nets(&avg, &mut nets, 3.0);
        assert_eq!((nets[0].speed, nets[1].speed), (0, 5));
    }

    #[test]
    fn the_seeds_poll_runs_only_while_the_torrent_is_live() {
        let mut p = SeedsPoll::default();
        // nothing to read for a torrent that does not run or seed
        assert_eq!(p.want(false), None);
        assert_eq!(p.ask(false), None);
        // it runs: the timer starts, the first read goes out at once, none until it answers
        assert_eq!(p.want(true), Some(true));
        assert_eq!(p.want(true), None, "one poller, not one per update");
        assert_eq!(p.shown(), None, "a dash until the first answer");
        let run = p.ask(false).expect("a first read");
        assert_eq!(p.ask(false), None, "one read out at a time");
        assert!(p.answer(run, Some(3)));
        assert_eq!(p.shown(), Some(3));
        let run = p.ask(false).expect("the next read");
        assert!(!p.answer(run, Some(3)), "the same answer changes nothing");
        // minimised: no read
        assert_eq!(p.ask(true), None);
        // the Core has nothing to say: a dash again, never 0
        let run = p.ask(false).expect("a read");
        assert!(p.answer(run, None));
        assert_eq!(p.shown(), None);
        // a read that never answers does not stop the poll for good; the next read is a
        // new run, so the lost one's late answer is not taken while it is out (batch 2 review)
        let lost = p.ask(false).expect("a read");
        assert_eq!(p.ask(false), None);
        assert_eq!(p.ask(false), None);
        let again = p.ask(false).expect("asked again");
        assert_ne!(again, lost);
        assert!(!p.answer(lost, Some(9)), "the read given up is not taken");
        assert_eq!(p.ask(false), None, "the new read is still the one out");
        assert!(p.answer(again, Some(4)));
        assert_eq!(p.shown(), Some(4));
        // paused or the window closed: the timer stops, the last number goes, a late answer is dropped
        assert_eq!(p.want(false), Some(false));
        assert_eq!(p.shown(), None);
        assert!(!p.answer(lost, Some(9)));
        assert_eq!(p.ask(false), None);
        // resumed: a new run, its own first answer; the old run's answers stay dropped
        assert_eq!(p.want(true), Some(true));
        assert!(!p.answer(lost, Some(9)));
        assert_eq!(p.shown(), None);
        let run = p.ask(false).expect("a read");
        assert_ne!(run, lost);
        assert!(p.answer(run, Some(1)));
        assert_eq!(p.shown(), Some(1));
        // a window opened again on the same torrent never shares a run with the one closed
        let mut closed = SeedsPoll::default();
        closed.want(true);
        let old = closed.ask(false).expect("a read");
        closed.want(false);
        let mut reopened = SeedsPoll::default();
        reopened.want(true);
        assert!(!reopened.answer(old, Some(7)), "the closed window's answer is not the new one's");
        assert_ne!(reopened.ask(false), Some(old));
    }

    /// Batch 2 review: a finished torrent's window closed during the 3 s wait
    /// for its seeding decision still gets its completion window, as the
    /// preference says for a download finishing with no window open; one
    /// that seeds keeps (or has) no completion window.
    #[test]
    fn the_seeding_wait_ends_in_a_completion_window_even_when_the_window_was_closed() {
        use AfterSeedWait::*;
        assert_eq!(after_seed_wait(true, true, true), Stay);
        assert_eq!(after_seed_wait(true, true, false), Completion);
        assert_eq!(after_seed_wait(false, false, false), CompletionIfWanted, "closed during the wait");
        assert_eq!(after_seed_wait(false, false, true), Stay, "it seeds: no completion window now");
        assert_eq!(after_seed_wait(true, false, false), Nothing, "the window already became the completion window");
        // the wait carries its path, and the preference was asked when the download finished
        let src = include_str!("progress.rs");
        let body = &src[src.find("fn seeding_decided(id: u64, path: String)").expect("seeding_decided")..];
        let body = &body[..body.find("\n}").expect("its end")];
        assert!(body.contains("let coming = unclaim(id);") && body.contains("DownloadState::Completed) && coming =>"), "{body}");
    }

    /// Seen on screen, 2026-12-28: of four windows two were exactly over one another.
    #[test]
    fn a_window_that_comes_by_itself_takes_a_free_place() {
        let mut up = vec![(900, 500), (964, 564)];
        assert_eq!(first_free((900, 500), &up), (932, 532), "the place one that closed left");
        up.clear();
        for _ in 0..12 {
            let at = first_free((900, 500), &up);
            assert!(!up.contains(&at), "{at:?} twice");
            up.push(at);
        }
    }

    /// Owner requirement, 2026-12-28: the completion window comes in front
    /// without the keyboard, only as its own setting says, a few at a time.
    #[test]
    fn a_completion_window_follows_its_own_setting_and_only_a_few_are_up() {
        assert!(completion_allowed(true, 0) && completion_allowed(true, DONE_AT_ONCE - 1));
        assert!(!completion_allowed(true, DONE_AT_ONCE), "the rest are counted in a notice");
        assert!(!completion_allowed(false, 0), "turned off: none, with or without a Progress window");
        let src = include_str!("progress.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        assert_eq!(code.matches("pref_bool(\"showCompletionWindow\", true)").count(), 3, "one rule: claimed, the box, its change");
        let c = &code[code.find("fn completion(id: u64").unwrap()..];
        let c = &c[..c.find("\n}\n").unwrap()];
        assert!(c.contains("app::quietly(CompletionWindow::new)") && c.contains("windows::keep_on_top(") && c.contains("options::prefs_changed()"));
        assert!(!c.contains("showProgressWindow") && !c.contains("bring_forward"));
        assert!(c.find("hold(&cw);").unwrap() < c.find("cw.win.show()").unwrap(), "held before it is seen");
        assert_eq!(c.matches("is_some_and(|w| w.get_ready())").count(), 2, "Open File and Open Folder");
        let w = include_str!("windows.rs");
        assert!(w.contains("notify::finished(id.0, !crate::progress::claim_completion(id.0))"));
    }

    #[test]
    fn the_figure_kinds_match_the_window() {
        // the .slint picks each figure's icon and label by these numbers
        let src = include_str!("../ui/progress.slint");
        assert_eq!((Fig::Download as i32, Fig::Upload as i32, Fig::Connections as i32, Fig::Ratio as i32), (0, 1, 2, 3));
        for needle in ["kind == 1 ? I18n.tu(\"progress.upload\")", "kind == 2 ? I18n.tu(\"progress.connections\")", "kind == 3 ? I18n.tu(\"torrent.ratio\")", "I18n.tu(\"progress.download\")"] {
            assert!(src.contains(needle), "{needle}");
        }
        assert_eq!((Ctx::Uploaded as i32, Ctx::Peers as i32, Ctx::Seeds as i32, Ctx::SeedingTime as i32), (0, 1, 2, 3));
        assert!(src.contains("icons/user-check.svg") && src.contains("icons/users.svg"));
    }

    // ── RC2 issues 06 and 10A: More Details in the window ──

    use crate::windows::Height;
    use voltget_app_api::WireTraffic;

    fn row<'a>(rows: &'a [(String, String)], label: &str) -> &'a str {
        rows.iter().find(|(k, _)| k == label).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("no {label} in {rows:?}"))
    }

    /// An HTTP download as the list holds it, and Volt Boost's telemetry for it, built by hand.
    fn http_running() -> (DownloadSummary, VoltBoostTelemetry) {
        let mut d = torrent_summary("downloading", "downloading", 0, 0, 0, 0);
        d.torrent = None;
        d.url = "https://example.com/a.iso".into();
        let mut vb = progress(VoltBoostState::Active, 3 * MIB, vec![iface(1, "Ethernet", "ethernet", 2 * MIB, 3, "healthy"), iface(2, "Wi-Fi", "wifi", MIB, 2, "healthy")]).volt_boost.expect("Volt Boost");
        vb.target_connections = 4;
        vb.active_segments = 5;
        vb.wire_bps = 4 * MIB;
        vb.wire = WireTraffic { useful_bytes: 750, received_bytes: 1000, redundant_bytes: 250, ..Default::default() };
        vb.transport = Some(VoltBoostTransport { open: 3, warm: 1 });
        vb.last_change = Some(VoltBoostChange { from: 2, to: 4, reason: "probe".into(), ago_ms: 3000 });
        (d, vb)
    }

    /// Round 93 (owner requirement 1): Pause/Resume, Cancel, More Details,
    /// Advanced in the window. Cancel discards, so a first click only arms
    /// it; the second cancels in the Core and closes. A browser download's
    /// window is shown without taking focus and stays on top.
    #[test]
    fn cancel_takes_two_clicks_and_a_browser_window_never_takes_focus() {
        let ui = include_str!("../ui/progress.slint").replace("\r\n", "\n");
        assert!(ui.contains("callback cancel-download();") && ui.contains("in-out property <bool> cancel-armed;"));
        assert!(ui.contains("root.cancel-armed ? I18n.t(\"progress.cancelAgain\") : I18n.t(\"menu.cancel\")"));
        let src = include_str!("progress.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        let c = &code[code.find("pw.win.on_cancel_download(").unwrap()..];
        let c = &c[..c.find("\n    });\n").unwrap()];
        let (arm, fire) = c.split_at(c.find("w.set_cancel_armed(false);\n        let core").expect("the second click"));
        assert!(arm.contains("if !w.get_cancel_armed()") && arm.contains("CANCEL_ARMED_FOR") && arm.contains("return;"), "the first click only arms: {arm}");
        assert!(!arm.contains("core.cancel"), "nothing is cancelled on the first click");
        assert!(fire.contains("core.cancel(DownloadId(id))") && fire.contains("close(id)"), "{fire}");
        assert!(CANCEL_ARMED_FOR >= Duration::from_secs(2));
        let o = &code[code.find("fn open_with(").unwrap()..];
        let o = &o[..o.find("\n}\n").unwrap()];
        assert!(o.contains("app::quietly(ProgressWindow::new)"), "{o}");
        let w = include_str!("windows.rs").replace("\r\n", "\n");
        let r = &w[w.find("pub fn keep_on_top(").unwrap()..];
        let r = &r[..r.find("\n}\n").unwrap()];
        assert!(r.contains("SWP_NOACTIVATE") && r.contains("SW_SHOWNOACTIVATE") && r.contains("HWND_TOPMOST") && !r.contains("HWND_NOTOPMOST"), "{r}");
        assert!(!r.contains("SetForegroundWindow"), "a browser's window never asks for the foreground");
        for loc in ["en", "ar", "ar-EG", "fa"] {
            let t = crate::i18n::I18n::new(loc);
            assert_ne!(t.s("progress.cancelAgain"), "progress.cancelAgain", "{loc}");
        }
    }

    #[test]
    fn more_details_expands_in_the_window_and_advanced_settings_opens_properties() {
        // the button's callback toggles the panel here: it opens no other window
        let src = include_str!("progress.rs");
        let start = src.find("pw.win.on_more_details(").expect("More Details is wired");
        let end = start + src[start..].find("pw.win.on_show_networks(").expect("then \"+N\"");
        let body = &src[start..end];
        assert!(!body.contains("open_tool"), "More Details must not open a window: {body}");
        assert!(body.contains("set_details("), "{body}");
        // Advanced Settings is still Properties
        assert!(src.contains("pw.win.on_advanced(move || crate::windows::open_tool(\"properties\", Some(id)));"));
        // the button says what it does next, turns its chevron and says it is expanded
        let ui = include_str!("../ui/progress.slint");
        assert!(ui.contains("text: root.details-open ? I18n.t(\"progress.lessDetails\") : I18n.t(\"progress.moreDetails\")"));
        assert!(ui.contains("expandable: true; expanded: root.details-open;"));
        assert!(ui.contains("icons/chevron-up.svg"));
        // the compact part keeps its height: the panel takes what the window grew by
        assert!(ui.contains("height: root.height - chrome.height - buttons.height - root.details-h;"));
        assert!(ui.contains("max(root.height - root.base-h, min(360px, max(0px, root.height - 368px)))"));
        assert_eq!(DETAILS_MAX, 360.0, "DETAILS_MAX_PX and the .slint's 360px");
        // "+N" opens it at its networks
        assert!(ui.contains("accessible-action-default => { root.show-networks(); }"));
        assert!(ui.contains("public function reveal-networks()"));
    }

    #[test]
    fn the_toggle_gives_back_the_height_the_window_had() {
        let mut d = Details::default();
        assert!(!d.open);
        assert!(d.want(true), "More Details opens");
        assert!(!d.want(true), "\"+N\" on an open panel changes nothing");
        let before = Height { top: 120, client_h: 384, scale_milli: 1000 };
        d.grew(Some(before));
        assert_eq!(d.give_back(false), None, "nothing is given back while it is open");
        assert!(d.want(false), "Less Details closes it");
        assert_eq!(d.give_back(false), Some(before));
        assert_eq!(d.give_back(false), None, "given back once");
        // opened while maximised: the window did not grow, nothing to give back
        assert!(d.want(true));
        d.grew(None);
        assert!(d.want(false));
        assert_eq!(d.give_back(false), None);
        // a growth reported after it closed again is not kept
        d.grew(Some(before));
        assert_eq!(d.give_back(false), None);
    }

    /// Batch 2 review: maximise or restore with More Details open keeps the
    /// rule that collapsing gives the window back its height.
    #[test]
    fn maximise_and_restore_keep_the_collapse_rule() {
        let before = Height { top: 120, client_h: 384, scale_milli: 1000 };
        // (a) grown, then maximised, then Less Details: the height is kept, and given back once restored
        let mut d = Details::default();
        d.want(true);
        d.grew(Some(before));
        d.want(false);
        assert_eq!(d.give_back(true), None, "not while maximised");
        assert_eq!(d.restored(), Restore::GiveBack(before), "the restored window gets its 384 px back");
        assert_eq!(d.restored(), Restore::Nothing, "once");
        // (b) opened while maximised: it grows once the window is restored
        let mut d = Details::default();
        d.want(true);
        d.grew(None);
        assert_eq!(d.restored(), Restore::Grow);
        d.grew(Some(before));
        assert_eq!(d.restored(), Restore::Nothing, "grown now");
        d.want(false);
        assert_eq!(d.give_back(false), Some(before));
        // grown, maximised and restored with the panel open: nothing to do, Less Details gives it back
        let mut d = Details::default();
        d.want(true);
        d.grew(Some(before));
        assert_eq!(d.restored(), Restore::Nothing);
        // re-opened while maximised with a height still owed: it stays owed
        let mut d = Details::default();
        d.want(true);
        d.grew(Some(before));
        d.want(false);
        assert_eq!(d.give_back(true), None);
        d.want(true);
        d.grew(None);
        d.want(false);
        assert_eq!(d.give_back(false), Some(before));
    }

    #[test]
    fn the_window_grows_by_at_most_details_max_and_collapses_to_the_same_height() {
        use crate::window_state::{given_back, grown_keep_top, kept_top};
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let extra = (DETAILS_MAX * scale).round() as u32;
            let client = (384.0 * scale) as u32;
            // room enough: exactly DETAILS_MAX more, the top kept
            let (y, h) = grown_keep_top(100, client, 0, extra, (0, 4000));
            assert_eq!((y, h - client), (100, extra), "scale {scale}");
            // a small monitor: bounded by its work area, the whole window on it
            let (y, h) = grown_keep_top(100, client, 2, extra, (0, client as i32 + 200));
            assert!(h - client <= extra && y >= 0 && y + (h + 2) as i32 <= client as i32 + 200, "scale {scale}: {y} {h}");
            // Less Details: the height and the top it had
            let before = Height { top: 100, client_h: client, scale_milli: crate::windows::milli(scale) };
            assert_eq!(kept_top(before.top, before.client_h, 0, (0, 4000)), 100);
            assert_eq!(given_back(before.top, before.client_h, before.scale_milli, before.scale_milli, 0, Some((0, 4000))), (100, client), "scale {scale}");
            // moved up the screen meanwhile and the monitor is short: the top kept inside it
            assert_eq!(given_back(900, client, before.scale_milli, before.scale_milli, 8, Some((0, 1000))), ((1000 - (client as i32 + 8)).clamp(0, 900), client), "scale {scale}");
            assert_eq!(given_back(120, client, before.scale_milli, before.scale_milli, 0, None), (120, client), "no work area known: the top as it was");
        }
        // grown at 100 % and given back on a 150 % monitor: the same logical height (384), not 256
        assert_eq!(given_back(100, 384, 1000, 1500, 0, None), (100, 576));
        assert_eq!(given_back(100, 576, 1500, 1000, 0, None), (100, 384));
        assert_eq!(given_back(100, 384, 0, 1500, 0, None), (100, 384), "a scale not measured changes nothing");
    }

    #[test]
    fn the_facts_of_a_running_http_download_count_requests_and_sockets_apart() {
        let t = I18n::new("en");
        let (d, vb) = http_running();
        let rows = detail_rows(&d, true, Some(&vb), None, &t);
        assert_eq!(row(&rows, "Downloaded"), t.bytes(2 * MIB));
        assert_eq!(row(&rows, "Remaining"), t.bytes(2 * MIB));
        assert_eq!(row(&rows, "Useful speed"), "3.000 MB/s");
        assert_eq!(row(&rows, "Wire speed"), "4.000 MB/s");
        assert_eq!(row(&rows, "Transfer efficiency"), "75%");
        assert_eq!(row(&rows, "Redundant traffic"), "25%");
        // requests in flight against the target, the one past it closing
        assert_eq!(row(&rows, "Requests in flight (now / target)"), "5 / 4 · 1 closing");
        assert_eq!(row(&rows, "Active segments"), "5");
        // the sockets under them, the transport's own count
        assert_eq!(row(&rows, "Open sockets"), "3 · 1 idle");
        assert_eq!(row(&rows, "Last level change"), "2 → 4 · trying a level · 3 s ago");
        // requests are never called connections here, and nothing of a torrent shows
        assert!(rows.iter().all(|(k, _)| k != &t.s("progress.connections") && k != "Connected peers"), "{rows:?}");
        // at the target: no "closing"; no warm sockets: just the count
        let mut calm = vb.clone();
        calm.active_connections = 4;
        calm.transport = Some(VoltBoostTransport { open: 2, warm: 0 });
        let rows = detail_rows(&d, true, Some(&calm), None, &t);
        assert_eq!(row(&rows, "Requests in flight (now / target)"), "4 / 4");
        assert_eq!(row(&rows, "Open sockets"), "2");
    }

    #[test]
    fn what_the_core_has_not_given_is_a_dash_never_zero() {
        let t = I18n::new("en");
        let (mut d, vb) = http_running();
        // sockets the engine did not count (a single stream, FTP), nothing read yet, no level change
        let mut bare = vb.clone();
        bare.transport = None;
        bare.wire = WireTraffic::default();
        bare.last_change = None;
        let rows = detail_rows(&d, true, Some(&bare), None, &t);
        for label in ["Open sockets", "Transfer efficiency", "Redundant traffic", "Last level change"] {
            assert_eq!(row(&rows, label), "—", "{label}");
        }
        // no Volt Boost telemetry at all (a plain stream): its figures are dashes, the useful speed is still the download's
        let rows = detail_rows(&d, true, None, None, &t);
        assert_eq!(row(&rows, "Useful speed"), "3.000 MB/s");
        for label in ["Wire speed", "Requests in flight (now / target)", "Active segments", "Open sockets"] {
            assert_eq!(row(&rows, label), "—", "{label}");
        }
        // paused: none of a stopped transfer's live figures stays, even with telemetry at hand
        d.state = DownloadState::Paused;
        d.speed_bps = 0;
        assert!(!is_running(&d));
        let rows = detail_rows(&d, false, Some(&vb), None, &t);
        assert_eq!(row(&rows, "Downloaded"), t.bytes(2 * MIB));
        assert!(rows.iter().skip(2).all(|(_, v)| v == "—"), "{rows:?}");
        // no total: what is left is not known
        d.total_bytes = None;
        assert_eq!(row(&detail_rows(&d, false, None, None, &t), "Remaining"), "—");
    }

    #[test]
    fn a_torrents_facts_are_its_swarms() {
        let t = I18n::new("en");
        let d = torrent_summary("downloading", "downloading", 7, 2 * KIB, 5 * MIB, 0);
        let rows = detail_rows(&d, true, None, None, &t);
        assert_eq!(row(&rows, "Upload"), "2.000 KB/s");
        assert_eq!(row(&rows, "Uploaded"), t.bytes(5 * MIB));
        assert_eq!(row(&rows, "Connected peers"), "7");
        // seeds not answered yet: a dash, never 0
        assert_eq!(row(&rows, "Connected seeds"), "—");
        assert_eq!(row(&detail_rows(&d, true, None, Some(3), &t), "Connected seeds"), "3");
        // no request or socket rows for a torrent
        assert!(rows.iter().all(|(k, _)| !k.contains("Requests") && !k.contains("sockets")), "{rows:?}");
        // paused: its swarm's live numbers are dashes
        let mut p = torrent_summary("paused", "downloading", 0, 0, 5 * MIB, 0);
        p.speed_bps = 0;
        let rows = detail_rows(&p, false, None, Some(3), &t);
        assert_eq!((row(&rows, "Upload"), row(&rows, "Connected peers"), row(&rows, "Connected seeds")), ("—", "—", "—"));
    }

    #[test]
    fn the_networks_table_gives_each_network_its_own_speed_share_and_requests() {
        let t = I18n::new("en");
        let mut refused = iface(3, "USB 5G", "mobile", 0, 0, "offline");
        refused.failure = Some("refused".into());
        refused.local_ip = None;
        let p = progress(VoltBoostState::Active, 8 * MIB, vec![iface(1, "Ethernet", "ethernet", 6 * MIB, 5, "healthy"), iface(2, "Wi-Fi", "wifi", 2 * MIB, 3, "healthy"), refused]);
        let rows = network_rows(&participating(true, &nets_of(&p), &t), &t);
        let view: Vec<(&str, &str, &str, &str, &str, &str, &str)> = rows.iter().map(|r| (r.name.as_str(), r.ip.as_str(), r.kind.as_str(), r.state.as_str(), r.speed.as_str(), r.share.as_str(), r.requests.as_str())).collect();
        assert_eq!(
            view,
            vec![
                ("Ethernet", "192.168.1.2", "Ethernet", "Active", "6.000 MB/s", "75%", "5"),
                ("Wi-Fi", "192.168.2.2", "Wi-Fi", "Active", "2.000 MB/s", "25%", "3"),
                // benched: why, in the catalog's words (never the raw engine text), and no share
                ("USB 5G", "", "Mobile broadband", "Server refused requests from this network", "0.000 KB/s", "—", "0"),
            ]
        );
        assert_eq!(rows[2].tone, Tone::Out);
        assert!(rows.iter().all(|r| !r.state.contains("server text")));
        // each network's speed is its own, never the download's total
        assert!(rows.iter().all(|r| r.speed != t.rate(8 * MIB)));
        // a torrent's networks: no request count, and no kind until the adapter list says one
        let rows = network_rows(&nets_of(&torrent(3 * MIB, &[(1, "Ethernet", 2 * MIB), (2, "Wi-Fi", MIB)])), &t);
        assert!(rows.iter().all(|r| r.requests == "—" && r.kind == "—" && r.ip.is_empty()), "{rows:?}");
        assert_eq!(rows.iter().map(|r| r.share.as_str()).collect::<Vec<_>>(), vec!["66%", "33%"]);
        // nothing carrying: no share at all
        let idle = network_rows(&[Net { id: 1, name: "Ethernet".into(), connections: Some(1), ..Default::default() }], &t);
        assert_eq!((idle[0].share.as_str(), idle[0].speed.as_str()), ("—", "0.000 KB/s"));
        // not running: no table rows (the panel shows a dash)
        assert!(network_rows(&participating(false, &nets_of(&p), &t), &t).is_empty());
    }

    #[test]
    fn right_to_left_keeps_the_details_numbers_left_to_right() {
        for lang in ["ar", "fa"] {
            let t = I18n::new(lang);
            let (d, vb) = http_running();
            let rows = detail_rows(&d, true, Some(&vb), None, &t);
            for (label, value) in &rows {
                // the level change is a sentence in the reader's direction, its numbers isolated in it
                if *label == t.s("progress.lastChange") {
                    assert!(value.contains(&t.ltr(&t.num(4.0, 0))), "{lang}: {value:?}");
                } else {
                    assert!(value.starts_with('\u{2066}'), "{lang}: {label} {value:?}");
                }
                // the label is the catalog's, not the English text
                assert!(!label.is_ascii(), "{lang}: {label}");
            }
            let p = progress(VoltBoostState::Active, 8 * MIB, vec![iface(1, "Ethernet", "ethernet", 6 * MIB, 5, "healthy"), iface(2, "Wi-Fi", "wifi", 2 * MIB, 3, "healthy")]);
            for r in network_rows(&participating(true, &nets_of(&p), &t), &t) {
                for v in [&r.ip, &r.speed, &r.share, &r.requests] {
                    assert!(v.starts_with('\u{2066}') && v.ends_with('\u{2069}'), "{lang}: {v:?}");
                }
                assert!(!r.state.is_ascii() && !r.kind.is_empty(), "{lang}: {r:?}");
            }
        }
    }

    // ── RC2 issues 04 and 11: the Core's history, timing and scan ──

    use voltget_app_api::{LinkRate, ThroughputPoint};

    fn details_of(d: &DownloadSummary, extra: serde_json::Value) -> DownloadDetails {
        let mut v = serde_json::json!({
            "summary": d, "final_url": null, "content_type": null, "range_capable": true, "segmentation_note": null,
            "validator": null, "resumed_bytes": 0, "sha256": null, "per_interface": [], "multi_link_active": false,
            "multi_link_reason": null
        });
        for (k, x) in extra.as_object().expect("an object") {
            v[k] = x.clone();
        }
        serde_json::from_value(v).expect("details")
    }

    #[test]
    fn a_window_opened_late_starts_from_the_cores_history() {
        let now_ms = 1_700_000_100_000;
        let point = |ago_ms: u64, bps: u64, links: &[(u32, u64)]| ThroughputPoint {
            at_unix_ms: now_ms - ago_ms,
            speed_bps: bps,
            links: links.iter().map(|(id, s)| LinkRate { interface_id: *id, speed_bps: *s }).collect(),
        };
        // out of order, as a reader must not rely on: oldest first once mapped
        let points = vec![point(1000, 9, &[(1, 6), (2, 3)]), point(3000, 7, &[(1, 7)]), point(2000, 8, &[])];
        let s = history_samples(&points, now_ms, 100.0, None);
        assert_eq!(s.iter().map(|x| x.at).collect::<Vec<_>>(), vec![97.0, 98.0, 99.0]);
        assert_eq!(s.iter().map(|x| x.speed).collect::<Vec<_>>(), vec![7.0, 8.0, 9.0]);
        // each network keeps its own speed by its id; a point without links names none
        assert_eq!(s[2].nets, vec![(1, 6.0), (2, 3.0)]);
        assert!(s[1].nets.is_empty());
        // the Core keeps no upload history: none is made up
        assert!(s.iter().all(|x| x.up.is_none()));
        // only up to where the window's own samples begin (half a second before)
        let s = history_samples(&points, now_ms, 100.0, Some(98.4));
        assert_eq!(s.iter().map(|x| x.at).collect::<Vec<_>>(), vec![97.0]);
        assert!(history_samples(&[], now_ms, 100.0, None).is_empty());
        // its networks' lines follow their ids through the history, as through live samples
        let s = history_samples(&points, now_ms, 100.0, None);
        let run: Vec<&Sample> = s.iter().collect();
        assert_eq!(series(&run, 1).iter().map(|p| p.1).collect::<Vec<_>>(), vec![7.0, 6.0]);
        // put in front of what the window has measured since it opened (batch 2 review: tested
        // as it runs, not by its source text)
        let own = Sample { at: 99.4, speed: 5.0, up: None, nets: vec![(1, 5.0)] };
        let mut samples: VecDeque<Sample> = VecDeque::from([own.clone()]);
        assert!(seed_history(&mut samples, &points, now_ms, 100.0));
        assert_eq!(samples.iter().map(|x| x.at).collect::<Vec<_>>(), vec![97.0, 98.0, 99.4], "the 99.0 point is within half a second of its own first (99.4)");
        assert_eq!(samples.back().map(|x| x.speed), Some(5.0));
        // nothing to add: the graph is not drawn again for it
        let mut samples: VecDeque<Sample> = VecDeque::from([own]);
        assert!(!seed_history(&mut samples, &[], now_ms, 100.0));
        assert_eq!(samples.len(), 1);
    }

    #[test]
    fn completed_in_is_the_cores_transfer_time_never_the_windows() {
        let t = I18n::new("en");
        let mut d = torrent_summary("completed", "complete", 0, 0, 0, 0);
        d.torrent = None;
        // the owner's 24 s (issue 11): the Core's own transfer_millis, whole seconds
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400 }));
        assert_eq!(completed_in(Some(&x), &t).as_deref(), Some("Completed in 0:24"));
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_600 }));
        assert_eq!(completed_in(Some(&x), &t).as_deref(), Some("Completed in 0:25"));
        // under a second: at least one
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 300 }));
        assert_eq!(completed_in(Some(&x), &t).as_deref(), Some("Completed in 0:01"));
        // past the 99 hours of the clock: still said
        let x = details_of(&d, serde_json::json!({ "transfer_millis": (100 * 3600 + 120) * 1000 }));
        assert!(completed_in(Some(&x), &t).is_some_and(|s| s.contains("100")));
        // no timing from the Core, or no answer: nothing, never a made-up time
        assert_eq!(completed_in(Some(&details_of(&d, serde_json::json!({}))), &t), None);
        assert_eq!(completed_in(None, &t), None);
        // right to left: the time isolated in the sentence
        let ar = I18n::new("ar");
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400 }));
        assert!(completed_in(Some(&x), &ar).is_some_and(|s| s.contains("\u{2066}0:24\u{2069}")));
        // one rounding with Properties' Time transferring (batch 2 review): 300 ms is 0:01 in both
        assert_eq!((whole_secs(0), whole_secs(300), whole_secs(1_499), whole_secs(1_500), whole_secs(24_400)), (0, 1, 1, 2, 24));
        // past the 99 hours, right to left: the sentence in the page's direction, its numbers isolated
        let x = details_of(&d, serde_json::json!({ "transfer_millis": (100 * 3600 + 120) * 1000 }));
        for code in ["ar", "fa"] {
            let t = I18n::new(code);
            let s = completed_in(Some(&x), &t).expect("a time");
            assert!(s.contains(&t.ltr(&t.num(100.0, 0))) && s.contains(&t.ltr(&t.num(2.0, 0))), "{code}: {s:?}");
            let long = span_ltr(100 * 3600 + 120, &t);
            assert_eq!(long, t.t("duration.hm", &[("h", t.ltr(&t.num(100.0, 0)).into()), ("m", t.ltr(&t.num(2.0, 0)).into())]), "{code}: no isolate around the sentence");
            assert_eq!(span_ltr(24, &t), t.ltr("0:24"), "{code}: the clock is one left-to-right run");
        }
    }

    #[test]
    fn completed_in_leaves_the_finishing_out_and_names_it_after() {
        // RC2 issue 11: 2 s of transfer, then 11 s saving to a slow disk
        let t = I18n::new("en");
        let mut d = torrent_summary("completed", "complete", 0, 0, 0, 0);
        d.torrent = None;
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400, "finishing_millis": 11_400 }));
        assert_eq!(completed_in(Some(&x), &t).as_deref(), Some("Completed in 0:24, plus 0:11 finishing"));
        // under a second of finishing: not worth the words
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400, "finishing_millis": 999 }));
        assert_eq!(completed_in(Some(&x), &t).as_deref(), Some("Completed in 0:24"));
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400, "finishing_millis": 1_000 }));
        assert_eq!(completed_in(Some(&x), &t).as_deref(), Some("Completed in 0:24, plus 0:01 finishing"));
        // not measured (a torrent, a record from before): nothing about it, never 0
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400 }));
        assert_eq!(completed_in(Some(&x), &t).as_deref(), Some("Completed in 0:24"));
        // a finishing alone is no transfer time
        assert_eq!(completed_in(Some(&details_of(&d, serde_json::json!({ "finishing_millis": 5_000 }))), &t), None);
        // right to left: both times isolated in the sentence
        let ar = I18n::new("ar");
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400, "finishing_millis": 11_400 }));
        let s = completed_in(Some(&x), &ar).expect("a time");
        assert!(s.contains("\u{2066}0:24\u{2069}") && s.contains("\u{2066}0:11\u{2069}"), "{s:?}");
    }

    #[test]
    fn a_finishing_download_shows_no_speed_networks_or_time_left() {
        // RC2 issue 11: every byte is in and the Core saves, checks and publishes it
        // (Verifying): the window says so, and never the last speed, frozen
        let t = I18n::new("en");
        let (mut d, _) = http_running();
        d.state = DownloadState::Verifying;
        d.downloaded_bytes = d.total_bytes.expect("a size");
        d.eta_seconds = None;
        assert!(is_running(&d), "it still runs: Pause and Cancel stay");
        assert!(!is_transferring(&d), "but transfers nothing");
        let label = model::status_of(&d, None).def().label;
        assert_eq!(t.s(label), "Verifying");
        assert_eq!(left_line(&d, is_transferring(&d), label, &t), "Verifying", "no time left to calculate");
        // a speed a late summary still carries is not shown
        d.speed_bps = 3 * MIB;
        let f = figures(&d, is_transferring(&d), 4, &t);
        assert_eq!((f.start.1.as_str(), f.end.1.as_str()), ("—", "—"));
        // no network is said to carry it
        let p = progress(VoltBoostState::Active, 0, vec![iface(1, "Ethernet", "ethernet", 0, 0, "healthy")]);
        let mut nets = nets_of(&p);
        nets[0].bytes = 4096;
        assert!(participating(is_transferring(&d), &nets, &t).is_empty());
        // while it transfers: the time left, or Calculating until the Core has one
        d.state = DownloadState::Downloading;
        assert!(is_transferring(&d));
        assert_eq!(left_line(&d, true, label, &t), "Calculating…");
        d.eta_seconds = Some(5);
        assert_ne!(left_line(&d, true, label, &t), "Calculating…");
        // the update uses the transfer, not the run, for all of these
        let src = include_str!("progress.rs");
        let body = &src[src.find("fn update(pw: &Pw, d: &DownloadSummary)").expect("update")..];
        let body = &body[..body.find("\n}").expect("its end")];
        for needle in ["figures(d, transferring,", "participating(transferring,", "left_line(d, transferring,", "if !transferring {"] {
            assert!(body.contains(needle), "{needle}");
        }
    }

    /// Batch 2 review: More Details also has the read-only speed limit, and
    /// for an HTTP download whether it can resume and how often it was
    /// retried; its Files lists the download's file or a torrent's files.
    #[test]
    fn more_details_has_the_limit_resume_retries_and_files() {
        let t = I18n::new("en");
        let (mut d, vb) = http_running();
        d.limit_bps = Some(512 * 1024);
        let rows = panel_rows(&d, true, Some(&vb), None, None, &t);
        assert_eq!(rows[2].0, "Speed limit", "after what is in and what is left: {rows:?}");
        assert_eq!(row(&rows, "Resume"), "—", "not known before the server was asked");
        assert_eq!(row(&rows, "Retries"), "0");
        let mut x = details_of(&d, serde_json::json!({ "final_url": "https://example.com/a.iso", "range_capable": true }));
        assert_eq!(row(&panel_rows(&d, true, Some(&vb), None, Some(&x), &t), "Resume"), "Supported");
        x.range_capable = false;
        assert_eq!(row(&panel_rows(&d, true, Some(&vb), None, Some(&x), &t), "Resume"), "Not supported by this server");
        d.restarts_on_resume = true;
        assert_eq!(row(&panel_rows(&d, true, Some(&vb), None, Some(&x), &t), "Resume"), t.s("progress.resumeRestarts"));
        d.retry = Some(serde_json::from_value(serde_json::json!({ "attempt": 3, "next_at_unix_ms": null })).unwrap());
        assert_eq!(row(&panel_rows(&d, true, Some(&vb), None, None, &t), "Retries"), "2");
        d.limit_bps = None;
        assert_eq!(row(&panel_rows(&d, true, Some(&vb), None, None, &t), "Speed limit"), t.s("speed.unlimited"));
        // a torrent: the limit after its swarm's facts, no resume or retries rows
        let tor = torrent_summary("downloading", "downloading", 4, 0, 0, 0);
        let rows = panel_rows(&tor, true, None, Some(2), None, &t);
        assert_eq!(rows.last().map(|r| r.0.as_str()), Some("Speed limit"));
        assert!(!rows.iter().any(|r| r.0 == "Resume" || r.0 == "Retries"), "{rows:?}");
        // Files: the one file of an HTTP download, with its size and how much is in
        let (files, count) = file_rows(&http_running().0, None, &t);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "debian.iso");
        assert_eq!(files[0].1, format!("{} · {}", t.bytes(4 * MIB), t.percent(0.5)));
        assert_eq!(count, "", "no count for one file");
        // a torrent's from the Core's details; none known yet: none listed
        assert!(file_rows(&tor, None, &t).0.is_empty());
        let x = details_of(&tor, serde_json::json!({ "torrent": { "info_hash": "abc",
            "files": [ { "index": 0, "path": "a/one.bin", "length": 100, "selected": true, "downloaded_bytes": 25 },
                       { "index": 1, "path": "a/two.bin", "length": 300, "selected": true, "downloaded_bytes": 300 } ],
            "trackers": [], "total_bytes": 400, "piece_length": 16384, "uploaded_bytes": 0 } }));
        let (files, count) = file_rows(&tor, Some(&x), &t);
        assert_eq!(files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), vec!["a/one.bin", "a/two.bin"]);
        assert!(files[0].1.contains(&t.percent(0.25)) && files[1].1.contains(&t.percent(1.0)), "{files:?}");
        assert_eq!(count, "(2)");
    }

    /// Batch 2 review: a level change for a reason this build does not know
    /// is said in the reader's language, never as the engine's own token.
    #[test]
    fn an_unknown_reason_is_a_word_in_the_readers_language() {
        for code in crate::i18n::SUPPORTED.iter().copied() {
            let t = I18n::new(code);
            let s = last_change(&VoltBoostChange { from: 2, to: 4, reason: "pace".into(), ago_ms: 1000 }, &t);
            assert!(!s.contains("pace"), "{code}: {s}");
            assert!(s.contains(&t.s("progress.reason.other")), "{code}: {s}");
            assert!(t.has("progress.reason.other") && t.s("progress.reason.other") != "progress.reason.other", "{code}");
        }
    }

    /// Batch 2 review: with a point about once a second, every second of a
    /// transfer that ran has its bar, also when the points drift to 1.25 s
    /// apart; a second with nothing measured within reach is still empty.
    #[test]
    fn the_activity_bars_have_no_false_gaps_at_a_quarter_second_drift() {
        let s = |at: f64, v: f64| Sample { at, speed: v, up: None, nets: Vec::new() };
        // points 1.25 s apart (each one 250 ms event late), full speed throughout
        let points: Vec<Sample> = (0..17).map(|k| s(100.0 + k as f64 * 1.25, 5.0)).collect();
        let last = points.last().unwrap().at;
        let (normal, hot, empty) = bars(points.iter(), last, |s| Some(s.speed));
        assert!(empty.is_empty(), "no second without a bar: {empty}");
        assert_eq!(hot.matches('M').count() + normal.matches('M').count(), BAR_COUNT);
        // a real gap of three seconds stays one
        let mut gap: Vec<Sample> = (0..8).map(|k| s(100.0 + k as f64, 5.0)).collect();
        gap.extend((11..20).map(|k| s(100.0 + k as f64, 5.0)));
        let last = gap.last().unwrap().at;
        let (_, _, empty) = bars(gap.iter(), last, |s| Some(s.speed));
        assert_eq!(empty.matches('M').count(), 3, "the three seconds of the stall");
        // an upload not measured is no bar, never a zero
        let (n, h, e) = bars(gap.iter(), last, |_| None);
        assert!(n.is_empty() && h.is_empty() && e.matches('M').count() == BAR_COUNT);
    }

    /// Batch 2 review: the graph holds every line it draws inside the plot,
    /// and no network reads above the download's own figure.
    #[test]
    fn network_lines_stay_inside_the_plot_and_under_the_total() {
        let s = Sample { at: 0.0, speed: 40.0, up: None, nets: vec![(1, 90.0), (2, 10.0), (3, 500.0)] };
        let value: fn(&Sample) -> f64 = |s| s.speed;
        assert_eq!(graph_peak(&s, value, &[1, 2]), 90.0, "the axis is sized for the network drawn above the total");
        assert_eq!(graph_peak(&s, value, &[2]), 40.0);
        assert_eq!(graph_peak(&s, value, &[]), 40.0, "a network not drawn does not size it");
        // a value above the axis top is drawn at the top, never above it; none below the floor
        assert_eq!(plot_y(200.0, 100.0, 120.0, 6.0), 6.0);
        assert_eq!(plot_y(-5.0, 100.0, 120.0, 6.0), 114.0);
        assert_eq!(plot_y(50.0, 100.0, 120.0, 6.0), 60.0);
        assert_eq!(plot_y(50.0, 0.0, 120.0, 6.0), 114.0);
        let speeds = |nets: &[Net]| nets.iter().map(|n| n.speed).collect::<Vec<_>>();
        let mut nets = vec![Net { id: 1, speed: 90, ..Default::default() }, Net { id: 2, speed: 10, ..Default::default() }];
        cap_nets(&mut nets, 40);
        assert_eq!(speeds(&nets), vec![36, 4], "scaled in proportion");
        cap_nets(&mut nets, 0);
        assert_eq!(nets[0].speed, 36, "no figure yet: nothing to hold them to");
        // batch 3 review: none above the total alone, yet together above it
        let mut nets = vec![Net { id: 1, speed: 30, ..Default::default() }, Net { id: 2, speed: 30, ..Default::default() }];
        cap_nets(&mut nets, 40);
        assert_eq!(speeds(&nets), vec![20, 20]);
        assert!(nets.iter().map(|n| n.speed).sum::<u64>() <= 40, "the parts never read above the whole");
        // under the total: as measured
        let mut nets = vec![Net { id: 1, speed: 25, ..Default::default() }, Net { id: 2, speed: 10, ..Default::default() }];
        cap_nets(&mut nets, 40);
        assert_eq!(speeds(&nets), vec![25, 10]);
    }

    /// Batch 3 review: a minimise is reported as "not maximised"; it is not a
    /// restore, neither while maximised nor after.
    #[test]
    fn a_minimise_is_not_a_restore_from_maximised() {
        let was = Cell::new(false);
        assert!(!left_max(&was, false, false), "normal to normal");
        assert!(!left_max(&was, true, false), "maximised");
        assert!(!left_max(&was, false, true), "minimised while maximised: passed over");
        assert!(was.get(), "it is still the maximised window");
        assert!(!left_max(&was, true, false), "shown maximised again: no restore");
        assert!(left_max(&was, false, false), "restored from maximised");
        assert!(!left_max(&was, false, false), "once");
        // minimised and shown again as a normal window
        assert!(!left_max(&was, false, true));
        assert!(!left_max(&was, false, false));
        // maximised, minimised, then shown as a normal window: that is the restore
        assert!(!left_max(&was, true, false));
        assert!(!left_max(&was, false, true));
        assert!(left_max(&was, false, false));
    }

    #[test]
    fn the_completion_windows_scan_line_is_the_downloads_own() {
        let t = I18n::new("en");
        let mut d = torrent_summary("completed", "complete", 0, 0, 0, 0);
        d.torrent = None;
        let with = |d: &mut DownloadSummary, scan: serde_json::Value| d.scan = serde_json::from_value(scan).ok();
        with(&mut d, serde_json::json!({ "state": "clean", "scanner": "Microsoft Defender" }));
        assert_eq!(scan_line(&d, Some(true), &t), ScanLine { text: "No threats detected".into(), sub: String::new(), tone: 3, can_open: true });
        with(&mut d, serde_json::json!({ "state": "scanning" }));
        let s = scan_line(&d, Some(true), &t);
        assert_eq!((s.text.as_str(), s.tone, s.can_open), ("Scanning for threats…", 0, false));
        // no verdict: says so and why
        with(&mut d, serde_json::json!({ "state": "failed", "fault": "access_denied" }));
        let s = scan_line(&d, Some(true), &t);
        assert_eq!((s.text.as_str(), s.sub.as_str(), s.tone, s.can_open), ("Couldn't scan this file", "The scanner wasn't allowed to read the file.", 1, true));
        with(&mut d, serde_json::json!({ "state": "unavailable" }));
        assert_eq!(scan_line(&d, Some(true), &t).text, "Not scanned: no supported scanner is available");
        with(&mut d, serde_json::json!({ "state": "cancelled" }));
        assert_eq!(scan_line(&d, Some(true), &t).text, "Not scanned");
        // a threat: its name (the scanner's own), what happened to it, and no Open
        with(&mut d, serde_json::json!({ "state": "threat", "threat": "Trojan:Win32/X", "removed": true }));
        let s = scan_line(&d, Some(true), &t);
        assert_eq!((s.text.as_str(), s.tone, s.can_open), ("Threat detected", 2, false));
        let who = if cfg!(windows) { "Windows Security" } else { "The scanner" };
        assert_eq!(s.sub, format!("Trojan:Win32/X · {who} has removed or quarantined it."));
        // no record: "Not scanned" when scanning is off; nothing yet when it is on or not known
        d.scan = None;
        assert_eq!(scan_line(&d, Some(false), &t).text, "Not scanned");
        assert_eq!(scan_line(&d, Some(true), &t).text, "");
        assert_eq!(scan_line(&d, None, &t).text, "");
        assert!(scan_line(&d, None, &t).can_open);
        // the window no longer writes a fixed verdict
        let src = include_str!("progress.rs");
        assert!(!src.contains(&["set_scan(t.s(\"scan.", "notScanned\")"].concat()));
        // right to left: the threat's name keeps its own direction
        with(&mut d, serde_json::json!({ "state": "threat", "threat": "EICAR" }));
        assert_eq!(scan_line(&d, Some(true), &I18n::new("fa")).sub, "\u{2066}EICAR\u{2069}");
    }

    // ── RC2 issue 11: the graph draws what was measured, at a steady scale ──

    /// The y of a cubic piece at `t`.
    fn piece_y(p: &[(f64, f64); 4], t: f64) -> f64 {
        let u = 1.0 - t;
        u * u * u * p[0].1 + 3.0 * u * u * t * p[1].1 + 3.0 * u * t * t * p[2].1 + t * t * t * p[3].1
    }

    #[test]
    fn the_line_never_overshoots_the_points_it_joins() {
        // a stall and a burst (y as pixels: 100 is 0 B/s, 10 the top), and a jagged run
        let inputs: Vec<Vec<(f64, f64)>> = vec![
            vec![(0.0, 50.0), (10.0, 50.0), (20.0, 100.0), (30.0, 100.0), (40.0, 10.0), (50.0, 10.0), (60.0, 50.0)],
            (0..40).map(|i| (i as f64 * 7.5, [90.0, 12.0, 100.0, 40.0, 41.0, 99.0, 10.0, 70.0][i % 8])).collect(),
            vec![(0.0, 30.0), (5.0, 80.0)],
        ];
        for pts in inputs {
            let pieces = curve_pieces(&pts);
            assert_eq!(pieces.len(), pts.len() - 1);
            let (lo, hi) = pts.iter().fold((f64::MAX, f64::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
            for (i, piece) in pieces.iter().enumerate() {
                let (a, b) = (pts[i].1.min(pts[i + 1].1), pts[i].1.max(pts[i + 1].1));
                // it passes through the measured points
                assert_eq!((piece[0], piece[3]), (pts[i], pts[i + 1]));
                // between two points, nothing beyond them: no dip under 0, no peak over the highest
                for k in 0..=100 {
                    let y = piece_y(piece, k as f64 / 100.0);
                    assert!(y >= a - 1e-9 && y <= b + 1e-9, "piece {i} at {k}: {y} outside {a}..{b}");
                    assert!(y >= lo - 1e-9 && y <= hi + 1e-9);
                }
                // and x keeps moving forward
                assert!(piece[0].0 <= piece[1].0 && piece[1].0 <= piece[2].0 && piece[2].0 <= piece[3].0);
            }
        }
        // the path: one move, then one cubic per piece; nothing for a single point
        let d = curve(&[(0.0, 50.0), (10.0, 20.0), (20.0, 30.0)]);
        assert!(d.starts_with("M0.0,50.0 C"), "{d}");
        assert_eq!(d.matches(" C").count(), 2);
        assert!(curve(&[(1.0, 1.0)]).is_empty());
        // the old spline is gone from the window
        assert!(!include_str!("progress.rs").contains(&["fn smo", "oth("].concat()));
    }

    #[test]
    fn the_axis_grows_at_once_and_shrinks_only_after_a_held_lull() {
        const M: f64 = 1024.0 * 1024.0;
        // round values: 1 to 10 times a power of ten of MB/s
        assert_eq!(nice(2.0 * M), 2.0 * M);
        assert_eq!(nice(2.3 * M), 3.0 * M);
        assert_eq!(nice(11.5 * M), 20.0 * M);
        assert!((nice(0.25 * M) - 0.3 * M).abs() < 1.0);
        let mut a = Axis::default();
        assert_eq!(a.next(0.0, 0.0), AXIS_FLOOR);
        // a burst: up at once, above it with room
        assert_eq!(a.next(40.0 * M, 1.0), 50.0 * M);
        // a dip to half and less, for less than the hold: the scale stays
        for s in 2..9 {
            assert_eq!(a.next(10.0 * M, s as f64), 50.0 * M, "at {s} s");
        }
        // back up in between: the wait starts again
        assert_eq!(a.next(30.0 * M, 9.0), 50.0 * M);
        assert_eq!(a.next(10.0 * M, 10.0), 50.0 * M);
        assert_eq!(a.next(10.0 * M, 17.0), 50.0 * M);
        // held for the whole wait: one halving, then the same wait before the next
        assert_eq!(a.next(10.0 * M, 18.0), 30.0 * M);
        assert_eq!(a.next(10.0 * M, 20.0), 30.0 * M);
        assert_eq!(a.next(5.0 * M, 26.0), 20.0 * M);
        // never below what the line needs
        assert_eq!(a.next(10.0 * M, 40.0), 20.0 * M);
        assert_eq!(a.next(8.0 * M, 60.0), 20.0 * M);
        // a stall (nothing measured on the graph) leaves the scale as it is
        assert_eq!(a.next(0.0, 100.0), 20.0 * M);
        // the axis is labelled in the one speed format
        assert_eq!(I18n::new("en").rate3(20.0 * M), "20.000 MB/s");
    }

    #[test]
    fn the_graph_takes_one_point_a_second_and_draws_only_when_it_changed() {
        // events every 250 ms: a point at the first, then one a second
        let mut last: Option<f64> = None;
        let mut taken = Vec::new();
        for k in 0..20 {
            let at = 10.0 + k as f64 * 0.25;
            if point_due(last, at) {
                taken.push(at);
                last = Some(at);
            }
        }
        assert_eq!(taken, vec![10.0, 11.0, 12.0, 13.0, 14.0]);
        // a key the window was drawn for is not drawn again
        let slot = RefCell::new(None);
        let key = |points| GraphKey { points, size: (600, 200), seeding: false, torrent: false, lines: vec![1], locale: "en" };
        assert!(due(&slot, key(1)));
        assert!(!due(&slot, key(1)));
        assert!(due(&slot, key(2)));
        // the wings: made from their boxes alone, the same for the same boxes, none before layout
        let boxes = WingBoxes { hero: (520.0, 120.0), rail: None, sf: (20.0, 160.0, 20.0, 80.0), ef: (360.0, 500.0, 80.0), mark: (217.0, 45.0, 86.0, 71.0), rtl: false };
        assert_eq!(wing_paths(&boxes).len(), 18);
        assert!(wing_paths(&boxes) == wing_paths(&boxes));
        assert!(wing_paths(&WingBoxes::default()).is_empty());
        let wings_slot = RefCell::new(None);
        assert!(due(&wings_slot, boxes.clone()));
        assert!(!due(&wings_slot, boxes.clone()));
        assert!(due(&wings_slot, WingBoxes { rtl: true, ..boxes }));
        // update() asks before it draws either
        let src = include_str!("progress.rs");
        let body = &src[src.find("fn update(pw: &Pw, d: &DownloadSummary)").expect("update")..];
        let body = &body[..body.find("\n}\n").or_else(|| body.find("\r\n}\r\n")).expect("its end")];
        assert!(body.contains("wings(pw);") && !body.contains("set_wing_paths("), "{body}");
    }

    #[test]
    fn the_window_shows_the_stores_speed_not_the_cores_window() {
        let t = I18n::new("en");
        let mut d = http_running().0;
        d.speed_bps = 5 * 1024 * 1024;
        // the event carries the Core's 3 s figure; the store already holds the shown one
        let mut p = progress(VoltBoostState::Active, 9 * 1024 * 1024, vec![]);
        p.id = d.id;
        let m = merged(d.clone(), &p);
        assert_eq!(m.speed_bps, 5 * 1024 * 1024);
        assert_eq!(figures(&m, true, 0, &t).start.1, "5.000 MB/s");
    }

    /// Round 97 (G12, seen on screen): the summary the window holds was read at
    /// the last state change, while Probing ("Resolving..."). Each progress event
    /// carries the source as it is now; the window shows that, not "Resolving..."
    /// under a download at 69 %.
    #[test]
    fn a_running_downloads_source_is_the_progress_events() {
        let t = I18n::new("en");
        let mut d = http_running().0;
        d.source = serde_json::from_value(serde_json::json!({ "origin": "address", "health": "resolving" })).expect("a source");
        let mut p = progress(VoltBoostState::Active, 1024 * 1024, vec![]);
        p.id = d.id;
        p.source = Some(serde_json::from_value(serde_json::json!({ "origin": "address", "health": "verified" })).expect("a source"));
        let shown = model::source_view(&merged(d.clone(), &p), &t);
        assert_eq!(shown.long, t.s("source.health.verified"), "the window still shows the source as it was while Probing");
        // an event that says nothing of its source leaves the summary's
        p.source = None;
        assert_eq!(model::source_view(&merged(d, &p), &t).long, t.s("source.health.resolving"));
    }

    /// A-03: a download is known as a live recording from its progress events (the summary was read while Probing,
    /// before anything was recorded). It has no size to reach, whatever was read before (the playlist's own).
    #[test]
    fn a_live_recording_is_known_from_its_progress_events() {
        let mut d = http_running().0;
        d.total_bytes = Some(1_200);
        let mut p = progress(VoltBoostState::Active, MIB, vec![]);
        p.id = d.id;
        p.capture = Some(serde_json::from_value(serde_json::json!({ "captured_secs": 12.5, "segments": 3 })).expect("a capture"));
        let live = merged(d.clone(), &p);
        assert!(live.capture.is_some_and(|c| c.segments == 3 && c.end.is_none()), "the window does not know that it records: {:?}", live.capture);
        assert_eq!(live.total_bytes, None);
        // an event that says nothing of a capture changes nothing about it
        p.capture = None;
        assert!(merged(live, &p).capture.is_some());
        let plain = merged(d, &p);
        assert_eq!((plain.capture.is_none(), plain.total_bytes), (true, Some(1_200)));
    }

    /// A-03: Stop and Keep ends the recording in the Core and nothing else: it neither cancels nor pauses, and the
    /// window stays until the Core says Completed.
    #[test]
    fn stop_and_keep_ends_the_recording_and_never_discards_it() {
        let src = include_str!("progress.rs").replace("\r\n", "\n");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        let c = &code[code.find("pw.win.on_stop_keep(").expect("the window answers Stop and Keep")..];
        let c = &c[..c.find("\n    });\n").unwrap()];
        assert!(c.contains("core.stop_capture(DownloadId(id)).await"), "{c}");
        assert!(!c.contains("core.cancel(") && !c.contains("pausing::") && !c.contains("close(id)"), "{c}");
    }

    /// Round 98 (O13): never set, the window closes after the seconds Options shows.
    #[test]
    fn the_close_seconds_never_set_are_the_ones_options_shows() {
        assert_eq!(completion_close_seconds(None), 5);
        assert_eq!(Some(completion_close_seconds(None)), crate::options::default_pref("completionCloseSeconds").as_i64());
        let v = |n: i64| serde_json::Value::from(n);
        assert_eq!((completion_close_seconds(Some(&v(20))), completion_close_seconds(Some(&v(1))), completion_close_seconds(Some(&v(600)))), (20, 3, 60));
    }
}
