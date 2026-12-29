// SPDX-License-Identifier: AGPL-3.0-only
//! Every command, as `model/commands.ts` defines it: its label, shortcut,
//! danger and what it needs of the selection, and the per-status command sets
//! of `model/status.ts`. Menus, the row menu, the toolbar and the keyboard read
//! these, so they agree with each other as they do in the WebView2 build.

use voltget_app_api::{DownloadState, DownloadSummary};

use crate::i18n::I18n;
use crate::model::{self, Status};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sel {
    Each,
    One,
    None,
}

#[derive(Clone, Copy)]
pub struct Shortcut {
    pub key: &'static str,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub table: bool,
}

const fn sc(key: &'static str, ctrl: bool, shift: bool, alt: bool, table: bool) -> Option<Shortcut> {
    Some(Shortcut { key, ctrl, shift, alt, table })
}

pub struct Def {
    pub id: &'static str,
    pub label: &'static str,
    pub shortcut: Option<Shortcut>,
    pub sel: Sel,
    pub danger: bool,
}

const fn d(id: &'static str, label: &'static str, shortcut: Option<Shortcut>, sel: Sel, danger: bool) -> Def {
    Def { id, label, shortcut, sel, danger }
}

pub const COMMANDS: &[Def] = &[
    d("add", "menu.addUrl", sc("n", true, false, false, false), Sel::None, false),
    d("batch", "menu.addBatch", sc("b", true, false, false, false), Sel::None, false),
    d("torrent", "menu.addTorrent", sc("t", true, false, false, false), Sel::None, false),
    d("importUrls", "menu.importUrls", None, Sel::None, false),
    d("exportUrls", "menu.exportUrls", None, Sel::None, false),
    d("resume", "menu.resume", None, Sel::Each, false),
    d("retryNow", "menu.retryNow", None, Sel::Each, false),
    d("pause", "menu.pause", None, Sel::Each, false),
    d("stopKeep", "progress.stopKeep", None, Sel::Each, false),
    d("togglePause", "shortcuts.toggle", sc(" ", false, false, false, true), Sel::Each, false),
    d("cancel", "menu.cancel", None, Sel::Each, true),
    d("redownload", "menu.redownload", None, Sel::One, false),
    d("refreshAddress", "menu.refreshAddress", None, Sel::One, false),
    d("open", "menu.open", None, Sel::One, false),
    d("openFolder", "menu.openFolder", None, Sel::One, false),
    d("showProgress", "menu.showProgress", None, Sel::One, false),
    d("preview", "menu.preview", None, Sel::One, false),
    d("extract", "menu.extract", None, Sel::Each, false),
    d("stopExtract", "menu.stopExtract", None, Sel::Each, false),
    d("exportTo", "menu.exportTo", None, Sel::Each, false),
    d("rescan", "menu.rescan", None, Sel::Each, false),
    d("seed", "menu.seed", None, Sel::Each, false),
    d("stopSeeding", "menu.stopSeeding", None, Sel::Each, false),
    d("recheck", "menu.recheck", None, Sel::Each, false),
    d("cancelScan", "menu.cancelScan", None, Sel::Each, false),
    d("copyUrl", "menu.copyUrl", None, Sel::Each, false),
    d("copyPath", "menu.copyPath", None, Sel::Each, false),
    d("properties", "menu.properties", sc("Enter", false, false, true, true), Sel::One, false),
    d("remove", "menu.remove", sc("Delete", false, false, false, true), Sel::Each, false),
    d("removeDelete", "menu.removeDelete", sc("Delete", false, true, false, true), Sel::Each, true),
    d("useMetered", "menu.useMetered", None, Sel::Each, false),
    d("moveTop", "menu.moveTop", None, Sel::Each, false),
    d("moveBottom", "menu.moveBottom", None, Sel::Each, false),
    d("moveToQueue", "menu.moveToQueue", None, Sel::Each, false),
    d("setCategory", "menu.category", None, Sel::Each, false),
    d("tags", "menu.tags", None, Sel::Each, false),
    d("setPriority", "priority.label", None, Sel::Each, false),
    d("setSpeedLimit", "menu.speedLimit", None, Sel::Each, false),
    d("resumeAll", "menu.resumeAll", None, Sel::None, false),
    d("pauseAll", "menu.pauseAll", None, Sel::None, false),
    d("cancelAll", "menu.cancelAll", None, Sel::None, true),
    d("removeCompleted", "menu.removeCompleted", None, Sel::None, false),
    d("setGlobalLimit", "menu.speedLimit", None, Sel::None, false),
    d("scheduler", "menu.scheduler", None, Sel::None, false),
    d("queues", "menu.queueManager", None, Sel::None, false),
    d("cloud", "cloud.menu", None, Sel::None, false),
    d("torrentSettings", "menu.torrentSettings", None, Sel::None, false),
    d("browser", "menu.browserIntegration", None, Sel::None, false),
    d("network", "menu.networkInspector", None, Sel::None, false),
    d("watches", "menu.watches", None, Sel::None, false),
    d("rssFeeds", "menu.rssFeeds", None, Sel::None, false),
    d("createTorrent", "menu.createTorrent", None, Sel::None, false),
    d("insights", "menu.insights", None, Sel::None, false),
    d("securityCenter", "menu.securityCenter", None, Sel::None, false),
    d("rules", "menu.rules", None, Sel::None, false),
    d("options", "menu.options", sc(",", true, false, false, false), Sel::None, false),
    d("about", "menu.about", None, Sel::None, false),
    d("help", "menu.helpCenter", sc("F1", false, false, false, false), Sel::None, false),
    d("supportInfo", "menu.supportInfo", None, Sel::None, false),
    d("exportDiagnostics", "menu.exportDiagnostics", None, Sel::None, false),
    d("checkUpdates", "menu.checkUpdates", None, Sel::None, false),
    d("shortcuts", "menu.shortcuts", sc("/", true, false, false, false), Sel::None, false),
    d("openDownloadFolder", "menu.openDownloadFolder", None, Sel::None, false),
    d("showMain", "tray.open", None, Sel::None, false),
    d("exit", "menu.exit", None, Sel::None, false),
    d("refresh", "menu.refresh", sc("F5", false, false, false, false), Sel::None, false),
    d("find", "shortcuts.search", sc("f", true, false, false, false), Sel::None, false),
    d("selectAll", "shortcuts.selectAll", sc("a", true, false, false, false), Sel::None, false),
];

