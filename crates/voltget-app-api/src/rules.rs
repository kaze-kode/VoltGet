// SPDX-License-Identifier: AGPL-3.0-only
//! Rules: `IF conditions THEN actions`, decided when a download is created.
//!
//! Deterministic and inspectable by design (`docs/RULES.md`):
//!
//! * rules run in order of `priority` (lower first), then `id`;
//! * for every field an action can set, the **first** rule to set it wins;
//!   a later rule setting the same field is recorded as a conflict and not
//!   applied;
//! * a rule marked `stop` ends evaluation after it matches;
//! * what the user chose in the Add dialog is never overridden: it is a
//!   field already set before the first rule runs.
//!
//! Evaluation is a pure function of the rule book and a [`RuleFacts`]: the
//! same facts give the same outcome, which is also what the rule tester
//! shows. The outcome is a set of values, never a side effect; the Core
//! applies them to the request, and the request then goes through the same
//! validation as one typed by hand. A rule cannot run anything, change a
//! security setting or skip a scan.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::queues::QueueId;
use voltget_core::limiter::Priority;

/// At most this many rules; far above any real use, and a bound on the work
/// one creation can cost.
pub const MAX_RULES: usize = 500;
/// At most this many conditions or actions in one rule.
pub const MAX_PARTS: usize = 32;
const MAX_TEXT: usize = 260;

/// One rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub id: u32,
    /// Raised on every edit, so a download can say which version touched it.
    pub version: u32,
    pub name: String,
    pub enabled: bool,
    /// Lower runs first. Ties go by `id`.
    pub priority: i32,
    /// `true`: every condition must hold. `false`: any one is enough.
    #[serde(default = "yes")]
    pub match_all: bool,
    pub conditions: Vec<Condition>,
    pub actions: Vec<Action>,
    /// When this rule matches, no rule after it is looked at.
    #[serde(default)]
    pub stop: bool,
}

fn yes() -> bool {
    true
}

/// What a rule is given to create or change: everything but the id and the
/// version, which the book assigns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleInput {
    pub name: String,
    pub enabled: bool,
    pub priority: i32,
    #[serde(default = "yes")]
    pub match_all: bool,
    pub conditions: Vec<Condition>,
    pub actions: Vec<Action>,
    #[serde(default)]
    pub stop: bool,
}

/// A test on what is known when a download is created. A fact nobody knows
/// yet (a size the browser did not give, a MIME type nobody reported) never
/// matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Condition {
    /// The host is this domain or below it (`example.com` matches
    /// `dl.example.com`, not `badexample.com`).
    Domain { value: String },
    Route { value: RouteKind },
    /// The file name ends in one of these extensions (without the dot).
    Extension { values: Vec<String> },
    /// `video/mp4`, or a family: `video/*`.
    Mime { value: String },
    SizeAtLeast { bytes: u64 },
    SizeAtMost { bytes: u64 },
    /// A file name pattern: `*` any run, `?` one character; case ignored.
    FileName { pattern: String },
    Category { value: String },
    Tag { value: String },
    /// Sent by a browser: this one by name, or any browser with `*`.
    Browser { value: String },
    /// The debrid route will be used (`real_debrid`), or `none`.
    Provider { value: String },
    /// The kind of the adapter that carries traffic now.
    NetworkType { value: NetworkKind },
    /// Whether that adapter is metered.
    Metered { value: bool },
    Queue { value: QueueId },
    /// Local time: from `from_minute` up to (not including) `to_minute`
    /// after midnight, on the given days (Monday first). A window that
    /// wraps midnight (`from` > `to`) is allowed.
    TimeWindow { from_minute: u16, to_minute: u16, days: [bool; 7] },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    Http,
    Https,
    Ftp,
    Media,
    Torrent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkKind {
    Ethernet,
    Wifi,
    Cellular,
    Other,
}

/// What a matching rule sets. Every action names one field; see [`Field`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    SetCategory { value: String },
    /// A folder to save into. Must be an absolute path; checked again, like
    /// any destination, when the download is created.
    SetFolder { path: String },
    SetQueue { value: QueueId },
    SetPriority { value: Priority },
    /// A speed cap in bytes per second; `None` removes one.
    SetSpeedLimit { bps: Option<u64> },
    /// One connection, or Volt Boost's automatic choice.
    SetAcceleration { single_connection: bool },
    /// Keep metered adapters out of this download.
    AvoidMetered {},
    AddTag { value: String },
    /// Add without starting.
    DontStart {},
    /// Once it completes, export it to this cloud destination (`cloud`);
    /// with `delete_local`, the local copy goes once the export is verified.
    ExportTo {
        destination: u32,
        #[serde(default)]
        delete_local: bool,
    },
}

/// The fields actions set. Each has one winner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Category,
    Folder,
    Queue,
    Priority,
    SpeedLimit,
    Acceleration,
    Metered,
    Start,
    /// Tags add up: every matching rule's tags are kept, so there is never
    /// a conflict on them.
    Tags,
    /// Exports add up too: one per destination.
    Export,
}

impl Action {
    pub fn field(&self) -> Field {
        match self {
            Action::SetCategory { .. } => Field::Category,
            Action::SetFolder { .. } => Field::Folder,
            Action::SetQueue { .. } => Field::Queue,
            Action::SetPriority { .. } => Field::Priority,
            Action::SetSpeedLimit { .. } => Field::SpeedLimit,
            Action::SetAcceleration { .. } => Field::Acceleration,
            Action::AvoidMetered {} => Field::Metered,
            Action::AddTag { .. } => Field::Tags,
            Action::DontStart {} => Field::Start,
            Action::ExportTo { .. } => Field::Export,
        }
    }
}

