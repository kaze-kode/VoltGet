// SPDX-License-Identifier: AGPL-3.0-only
//! The main window's menus, entry for entry as `main/MainWindow.tsx` builds
//! them (`menus`, `rowMenuItems`, the submenu builders), over the command
//! model of `commands.rs`.

use voltget_app_api::{DownloadState, DownloadSummary};

use crate::commands::{self, COMPLETION_KINDS, SPEED_PRESETS};
use crate::i18n::I18n;
use crate::MenuEntry;

/// What the menus read: the selection, every download, and the snapshot's
/// queues, categories, cloud destinations and settings.
pub struct Ctx<'a> {
    pub sel: Vec<&'a DownloadSummary>,
    pub all: Vec<&'a DownloadSummary>,
    pub queues: Vec<(String, String)>,     // (id, label)
    pub categories: Vec<(String, String)>, // (id, label)
    /// Cloud destinations: id, label, and how its connection stands (`destinationStatus`).
    pub destinations: Vec<(u32, String, String)>,
    pub global_limit: Option<u64>,
    pub scoped_done: String, // the selected download's completion action kind
    pub columns_hidden: Vec<String>,
    /// The columns in their order, and those shown that the window has no room for.
    pub columns_order: Vec<String>,
    pub columns_no_room: Vec<String>,
    pub t: &'a I18n,
}

fn base(id: &str, text: String) -> MenuEntry {
    MenuEntry { id: id.into(), text: text.into(), shortcut: "".into(), enabled: true, separator: false, checked: false, checkable: false, danger: false, submenu: false, icon: 0, stays: false }
}

pub fn sep() -> MenuEntry {
    MenuEntry { separator: true, enabled: false, ..base("", String::new()) }
}

fn check(id: &str, text: String, on: bool) -> MenuEntry {
    MenuEntry { checkable: true, checked: on, ..base(id, text) }
}

fn submenu(id: &str, text: String, enabled: bool) -> MenuEntry {
    MenuEntry { submenu: true, enabled, ..base(id, text) }
}

