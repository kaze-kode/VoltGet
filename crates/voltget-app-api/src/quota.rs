// SPDX-License-Identifier: AGPL-3.0-only
//! Data quotas: how much VoltGet may download in an hour, a day, a week or a
//! month — over everything, one queue, or one network adapter.
//!
//! A quota that is used up does not fail anything. What it covers waits,
//! as Queued with [`WaitReason::Quota`](crate::queues::WaitReason::Quota),
//! until its period resets or the user allows more for the rest of the
//! period; a download already running is stopped the way a stopped queue
//! stops it and waits the same way. An adapter's quota takes only that
//! adapter away: a download that has another carries on over it, and one
//! that has none waits.
//!
//! **What is counted** is network traffic, at the socket
//! (`voltget_core::net::traffic`): for a file or a stream over HTTP(S) or
//! FTP, every byte that arrived for the download over all its runs, kept or
//! not, read or not, headers and TLS included, adapter by adapter. What was
//! still on its way when a connection closed cannot be measured and is
//! estimated; the estimate is in the count, and told apart in
//! [`QuotaStatus::estimated_bytes`]. A torrent counts the pieces it fetched
//! from the network and verified — never what a check found already on disk
//! — and per adapter too: a Multi-WAN torrent each adapter what it carried,
//! any other torrent the adapter Windows routes it over at that moment.
//! Read once a second and charged to every quota that covers the download:
//! the global one, its queue's, each adapter's for what that adapter
//! carried, and the metered-networks quota for what metered adapters
//! carried. TCP/IP's own headers, what TCP sent twice and a torrent's
//! overhead and upload are not counted, so a quota meant to match a
//! provider's cap should still leave a little room. Up to a second's worth
//! of transfer can land after a quota is reached, before it is enforced.
//!
//! **What a used-up quota does** is the quota's `action`: hold what it
//! covers (the default), or only warn. A quota may also warn when it passes
//! a share of its limit (`warn_percent`). Each warning is given once per
//! period (`due_warnings`).
//!
//! **Periods** follow the computer's local clock: an hour, a calendar day
//! from midnight, an ISO week from Monday, or a month from a chosen day
//! (1–28). A period is named by its local start (`period_key`), so a new
//! period — including one that begins because the clock or the time zone
//! changed — resets the count exactly once, and a restart in the same
//! period keeps it. On the night the clocks go back the repeated hour is
//! its own hour: the key carries the UTC offset.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, Offset, TimeZone, Timelike};
use serde::{Deserialize, Serialize};

use crate::queues::QueueId;

/// At most this many quotas.
pub const MAX_QUOTAS: usize = 32;
/// The smallest limit accepted: anything below is a typo, not a plan.
pub const MIN_LIMIT_BYTES: u64 = 1024 * 1024;

/// What a quota covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum QuotaScope {
    /// Every download.
    All,
    /// The downloads in one queue.
    Queue(QueueId),
    /// The bytes one adapter carries, by its name as Windows shows it
    /// ("Wi-Fi", "Cellular"): an adapter's index can change between starts,
    /// its name does not unless the user renames it.
    Adapter(String),
    /// The bytes every adapter Windows marks as metered carries (a phone's
    /// hotspot, a cellular modem, a network set as metered), whichever it
    /// is. Used up, every metered adapter is taken away.
    Metered,
}

/// What a used-up quota does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaAction {
    /// What it covers waits until the period resets or the user allows more.
    #[default]
    Hold,
    /// Nothing waits; the user is told.
    Warn,
}

/// How often a quota starts again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "reset_day")]
pub enum QuotaPeriod {
    Hourly,
    Daily,
    /// ISO weeks, from Monday 00:00.
    Weekly,
    /// From 00:00 on this day of the month, 1–28.
    Monthly(u8),
}

/// One quota, as the user set it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    pub id: u32,
    pub scope: QuotaScope,
    pub period: QuotaPeriod,
    pub limit_bytes: u64,
    pub enabled: bool,
    #[serde(default)]
    pub action: QuotaAction,
    /// Also warn when this share of the limit is used, 1–99.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_percent: Option<u8>,
}

/// A quota as the user submits it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaInput {
    pub scope: QuotaScope,
    pub period: QuotaPeriod,
    pub limit_bytes: u64,
    pub enabled: bool,
    #[serde(default)]
    pub action: QuotaAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_percent: Option<u8>,
}

/// What a quota has used in its current period.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaUsage {
    /// The period this count belongs to (see the module docs).
    pub period_key: String,
    pub used_bytes: u64,
    /// Of `used_bytes`, estimated rather than measured.
    #[serde(default)]
    pub estimated_bytes: u64,
    /// The user allowed this period to go over.
    #[serde(default)]
    pub overridden: bool,
    /// Warnings already given this period: 1 the share, 2 the limit.
    #[serde(default)]
    pub warned: u8,
}

/// A quota with its current state, for the UI and the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaStatus {
    pub quota: Quota,
    pub used_bytes: u64,
    /// Of `used_bytes`, what was still on its way when connections closed:
    /// estimated, the rest is measured.
    #[serde(default)]
    pub estimated_bytes: u64,
    /// When the current period ends, in seconds since 1970.
    pub resets_at_unix: i64,
    /// Used up, and not allowed over, and holding: what it covers waits.
    pub exhausted: bool,
    pub overridden: bool,
    /// Past its warning share, or its limit for a quota that only warns.
    #[serde(default)]
    pub warning: bool,
}

/// A warning a quota gives: it passed its warning share, or its limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaWarning {
    pub quota: Quota,
    pub used_bytes: u64,
    /// The limit itself was reached (else the warning share).
    pub reached_limit: bool,
    pub resets_at_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuotaError {
    #[error("a quota must be at least 1 MB")]
    TooSmall,
    #[error("that quota is larger than VoltGet can count")]
    TooLarge,
    #[error("a monthly quota resets on a day from 1 to 28")]
    BadResetDay,
    #[error("name the adapter the quota is for")]
    NoAdapter,
    #[error("there is no such queue")]
    UnknownQueue,
    #[error("VoltGet keeps at most {MAX_QUOTAS} quotas")]
    TooMany,
    #[error("there is no such quota")]
    Unknown,
    #[error("a quota for that already exists")]
    Duplicate,
    #[error("warn at a share from 1 to 99 percent")]
    BadWarnPercent,
}