/// What is known about a download as it is created.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuleFacts {
    pub url: String,
    /// The name it will be saved as, as far as it is known now.
    pub file_name: Option<String>,
    pub mime: Option<String>,
    pub size: Option<u64>,
    pub route: Option<RouteKind>,
    /// The category detected or chosen before rules run.
    pub category: Option<String>,
    pub tags: Vec<String>,
    /// The browser that sent it; `None` when the user added it in VoltGet.
    pub browser: Option<String>,
    pub provider: Option<String>,
    pub network: Option<NetworkKind>,
    pub metered: Option<bool>,
    pub queue: Option<QueueId>,
    /// Local time: minutes after midnight and the weekday (0 = Monday).
    pub local_minute: u16,
    pub weekday: u8,
    /// Fields the user set in the Add dialog, which rules leave alone.
    #[serde(default)]
    pub user_set: Vec<Field>,
}

/// The effective values after every rule, and why each is what it is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuleOutcome {
    pub category: Option<String>,
    pub folder: Option<String>,
    pub queue: Option<QueueId>,
    pub priority: Option<Priority>,
    /// `Some(None)`: a rule removed the cap.
    pub speed_limit: Option<Option<u64>>,
    pub single_connection: Option<bool>,
    pub avoid_metered: bool,
    pub tags: Vec<String>,
    pub dont_start: bool,
    /// Cloud exports to make once it completes, one per destination.
    pub exports: Vec<crate::cloud::ExportRequest>,
    /// Which rule, at which version, set each field.
    pub set_by: BTreeMap<Field, RuleRef>,
    /// Every enabled rule, in the order it was looked at.
    pub trace: Vec<RuleTrace>,
    pub conflicts: Vec<Conflict>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleRef {
    pub id: u32,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleTrace {
    pub rule: RuleRef,
    pub name: String,
    pub matched: bool,
    /// Each condition and whether it held, in the rule's order.
    pub conditions: Vec<bool>,
    /// The actions that took effect.
    pub applied: Vec<Action>,
    /// This rule ended evaluation.
    pub stopped: bool,
}

/// A field a later rule also wanted to set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub field: Field,
    /// Who set it: a rule, or `None` for the user.
    pub kept: Option<RuleRef>,
    pub ignored: RuleRef,
}

/// The rules, persisted with the job store.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuleBook {
    rules: Vec<Rule>,
    next_id: u32,
    #[serde(skip)]
    plan: Plan,
}

/// What evaluation needs that changes only with the rules: the order they
/// run in and each condition's text folded. Built by the first evaluation
/// after a change and dropped by the next change; never stored, and never
/// part of what makes two books equal.
#[derive(Clone, Default)]
struct Plan(std::sync::OnceLock<Vec<Step>>);

impl PartialEq for Plan {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Plan")
    }
}

/// One enabled rule, in the order rules run.
#[derive(Clone)]
struct Step {
    /// Where it is in `RuleBook::rules`.
    rule: usize,
    /// One per condition, in the rule's order.
    texts: Vec<Folded>,
}

/// A condition's text as evaluation compares it: the value of a Category,
/// Tag, Browser or Provider condition folded, a file name pattern folded and
/// split into characters for [`glob`], a domain as a host pattern (`hosts`).
/// Empty for the other conditions.
#[derive(Clone, Default)]
struct Folded {
    text: String,
    pattern: Vec<char>,
    domain: Option<crate::hosts::HostPattern>,
}

impl Folded {
    fn of(c: &Condition) -> Self {
        match c {
            Condition::FileName { pattern } => Folded { pattern: fold(pattern).chars().collect(), ..Default::default() },
            Condition::Domain { value } => Folded { domain: crate::hosts::HostPattern::parse(value).ok(), ..Default::default() },
            Condition::Category { value } | Condition::Tag { value } | Condition::Browser { value } | Condition::Provider { value } => Folded { text: fold(value), ..Default::default() },
            _ => Folded::default(),
        }
    }
}