pub fn def(id: &str) -> &'static Def {
    COMMANDS.iter().find(|c| c.id == id).unwrap_or(&COMMANDS[0])
}

/// The per-status command sets of `status.ts` (`STATUS[k].commands`).
pub fn status_allows(st: Status, cmd: &str) -> bool {
    use Status::*;
    const RUNNING: &[&str] = &["pause", "cancel", "showProgress", "setPriority", "setLimit"];
    let set: &[&str] = match st {
        NeedsConfirmation => &["pause", "cancel", "setPriority", "setLimit", "queueOrder"],
        Starting | FetchingMetadata | Downloading | WaitingPeers | PreparingRemotely | Retrying | Verifying | Merging | Converting | CheckingFile => RUNNING,
        Checking => &["pause", "cancel", "showProgress"],
        Waiting | Scheduled | QuotaWait => &["pause", "cancel", "setPriority", "setLimit", "queueOrder"],
        RetryWait | Offline | LoginWait => &["retryNow", "pause", "cancel", "setPriority", "setLimit"],
        Queued => &["resume", "pause", "cancel", "setPriority", "setLimit", "queueOrder"],
        // a Pause under way: not again, and not Resume until it is Paused
        Pausing => &["cancel", "showProgress"],
        Paused | PausedRestart => &["resume", "cancel", "showProgress", "setPriority", "setLimit", "queueOrder", "recheck"],
        Failed => &["resume", "cancel", "redownload", "setPriority", "setLimit", "recheck"],
        Cancelled => &["redownload"],
        Seeding | SeedWaiting => &["stopSeeding", "open", "showProgress"],
        Completed => &["open", "redownload", "rescan", "seed", "recheck"],
        Scanning => &["cancelScan"],
        Threat => &["rescan"],
        ScanUnverified => &["open", "rescan", "redownload"],
        ArchiveReady => &["open", "extract", "redownload"],
        ArchiveReading | Extracting => &["open", "stopExtract"],
        ArchivePassword | ExtractInterrupted => &["open", "extract"],
        ExtractFailed => &["open", "extract", "redownload"],
    };
    set.contains(&cmd)
}