/// Every quota and what each has used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaBook {
    quotas: Vec<Quota>,
    #[serde(default)]
    usage: BTreeMap<u32, QuotaUsage>,
}

/// The period containing `now`: its key, its start and its end (seconds).
pub fn period_of<Tz: TimeZone>(period: QuotaPeriod, now: i64, tz: &Tz) -> (String, i64, i64) {
    let t = tz.timestamp_opt(now, 0).single().unwrap_or_else(|| tz.timestamp_opt(0, 0).unwrap());
    let date = t.date_naive();
    match period {
        QuotaPeriod::Hourly => {
            let start = now - i64::from(t.minute()) * 60 - i64::from(t.second());
            let offset = t.offset().fix().local_minus_utc();
            let key = format!("{}T{:02}{:+05}", date, t.hour(), offset / 36);
            (key, start, start + 3600)
        }
        QuotaPeriod::Daily => {
            let next = date.succ_opt().unwrap_or(date);
            (date.to_string(), local_midnight(date, tz), local_midnight(next, tz))
        }
        QuotaPeriod::Weekly => {
            let monday = date - ChronoDuration::days(i64::from(date.weekday().num_days_from_monday()));
            let week = monday.iso_week();
            let key = format!("{}-W{:02}", week.year(), week.week());
            (key, local_midnight(monday, tz), local_midnight(monday + ChronoDuration::days(7), tz))
        }
        QuotaPeriod::Monthly(day) => {
            let day = u32::from(day.clamp(1, 28));
            let this = NaiveDate::from_ymd_opt(date.year(), date.month(), day).expect("days 1-28 exist in every month");
            let start = if date >= this { this } else { add_months(this, -1) };
            let key = format!("{}-{:02}", start.year(), start.month());
            (key, local_midnight(start, tz), local_midnight(add_months(start, 1), tz))
        }
    }
}

fn add_months(d: NaiveDate, n: i32) -> NaiveDate {
    let months = d.year() * 12 + d.month0() as i32 + n;
    NaiveDate::from_ymd_opt(months.div_euclid(12), months.rem_euclid(12) as u32 + 1, d.day()).unwrap_or(d)
}

/// The first moment of `date` in `tz`. Where midnight does not exist (a
/// zone that moves its clocks at midnight), the first minute after it that
/// does.
fn local_midnight<Tz: TimeZone>(date: NaiveDate, tz: &Tz) -> i64 {
    let midnight = date.and_hms_opt(0, 0, 0).expect("midnight");
    for minutes in 0..=180 {
        if let Some(t) = tz.from_local_datetime(&(midnight + ChronoDuration::minutes(minutes))).earliest() {
            return t.timestamp();
        }
    }
    tz.from_utc_datetime(&midnight).timestamp()
}

fn validate(input: &QuotaInput, queue_exists: impl Fn(QueueId) -> bool) -> Result<QuotaInput, QuotaError> {
    if input.limit_bytes < MIN_LIMIT_BYTES {
        return Err(QuotaError::TooSmall);
    }
    if input.limit_bytes > 1 << 60 {
        return Err(QuotaError::TooLarge);
    }
    if let QuotaPeriod::Monthly(d) = input.period {
        if !(1..=28).contains(&d) {
            return Err(QuotaError::BadResetDay);
        }
    }
    let scope = match &input.scope {
        QuotaScope::Adapter(name) => {
            let name: String = name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
            if name.is_empty() {
                return Err(QuotaError::NoAdapter);
            }
            QuotaScope::Adapter(name)
        }
        QuotaScope::Queue(q) if !queue_exists(*q) => return Err(QuotaError::UnknownQueue),
        other => other.clone(),
    };
    if input.warn_percent.is_some_and(|p| !(1..=99).contains(&p)) {
        return Err(QuotaError::BadWarnPercent);
    }
    Ok(QuotaInput { scope, ..input.clone() })
}

fn same_scope(a: &QuotaScope, b: &QuotaScope) -> bool {
    match (a, b) {
        (QuotaScope::Adapter(x), QuotaScope::Adapter(y)) => x.eq_ignore_ascii_case(y),
        _ => a == b,
    }
}

impl QuotaBook {
    pub fn quotas(&self) -> &[Quota] {
        &self.quotas
    }

    pub fn add(&mut self, input: QuotaInput, queue_exists: impl Fn(QueueId) -> bool) -> Result<u32, QuotaError> {
        let input = validate(&input, queue_exists)?;
        if self.quotas.len() >= MAX_QUOTAS {
            return Err(QuotaError::TooMany);
        }
        if self.quotas.iter().any(|q| same_scope(&q.scope, &input.scope) && q.period == input.period) {
            return Err(QuotaError::Duplicate);
        }
        let id = self.quotas.iter().map(|q| q.id).max().unwrap_or(0) + 1;
        self.quotas.push(Quota {
            id,
            scope: input.scope,
            period: input.period,
            limit_bytes: input.limit_bytes,
            enabled: input.enabled,
            action: input.action,
            warn_percent: input.warn_percent,
        });
        Ok(id)
    }

    /// Change a quota. A new period kind starts its count again; a new
    /// limit or scope keeps what was used.
    pub fn update(&mut self, id: u32, input: QuotaInput, queue_exists: impl Fn(QueueId) -> bool) -> Result<(), QuotaError> {
        let input = validate(&input, queue_exists)?;
        if self.quotas.iter().any(|q| q.id != id && same_scope(&q.scope, &input.scope) && q.period == input.period) {
            return Err(QuotaError::Duplicate);
        }
        let q = self.quotas.iter_mut().find(|q| q.id == id).ok_or(QuotaError::Unknown)?;
        if q.period != input.period {
            self.usage.remove(&id);
        }
        *q = Quota {
            id,
            scope: input.scope,
            period: input.period,
            limit_bytes: input.limit_bytes,
            enabled: input.enabled,
            action: input.action,
            warn_percent: input.warn_percent,
        };
        if let Some(u) = self.usage.get_mut(&id) {
            // A new limit or share may warn again.
            u.warned = 0;
        }
        Ok(())
    }