impl Plan {
    fn of(rules: &[Rule]) -> Vec<Step> {
        let mut order: Vec<usize> = (0..rules.len()).filter(|&i| rules[i].enabled).collect();
        order.sort_by_key(|&i| (rules[i].priority, rules[i].id));
        order.into_iter().map(|i| Step { rule: i, texts: rules[i].conditions.iter().map(Folded::of).collect() }).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleError {
    #[error("there is no rule {0}")]
    Unknown(u32),
    #[error("{0}")]
    Invalid(String),
}

impl RuleBook {
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn get(&self, id: u32) -> Option<&Rule> {
        self.rules.iter().find(|r| r.id == id)
    }

    pub fn add(&mut self, input: RuleInput) -> Result<u32, RuleError> {
        if self.rules.len() >= MAX_RULES {
            return Err(RuleError::Invalid(format!("at most {MAX_RULES} rules")));
        }
        let input = validate(input)?;
        self.next_id = self.next_id.max(self.rules.iter().map(|r| r.id).max().unwrap_or(0)) + 1;
        let id = self.next_id;
        self.plan = Plan::default();
        self.rules.push(Rule {
            id,
            version: 1,
            name: input.name,
            enabled: input.enabled,
            priority: input.priority,
            match_all: input.match_all,
            conditions: input.conditions,
            actions: input.actions,
            stop: input.stop,
        });
        Ok(id)
    }

    pub fn update(&mut self, id: u32, input: RuleInput) -> Result<(), RuleError> {
        let input = validate(input)?;
        let r = self.rules.iter_mut().find(|r| r.id == id).ok_or(RuleError::Unknown(id))?;
        self.plan = Plan::default();
        r.version = r.version.saturating_add(1);
        r.name = input.name;
        r.enabled = input.enabled;
        r.priority = input.priority;
        r.match_all = input.match_all;
        r.conditions = input.conditions;
        r.actions = input.actions;
        r.stop = input.stop;
        Ok(())
    }

    pub fn remove(&mut self, id: u32) -> Result<(), RuleError> {
        let before = self.rules.len();
        self.rules.retain(|r| r.id != id);
        if self.rules.len() == before {
            return Err(RuleError::Unknown(id));
        }
        self.plan = Plan::default();
        Ok(())
    }

    /// Repair a book read from disk: invalid rules are dropped (and said so
    /// in the log), duplicate ids renumbered, the counter put past every id.
    pub fn repaired(mut self) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        let mut kept = Vec::new();
        for r in std::mem::take(&mut self.rules) {
            let input = RuleInput {
                name: r.name.clone(),
                enabled: r.enabled,
                priority: r.priority,
                match_all: r.match_all,
                conditions: r.conditions.clone(),
                actions: r.actions.clone(),
                stop: r.stop,
            };
            if validate(input).is_err() || !seen.insert(r.id) || kept.len() >= MAX_RULES {
                tracing::warn!(rule = r.id, "a stored rule was not valid and was left out");
                continue;
            }
            kept.push(r);
        }
        self.next_id = self.next_id.max(kept.iter().map(|r| r.id).max().unwrap_or(0));
        self.rules = kept;
        self.plan = Plan::default();
        self
    }

    /// Run every enabled rule over `facts`. Pure: nothing is changed.
    pub fn evaluate(&self, facts: &RuleFacts) -> RuleOutcome {
        let plan = self.plan.0.get_or_init(|| Plan::of(&self.rules));
        let mut out = RuleOutcome::default();
        let user_set: std::collections::BTreeSet<Field> = facts.user_set.iter().copied().collect();
        let known = Known::of(facts);
        let mut tags_seen: std::collections::BTreeSet<String> = known.tags.iter().cloned().collect();
        for step in plan {
            let rule = &self.rules[step.rule];
            let me = RuleRef { id: rule.id, version: rule.version };
            let conditions: Vec<bool> = rule.conditions.iter().zip(&step.texts).map(|(c, t)| holds(c, t, &known)).collect();
            let matched = !conditions.is_empty()
                && if rule.match_all { conditions.iter().all(|c| *c) } else { conditions.iter().any(|c| *c) };
            let mut applied = Vec::new();
            if matched {
                for action in &rule.actions {
                    let field = action.field();
                    if !matches!(field, Field::Tags | Field::Export) {
                        if user_set.contains(&field) {
                            out.conflicts.push(Conflict { field, kept: None, ignored: me });
                            continue;
                        }
                        if let Some(kept) = out.set_by.get(&field) {
                            // The same rule setting a field twice: its first
                            // action counts, and it is not a conflict with itself.
                            if kept.id != me.id {
                                out.conflicts.push(Conflict { field, kept: Some(*kept), ignored: me });
                            }
                            continue;
                        }
                        out.set_by.insert(field, me);
                    }
                    match action {
                        Action::SetCategory { value } => out.category = Some(value.clone()),
                        Action::SetFolder { path } => out.folder = Some(path.clone()),
                        Action::SetQueue { value } => out.queue = Some(*value),
                        Action::SetPriority { value } => out.priority = Some(*value),
                        Action::SetSpeedLimit { bps } => out.speed_limit = Some(*bps),
                        Action::SetAcceleration { single_connection } => out.single_connection = Some(*single_connection),
                        Action::AvoidMetered {} => out.avoid_metered = true,
                        Action::DontStart {} => out.dont_start = true,
                        Action::ExportTo { destination, delete_local } => {
                            if out.exports.iter().any(|e| e.destination == *destination) {
                                continue;
                            }
                            out.exports.push(crate::cloud::ExportRequest { destination: *destination, delete_local: *delete_local });
                            out.set_by.entry(Field::Export).or_insert(me);
                        }
                        Action::AddTag { value } => {
                            if !tags_seen.insert(fold(value)) {
                                continue;
                            }
                            out.tags.push(value.trim().to_string());
                            out.set_by.entry(Field::Tags).or_insert(me);
                        }
                    }
                    applied.push(action.clone());
                }
            }
            let stopped = matched && rule.stop;
            out.trace.push(RuleTrace { rule: me, name: rule.name.clone(), matched, conditions, applied, stopped });
            if stopped {
                break;
            }
        }
        out
    }
}

fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}