/// `allows` (status.ts): the status permits it, and the torrent-only ones
/// need a torrent past its metadata.
pub fn allows(d: &DownloadSummary, cmd: &str) -> bool {
    allows_status(d, model::status_of(d, None), cmd)
}

/// [`allows`] for a caller that has the download's status already (the
/// Progress window, on every event).
pub fn allows_status(d: &DownloadSummary, st: Status, cmd: &str) -> bool {
    // the Core's own condition (`stop_capture`): a live capture that runs. Not while it only starts again, while a
    // Pause is under way, or once it is being finished
    if cmd == "stopKeep" {
        return matches!(st, Status::Downloading | Status::Retrying) && capturing(d);
    }
    if !status_allows(st, cmd) {
        return false;
    }
    if matches!(cmd, "seed" | "stopSeeding" | "recheck") {
        return d.torrent.is_some() && st != Status::FetchingMetadata;
    }
    true
}

/// A live stream being recorded, running or paused: its capture has not ended, and something of it is stored, which is
/// all there is to keep.
pub fn capturing(d: &DownloadSummary) -> bool {
    d.capture.is_some_and(|c| c.end.is_none() && c.segments > 0)
}

/// `hasCapability(d, 'sourceUrl')`: every protocol but BitTorrent.
pub fn has_source_url(d: &DownloadSummary) -> bool {
    d.torrent.is_none() && !d.url.starts_with("magnet:") && !d.url.is_empty()
}

pub fn is_running(d: &DownloadSummary) -> bool {
    matches!(d.state, DownloadState::Downloading | DownloadState::Probing | DownloadState::Verifying)
}

/// The command's `eligible` predicate, when it has one.
fn eligible(cmd: &str, d: &DownloadSummary) -> Option<bool> {
    Some(match cmd {
        "resume" | "retryNow" | "pause" | "stopKeep" | "cancel" | "extract" | "stopExtract" | "rescan" | "seed" | "stopSeeding" | "recheck" | "cancelScan" => allows(d, cmd),
        "exportTo" => d.state == DownloadState::Completed,
        "copyUrl" => has_source_url(d),
        "useMetered" => d.metered_available,
        "moveTop" | "moveBottom" => allows(d, "queueOrder"),
        "setPriority" => allows(d, "setPriority"),
        "setSpeedLimit" => allows(d, "setLimit"),
        _ => return None,
    })
}

/// `enabled(cmd, sel, all)`.
pub fn enabled(cmd: &str, sel: &[&DownloadSummary], all: &[&DownloadSummary]) -> bool {
    let one = |f: &dyn Fn(&DownloadSummary) -> bool| sel.len() == 1 && f(sel[0]);
    match cmd {
        "exportUrls" => !all.is_empty(),
        "togglePause" => sel.iter().any(|d| allows(d, "pause")) || sel.iter().any(|d| allows(d, "resume")),
        "redownload" => one(&|d| allows(d, "redownload") && has_source_url(d)),
        "refreshAddress" => one(&|d| has_source_url(d) && d.torrent.is_none() && !is_running(d) && d.state != DownloadState::Completed && d.state != DownloadState::Verifying),
        "open" => one(&|d| allows(d, "open")),
        "openFolder" | "properties" => one(&|_| true),
        "showProgress" => one(&|d| allows(d, "showProgress")),
        "preview" => one(&|d| d.previewable && d.downloaded_bytes > 0),
        "copyPath" | "remove" | "removeDelete" | "moveToQueue" | "setCategory" | "tags" => !sel.is_empty(),
        "resumeAll" => all.iter().any(|d| d.state == DownloadState::Paused && d.hold.is_none()),
        "pauseAll" => all.iter().any(|d| (is_running(d) && model::status_of(d, None) != Status::Pausing) || (d.state == DownloadState::Queued && d.waiting.is_some())),
        "cancelAll" => all.iter().any(|d| is_running(d)),
        "removeCompleted" => all.iter().any(|d| d.state == DownloadState::Completed),
        // an `eligible` command: some selected download is eligible
        c if HAS_ELIGIBLE.contains(&c) => sel.iter().any(|d| eligible(c, d).unwrap_or(false)),
        _ => true,
    }
}