    pub fn remove(&mut self, id: u32) -> Result<(), QuotaError> {
        let before = self.quotas.len();
        self.quotas.retain(|q| q.id != id);
        self.usage.remove(&id);
        if self.quotas.len() == before {
            return Err(QuotaError::Unknown);
        }
        Ok(())
    }

    /// A queue was deleted: its quotas go with it.
    pub fn forget_queue(&mut self, queue: QueueId) {
        let gone: Vec<u32> = self.quotas.iter().filter(|q| q.scope == QuotaScope::Queue(queue)).map(|q| q.id).collect();
        for id in gone {
            let _ = self.remove(id);
        }
    }

    /// Start each quota's count again whose period has ended. Returns
    /// whether anything that was used up is not any more.
    pub fn roll<Tz: TimeZone>(&mut self, now: i64, tz: &Tz) -> bool {
        let mut freed = false;
        for q in &self.quotas {
            let (key, _, _) = period_of(q.period, now, tz);
            let u = self.usage.entry(q.id).or_default();
            if u.period_key != key {
                if u.used_bytes >= q.limit_bytes && !u.overridden && q.action == QuotaAction::Hold {
                    freed = true;
                }
                *u = QuotaUsage { period_key: key, ..QuotaUsage::default() };
            }
        }
        self.usage.retain(|id, _| self.quotas.iter().any(|q| q.id == *id));
        freed
    }

    /// Charge what a download in `queue` moved: `total` to the global and
    /// queue quotas, each adapter's share to that adapter's, and the shares
    /// of the adapters in `metered` (lower case) to the metered quota.
    pub fn charge<Tz: TimeZone>(&mut self, now: i64, tz: &Tz, queue: QueueId, total: u64, by_adapter: &[(String, u64)], metered: &BTreeSet<String>) {
        let by_adapter: Vec<(String, Moved)> = by_adapter.iter().map(|(a, b)| (a.clone(), Moved { bytes: *b, estimated: 0 })).collect();
        self.charge_moved(now, tz, queue, Moved { bytes: total, estimated: 0 }, &by_adapter, metered);
    }

    /// [`Self::charge`], the estimated part known.
    fn charge_moved<Tz: TimeZone>(&mut self, now: i64, tz: &Tz, queue: QueueId, total: Moved, by_adapter: &[(String, Moved)], metered: &BTreeSet<String>) {
        if total.bytes == 0 && by_adapter.iter().all(|(_, b)| b.bytes == 0) {
            return;
        }
        self.roll(now, tz);
        for q in self.quotas.iter().filter(|q| q.enabled) {
            let moved: Moved = match &q.scope {
                QuotaScope::All => total,
                QuotaScope::Queue(id) if *id == queue => total,
                QuotaScope::Queue(_) => Moved::default(),
                QuotaScope::Adapter(name) => by_adapter.iter().filter(|(a, _)| a.eq_ignore_ascii_case(name)).map(|(_, b)| *b).sum(),
                QuotaScope::Metered => by_adapter.iter().filter(|(a, _)| metered.contains(&a.to_lowercase())).map(|(_, b)| *b).sum(),
            };
            if moved.bytes > 0 {
                let u = self.usage.entry(q.id).or_default();
                u.used_bytes = u.used_bytes.saturating_add(moved.bytes);
                u.estimated_bytes = u.estimated_bytes.saturating_add(moved.estimated);
            }
        }
    }

    /// Used up and holding what it covers. A quota that only warns never is.
    fn is_exhausted(&self, q: &Quota) -> bool {
        q.enabled && q.action == QuotaAction::Hold && self.usage.get(&q.id).is_some_and(|u| u.used_bytes >= q.limit_bytes && !u.overridden)
    }

    /// Whether the metered-networks quota is used up: every metered adapter
    /// is then taken away.
    pub fn metered_exhausted(&self) -> bool {
        self.quotas.iter().any(|q| q.scope == QuotaScope::Metered && self.is_exhausted(q))
    }

    /// Warnings due now, each given once per period: a quota that passed
    /// its warning share, and one that only warns and reached its limit.
    /// They are marked given.
    pub fn due_warnings<Tz: TimeZone>(&mut self, now: i64, tz: &Tz) -> Vec<QuotaWarning> {
        let mut out = Vec::new();
        for q in self.quotas.iter().filter(|q| q.enabled) {
            let (key, _, end) = period_of(q.period, now, tz);
            let Some(u) = self.usage.get_mut(&q.id).filter(|u| u.period_key == key) else { continue };
            let reached = u.used_bytes >= q.limit_bytes;
            let share = q.warn_percent.is_some_and(|p| u.used_bytes.saturating_mul(100) >= q.limit_bytes.saturating_mul(p as u64));
            let level = if reached && q.action == QuotaAction::Warn { 2 } else if share { 1 } else { 0 };
            // Both passed since the last look (one large step, or a late
            // one): the share is still told, before the limit.
            for l in u.warned + 1..=level {
                if l == 1 && !share {
                    continue;
                }
                out.push(QuotaWarning { quota: q.clone(), used_bytes: u.used_bytes, reached_limit: l == 2, resets_at_unix: end });
            }
            u.warned = u.warned.max(level);
        }
        out
    }

    /// Whether a download in `queue` must wait, and until when (seconds):
    /// the latest reset among the global and queue quotas that are used up.
    pub fn blocks_queue<Tz: TimeZone>(&self, queue: QueueId, now: i64, tz: &Tz) -> Option<i64> {
        self.quotas
            .iter()
            .filter(|q| matches!(&q.scope, QuotaScope::All) || q.scope == QuotaScope::Queue(queue))
            .filter(|q| self.is_exhausted(q))
            .map(|q| period_of(q.period, now, tz).2)
            .max()
    }