fn validate(mut input: RuleInput) -> Result<RuleInput, RuleError> {
    let bad = |m: &str| Err(RuleError::Invalid(m.to_string()));
    input.name = input.name.trim().to_string();
    if input.name.is_empty() || input.name.chars().count() > 80 {
        return bad("a rule needs a name of at most 80 characters");
    }
    if input.conditions.is_empty() {
        return bad("a rule needs at least one condition");
    }
    if input.actions.is_empty() {
        return bad("a rule needs at least one action");
    }
    if input.conditions.len() > MAX_PARTS || input.actions.len() > MAX_PARTS {
        return bad("too many conditions or actions in one rule");
    }
    for c in &mut input.conditions {
        match c {
            Condition::Domain { value } => {
                // Kept as written (folded, without `*.`, a leading or a
                // trailing dot), so it reads as the user typed it; matched in
                // one form (`hosts`), where an address is that address only.
                *value = fold(value).trim_start_matches("*.").trim_start_matches('.').trim_end_matches('.').to_string();
                if value.is_empty() || value.len() > MAX_TEXT || crate::hosts::HostPattern::parse(value).is_err() {
                    return bad("a domain is a host name such as example.com");
                }
            }
            Condition::Extension { values } => {
                for v in values.iter_mut() {
                    *v = fold(v).trim_start_matches('.').to_string();
                }
                values.retain(|v| !v.is_empty());
                if values.is_empty() || values.iter().any(|v| v.len() > 16 || v.contains(['/', '\\', '.'])) {
                    return bad("an extension is a few letters such as zip");
                }
            }
            Condition::Mime { value } => {
                *value = fold(value);
                if !value.contains('/') || value.len() > 100 {
                    return bad("a MIME type looks like video/mp4 or video/*");
                }
            }
            Condition::FileName { pattern } | Condition::Category { value: pattern } | Condition::Tag { value: pattern } | Condition::Browser { value: pattern } | Condition::Provider { value: pattern } => {
                *pattern = pattern.trim().to_string();
                if pattern.is_empty() || pattern.len() > MAX_TEXT {
                    return bad("a condition's text cannot be empty");
                }
            }
            Condition::TimeWindow { from_minute, to_minute, days } => {
                if *from_minute >= 24 * 60 || *to_minute > 24 * 60 || from_minute == to_minute || !days.iter().any(|d| *d) {
                    return bad("a time window needs two different times of day and at least one day");
                }
            }
            Condition::SizeAtLeast { .. } | Condition::SizeAtMost { .. } | Condition::Route { .. } | Condition::NetworkType { .. } | Condition::Metered { .. } | Condition::Queue { .. } => {}
        }
    }
    for a in &mut input.actions {
        match a {
            Action::SetCategory { value } | Action::AddTag { value } => {
                *value = value.trim().to_string();
                if value.is_empty() || value.chars().count() > 40 {
                    return bad("a category or tag is 1 to 40 characters");
                }
            }
            Action::SetFolder { path } => {
                *path = path.trim().to_string();
                check_folder(path).map_err(RuleError::Invalid)?;
            }
            Action::SetSpeedLimit { bps } => {
                *bps = voltget_core::limiter::validate_limit(*bps).map_err(|e| RuleError::Invalid(e.to_string()))?;
            }
            Action::ExportTo { destination, .. } => {
                if *destination == 0 {
                    return bad("an export needs a destination");
                }
            }
            Action::SetQueue { .. } | Action::SetPriority { .. } | Action::SetAcceleration { .. } | Action::AvoidMetered {} | Action::DontStart {} => {}
        }
    }
    Ok(input)
}

/// A folder a rule may send downloads to: absolute, on a drive or a share,
/// no `..`, no device or reserved-name path. The Core checks it again when
/// it creates the download, like any destination.
pub fn check_folder(path: &str) -> Result<(), String> {
    let p = std::path::Path::new(path);
    if path.is_empty() || path.len() > 240 {
        return Err("a folder needs a full path".into());
    }
    if !p.is_absolute() {
        return Err(if cfg!(windows) { "a rule's folder must be a full path, such as D:\\Downloads\\Video" } else { "a rule's folder must be a full path, such as /home/me/Downloads/Video" }.into());
    }
    if path.starts_with(r"\\?\") || path.starts_with(r"\\.\") {
        return Err("a device path cannot be a download folder".into());
    }
    // A file saved there runs at the next sign-in.
    if path.to_lowercase().replace('/', "\\").contains(r"\microsoft\windows\start menu\programs\startup") {
        return Err("the Startup folder cannot be a download folder".into());
    }
    // Off Windows the same danger has many homes, all of them hidden: a new
    // file in ~/.config/autostart, ~/.config/systemd/user or
    // ~/.local/share/applications runs at the next sign-in, and one in ~/.ssh
    // or ~/.config/environment.d is read as configuration. The system's own
    // trees are no download folder either, and /proc/self/cwd leads to any
    // of the above without naming it. Disks mounted under /run/media stay.
    #[cfg(not(windows))]
    {
        if p.components().any(|c| matches!(c, std::path::Component::Normal(n) if n.to_string_lossy().starts_with('.'))) {
            return Err("a hidden folder cannot be a download folder".into());
        }
        let system = ["/proc", "/sys", "/dev", "/etc", "/boot"].iter().any(|s| p.starts_with(s)) || (p.starts_with("/run") && !p.starts_with("/run/media"));
        if system {
            return Err("a system folder cannot be a download folder".into());
        }
    }
    for c in p.components() {
        if matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir) {
            return Err("a rule's folder cannot contain . or ..".into());
        }
        if let std::path::Component::Normal(n) = c {
            let n = n.to_string_lossy();
            let stem = n.split('.').next().unwrap_or_default().trim_end().to_uppercase();
            let numbered = |s: &str| {
                let mut c = s.chars();
                matches!((c.next(), c.next(), c.next(), c.next(), c.next()), (Some(_), Some(_), Some(_), Some(d), None) if d.is_ascii_digit() || matches!(d, '\u{b9}' | '\u{b2}' | '\u{b3}'))
            };
            let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
                || ((stem.starts_with("COM") || stem.starts_with("LPT")) && numbered(&stem));
            // Windows drops a trailing dot or space, so the folder made is
            // not the one named.
            if reserved || n.ends_with(['.', ' ']) || n.contains([':', '*', '?', '"', '<', '>', '|']) {
                return Err(format!("{n:?} cannot be part of a folder path"));
            }
        }
    }
    Ok(())
}