impl Ctx<'_> {
    fn on(&self, cmd: &str) -> bool {
        commands::enabled(cmd, &self.sel, &self.all)
    }

    /// `item(cmd)`.
    fn item(&self, cmd: &str) -> MenuEntry {
        let d = commands::def(cmd);
        MenuEntry {
            shortcut: commands::shortcut_of(cmd, self.t).into(),
            danger: d.danger,
            enabled: self.on(cmd),
            ..base(cmd, commands::item_label(cmd, &self.sel, self.t))
        }
    }

    fn show_progress(&self) -> MenuEntry {
        let mut e = self.item("showProgress");
        if self.sel.len() == 1 && self.sel[0].state == DownloadState::Completed && self.on("showProgress") {
            e.text = self.t.s("menu.seedingActivity").into();
        }
        e
    }

    fn export_or_cloud(&self) -> MenuEntry {
        if self.destinations.is_empty() {
            self.item("cloud")
        } else {
            submenu("exportTo", self.t.s("menu.exportTo"), self.on("exportTo"))
        }
    }

    pub fn bar(&self, i: i32) -> Vec<MenuEntry> {
        let t = self.t;
        match i {
            0 => vec![self.item("add"), self.item("batch"), self.item("torrent"), self.item("importUrls"), self.item("exportUrls"), sep(), self.item("openDownloadFolder"), sep(), self.item("exit")],
            1 => vec![self.item("selectAll"), self.item("find"), sep(), self.item("copyUrl"), self.item("copyPath")],
            2 => {
                let mut v = vec![self.item("resume"), self.item("pause"), self.item("stopKeep"), self.item("retryNow"), sep(), self.item("open"), self.item("openFolder"), self.item("redownload"), self.item("refreshAddress"), sep()];
                v.push(submenu("priority", t.s("priority.label"), self.on("setPriority")));
                v.push(submenu("speedLimit", t.s("menu.speedLimit"), self.on("setSpeedLimit")));
                v.push(submenu("moveToQueue", t.s("menu.moveToQueue"), self.on("moveToQueue")));
                v.push(submenu("category", t.s("menu.category"), self.on("setCategory")));
                v.push(self.item("tags"));
                if self.on("moveTop") {
                    v.push(submenu("queueOrder", t.s("menu.queueOrder"), true));
                }
                v.push(self.export_or_cloud());
                v.extend([sep(), self.item("rescan"), self.item("cancelScan"), self.item("extract"), self.item("stopExtract"), self.item("seed"), self.item("stopSeeding"), self.item("recheck"), sep()]);
                v.extend([self.item("properties"), self.show_progress(), sep(), self.item("resumeAll"), self.item("pauseAll"), sep(), self.item("remove"), self.item("removeCompleted"), sep()]);
                v.extend([self.item("cancel"), self.item("cancelAll"), self.item("removeDelete")]);
                v
            }
            3 => {
                let p = crate::app::prefs();
                let b = |k: &str, d: bool| p.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
                vec![
                    submenu("columns", t.s("menu.columns"), true),
                    sep(),
                    check("sidebar", t.s("menu.sidebar"), !b("sidebarCollapsed", false)),
                    check("toolbar", t.s("menu.toolbar"), b("showToolbar", true)),
                    check("inspector", t.s("menu.inspector"), b("showInspector", true)),
                    check("statusbar", t.s("menu.statusBar"), b("showStatusBar", true)),
                    sep(),
                    submenu("density", t.s("menu.density"), true),
                    submenu("theme", t.s("menu.theme"), true),
                    base("customize", t.s("toolbar.customize")),
                    sep(),
                    self.item("refresh"),
                ]
            }
            // Tools without the windows v1.0.0 does not have (routes.rs HIDDEN:
            // Scheduler, Queues, Create torrent, RSS feeds, Insights, Network,
            // Watches, Security Center; the development records §2)
            4 => vec![
                self.item("torrentSettings"),
                self.item("cloud"),
                sep(),
                self.item("browser"),
                sep(),
                self.item("rules"),
                sep(),
                self.item("options"),
            ],
            _ => {
                let help = |id: &str, label: &str| MenuEntry { id: id.into(), ..MenuEntry { text: t.s(label).into(), ..self.item("help") } };
                let mut v = vec![
                    self.item("help"),
                    help("help:gettingStarted", "menu.gettingStarted"),
                    help("help:howItWorks", "menu.howItWorks"),
                    submenu("helpTopics", t.s("menu.helpTopics"), true),
                    self.item("shortcuts"),
                    sep(),
                    help("help:tStart", "menu.troubleshooting"),
                    self.item("supportInfo"),
                    self.item("exportDiagnostics"),
                    sep(),
                    self.item("checkUpdates"),
                    self.item("about"),
                ];
                // Linux: the package manager updates VoltGet (updater.rs).
                if !crate::updater::offered() {
                    v.retain(|e| e.id.as_str() != "checkUpdates");
                }
                v
            }
        }
    }

    /// `rowMenuItems`: the list's context menu for the selection.
    pub fn row(&self) -> Vec<MenuEntry> {
        let t = self.t;
        let many = self.sel.len() > 1;
        let mut v = Vec::new();
        if !many {
            v.push(self.item("open"));
            v.push(self.item("openFolder"));
            if self.on("showProgress") {
                v.push(self.show_progress());
            }
            if self.on("preview") {
                v.push(self.item("preview"));
            }
            v.push(sep());
        }
        v.push(self.item("resume"));
        v.push(self.item("pause"));
        if self.on("stopKeep") {
            v.push(self.item("stopKeep"));
        }
        if self.on("retryNow") {
            v.push(self.item("retryNow"));
        }
        if self.sel.iter().any(|d| d.metered_available) {
            v.push(self.item("useMetered"));
        }
        v.extend([
            sep(),
            submenu("priority", t.s("priority.label"), self.on("setPriority")),
            submenu("speedLimit", t.s("menu.speedLimit"), self.on("setSpeedLimit")),
            submenu("moveToQueue", t.s("menu.moveToQueue"), self.on("moveToQueue")),
            submenu("category", t.s("menu.category"), self.on("setCategory")),
            self.item("tags"),
        ]);
        if self.on("moveTop") {
            v.push(submenu("queueOrder", t.s("menu.queueOrder"), true));
        }
        v.push(sep());
        let addressed = self.sel.iter().any(|d| commands::has_source_url(d));
        if addressed {
            v.push(self.item("copyUrl"));
        }
        v.push(self.item("copyPath"));
        if !many && self.sel.first().is_some_and(|d| d.torrent.is_some()) {
            v.push(submenu("torrentTools", t.s("menu.torrentTools"), true));
        }
        let content: Vec<MenuEntry> = ["rescan", "cancelScan", "extract", "stopExtract", "seed", "stopSeeding", "recheck"].iter().filter(|c| self.on(c)).map(|c| self.item(c)).collect();
        if !content.is_empty() {
            v.push(sep());
            v.extend(content);
        }
        if self.on("exportTo") && !self.destinations.is_empty() {
            v.push(submenu("exportTo", t.s("menu.exportTo"), true));
        }
        if !many && self.sel.first().is_some_and(|d| !matches!(d.state, DownloadState::Completed | DownloadState::Cancelled)) {
            v.push(submenu("downloadWhenDone", t.s("download.whenDone"), true));
        }
        if !many {
            v.push(sep());
            if addressed {
                v.push(self.item("redownload"));
            }
            if self.on("refreshAddress") {
                v.push(self.item("refreshAddress"));
            }
            v.push(self.item("properties"));
        }
        v.extend([sep(), self.item("remove"), sep(), self.item("cancel"), self.item("removeDelete")]);
        v
    }

    /// The empty part of the list: what File offers for adding, and the
    /// whole-list actions (`onRowMenu` with no row).
    pub fn empty(&self) -> Vec<MenuEntry> {
        let i = |c: &str| self.item(c);
        vec![i("add"), i("batch"), i("torrent"), i("importUrls"), sep(), i("selectAll"), i("find"), sep(), i("resumeAll"), i("pauseAll"), i("cancelAll"), i("removeCompleted")]
    }

    /// The toolbar's Add arrow.
    pub fn add_more(&self) -> Vec<MenuEntry> {
        vec![self.item("add"), self.item("batch"), self.item("torrent"), self.item("importUrls")]
    }

    /// The toolbar's own menu (right-click on it).
    pub fn toolbar(&self) -> Vec<MenuEntry> {
        vec![base("customize", self.t.s("toolbar.customize")), base("hideToolbar", self.t.s("toolbar.hide"))]
    }

    /// The status bar's speed limit (`speedMenuItems`): the global limit.
    pub fn speed(&self) -> Vec<MenuEntry> {
        let t = self.t;
        let limit = self.global_limit.filter(|l| *l > 0);
        let mut v = vec![check("g-0", t.s("speed.unlimited"), limit.is_none()), sep()];
        v.extend(SPEED_PRESETS.iter().map(|b| check(&format!("g-{b}"), t.limit_speed(*b), limit == Some(*b))));
        v.push(sep());
        let other = limit.filter(|l| !SPEED_PRESETS.contains(l));
        v.push(check("g-custom", match other {
            Some(o) => t.t("speed.customCurrent", &[("limit", t.limit_speed(o).into())]),
            None => t.s("speed.custom"),
        }, other.is_some()));
        v
    }

    /// A submenu's entries.
    pub fn sub(&self, id: &str) -> Vec<MenuEntry> {
        let t = self.t;
        let limited: Vec<&&DownloadSummary> = self.sel.iter().filter(|d| commands::allows(d, "setLimit")).collect();
        match id {
            "priority" => ["high", "normal", "low"]
                .iter()
                .map(|p| {
                    let on = !self.sel.is_empty() && self.sel.iter().filter(|d| commands::allows(d, "setPriority")).all(|d| serde_json::to_value(d.priority).ok().and_then(|v| v.as_str().map(str::to_string)).as_deref() == Some(*p));
                    check(&format!("p-{p}"), t.s(&format!("priority.{p}")), on)
                })
                .collect(),
            "speedLimit" => {
                let all = |v: Option<u64>| !limited.is_empty() && limited.iter().all(|d| d.limit_bps == v);
                let shared = if !limited.is_empty() && limited.iter().all(|d| d.limit_bps == limited[0].limit_bps) { limited[0].limit_bps } else { None };
                let other = shared.filter(|s| !SPEED_PRESETS.contains(s));
                let mut v = vec![check("l-none", t.s("speed.unlimited"), all(None)), sep()];
                v.extend(SPEED_PRESETS.iter().map(|b| check(&format!("l-{b}"), t.limit_speed(*b), all(Some(*b)))));
                v.push(sep());
                v.push(check("l-custom", match other {
                    Some(o) => t.t("speed.customCurrent", &[("limit", t.limit_speed(o).into())]),
                    None => t.s("speed.custom"),
                }, other.is_some()));
                v
            }
            "moveToQueue" => self
                .queues
                .iter()
                .map(|(id, label)| {
                    let on = !self.sel.is_empty() && self.sel.iter().all(|d| serde_json::to_value(&d.queue_id).ok().map(|v| v.to_string().trim_matches('"').to_string()).as_deref() == Some(id.as_str()));
                    check(&format!("q{id}"), label.clone(), on)
                })
                .collect(),
            "category" => self.categories.iter().map(|(id, label)| check(&format!("c{id}"), label.clone(), !self.sel.is_empty() && self.sel.iter().all(|d| d.category == *id))).collect(),
            "queueOrder" => vec![self.item("moveTop"), self.item("moveBottom")],
            // exportMenu (MainWindow.tsx): an account to sign in again offers the way there, not an export that
            // could only fail; a place that is not usable now says so; one being disconnected is off
            "exportTo" => self
                .destinations
                .iter()
                .map(|(id, label, state)| match state.as_str() {
                    "auth_required" => base("cloud", t.t("cloud.menu.signIn", &[("name", label.as_str().into())])),
                    "offline" | "limited" | "failed" | "testing" | "disconnecting" => MenuEntry {
                        enabled: state != "disconnecting",
                        ..base(&format!("x{id}"), t.t("cloud.menu.state", &[("name", label.as_str().into()), ("state", t.s(&format!("cloud.status.{state}")).into())]))
                    },
                    _ => base(&format!("x{id}"), label.clone()),
                })
                .collect(),
            // Linux: sleep, hibernate and shut down only where logind does them unattended (automation.rs);
            // the one already chosen stays, so it can be seen and changed
            "downloadWhenDone" => COMPLETION_KINDS.iter().filter(|k| crate::automation::offered(k) || self.scoped_done == **k).map(|k| check(&format!("done-{k}"), t.s(&format!("completion.action.{k}")), self.scoped_done == *k)).collect(),
            "torrentTools" => [("files", "props.tab.files"), ("trackers", "props.tab.trackers"), ("peers", "props.tab.peers"), ("seeding", "props.tab.seeding")]
                .iter()
                .map(|(tab, label)| base(&format!("tt-{tab}"), t.s(label)))
                .collect(),
            "columns" => {
                let mut v: Vec<MenuEntry> = self
                    .columns_order
                    .iter()
                    .filter_map(|c| crate::columns::def(c))
                    .map(|c| MenuEntry {
                        // several are chosen in one go; the name can only be moved
                        stays: true,
                        shortcut: if self.columns_no_room.iter().any(|h| h == c.id) { t.s("columns.noRoom").into() } else { Default::default() },
                        ..check(&format!("col-{}", c.id), t.s(c.label), !self.columns_hidden.iter().any(|h| h == c.id))
                    })
                    .collect();
                v.extend([sep(), MenuEntry { enabled: false, ..base("", t.s("columns.moveHint")) }, sep(), base("autosize", t.s("menu.autoSizeColumns")), base("resetColumns", t.s("menu.resetColumns"))]);
                v
            }
            "density" => {
                let compact = crate::app::pref_str("density").as_deref() == Some("compact");
                vec![check("d-normal", t.s("menu.densityComfortable"), !compact), check("d-compact", t.s("menu.densityCompact"), compact)]
            }
            "theme" => {
                let th = crate::app::pref_str("theme").unwrap_or_else(|| "system".into());
                ["system", "light", "dark"].iter().map(|v| check(&format!("theme-{v}"), t.s(&format!("theme.{v}")), th == *v)).collect()
            }
            "helpTopics" => ["browser", "boost", "queues", "torrent", "organize", "insights", "security"]
                .iter()
                .map(|a| MenuEntry { shortcut: commands::shortcut_of("help", t).into(), ..base(&format!("help:{a}"), t.s(&format!("help.{a}.title"))) })
                .collect(),
            _ => vec![],
        }
    }
}