    /// Adapters whose quota is used up, lower case.
    pub fn exhausted_adapters(&self) -> BTreeSet<String> {
        self.quotas
            .iter()
            .filter(|q| self.is_exhausted(q))
            .filter_map(|q| match &q.scope {
                QuotaScope::Adapter(n) => Some(n.to_lowercase()),
                _ => None,
            })
            .collect()
    }

    /// When the earliest used-up adapter quota resets (seconds).
    pub fn adapter_reset<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> Option<i64> {
        self.quotas
            .iter()
            .filter(|q| matches!(q.scope, QuotaScope::Adapter(_) | QuotaScope::Metered) && self.is_exhausted(q))
            .map(|q| period_of(q.period, now, tz).2)
            .min()
    }

    /// Let a used-up quota go over for the rest of its period.
    pub fn allow_over<Tz: TimeZone>(&mut self, id: u32, now: i64, tz: &Tz) -> Result<(), QuotaError> {
        if !self.quotas.iter().any(|q| q.id == id) {
            return Err(QuotaError::Unknown);
        }
        self.roll(now, tz);
        self.usage.entry(id).or_default().overridden = true;
        Ok(())
    }

    pub fn status<Tz: TimeZone>(&self, now: i64, tz: &Tz) -> Vec<QuotaStatus> {
        self.quotas
            .iter()
            .map(|q| {
                let (key, _, end) = period_of(q.period, now, tz);
                let usage = self.usage.get(&q.id).filter(|u| u.period_key == key);
                let used = usage.map_or(0, |u| u.used_bytes);
                let overridden = usage.is_some_and(|u| u.overridden);
                let share = q.warn_percent.is_some_and(|p| used.saturating_mul(100) >= q.limit_bytes.saturating_mul(p as u64));
                QuotaStatus {
                    quota: q.clone(),
                    used_bytes: used,
                    estimated_bytes: usage.map_or(0, |u| u.estimated_bytes),
                    resets_at_unix: end,
                    exhausted: q.enabled && q.action == QuotaAction::Hold && used >= q.limit_bytes && !overridden,
                    overridden,
                    warning: q.enabled && (share || (q.action == QuotaAction::Warn && used >= q.limit_bytes)),
                }
            })
            .collect()
    }

    /// Drop quotas whose queue is gone and usage no quota owns. For a book
    /// read from disk.
    pub fn repaired(mut self, queue_exists: impl Fn(QueueId) -> bool) -> Self {
        self.quotas.retain(|q| match &q.scope {
            QuotaScope::Queue(id) => queue_exists(*id),
            QuotaScope::Adapter(n) => !n.trim().is_empty(),
            QuotaScope::All | QuotaScope::Metered => true,
        } && q.limit_bytes >= MIN_LIMIT_BYTES);
        self.quotas.truncate(MAX_QUOTAS);
        let ids: BTreeSet<u32> = self.quotas.iter().map(|q| q.id).collect();
        self.usage.retain(|id, _| ids.contains(id));
        self
    }
}

/// Every adapter whose quota is used up, lower case: those with a used-up
/// quota of their own, and every metered one (`metered`, lower case) when
/// the metered-networks quota is used up.
pub fn spent_adapters(book: &QuotaBook, metered: &BTreeSet<String>) -> BTreeSet<String> {
    let mut spent = book.exhausted_adapters();
    if book.metered_exhausted() {
        spent.extend(metered.iter().cloned());
    }
    spent
}

/// The names (lower case) of the adapters Windows marks as metered.
pub fn metered_names(adapters: &[voltget_core::interfaces::NetInterface]) -> BTreeSet<String> {
    adapters
        .iter()
        .filter(|i| matches!(i.metered_hint, voltget_core::interfaces::MeteredHint::LikelyMetered))
        .map(|i| i.name.to_lowercase())
        .collect()
}

/// Bytes a download moved, and how many of them are estimated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Moved {
    bytes: u64,
    estimated: u64,
}

impl std::iter::Sum for Moved {
    fn sum<I: Iterator<Item = Moved>>(iter: I) -> Self {
        iter.fold(Moved::default(), |a, b| Moved { bytes: a.bytes.saturating_add(b.bytes), estimated: a.estimated.saturating_add(b.estimated) })
    }
}

/// A download's traffic at the socket, over all its runs, and how much of it
/// quotas have counted. It stays until its last connection has closed, also
/// once the download is gone from the list. Live only.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    book: std::sync::Arc<voltget_core::net::traffic::Book>,
    counted: Vec<(String, voltget_core::net::traffic::Traffic)>,
    queue: QueueId,
}

impl Tally {
    /// What arrived since the last time, by adapter (lower case). The book
    /// only ever grows, so nothing is counted twice and nothing is missed,
    /// however runs follow each other in between.
    fn advance(&mut self) -> Vec<(String, Moved)> {
        let now = self.book.by_adapter();
        let since = now
            .iter()
            .map(|(name, t)| {
                let was = self.counted.iter().find(|(n, _)| n == name).map(|(_, t)| *t).unwrap_or_default();
                let moved = Moved { bytes: t.total().saturating_sub(was.total()), estimated: t.in_air.saturating_sub(was.in_air) };
                (name.to_lowercase(), moved)
            })
            .filter(|(_, m)| m.bytes > 0)
            .collect();
        self.counted = now;
        since
    }
}

/// What a torrent had moved when quotas last counted it: its total and each
/// adapter's share (names lower case). Live only.
#[derive(Debug, Clone, Default)]
pub(crate) struct Seen {
    total: u64,
    by_adapter: BTreeMap<String, u64>,
}

impl Seen {
    /// `network`: all its engine fetched so far, over all its runs.
    pub(crate) fn of(network: u64, per_interface: &[crate::dto::InterfaceContribution]) -> Self {
        Seen { total: network, by_adapter: per_interface.iter().map(|c| (c.interface_name.to_lowercase(), c.bytes)).collect() }
    }