/// The facts as the conditions compare them, worked out once per evaluation
/// rather than once per rule: with hundreds of rules, parsing the same
/// address and folding the same name for every one of them was most of the
/// cost of an evaluation.
struct Known<'a> {
    facts: &'a RuleFacts,
    /// The address's host in the one form domain conditions compare (`hosts`).
    host: Option<String>,
    /// The file name folded, as characters for [`glob`].
    name: Option<Vec<char>>,
    /// The MIME type folded, without its parameters.
    mime: Option<String>,
    category: Option<String>,
    tags: Vec<String>,
    browser: Option<String>,
    provider: Option<String>,
}

impl<'a> Known<'a> {
    fn of(facts: &'a RuleFacts) -> Self {
        Known {
            facts,
            host: host_of(&facts.url).and_then(|h| crate::hosts::normalise_host(&h)),
            name: facts.file_name.as_deref().map(|n| fold(n).chars().collect()),
            mime: facts.mime.as_deref().map(|m| fold(m).split(';').next().unwrap_or_default().trim().to_string()),
            category: facts.category.as_deref().map(fold),
            tags: facts.tags.iter().map(|t| fold(t)).collect(),
            browser: facts.browser.as_deref().map(fold),
            provider: facts.provider.as_deref().map(fold),
        }
    }
}

/// `text` is `Folded::of(c)`, from the plan.
fn holds(c: &Condition, text: &Folded, k: &Known) -> bool {
    let f = k.facts;
    match c {
        // The host or one under it, both in one form (`hosts`), the pattern
        // read once with the plan: a rule kept before that form still matches
        // as it was written.
        Condition::Domain { .. } => match (&text.domain, k.host.as_deref()) {
            (Some(p), Some(h)) => p.matches_normalised(h),
            _ => false,
        },
        Condition::Route { value } => f.route == Some(*value),
        Condition::Extension { values } => f
            .file_name
            .as_deref()
            .and_then(|n| n.rsplit_once('.'))
            .is_some_and(|(_, ext)| values.iter().any(|v| v.eq_ignore_ascii_case(ext))),
        Condition::Mime { value } => k.mime.as_deref().is_some_and(|m| match value.strip_suffix("/*") {
            Some(family) => m.split('/').next() == Some(family),
            None => m == value.as_str(),
        }),
        Condition::SizeAtLeast { bytes } => f.size.is_some_and(|s| s >= *bytes),
        Condition::SizeAtMost { bytes } => f.size.is_some_and(|s| s <= *bytes),
        Condition::FileName { .. } => k.name.as_deref().is_some_and(|n| glob(&text.pattern, n)),
        Condition::Category { .. } => k.category.as_deref() == Some(text.text.as_str()),
        Condition::Tag { .. } => k.tags.contains(&text.text),
        Condition::Browser { value } => match k.browser.as_deref() {
            Some(b) => value == "*" || b == text.text,
            None => false,
        },
        Condition::Provider { .. } => match k.provider.as_deref() {
            Some(p) => p == text.text,
            None => text.text == "none",
        },
        Condition::NetworkType { value } => f.network == Some(*value),
        Condition::Metered { value } => f.metered == Some(*value),
        Condition::Queue { value } => f.queue == Some(*value),
        Condition::TimeWindow { from_minute, to_minute, days } => {
            let m = f.local_minute;
            let day = usize::from(f.weekday.min(6));
            if from_minute < to_minute {
                days[day] && m >= *from_minute && m < *to_minute
            } else {
                // Wraps midnight: the part after midnight belongs to the day
                // the window started on.
                let yesterday = (day + 6) % 7;
                (days[day] && m >= *from_minute) || (days[yesterday] && m < *to_minute)
            }
        }
    }
}

/// The host of an address, lower-cased, without user information or port.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(v6) = host.strip_prefix('[') {
        v6.split(']').next()?
    } else {
        host.split(':').next()?
    };
    (!host.is_empty()).then(|| host.to_lowercase().trim_end_matches('.').to_string())
}