/// The commands `commands.ts` gives an `eligible` predicate.
const HAS_ELIGIBLE: &[&str] = &[
    "resume", "retryNow", "pause", "stopKeep", "cancel", "extract", "stopExtract", "rescan", "seed", "stopSeeding", "recheck", "cancelScan", "exportTo",
    "copyUrl", "useMetered", "moveTop", "moveBottom", "setPriority", "setSpeedLimit",
];

/// `reach`: how many of a mixed selection an `each` command acts on.
pub fn reach(cmd: &str, sel: &[&DownloadSummary]) -> Option<(usize, usize)> {
    if def(cmd).sel != Sel::Each || sel.len() < 2 {
        return None;
    }
    let n = sel.iter().filter(|d| eligible(cmd, d).unwrap_or(true)).count();
    Some((n, sel.len()))
}

/// `shortcutText`: Ctrl+Alt+Shift+Key, with the language's key names.
pub fn shortcut_text(s: &Shortcut, t: &I18n) -> String {
    let k = match s.key {
        " " => t.s("key.space"),
        "Delete" => t.s("key.delete"),
        "Enter" => t.s("key.enter"),
        k if k.chars().count() == 1 => k.to_uppercase(),
        k => k.to_string(),
    };
    let mut parts = Vec::new();
    if s.ctrl {
        parts.push(t.s("key.ctrl"));
    }
    if s.alt {
        parts.push(t.s("key.alt"));
    }
    if s.shift {
        parts.push(t.s("key.shift"));
    }
    parts.push(k);
    parts.join("+")
}

pub fn shortcut_of(cmd: &str, t: &I18n) -> String {
    def(cmd).shortcut.map(|s| shortcut_text(&s, t)).unwrap_or_default()
}

/// `item(cmd)`: the label (with the partial-selection count), shortcut,
/// danger and enabled state of a menu entry for `cmd`.
pub fn item_label(cmd: &str, sel: &[&DownloadSummary], t: &I18n) -> String {
    let base = t.s(def(cmd).label);
    match reach(cmd, sel) {
        Some((n, total)) if n > 0 && n < total => t.t("selection.menuPartial", &[("label", base.into()), ("count", n.into()), ("total", total.into())]),
        _ => base,
    }
}

/// `commandForKey`: the command a key press runs in `table` or global scope.
pub fn for_key(key: &str, ctrl: bool, shift: bool, alt: bool, table: bool, typing: bool) -> Option<&'static str> {
    COMMANDS.iter().find_map(|c| {
        let s = c.shortcut?;
        if s.table != table || (typing && !matches!(c.id, "add" | "batch" | "torrent" | "options" | "help" | "shortcuts" | "refresh" | "find")) {
            return None;
        }
        let hit = if s.key.chars().count() == 1 { key.to_lowercase() == s.key } else { key == s.key };
        (hit && s.ctrl == ctrl && s.shift == shift && s.alt == alt).then_some(c.id)
    })
}

/// Speed presets of the Speed Limit menus (`SPEED_PRESETS`).
pub const SPEED_PRESETS: [u64; 7] = [512 * 1024, 1 << 20, 2 << 20, 5 << 20, 10 << 20, 20 << 20, 50 << 20];

/// `SCOPED_COMPLETION_KINDS`.
pub const COMPLETION_KINDS: [&str; 5] = ["none", "exit", "sleep", "hibernate", "shutdown"];