    /// What was saved since `self`, and `self` moved on to `now`. A count
    /// that went down started again (a new attempt from zero, a new
    /// attempt's own per-adapter counts), so all of it is new.
    fn advance(&mut self, now: Seen) -> (u64, Vec<(String, u64)>) {
        let since = |was: u64, is: u64| if is >= was { is - was } else { is };
        let total = since(self.total, now.total);
        let by_adapter = now
            .by_adapter
            .iter()
            .map(|(a, b)| (a.clone(), since(self.by_adapter.get(a).copied().unwrap_or(0), *b)))
            .filter(|(_, b)| *b > 0)
            .collect();
        *self = now;
        (total, by_adapter)
    }
}

/// Quota usage is written to the store at most this often while it changes.
const SAVE_EVERY_SECS: u64 = 30;

impl crate::CoreState {
    /// Count what downloads saved since the last tick, start new periods, and
    /// enforce what is used up: running downloads a used-up quota covers go
    /// back to wait, and what a reset or an allowance frees may start.
    /// On the retry ticker, once a second. True when the caller is to
    /// dispatch: something was stopped, or may go.
    #[must_use]
    pub(crate) async fn quota_tick(&self) -> bool {
        let now = crate::unix_now() as i64;
        let tz = chrono::Local;
        let metered = metered_names(&self.adapters.list());
        let (stopped, freed, save, warnings) = {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            // What each download's connections brought since the last time,
            // also when no quota wants to know yet: one added later counts
            // from then on. A download nothing runs for any more is let go,
            // after its last count.
            let mut arrived = Vec::new();
            {
                let (jobs, running) = (&inner.jobs, &inner.running);
                inner.traffic.retain(|id, tally| {
                    let over = !running.contains_key(id) && jobs.get(id).is_none_or(|j| !j.state.is_active()) && std::sync::Arc::strong_count(&tally.book) == 1 && tally.book.is_settled();
                    if let Some(job) = jobs.get(id) {
                        tally.queue = job.queue;
                    }
                    let moved = tally.advance();
                    if !moved.is_empty() {
                        arrived.push((tally.queue, moved));
                    }
                    !over
                });
            }
            if inner.quotas.quotas().is_empty() {
                inner.quota_seen.clear();
                return false;
            }
            let spent_before = spent_adapters(&inner.quotas, &metered);
            let mut freed = inner.quotas.roll(now, &tz);
            let mut charged = !arrived.is_empty();
            for (queue, by_adapter) in &arrived {
                let total = by_adapter.iter().map(|(_, m)| *m).sum();
                inner.quotas.charge_moved(now, &tz, *queue, total, by_adapter, &metered);
            }
            // Torrents, which have their own engine and their own count.
            for job in inner.jobs.values().filter(|j| j.torrent.is_some()) {
                let now_seen = Seen::of(job.torrent_network, &job.per_interface);
                match inner.quota_seen.get_mut(&job.id) {
                    // First sight of a download that was already going
                    // when quotas started counting: from here on.
                    None => {
                        inner.quota_seen.insert(job.id, now_seen);
                    }
                    Some(seen) => {
                        let (total, by_adapter) = seen.advance(now_seen);
                        if total > 0 || !by_adapter.is_empty() {
                            inner.quotas.charge(now, &tz, job.queue, total, &by_adapter, &metered);
                            charged = true;
                        }
                    }
                }
            }
            let jobs = &inner.jobs;
            inner.quota_seen.retain(|id, _| jobs.contains_key(id));
            let spent_after = spent_adapters(&inner.quotas, &metered);
            let warnings = inner.quotas.due_warnings(now, &tz);
            freed |= spent_after.len() < spent_before.len();
            // Running downloads a used-up global or queue quota covers stop
            // and wait, as for a stopped queue. An adapter's quota is the
            // adapter refresh's business: it takes the adapter away.
            let mut stopped = Vec::new();
            for (id, r) in inner.running.iter_mut() {
                let queue = inner.jobs.get(id).map(|j| j.queue).unwrap_or_default();
                if r.intent == crate::StopIntent::RunToCompletion && inner.quotas.blocks_queue(queue, now, &tz).is_some() {
                    r.intent = crate::StopIntent::Requeue;
                    r.handle.cancel();
                    stopped.push(*id);
                }
            }
            inner.quota_unsaved |= charged || freed || !stopped.is_empty() || !warnings.is_empty();
            let save = inner.quota_unsaved
                && (freed || !stopped.is_empty() || spent_after != spent_before || !warnings.is_empty() || now as u64 % SAVE_EVERY_SECS == 0);
            if save {
                inner.quota_unsaved = false;
            }
            (stopped, freed, save, warnings)
        };
        for w in warnings {
            tracing::info!(quota = w.quota.id, used = w.used_bytes, limit = w.quota.limit_bytes, reached = w.reached_limit, "a data quota warns");
            self.emit(crate::CoreEvent::QuotaWarning(w));
        }
        for id in &stopped {
            tracing::info!(%id, "a data quota is used up; the download waits");
        }
        if save {
            let _ = self.persist().await;
        }
        let changed = freed || !stopped.is_empty();
        if changed {
            self.emit(crate::CoreEvent::ConfigurationChanged);
        }
        changed
    }

    /// Where everything the connections of download `id` take from the
    /// network is counted, over all its runs: for its engine's client
    /// options.
    pub(crate) async fn traffic_of(&self, id: crate::DownloadId) -> voltget_core::net::traffic::BookRef {
        let mut inner = self.inner.lock().await;
        let queue = inner.jobs.get(&id).map(|j| j.queue).unwrap_or_default();
        let tally = inner.traffic.entry(id).or_insert_with(|| Tally { queue, ..Tally::default() });
        voltget_core::net::traffic::BookRef(Some(tally.book.clone()))
    }

    /// Every quota, with what it has used and when it resets.
    pub async fn quotas(&self) -> Vec<QuotaStatus> {
        self.inner.lock().await.quotas.status(crate::unix_now() as i64, &chrono::Local)
    }