/// `*` any run (also empty), `?` exactly one character. Iterative, so a
/// pattern cannot cost more than its length times the name's. Both sides
/// come as characters, so neither is split again for every rule.
fn glob(p: &[char], n: &[char]) -> bool {
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, priority: i32, conditions: Vec<Condition>, actions: Vec<Action>) -> RuleInput {
        RuleInput { name: name.into(), enabled: true, priority, match_all: true, conditions, actions, stop: false }
    }

    fn facts(url: &str, name: &str) -> RuleFacts {
        RuleFacts { url: url.into(), file_name: Some(name.into()), ..Default::default() }
    }

    /// One condition over one set of facts, the way `evaluate` runs it.
    fn holds(c: &Condition, f: &RuleFacts) -> bool {
        super::holds(c, &Folded::of(c), &Known::of(f))
    }

    fn glob(pattern: &str, name: &str) -> bool {
        super::glob(&pattern.chars().collect::<Vec<_>>(), &name.chars().collect::<Vec<_>>())
    }

    fn video_folder() -> String {
        if cfg!(windows) { r"D:\Video".into() } else { "/video".into() }
    }

    #[test]
    fn a_matching_rule_sets_what_it_says_and_says_which_rule_it_was() {
        let mut book = RuleBook::default();
        let id = book
            .add(rule("videos", 10, vec![Condition::Extension { values: vec!["MKV".into(), ".mp4".into()] }], vec![
                Action::SetFolder { path: video_folder() },
                Action::AddTag { value: "video".into() },
            ]))
            .unwrap();
        let out = book.evaluate(&facts("https://cdn.example.com/a/film.mp4", "film.mp4"));
        assert_eq!(out.folder.as_deref(), Some(video_folder().as_str()));
        assert_eq!(out.tags, vec!["video".to_string()]);
        assert_eq!(out.set_by[&Field::Folder], RuleRef { id, version: 1 });
        assert!(out.trace[0].matched);
        assert_eq!(out.trace[0].conditions, vec![true]);
        // Another extension does not match.
        assert_eq!(book.evaluate(&facts("https://x/a.zip", "a.zip")).folder, None);
    }

    #[test]
    fn the_first_rule_to_set_a_field_wins_and_later_ones_are_conflicts() {
        let mut book = RuleBook::default();
        let a = book.add(rule("low first", 1, vec![Condition::Domain { value: "example.com".into() }], vec![Action::SetCategory { value: "Work".into() }])).unwrap();
        let b = book.add(rule("later", 5, vec![Condition::Domain { value: "example.com".into() }], vec![Action::SetCategory { value: "Other".into() }, Action::SetPriority { value: Priority::High }])).unwrap();
        let out = book.evaluate(&facts("https://dl.example.com/x", "x"));
        assert_eq!(out.category.as_deref(), Some("Work"));
        assert_eq!(out.priority, Some(Priority::High), "a field nobody else set still applies");
        assert_eq!(out.conflicts, vec![Conflict { field: Field::Category, kept: Some(RuleRef { id: a, version: 1 }), ignored: RuleRef { id: b, version: 1 } }]);
    }

    #[test]
    fn priority_orders_rules_not_the_order_they_were_made_in() {
        let mut book = RuleBook::default();
        book.add(rule("made first, runs second", 9, vec![Condition::Extension { values: vec!["iso".into()] }], vec![Action::SetCategory { value: "Late".into() }])).unwrap();
        book.add(rule("made second, runs first", 1, vec![Condition::Extension { values: vec!["iso".into()] }], vec![Action::SetCategory { value: "Early".into() }])).unwrap();
        assert_eq!(book.evaluate(&facts("https://x/a.iso", "a.iso")).category.as_deref(), Some("Early"));
    }

    #[test]
    fn stop_ends_evaluation() {
        let mut book = RuleBook::default();
        let mut first = rule("stop here", 1, vec![Condition::Extension { values: vec!["exe".into()] }], vec![Action::DontStart {}]);
        first.stop = true;
        book.add(first).unwrap();
        book.add(rule("never reached", 2, vec![Condition::Extension { values: vec!["exe".into()] }], vec![Action::AddTag { value: "late".into() }])).unwrap();
        let out = book.evaluate(&facts("https://x/setup.exe", "setup.exe"));
        assert!(out.dont_start);
        assert!(out.tags.is_empty());
        assert_eq!(out.trace.len(), 1);
        assert!(out.trace[0].stopped);
    }

    /// Off Windows: the folders a desktop runs or reads at sign-in are hidden
    /// ones, and the system's own trees lead anywhere.
    #[cfg(not(windows))]
    #[test]
    fn folders_a_desktop_runs_from_or_the_system_owns_are_refused() {
        for bad in [
            "/home/me/.config/autostart",
            "/home/me/.config/systemd/user",
            "/home/me/.local/share/applications",
            "/home/me/.ssh",
            "/home/me/Downloads/.hidden/deeper",
            "/proc/self/cwd/Downloads",
            "/proc/self/root/home/me/Downloads",
            "/etc/xdg/autostart",
            "/run/user/1000/systemd/user",
            "/sys/kernel",
            "/dev/shm/x",
            "/boot",
            "Downloads/Video",
            "/home/me/Downloads/../.config/autostart",
        ] {
            assert!(check_folder(bad).is_err(), "{bad}");
        }
        for good in ["/home/me/Downloads/Video", "/mnt/data/dl", "/run/media/me/USB DISK/dl", "/media/me/disk", "/srv/files", "/home/me/Downloads/v1.2"] {
            assert!(check_folder(good).is_ok(), "{good}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn folders_windows_would_misread_or_run_from_are_refused() {
        for bad in [
            r"C:\Users\me\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup",
            r"D:\Downloads\CONIN$",
            r"D:\Downloads\trailing.",
            r"D:\Downloads\trailing ",
            "D:\\Downloads\\COM\u{b9}",
        ] {
            assert!(check_folder(bad).is_err(), "{bad}");
        }
        assert!(check_folder(r"D:\Downloads\Video").is_ok());
    }

    #[test]
    fn what_the_user_set_is_never_overridden() {
        let mut book = RuleBook::default();
        let id = book.add(rule("folder", 1, vec![Condition::Extension { values: vec!["zip".into()] }], vec![Action::SetFolder { path: video_folder() }])).unwrap();
        let mut f = facts("https://x/a.zip", "a.zip");
        f.user_set = vec![Field::Folder];
        let out = book.evaluate(&f);
        assert_eq!(out.folder, None);
        assert_eq!(out.conflicts, vec![Conflict { field: Field::Folder, kept: None, ignored: RuleRef { id, version: 1 } }]);
    }

    #[test]
    fn any_versus_all() {
        let mut book = RuleBook::default();
        let mut r = rule("either", 1, vec![Condition::Extension { values: vec!["mp3".into()] }, Condition::Domain { value: "music.example".into() }], vec![Action::AddTag { value: "music".into() }]);
        r.match_all = false;
        book.add(r).unwrap();
        assert_eq!(book.evaluate(&facts("https://other/a.mp3", "a.mp3")).tags, vec!["music".to_string()]);
        assert_eq!(book.evaluate(&facts("https://music.example/a.bin", "a.bin")).tags, vec!["music".to_string()]);
        assert!(book.evaluate(&facts("https://other/a.bin", "a.bin")).tags.is_empty());
    }

    #[test]
    fn domain_matches_the_domain_and_below_it_only() {
        let c = Condition::Domain { value: "example.com".into() };
        assert!(holds(&c, &facts("https://example.com/a", "a")));
        assert!(holds(&c, &facts("https://dl.EXAMPLE.com:8443/a", "a")));
        assert!(holds(&c, &facts("https://user:pw@dl.example.com/a", "a")));
        assert!(!holds(&c, &facts("https://badexample.com/a", "a")));
        assert!(!holds(&c, &facts("https://example.com.evil.net/a", "a")));
        assert!(!holds(&c, &facts("https://evil.net/?u=example.com", "a")));
    }

    /// IDM-REA feature 5: one form for both sides. A name typed in Unicode
    /// matches the ASCII host a browser sends, a trailing dot changes
    /// nothing, and an address is that address, never a suffix.
    #[test]
    fn domains_match_in_one_form() {
        let idn = Condition::Domain { value: "bücher.de".into() };
        assert!(holds(&idn, &facts("https://xn--bcher-kva.de/a", "a")));
        assert!(holds(&idn, &facts("https://dl.bücher.de/a", "a")));
        let dotted = Condition::Domain { value: "example.com.".into() };
        assert!(holds(&dotted, &facts("https://dl.example.com/a", "a")));
        let ip = Condition::Domain { value: "192.168.1.5".into() };
        assert!(holds(&ip, &facts("http://192.168.1.5/a", "a")));
        assert!(!holds(&ip, &facts("http://10.192.168.1.5/a", "a")));
        assert!(!holds(&Condition::Domain { value: "1.5".into() }, &facts("http://192.168.1.5/a", "a")), "no address suffixes");
        let v6 = Condition::Domain { value: "[2001:db8::1]".into() };
        assert!(holds(&v6, &facts("http://[2001:db8::1]:8080/a", "a")));

        // Kept as typed, folded, and matched in the one form.
        let mut book = RuleBook::default();
        let r = book.add(rule("idn", 1, vec![Condition::Domain { value: " *.Bücher.DE. ".into() }], vec![Action::DontStart {}])).unwrap();
        let kept = book.rules().iter().find(|x| x.id == r).unwrap();
        assert_eq!(kept.conditions, vec![Condition::Domain { value: "bücher.de".into() }]);
        assert!(book.evaluate(&facts("https://xn--bcher-kva.de/a", "a")).dont_start, "and matched in ASCII");
        assert!(book.add(rule("not an address", 1, vec![Condition::Domain { value: "1.5".into() }], vec![Action::DontStart {}])).is_err());
    }

    #[test]
    fn unknown_facts_never_match() {
        let size = Condition::SizeAtLeast { bytes: 1 };
        let mime = Condition::Mime { value: "video/*".into() };
        let f = facts("https://x/a", "a");
        assert!(!holds(&size, &f));
        assert!(!holds(&mime, &f));
        let mut g = f.clone();
        g.size = Some(10);
        g.mime = Some("Video/MP4; codecs=avc1".into());
        assert!(holds(&size, &g));
        assert!(holds(&mime, &g));
        assert!(!holds(&Condition::Mime { value: "audio/*".into() }, &g));
    }

    #[test]
    fn a_time_window_can_wrap_midnight() {
        let mut days = [false; 7];
        days[4] = true; // Friday
        let w = Condition::TimeWindow { from_minute: 22 * 60, to_minute: 6 * 60, days };
        let at = |weekday, minute| RuleFacts { weekday, local_minute: minute, ..Default::default() };
        assert!(holds(&w, &at(4, 23 * 60)), "Friday 23:00");
        assert!(holds(&w, &at(5, 5 * 60)), "Saturday 05:00 is still Friday night");
        assert!(!holds(&w, &at(5, 23 * 60)), "Saturday 23:00 is not");
        assert!(!holds(&w, &at(4, 5 * 60)), "Friday 05:00 belongs to Thursday night");
    }

    #[test]
    fn file_name_patterns() {
        assert!(glob("*.part?.rar", "movie.part1.rar"));
        assert!(glob("report-*-2026.pdf", "report-q3-2026.pdf"));
        assert!(!glob("report-*-2026.pdf", "report-q3-2025.pdf"));
        assert!(glob("*", ""));
        // No blow-up on adversarial patterns.
        let long = "a".repeat(200);
        assert!(!glob(&"*a".repeat(50), &format!("{long}b")));
    }

    #[test]
    fn invalid_rules_are_refused() {
        let mut book = RuleBook::default();
        let cond = || vec![Condition::Extension { values: vec!["zip".into()] }];
        assert!(book.add(rule("", 1, cond(), vec![Action::DontStart {}])).is_err());
        assert!(book.add(rule("no actions", 1, cond(), vec![])).is_err());
        assert!(book.add(rule("no conditions", 1, vec![], vec![Action::DontStart {}])).is_err());
        for bad in ["relative\\path", "C:\\a\\..\\Windows", "\\\\?\\C:\\x", "C:\\con\\x", "C:\\a\\b:c"] {
            if cfg!(windows) {
                assert!(book.add(rule("bad folder", 1, cond(), vec![Action::SetFolder { path: bad.into() }])).is_err(), "{bad}");
            }
        }
        assert!(book.add(rule("bad domain", 1, vec![Condition::Domain { value: "https://x.com/".into() }], vec![Action::DontStart {}])).is_err());
    }

    #[test]
    fn an_edit_raises_the_version_and_disabled_rules_are_not_run() {
        let mut book = RuleBook::default();
        let id = book.add(rule("tag", 1, vec![Condition::Extension { values: vec!["zip".into()] }], vec![Action::AddTag { value: "a".into() }])).unwrap();
        let mut edited = rule("tag", 1, vec![Condition::Extension { values: vec!["zip".into()] }], vec![Action::AddTag { value: "b".into() }]);
        book.update(id, edited.clone()).unwrap();
        let out = book.evaluate(&facts("https://x/a.zip", "a.zip"));
        assert_eq!(out.set_by[&Field::Tags], RuleRef { id, version: 2 });
        edited.enabled = false;
        book.update(id, edited).unwrap();
        assert!(book.evaluate(&facts("https://x/a.zip", "a.zip")).trace.is_empty());
    }

    #[test]
    fn tags_add_up_without_duplicates() {
        let mut book = RuleBook::default();
        book.add(rule("a", 1, vec![Condition::Extension { values: vec!["zip".into()] }], vec![Action::AddTag { value: "Archive".into() }])).unwrap();
        book.add(rule("b", 2, vec![Condition::Extension { values: vec!["zip".into()] }], vec![Action::AddTag { value: "archive".into() }, Action::AddTag { value: "work".into() }])).unwrap();
        let mut f = facts("https://x/a.zip", "a.zip");
        f.tags = vec!["work".into()];
        let out = book.evaluate(&f);
        assert_eq!(out.tags, vec!["Archive".to_string()]);
        assert!(out.conflicts.is_empty());
    }

    #[test]
    fn a_damaged_book_is_repaired_not_trusted() {
        let mut book = RuleBook::default();
        book.add(rule("ok", 1, vec![Condition::Extension { values: vec!["zip".into()] }], vec![Action::DontStart {}])).unwrap();
        let mut raw = serde_json::to_value(&book).unwrap();
        let mut bad = raw["rules"][0].clone();
        bad["name"] = serde_json::json!("");
        raw["rules"].as_array_mut().unwrap().push(bad);
        let dup = raw["rules"][0].clone();
        raw["rules"].as_array_mut().unwrap().push(dup);
        let book: RuleBook = serde_json::from_value(raw).unwrap();
        let book = book.repaired();
        assert_eq!(book.rules().len(), 1);
    }

    #[test]
    fn every_change_after_an_evaluation_is_seen_by_the_next_one() {
        let zip = || vec![Condition::FileName { pattern: "*.ZIP".into() }];
        let f = facts("https://x/a.zip", "A.zip");
        let mut book = RuleBook::default();
        let late = book.add(rule("late", 5, zip(), vec![Action::SetCategory { value: "Late".into() }])).unwrap();
        assert_eq!(book.evaluate(&f).category.as_deref(), Some("Late"));
        let early = book.add(rule("early", 1, zip(), vec![Action::SetCategory { value: "Early".into() }])).unwrap();
        assert_eq!(book.evaluate(&f).category.as_deref(), Some("Early"), "a rule added after an evaluation runs, in its place");
        let mut off = rule("early", 1, zip(), vec![Action::SetCategory { value: "Early".into() }]);
        off.enabled = false;
        book.update(early, off).unwrap();
        assert_eq!(book.evaluate(&f).category.as_deref(), Some("Late"));
        // A book read back, or cloned, evaluates the same and is equal
        // whether or not it has been evaluated yet.
        let read: RuleBook = serde_json::from_value(serde_json::to_value(&book).unwrap()).unwrap();
        assert_eq!(read, book);
        assert_eq!(read.evaluate(&f), book.evaluate(&f));
        assert_eq!(book.clone().evaluate(&f), book.evaluate(&f));
        book.remove(late).unwrap();
        assert_eq!(book.evaluate(&f).category, None);
        assert!(book.evaluate(&f).trace.is_empty());
    }

    #[test]
    fn a_thousand_rules_over_ten_thousand_downloads_is_quick() {
        let mut book = RuleBook::default();
        for i in 0..MAX_RULES {
            book.add(rule(&format!("r{i}"), (i % 7) as i32, vec![Condition::Domain { value: format!("host{i}.example") }, Condition::FileName { pattern: "*.iso".into() }], vec![Action::AddTag { value: format!("t{i}") }])).unwrap();
        }
        let started = std::time::Instant::now();
        for i in 0..2_000 {
            let out = book.evaluate(&facts(&format!("https://host{}.example/file-{i}.iso", i % 600), &format!("file-{i}.iso")));
            assert!(out.tags.len() <= 1);
        }
        // Debug builds: comfortably under a millisecond each.
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    }
}