    pub async fn add_quota(&self, input: QuotaInput) -> crate::ApiResult<u32> {
        let id = {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            let queues = &inner.queues;
            inner.quotas.add(input, |q| queues.get(q).is_some()).map_err(|e| crate::CoreApiError::InvalidRequest(e.to_string()))?
        };
        self.quota_changed().await?;
        Ok(id)
    }

    pub async fn update_quota(&self, id: u32, input: QuotaInput) -> crate::ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let inner = &mut *inner;
            let queues = &inner.queues;
            inner.quotas.update(id, input, |q| queues.get(q).is_some()).map_err(|e| crate::CoreApiError::InvalidRequest(e.to_string()))?;
        }
        self.quota_changed().await
    }

    pub async fn remove_quota(&self, id: u32) -> crate::ApiResult<()> {
        self.inner.lock().await.quotas.remove(id).map_err(|e| crate::CoreApiError::InvalidRequest(e.to_string()))?;
        self.quota_changed().await
    }

    /// Let a used-up quota go over for the rest of its period: what it held
    /// back starts. The next period counts from zero again, with no allowance.
    pub async fn allow_quota_overrun(&self, id: u32) -> crate::ApiResult<()> {
        self.inner
            .lock()
            .await
            .quotas
            .allow_over(id, crate::unix_now() as i64, &chrono::Local)
            .map_err(|e| crate::CoreApiError::InvalidRequest(e.to_string()))?;
        self.quota_changed().await
    }

    async fn quota_changed(&self) -> crate::ApiResult<()> {
        self.changed().await?;
        // A running download a new or lower quota covers stops at once, and
        // whatever a change freed starts.
        let _ = self.quota_tick().await; // dispatched below either way
        self.refresh_running_adapters().await;
        self.dispatch().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use chrono_tz::Europe::Berlin;

    const MB: u64 = 1024 * 1024;

    fn at<Tz: TimeZone>(tz: &Tz, y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
        tz.with_ymd_and_hms(y, m, d, h, min, 0).earliest().unwrap().timestamp()
    }

    fn quota(scope: QuotaScope, period: QuotaPeriod, limit: u64) -> QuotaInput {
        QuotaInput { scope, period, limit_bytes: limit, enabled: true, action: Default::default(), warn_percent: None }
    }

    /// A download's count goes on over its runs: what a second run brings is
    /// added to the first's, however much more it is, once, and under the
    /// adapter that carried it.
    #[test]
    fn a_tally_counts_every_run_once_and_by_adapter() {
        let mut tally = Tally::default();
        let first = std::sync::Arc::<voltget_core::net::traffic::Meter>::default();
        tally.book.open("Wi-Fi", &first);
        first.took(1_000);
        assert_eq!(tally.advance(), [("wi-fi".to_string(), Moved { bytes: 1_000, estimated: 0 })]);
        assert_eq!(tally.advance(), []);
        // The first run ends with a little more, and the next has moved far
        // more than it by the time of the next look.
        first.took(50);
        drop(first);
        let (again, other) = (std::sync::Arc::<voltget_core::net::traffic::Meter>::default(), std::sync::Arc::default());
        tally.book.open("Wi-Fi", &again);
        tally.book.open("Ethernet", &other);
        again.took(9_000);
        other.took(7);
        let mut moved = tally.advance();
        moved.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(moved, [("ethernet".to_string(), Moved { bytes: 7, estimated: 0 }), ("wi-fi".to_string(), Moved { bytes: 9_050, estimated: 0 })]);
        assert_eq!(tally.advance(), []);
    }

    /// One step past both its share and its limit: the share is still told,
    /// then the limit, each once. (Before, only the limit was.)
    #[test]
    fn a_quota_passed_at_once_past_its_share_and_its_limit_tells_both_in_order() {
        let tz = chrono::Utc;
        let mut book = QuotaBook::default();
        book.add(QuotaInput { action: QuotaAction::Warn, warn_percent: Some(50), ..quota(QuotaScope::All, QuotaPeriod::Daily, 10 * MB) }, |_| true).unwrap();
        let t = 1_790_000_000;
        book.charge(t, &tz, QueueId::MAIN, 4 * MB, &[], &BTreeSet::new());
        assert!(book.due_warnings(t, &tz).is_empty());
        book.charge(t, &tz, QueueId::MAIN, 7 * MB, &[], &BTreeSet::new());
        let w: Vec<bool> = book.due_warnings(t, &tz).iter().map(|w| w.reached_limit).collect();
        assert_eq!(w, [false, true]);
        assert!(book.due_warnings(t, &tz).is_empty(), "each once");
        // Without a share, the limit alone.
        let mut book = QuotaBook::default();
        book.add(QuotaInput { action: QuotaAction::Warn, warn_percent: None, ..quota(QuotaScope::All, QuotaPeriod::Daily, 10 * MB) }, |_| true).unwrap();
        book.charge(t, &tz, QueueId::MAIN, 11 * MB, &[], &BTreeSet::new());
        let w: Vec<bool> = book.due_warnings(t, &tz).iter().map(|w| w.reached_limit).collect();
        assert_eq!(w, [true]);
    }

    #[test]
    fn a_quota_that_only_warns_never_holds_and_warns_once_per_period() {
        let tz = chrono::Utc;
        let mut book = QuotaBook::default();
        let id = book
            .add(QuotaInput { action: QuotaAction::Warn, warn_percent: Some(80), ..quota(QuotaScope::All, QuotaPeriod::Daily, 10 * MB) }, |_| true)
            .unwrap();
        let t = 1_790_000_000;
        book.charge(t, &tz, QueueId::MAIN, 7 * MB, &[], &BTreeSet::new());
        assert!(book.due_warnings(t, &tz).is_empty(), "70 % is below the share");
        book.charge(t, &tz, QueueId::MAIN, 2 * MB, &[], &BTreeSet::new());
        let w = book.due_warnings(t, &tz);
        assert_eq!(w.len(), 1);
        assert!(!w[0].reached_limit && w[0].quota.id == id);
        assert!(book.due_warnings(t, &tz).is_empty(), "the share is warned once");
        book.charge(t, &tz, QueueId::MAIN, 2 * MB, &[], &BTreeSet::new());
        let w = book.due_warnings(t, &tz);
        assert!(w.len() == 1 && w[0].reached_limit, "then the limit, once");
        assert!(book.blocks_queue(QueueId::MAIN, t, &tz).is_none(), "a warning quota holds nothing");
        let st = &book.status(t, &tz)[0];
        assert!(st.warning && !st.exhausted);
        // The next day starts afresh.
        let tomorrow = t + 86_400;
        book.charge(tomorrow, &tz, QueueId::MAIN, 9 * MB, &[], &BTreeSet::new());
        assert_eq!(book.due_warnings(tomorrow, &tz).len(), 1);
    }

    #[test]
    fn a_holding_quota_warns_at_its_share_and_then_holds() {
        let tz = chrono::Utc;
        let mut book = QuotaBook::default();
        book.add(QuotaInput { warn_percent: Some(50), ..quota(QuotaScope::All, QuotaPeriod::Daily, 10 * MB) }, |_| true).unwrap();
        let t = 1_790_000_000;
        book.charge(t, &tz, QueueId::MAIN, 6 * MB, &[], &BTreeSet::new());
        assert_eq!(book.due_warnings(t, &tz).len(), 1);
        book.charge(t, &tz, QueueId::MAIN, 6 * MB, &[], &BTreeSet::new());
        assert!(book.due_warnings(t, &tz).is_empty(), "a holding quota says so by holding");
        assert!(book.blocks_queue(QueueId::MAIN, t, &tz).is_some());
        assert!(book.add(QuotaInput { warn_percent: Some(100), ..quota(QuotaScope::All, QuotaPeriod::Hourly, 10 * MB) }, |_| true).is_err());
    }

    #[test]
    fn the_metered_quota_counts_metered_adapters_and_spends_all_of_them() {
        let tz = chrono::Utc;
        let mut book = QuotaBook::default();
        book.add(quota(QuotaScope::Metered, QuotaPeriod::Monthly(1), 5 * MB), |_| true).unwrap();
        let metered: BTreeSet<String> = ["cellular".to_string(), "phone hotspot".to_string()].into();
        let t = 1_790_000_000;
        book.charge(t, &tz, QueueId::MAIN, 10 * MB, &[("Ethernet".into(), 7 * MB), ("Cellular".into(), 3 * MB)], &metered);
        assert_eq!(book.status(t, &tz)[0].used_bytes, 3 * MB, "only what metered adapters carried");
        assert!(spent_adapters(&book, &metered).is_empty());
        book.charge(t, &tz, QueueId::MAIN, 2 * MB, &[("Phone Hotspot".into(), 2 * MB)], &metered);
        assert!(book.metered_exhausted());
        assert_eq!(spent_adapters(&book, &metered), metered, "every metered adapter is taken away");
        assert!(book.blocks_queue(QueueId::MAIN, t, &tz).is_none(), "downloads carry on over the others");
    }

    #[test]
    fn periods_start_at_local_boundaries() {
        let tz = FixedOffset::east_opt(3 * 3600).unwrap();
        let now = at(&tz, 2026, 9, 25, 14, 37);
        let (k, s, e) = period_of(QuotaPeriod::Hourly, now, &tz);
        assert_eq!((k.as_str(), s, e), ("2026-09-25T14+0300", at(&tz, 2026, 9, 25, 14, 0), at(&tz, 2026, 9, 25, 15, 0)));
        let (k, s, e) = period_of(QuotaPeriod::Daily, now, &tz);
        assert_eq!((k.as_str(), s, e), ("2026-09-25", at(&tz, 2026, 9, 25, 0, 0), at(&tz, 2026, 9, 26, 0, 0)));
        // 2026-09-25 is a Friday: the week began on Monday the 21st.
        let (k, s, e) = period_of(QuotaPeriod::Weekly, now, &tz);
        assert_eq!((k.as_str(), s, e), ("2026-W39", at(&tz, 2026, 9, 21, 0, 0), at(&tz, 2026, 9, 28, 0, 0)));
        // A month from the 10th: the 25th is in the period that began on the 10th.
        let (k, s, e) = period_of(QuotaPeriod::Monthly(10), now, &tz);
        assert_eq!((k.as_str(), s, e), ("2026-09", at(&tz, 2026, 9, 10, 0, 0), at(&tz, 2026, 10, 10, 0, 0)));
        // Before the reset day, still last month's period, across a year.
        let jan = at(&tz, 2027, 1, 5, 9, 0);
        let (k, s, e) = period_of(QuotaPeriod::Monthly(10), jan, &tz);
        assert_eq!((k.as_str(), s, e), ("2026-12", at(&tz, 2026, 12, 10, 0, 0), at(&tz, 2027, 1, 10, 0, 0)));
    }

    #[test]
    fn daylight_saving_days_are_whole_days_and_the_repeated_hour_is_its_own() {
        // Berlin, 2026-03-29: 02:00 does not exist. The day is 23 hours.
        let (_, s, e) = period_of(QuotaPeriod::Daily, at(&Berlin, 2026, 3, 29, 12, 0), &Berlin);
        assert_eq!(e - s, 23 * 3600);
        // 2026-10-25: 02:00-03:00 happens twice. The day is 25 hours, and the
        // two 02:xx hours are two periods.
        let (_, s, e) = period_of(QuotaPeriod::Daily, at(&Berlin, 2026, 10, 25, 12, 0), &Berlin);
        assert_eq!(e - s, 25 * 3600);
        let first = Berlin.with_ymd_and_hms(2026, 10, 25, 2, 30, 0).earliest().unwrap().timestamp();
        let second = Berlin.with_ymd_and_hms(2026, 10, 25, 2, 30, 0).latest().unwrap().timestamp();
        assert_ne!(first, second);
        assert_ne!(period_of(QuotaPeriod::Hourly, first, &Berlin).0, period_of(QuotaPeriod::Hourly, second, &Berlin).0);
    }

    #[test]
    fn a_used_up_quota_blocks_until_its_period_resets_and_a_restart_keeps_the_count() {
        let tz = FixedOffset::east_opt(0).unwrap();
        let mut book = QuotaBook::default();
        let main = QueueId::MAIN;
        book.add(quota(QuotaScope::All, QuotaPeriod::Daily, 10 * MB), |_| true).unwrap();
        let morning = at(&tz, 2026, 9, 25, 9, 0);
        book.charge(morning, &tz, main, 6 * MB, &[], &BTreeSet::new());
        assert_eq!(book.blocks_queue(main, morning, &tz), None);
        book.charge(morning + 60, &tz, main, 5 * MB, &[], &BTreeSet::new());
        let midnight = at(&tz, 2026, 9, 26, 0, 0);
        assert_eq!(book.blocks_queue(main, morning + 60, &tz), Some(midnight), "used up until midnight");

        // Written to the store and read back: the same count, still blocked.
        let restored: QuotaBook = serde_json::from_str(&serde_json::to_string(&book).unwrap()).unwrap();
        assert_eq!(restored.blocks_queue(main, morning + 120, &tz), Some(midnight));

        // A new day: the count starts again, once.
        let mut book = restored;
        assert!(book.roll(midnight + 1, &tz), "what was used up is free again");
        assert!(!book.roll(midnight + 2, &tz));
        assert_eq!(book.blocks_queue(main, midnight + 2, &tz), None);
        assert_eq!(book.status(midnight + 2, &tz)[0].used_bytes, 0);
    }

    #[test]
    fn a_time_zone_change_that_starts_a_new_period_resets_it_once() {
        let mut book = QuotaBook::default();
        book.add(quota(QuotaScope::All, QuotaPeriod::Daily, 10 * MB), |_| true).unwrap();
        let utc = FixedOffset::east_opt(0).unwrap();
        let now = at(&utc, 2026, 9, 25, 22, 0);
        book.charge(now, &utc, QueueId::MAIN, 10 * MB, &[], &BTreeSet::new());
        assert!(book.blocks_queue(QueueId::MAIN, now, &utc).is_some());
        // The PC moves to UTC+3: locally it is now past midnight, a new day.
        let east = FixedOffset::east_opt(3 * 3600).unwrap();
        assert!(book.roll(now, &east));
        assert_eq!(book.blocks_queue(QueueId::MAIN, now, &east), None);
    }

    #[test]
    fn queue_and_adapter_quotas_cover_only_what_they_name() {
        let tz = FixedOffset::east_opt(0).unwrap();
        let now = at(&tz, 2026, 9, 25, 9, 0);
        let (main, night) = (QueueId::MAIN, QueueId(2));
        let mut book = QuotaBook::default();
        book.add(quota(QuotaScope::Queue(night), QuotaPeriod::Daily, 2 * MB), |_| true).unwrap();
        let cell = book.add(quota(QuotaScope::Adapter("Cellular".into()), QuotaPeriod::Monthly(1), 3 * MB), |_| true).unwrap();
        book.charge(now, &tz, main, 5 * MB, &[("Ethernet".into(), 3 * MB), ("cellular".into(), 2 * MB)], &BTreeSet::new());
        assert_eq!(book.blocks_queue(main, now, &tz), None);
        assert_eq!(book.blocks_queue(night, now, &tz), None, "the main queue's bytes are not the night queue's");
        assert!(book.exhausted_adapters().is_empty());
        book.charge(now, &tz, night, 2 * MB, &[("CELLULAR".into(), MB)], &BTreeSet::new());
        assert!(book.blocks_queue(night, now, &tz).is_some());
        assert_eq!(book.blocks_queue(main, now, &tz), None);
        assert_eq!(book.exhausted_adapters(), BTreeSet::from(["cellular".to_string()]), "names match whatever their case");

        // Allowed over for the rest of the month.
        book.allow_over(cell, now, &tz).unwrap();
        assert!(book.exhausted_adapters().is_empty());
        let status = book.status(now, &tz);
        assert!(status.iter().any(|s| s.quota.id == cell && s.overridden && !s.exhausted));
        // Next month the override is gone with the count.
        let next = at(&tz, 2026, 10, 1, 0, 1);
        book.charge(next, &tz, main, 4 * MB, &[("Cellular".into(), 4 * MB)], &BTreeSet::new());
        assert_eq!(book.exhausted_adapters().len(), 1);
    }

    #[test]
    fn bad_quotas_are_refused() {
        let mut book = QuotaBook::default();
        let yes = |_| true;
        assert_eq!(book.add(quota(QuotaScope::All, QuotaPeriod::Daily, 1000), yes), Err(QuotaError::TooSmall));
        assert_eq!(book.add(quota(QuotaScope::All, QuotaPeriod::Monthly(31), 5 * MB), yes), Err(QuotaError::BadResetDay));
        assert_eq!(book.add(quota(QuotaScope::Adapter("  ".into()), QuotaPeriod::Daily, 5 * MB), yes), Err(QuotaError::NoAdapter));
        assert_eq!(book.add(quota(QuotaScope::Queue(QueueId(9)), QuotaPeriod::Daily, 5 * MB), |_| false), Err(QuotaError::UnknownQueue));
        book.add(quota(QuotaScope::Adapter("Wi-Fi".into()), QuotaPeriod::Daily, 5 * MB), yes).unwrap();
        assert_eq!(book.add(quota(QuotaScope::Adapter("wi-fi".into()), QuotaPeriod::Daily, 9 * MB), yes), Err(QuotaError::Duplicate));
        // A disabled quota counts nothing and blocks nothing.
        let id = book.add(quota(QuotaScope::All, QuotaPeriod::Hourly, 5 * MB), yes).unwrap();
        book.update(id, QuotaInput { enabled: false, ..quota(QuotaScope::All, QuotaPeriod::Hourly, 5 * MB) }, yes).unwrap();
        let tz = FixedOffset::east_opt(0).unwrap();
        book.charge(100, &tz, QueueId::MAIN, 50 * MB, &[], &BTreeSet::new());
        assert_eq!(book.blocks_queue(QueueId::MAIN, 100, &tz), None);
    }
}
