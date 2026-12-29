// SPDX-License-Identifier: AGPL-3.0-only
//! Volt Boost's memory: how many connections turned out to be useful for an
//! origin over a kind of link, so the next download there starts near that
//! level instead of climbing to it again.
//!
//! # What is kept, and what never is
//!
//! One small record per (origin, link class): the useful connection count,
//! a coarse throughput band, whether the origin throttled, the level it last
//! refused more above, how many downloads agreed, and when it was last
//! confirmed. The origin is `scheme://host:port`
//! only, and it is stored as a salted SHA-256, so the file does not list the
//! sites visited. (A salt stops the file being read as a list; it does not
//! stop someone who has the file from testing a site they already suspect.)
//! Paths, query strings, user names, passwords, cookies and tokens are never
//! part of a key or a value.
//!
//! # A hint, never a rule
//!
//! A record only chooses where a link *starts*. The controller judges every
//! level from there exactly as it would from a size-based start, and probes
//! down as readily as up. A refusal level is the one exception that bounds
//! anything, and only as a refusal in the download itself would: no step
//! above it for a throttle hold, then one at a time (`seed_ceiling`). Records
//! older than [`STALE_AFTER_SECS`] count for half, and their refusal level
//! for nothing; older than [`EXPIRE_AFTER_SECS`] they are ignored and
//! dropped. The
//! file holds at most [`MAX_ENTRIES`], oldest dropped first, and the user can
//! clear it (Options › Connections).
//!
//! An origin that limits *requests* rather than connections (it refused a
//! burst of requests while serving the responses it had granted) is
//! remembered with the pace it was held to ([`PaceEntry`]): the next download
//! opens the served burst at once and spaces its requests from the first,
//! instead of being held to one connection. A pace is applied for
//! [`PACE_FRESH_SECS`] after it was first set, then dropped: the origin is
//! then approached from its learned level, held there as an origin that
//! refused before ([`Hint::throttled`]: no ramp from it, quarter steps above
//! it), and a refusal paces it afresh.
//!
//! # Three facts, kept apart (77)
//!
//! What a download shows about an origin is one of three things, and each is
//! kept, merged and aged on its own:
//! - **Known good** ([`Good`]): levels the origin served, measured, with no
//!   refusal. One clean level judged is an answer (it was not recorded before
//!   77: n76a B2 r1 ran 8 connections clean in 6.97 s and left nothing). It is
//!   a floor: it may start the next download, never hold or cap it, and a
//!   single level at or under the size-based start ([`START_MAX`]) starts
//!   nothing.
//! - **Unsafe** ([`Unsafe`]): the level a step up asked when the origin,
//!   while serving, answered it with a wait (a capacity cooldown,
//!   `LearnedLevel::unsafe_at`). Never promoted to known good, never averaged
//!   with it. The next downloads start under it and hold there
//!   (`seed_unsafe`) for [`STALE_AFTER_SECS`] from its last answer; one that
//!   serves it clean clears it. A cooldown with nothing served (an outage, the
//!   door shut) teaches nothing, so an open origin is never held for one: c18
//!   recorded any refusal as "refused before" and held the next download at
//!   the level where the cooldowns came (n76a B2 r2: 32).
//! - **Paced** ([`PaceEntry`]), as before.
//!
//! # Link classes
//!
//! Ethernet and Wi-Fi and mobile data differ in kind, not just in speed: what
//! a wired line to a CDN sustained says nothing useful about a phone tether.
//! Each class keeps its own record for the same origin.
//!
//! # Only from what a download had to itself
//!
//! Downloads running together share what is between them and the bytes:
//! the line, and an origin's limit on connections. Each finds its share, and
//! a level judged then is too low for the next download alone. Measured
//! (Advanced G, four downloads at once from one origin over one line): each
//! judged 4 to 16 connections useful where one alone judged 16 to 32 (a
//! shared bandwidth cap); from an origin that takes four, each was refused
//! above one (a shared connection limit).
//!
//! So a link's measurements are kept only if no other transfer shared, while
//! the download ran ([`Running`]), either of those: the same origin (every
//! link of the download), or the same link. A download from another origin
//! over another adapter shares neither, and does not stop it learning.
//! Where a transfer's origin cannot be named before it runs (a stream's
//! segment hosts, a debrid service's file host), it is taken as possibly
//! any; a torrent, routed by the system, as possibly on any link.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface};
use voltget_core::net::pacing::PaceHint;
use voltget_core::scheduler::boost::{LearnedLevel, START_MAX};

pub const PROFILE_FILE: &str = "volt-boost-profile.json";
/// After a week a record counts for half.
pub const STALE_AFTER_SECS: i64 = 7 * 86_400;
/// After thirty days it is forgotten.
pub const EXPIRE_AFTER_SECS: i64 = 30 * 86_400;
/// A remembered request pace is applied for this long after it was first
/// set; then the origin is approached as an unknown one again.
pub const PACE_FRESH_SECS: i64 = 6 * 3600;
pub const MAX_ENTRIES: usize = 1_000;

/// Kinds of link whose histories are kept apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkClass {
    Wired,
    WiFi,
    /// Cellular, or anything Windows or VoltGet believes metered.
    Mobile,
    /// VPNs, tunnels and anything unclassified.
    Other,
}

impl LinkClass {
    pub fn of(iface: &NetInterface) -> Self {
        if iface.kind == InterfaceKind::Mobile || iface.metered_hint == MeteredHint::LikelyMetered {
            return Self::Mobile;
        }
        match iface.kind {
            InterfaceKind::Ethernet => Self::Wired,
            InterfaceKind::WiFi => Self::WiFi,
            _ => Self::Other,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Wired => "wired",
            Self::WiFi => "wifi",
            Self::Mobile => "mobile",
            Self::Other => "other",
        }
    }
}

/// One remembered answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub connections: u8,
    /// `floor(log2(best useful bytes per second))`: 20 is about 1 MiB/s.
    pub band: u8,
    pub throttled: bool,
    pub samples: u16,
    /// Unix seconds.
    pub updated: i64,
    /// The level the origin was still serving when it last refused more
    /// (429, or 503 with `Retry-After`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_above: Option<u8>,
    /// The request pace the origin was held to, when it limits requests
    /// rather than connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace: Option<PaceEntry>,
    /// Known good (77). The fields above are still written, derived from the
    /// facts, so a c18 build reading this file starts no higher than it may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub good: Option<Good>,
    /// Unsafe (77).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsafe_level: Option<Unsafe>,
    /// 0: written before 77, read through [`Entry::migrated`] on load.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub model: u8,
}

fn is_zero(v: &u8) -> bool {
    *v == 0
}

/// Levels an origin served unrefused, measured: see the module's "Three
/// facts".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Good {
    /// The useful level: the fewest clean connections within `min_gain` of
    /// the best clean throughput.
    pub n: u8,
    /// The highest level served clean.
    pub max: u8,
    /// `floor(log2(best clean bytes per second))`.
    pub band: u8,
    /// A clean level above `n` was judged and did not pay: `n` is a knee, not
    /// only a floor.
    pub knee: bool,
    /// Unix seconds when a download last served clean.
    pub at: i64,
    pub runs: u16,
}

/// A level the origin answered with a wait while serving: see the module's
/// "Three facts".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsafe {
    pub n: u8,
    /// Unix seconds of the last answer.
    pub at: i64,
    pub hits: u16,
}

impl Entry {
    /// A record written before 77 read as the facts (`model` 0). It was
    /// recorded only from downloads that judged two levels or refused, so an
    /// unthrottled level is a knee. Refused before with neither a ceiling nor
    /// a pace (c18's "held" record, from cooldowns or a lapsed pace, or an
    /// outage) keeps c18's own answer: held at its level and no higher, as
    /// two answers above it, for at most a month.
    fn migrated(mut self) -> Self {
        if self.model != 0 {
            return self;
        }
        let good = |n: u8, max: u8| Good { n, max, band: self.band, knee: true, at: self.updated, runs: self.samples.max(1) };
        match (self.throttled, self.refused_above, self.pace) {
            (false, _, _) => self.good = Some(good(self.connections, self.connections)),
            (true, Some(r), _) => self.good = Some(good(self.connections.min(r), r)),
            (true, None, Some(_)) => self.good = Some(good(self.connections, self.connections)),
            (true, None, None) => {
                self.good = Some(good(self.connections, self.connections));
                self.unsafe_level = Some(Unsafe { n: self.connections.saturating_add(1).clamp(2, 65), at: self.updated, hits: 2 });
            }
        }
        self.model = 1;
        self
    }
}

/// A remembered request pace: see `voltget_core::net::pacing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaceEntry {
    /// One new request per this long once the burst is spent.
    pub interval_ms: u32,
    /// Requests the origin took at once.
    pub burst: u8,
    /// Unix seconds when this pace was first set for the origin: it is
    /// applied for [`PACE_FRESH_SECS`] from then.
    pub since: i64,
}

/// Where a link should start for an origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hint {
    /// The start, or `None` for the size-based one.
    pub connections: Option<usize>,
    /// Start no higher, and hold, as after a refusal: see
    /// [`Entry::refused_above`].
    pub ceiling: Option<usize>,
    /// Hold under this level: see [`Unsafe`].
    pub unsafe_at: Option<usize>,
    /// Space requests so from the first: see [`Entry::pace`].
    pub pace: Option<PaceHint>,
    /// The origin refused an earlier download: its start is held, not
    /// ramped from (`seed_learned`).
    pub throttled: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    version: u32,
    salt: String,
    #[serde(default)]
    entries: BTreeMap<String, Entry>,
}

/// The profile, loaded once and written after each learning download.
#[derive(Debug)]
pub struct PerfHistory {
    path: PathBuf,
    salt: String,
    entries: BTreeMap<String, Entry>,
}

/// Where a running transfer fetches from, as far as another could share it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetching {
    /// An http(s) origin, as [`origin_of`] names it.
    Origin(String),
    /// An origin not known before the transfer runs: taken as possibly any.
    Unknown,
    /// Nothing a download could share an origin with: a torrent's peers.
    Peers,
}

impl Fetching {
    fn may_share(&self, other: &Fetching) -> bool {
        match (self, other) {
            (Fetching::Peers, _) | (_, Fetching::Peers) => false,
            (Fetching::Origin(a), Fetching::Origin(b)) => a == b,
            _ => true,
        }
    }
}

/// The transfers running, of every kind, and what each has shared.
#[derive(Debug, Default, Clone)]
pub struct Running(Arc<Mutex<Transfers>>);

#[derive(Debug, Default)]
pub struct Transfers {
    next: u64,
    live: BTreeMap<u64, Transfer>,
}

#[derive(Debug)]
struct Transfer {
    fetching: Fetching,
    /// `None`: whichever the system routes it over, taken as any.
    links: Option<BTreeSet<InterfaceId>>,
    /// Shared with another transfer at some point while running: its origin
    /// or a link it cannot name (every link of this one), or these links.
    shared_all: bool,
    shared_links: BTreeSet<InterfaceId>,
}

impl Transfers {
    /// Mark what `id` shares with every other transfer running now. Marks
    /// only ever grow: a share is remembered after the other one ends.
    fn share(&mut self, id: u64) {
        let Some(me) = self.live.get(&id) else { return };
        let (fetching, links) = (me.fetching.clone(), me.links.clone());
        let mut mine = (false, BTreeSet::new());
        for (_, other) in self.live.iter_mut().filter(|(k, _)| **k != id) {
            if fetching.may_share(&other.fetching) {
                mine.0 = true;
                other.shared_all = true;
                continue;
            }
            // The line: links both may be on.
            match (&links, &other.links) {
                (Some(a), Some(b)) => {
                    let both: Vec<_> = a.intersection(b).copied().collect();
                    mine.1.extend(both.iter().copied());
                    other.shared_links.extend(both);
                }
                (Some(a), None) => {
                    mine.1.extend(a.iter().copied());
                    other.shared_all = true;
                }
                (None, Some(b)) => {
                    mine.0 = true;
                    other.shared_links.extend(b.iter().copied());
                }
                (None, None) => {
                    mine.0 = true;
                    other.shared_all = true;
                }
            }
        }
        let me = self.live.get_mut(&id).expect("checked above");
        me.shared_all |= mine.0;
        me.shared_links.extend(mine.1);
    }
}

impl Running {
    /// Count a transfer as running until the guard is dropped. `links`:
    /// the adapters it fetches over, or `None` if the system chooses.
    pub fn start(&self, fetching: Fetching, links: Option<BTreeSet<InterfaceId>>) -> RunningGuard {
        let mut all = self.0.lock().unwrap();
        let id = all.next;
        all.next += 1;
        all.live.insert(id, Transfer { fetching, links, shared_all: false, shared_links: BTreeSet::new() });
        all.share(id);
        RunningGuard { all: self.0.clone(), id }
    }
}

/// One running transfer.
#[derive(Debug)]
pub struct RunningGuard {
    all: Arc<Mutex<Transfers>>,
    id: u64,
}

impl RunningGuard {
    /// Links this transfer is using now: an adapter that joined it is
    /// shared with whatever else is on it from then on.
    pub fn using(&self, links: impl IntoIterator<Item = InterfaceId>) {
        let mut all = self.all.lock().unwrap();
        let Some(me) = all.live.get_mut(&self.id) else { return };
        let Some(mine) = me.links.as_mut() else { return };
        let before = mine.len();
        mine.extend(links);
        if mine.len() != before {
            all.share(self.id);
        }
    }

    /// Whether what this transfer measured on `link` was its own: no other
    /// transfer shared its origin, or that link, at any point so far.
    pub fn alone_on(&self, link: InterfaceId) -> bool {
        let all = self.all.lock().unwrap();
        all.live.get(&self.id).is_some_and(|me| !me.shared_all && !me.shared_links.contains(&link))
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if let Ok(mut all) = self.all.lock() {
            all.live.remove(&self.id);
        }
    }
}

/// `scheme://host:port` of an http(s) URL, lower case, nothing else. `None`
/// for anything that is not a plain http(s) URL.
pub fn origin_of(url: &str) -> Option<String> {
    let uri: http::Uri = url.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let port = match (uri.port_u16(), scheme.as_str()) {
        (Some(p), _) => p,
        (None, "http") => 80,
        (None, "https") => 443,
        _ => return None,
    };
    let host = uri.host()?.to_ascii_lowercase();
    Some(format!("{scheme}://{host}:{port}"))
}

/// Where a link should start from one record, as of `now`: see the module's
/// "Three facts".
fn hint_of(e: &Entry, now: i64) -> Option<Hint> {
    if now.saturating_sub(e.updated) > EXPIRE_AFTER_SECS {
        return None;
    }
    let fresh = |at: i64| now.saturating_sub(at) <= STALE_AFTER_SECS;
    let good = e.good.filter(|g| now.saturating_sub(g.at) <= EXPIRE_AFTER_SECS);
    // Known good starts a held link only where it is a knee or above the
    // size-based start: a small file's single level is a floor, not a start.
    let good_start = good.filter(|g| fresh(g.at) && (g.knee || usize::from(g.n) > START_MAX)).map(|g| usize::from(g.n.max(1)));
    let pace = e
        .pace
        .filter(|p| now.saturating_sub(p.since) <= PACE_FRESH_SECS)
        .map(|p| PaceHint { interval: Duration::from_millis(u64::from(p.interval_ms)), burst: u32::from(p.burst.max(1)) });
    let ceiling = e.refused_above.filter(|_| fresh(e.updated)).map(|r| usize::from(r.max(1)));
    // Unsafe and fresh: held under it, from the known good level (or the
    // size-based most) if lower.
    if let Some(u) = e.unsafe_level.filter(|u| fresh(u.at)) {
        let below = usize::from(u.n).saturating_sub(1).max(1);
        let start = good_start.unwrap_or(START_MAX).min(below).min(ceiling.unwrap_or(usize::MAX));
        return Some(Hint { connections: Some(start), ceiling, unsafe_at: Some(usize::from(u.n)), pace, throttled: true });
    }
    // A connection ceiling, or a pace, as before 77; a pace that has run
    // out still holds the level for a while (refused before, 76).
    let paced = e.pace.filter(|p| fresh(p.since));
    if ceiling.is_some() || paced.is_some() {
        // Paced: at least the burst the origin took, and at least the level
        // it served clean (a burst of one learned at a refusal started the
        // next download at one connection, against eight served clean).
        let good_floor = good.filter(|g| fresh(g.at)).map_or(0, |g| usize::from(g.n));
        let start = match paced {
            Some(p) => good_start.unwrap_or(0).max(good_floor).max(usize::from(p.burst.max(1))),
            None => good_start.unwrap_or(START_MAX),
        };
        let start = start.min(ceiling.unwrap_or(usize::MAX));
        return Some(Hint { connections: Some(start), ceiling, unsafe_at: None, pace, throttled: true });
    }
    // Unsafe twice and up to a month old: held from the known good level,
    // quarter steps re-asking it, with no ceiling.
    if e.unsafe_level.is_some_and(|u| u.hits >= 2 && now.saturating_sub(u.at) <= EXPIRE_AFTER_SECS) {
        let start = good_start.unwrap_or(START_MAX);
        return Some(Hint { connections: Some(start), ceiling: None, unsafe_at: None, pace: None, throttled: true });
    }
    // Open: known good starts the next download where it is a knee or
    // above the size-based start, never held and never capped; a week old
    // it counts for half.
    let g = good?;
    let n = usize::from(g.n.max(1));
    let start = match fresh(g.at) {
        true => (g.knee || n > START_MAX).then_some(n),
        false => g.knee.then(|| n.div_ceil(2)),
    };
    start.map(|n| Hint { connections: Some(n), ceiling: None, unsafe_at: None, pace: None, throttled: false })
}

impl PerfHistory {
    /// Load from `dir`, or start empty. A file that cannot be read is
    /// replaced on the next save: it is a cache of hints, not user data.
    pub fn load(dir: &Path, now: i64) -> Self {
        let path = dir.join(PROFILE_FILE);
        let stored: Option<Stored> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let (salt, entries) = match stored {
            Some(s) if s.version == 1 && s.salt.len() == 32 => (s.salt, s.entries),
            _ => (hex::encode(rand::random::<[u8; 16]>()), BTreeMap::new()),
        };
        let entries = entries.into_iter().map(|(k, e)| (k, e.migrated())).collect();
        let mut h = Self { path, salt, entries };
        h.prune(now);
        h
    }

    fn key(&self, origin: &str, class: LinkClass) -> String {
        let mut d = Sha256::new();
        d.update(self.salt.as_bytes());
        d.update([0]);
        d.update(origin.as_bytes());
        d.update([0]);
        d.update(class.tag().as_bytes());
        hex::encode(&d.finalize()[..16])
    }

    /// Where a link of `class` should start for `origin`, if anything fresh
    /// enough is known.
    pub fn hint(&self, origin: &str, class: LinkClass, now: i64) -> Option<Hint> {
        hint_of(self.entries.get(&self.key(origin, class))?, now)
    }

    /// Remember what a finished download found, per the module's "Three
    /// facts": the clean levels it judged (one is enough), the level a step
    /// up was answered with a wait at, a connection refusal, and the pace a
    /// paced origin was held to. A download that showed none of them changes
    /// nothing: a confirmation at a held level refreshes known good, and a
    /// refusal with nothing served (an outage) is not recorded at all.
    pub fn record(&mut self, origin: &str, class: LinkClass, learned: Option<&LearnedLevel>, pace: Option<PaceHint>, now: i64) -> bool {
        let level = |n: usize| n.clamp(1, 64) as u8;
        let clean = learned.and_then(|l| l.clean).filter(|c| c.best_bps > 0.0 && c.max > 0);
        let served = clean.map(|c| level(c.max));
        let unsafe_at = learned.and_then(|l| l.unsafe_at).map(|u| u.clamp(2, 64) as u8);
        // A connection refusal under a level this download then served clean
        // was read low (a drained or edge count): the origin took more.
        let refused = learned.and_then(|l| l.refused_above).map(level).filter(|r| served.is_none_or(|m| m <= *r));
        if clean.is_none() && unsafe_at.is_none() && refused.is_none() && pace.is_none() {
            return false;
        }
        let key = self.key(origin, class);
        let old = self.entries.get(&key).copied().filter(|e| now.saturating_sub(e.updated) <= EXPIRE_AFTER_SECS).map(Entry::migrated);
        let fresh = |at: i64| now.saturating_sub(at) <= STALE_AFTER_SECS;
        let band_of = |bps: f64| bps.max(1.0).log2().floor().clamp(0.0, 63.0) as u8;

        // Known good: a knee moves a fresh record halfway, so one odd
        // download moves the answer but does not replace it; a floor raises
        // it only past everything known.
        let old_good = old.and_then(|o| o.good).filter(|g| fresh(g.at));
        let good = match (old_good, clean) {
            (Some(o), Some(c)) => {
                let (useful, max) = (level(c.useful), level(c.max));
                let knee = useful < max;
                let n = if knee {
                    ((u16::from(o.n) + u16::from(useful)).div_ceil(2)) as u8
                } else if useful > o.max {
                    useful
                } else {
                    o.n
                };
                Some(Good { n, max: o.max.max(max), band: band_of(c.best_bps), knee: knee || o.knee, at: now, runs: o.runs.saturating_add(1) })
            }
            (None, Some(c)) => Some(Good {
                n: level(c.useful),
                max: level(c.max),
                band: band_of(c.best_bps),
                knee: c.useful < c.max,
                at: now,
                runs: 1,
            }),
            (o, None) => o.or(old.and_then(|o| o.good)),
        };
        // Unsafe: the lowest standing answer binds; one this download served
        // clean is gone; a single answer a week old is forgotten, two are
        // kept up to a month. One download counts once, whatever its links.
        let old_unsafe = old
            .and_then(|o| o.unsafe_level)
            .filter(|u| served.is_none_or(|m| m < u.n))
            .filter(|u| fresh(u.at) || (u.hits >= 2 && now.saturating_sub(u.at) <= EXPIRE_AFTER_SECS));
        let unsafe_level = match (old_unsafe, unsafe_at) {
            (Some(o), Some(_)) if o.at == now => Some(o),
            (Some(o), Some(u)) => Some(Unsafe { n: if fresh(o.at) { o.n.min(u) } else { u }, at: now, hits: o.hits.saturating_add(1) }),
            (None, Some(u)) => Some(Unsafe { n: u, at: now, hits: 1 }),
            (o, None) => o,
        };
        // A connection refusal stands until a download serves above it
        // unrefused: one held under it has not tested it.
        let tested = served.or(learned.map(|l| level(l.connections))).unwrap_or(1);
        let refused_above = refused.or_else(|| old.filter(|o| fresh(o.updated)).and_then(|o| o.refused_above).filter(|r| tested <= *r));
        // The pace keeps the time it was first set, so it is applied for
        // `PACE_FRESH_SECS` from then and not for ever.
        let pace = pace.map(|p| PaceEntry {
            interval_ms: u32::try_from(p.interval.as_millis()).unwrap_or(u32::MAX),
            burst: p.burst.clamp(1, 64) as u8,
            since: old.and_then(|o| o.pace).filter(|o| now.saturating_sub(o.since) <= PACE_FRESH_SECS).map_or(now, |o| o.since),
        });
        let mut entry = Entry {
            connections: START_MAX as u8,
            band: good.map_or(0, |g| g.band),
            throttled: false,
            samples: good.map_or(1, |g| g.runs),
            updated: now,
            refused_above,
            pace,
            good,
            unsafe_level,
            model: 1,
        };
        // The fields a c18 build reads: what this build would start at, and
        // whether it would hold (a rollback starts no lower and holds no
        // more than this build does).
        let h = hint_of(&entry, now);
        entry.connections = level(h.and_then(|h| h.connections).unwrap_or(START_MAX));
        entry.throttled = h.is_some_and(|h| h.throttled);
        self.entries.insert(key, entry);
        self.prune(now);
        true
    }

    fn prune(&mut self, now: i64) {
        self.entries.retain(|_, e| now.saturating_sub(e.updated) <= EXPIRE_AFTER_SECS);
        while self.entries.len() > MAX_ENTRIES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.updated).map(|(k, _)| k.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    /// Records still in use.
    pub fn remembered(&self) -> usize {
        self.entries.len()
    }

    /// Forget everything, and take a new salt so nothing can be linked to
    /// what was there before.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.salt = hex::encode(rand::random::<[u8; 16]>());
    }

    /// Write the profile: to a temporary file, then renamed over the old one.
    pub fn save(&self) -> std::io::Result<()> {
        let stored = Stored { version: 1, salt: self.salt.clone(), entries: self.entries.clone() };
        let bytes = serde_json::to_vec(&stored).map_err(std::io::Error::other)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_core::scheduler::boost::CleanLevel;

    const DAY: i64 = 86_400;
    const MBPS: f64 = 8.0 * 1024.0 * 1024.0;

    /// A download whose link judged clean levels from `useful` up to `max`
    /// (one level when they are equal), nothing refused.
    fn clean(useful: usize, max: usize) -> LearnedLevel {
        LearnedLevel {
            connections: useful,
            best_bps: MBPS,
            levels_judged: if useful == max { 1 } else { 2 },
            refused_above: None,
            clean: Some(CleanLevel { useful, max, best_bps: MBPS, levels: if useful == max { 1 } else { 2 } }),
            unsafe_at: None,
        }
    }

    fn start(h: &PerfHistory, origin: &str, class: LinkClass, now: i64) -> Option<usize> {
        h.hint(origin, class, now).and_then(|h| h.connections)
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-perf-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn origins_are_scheme_host_and_port_only() {
        assert_eq!(origin_of("https://User:pw@CDN.Example/a/b.iso?token=s3cret#x").as_deref(), Some("https://cdn.example:443"));
        assert_eq!(origin_of("http://h.example:8080/f").as_deref(), Some("http://h.example:8080"));
        assert_eq!(origin_of("ftp://h.example/f"), None);
        assert_eq!(origin_of("not a url"), None);
    }

    /// **n76a B2, the sequence (77).** r1 ran 8 connections clean (one level
    /// judged): known good, and no start of its own, since 8 is the size-based
    /// start. r2 climbed 8 -> 16 -> 32 and the origin, serving, answered the
    /// step with waits: 17 is unsafe (one above the 16 it served), 16 known
    /// good. r3 starts held at 16 under it, and 32 is never a level it is
    /// told to start at, hold at or trust. c18 recorded nothing for r1 and
    /// `{32, throttled}` for r2: r3 held at 32, where the cooldowns came.
    #[test]
    fn a_capacity_cooldown_is_an_unsafe_level_and_never_known_good() {
        let d = dir("unsafe");
        let mut h = PerfHistory::load(&d, 0);
        let o = "https://hexaqa.example:443";
        assert!(h.record(o, LinkClass::Wired, Some(&clean(8, 8)), None, 0), "one clean level is an answer");
        assert_eq!(h.hint(o, LinkClass::Wired, 60), None, "8 is where it starts anyway: r2 is the same run");
        let r2 = LearnedLevel { connections: 32, levels_judged: 3, unsafe_at: Some(17), ..clean(16, 16) };
        assert!(h.record(o, LinkClass::Wired, Some(&r2), None, 120));
        let hint = h.hint(o, LinkClass::Wired, 180).unwrap();
        assert_eq!((hint.connections, hint.unsafe_at, hint.ceiling, hint.throttled), (Some(16), Some(17), None, true));
        let e = h.entries.values().next().copied().unwrap();
        assert_eq!(e.good.map(|g| (g.n, g.max)), Some((16, 16)));
        assert!(e.connections != 32 && e.good.unwrap().max != 32, "{e:?}");
        // r3, held at 16 and clean: known good refreshed, the unsafe level kept.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(16, 16)), None, 300));
        assert_eq!(h.hint(o, LinkClass::Wired, 360).unwrap().unsafe_at, Some(17));
        assert_eq!(h.entries.values().next().unwrap().good.unwrap().at, 300);
        // One that serves 20 clean has asked it again and was answered: cleared.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(20, 20)), None, 400));
        let hint = h.hint(o, LinkClass::Wired, 460).unwrap();
        assert_eq!((hint.connections, hint.unsafe_at, hint.throttled), (Some(20), None, false));
        std::fs::remove_dir_all(&d).ok();
    }

    /// The lowest fresh unsafe level binds; one answer is kept a week, two
    /// hold the origin (without a ceiling) for up to a month.
    #[test]
    fn the_lowest_unsafe_level_binds_and_fades_by_its_own_age() {
        let d = dir("unsafe-age");
        let mut h = PerfHistory::load(&d, 0);
        let o = "https://busy.example:443";
        let refused = |u| LearnedLevel { unsafe_at: Some(u), ..clean(12, 12) };
        assert!(h.record(o, LinkClass::Wired, Some(&refused(25)), None, 0));
        assert!(h.record(o, LinkClass::Wired, Some(&refused(30)), None, DAY));
        assert_eq!(h.hint(o, LinkClass::Wired, DAY).unwrap().unsafe_at, Some(25));
        // A week after its last answer a single answer is forgotten...
        let p = "https://once.example:443";
        assert!(h.record(p, LinkClass::Wired, Some(&refused(20)), None, 0));
        // (and a week-old single clean level starts nothing: approached as new)
        assert_eq!(h.hint(p, LinkClass::Wired, 8 * DAY), None);
        // ...two hold the origin, with no ceiling, from the size-based start
        // (its known good level is a week old too), and for a month at most.
        let later = h.hint(o, LinkClass::Wired, 9 * DAY).unwrap();
        assert_eq!((later.unsafe_at, later.ceiling, later.throttled, later.connections), (None, None, true, Some(8)));
        assert_eq!(h.hint(o, LinkClass::Wired, 32 * DAY), None);
        std::fs::remove_dir_all(&d).ok();
    }

    /// **An open origin is never held or capped by what one download saw.**
    /// A single clean level is a floor: at or under the size-based start it
    /// starts nothing, above it it starts the next download unheld. A
    /// download that refused with nothing served (an outage) brings no
    /// unsafe level from the engine, and the history no longer reads the
    /// download-wide "refused" flag: c18 held the next download for it.
    #[test]
    fn one_clean_download_or_an_outage_never_holds_or_caps_an_open_origin() {
        let d = dir("open");
        let mut h = PerfHistory::load(&d, 0);
        let small = "https://small.example:443";
        assert!(h.record(small, LinkClass::Wired, Some(&clean(3, 3)), None, 0));
        assert_eq!(start(&h, small, LinkClass::Wired, 60), None, "a small first file does not lower the next start");
        let o = "https://vultr.example:443";
        assert!(h.record(o, LinkClass::Wired, Some(&clean(32, 32)), None, 0));
        let hint = h.hint(o, LinkClass::Wired, 60).unwrap();
        assert_eq!((hint.connections, hint.ceiling, hint.unsafe_at, hint.throttled), (Some(32), None, None, false));
        // The next one confirms 32 at the held start, with an outage's
        // refusals: nothing in what the engine learned says unsafe.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(32, 32)), None, 120));
        let hint = h.hint(o, LinkClass::Wired, 180).unwrap();
        assert_eq!((hint.connections, hint.throttled), (Some(32), false));
        // A download that learned nothing at all records nothing.
        assert!(!h.record(o, LinkClass::Wired, None, None, 200));
        let nothing = LearnedLevel { clean: None, ..clean(8, 8) };
        assert!(!h.record(o, LinkClass::Wired, Some(&nothing), None, 200));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_hint_is_per_origin_and_link_class_and_fades() {
        let d = dir("hint");
        let mut h = PerfHistory::load(&d, 0);
        let o = "https://cdn.example:443";
        assert!(h.record(o, LinkClass::Wired, Some(&clean(24, 32)), None, 0));
        assert_eq!(start(&h, o, LinkClass::Wired, DAY), Some(24));
        assert_eq!(start(&h, o, LinkClass::Mobile, DAY), None, "wired history never starts a phone tether");
        assert_eq!(start(&h, "https://other.example:443", LinkClass::Wired, DAY), None);
        assert_eq!(start(&h, o, LinkClass::Wired, 10 * DAY), Some(12), "a stale record counts for half");
        assert_eq!(start(&h, o, LinkClass::Wired, 31 * DAY), None, "an expired record is ignored");
        // A fresh knee is moved halfway, not replaced.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(8, 16)), None, DAY));
        assert_eq!(start(&h, o, LinkClass::Wired, DAY), Some(16));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn the_file_holds_no_site_names_survives_reload_and_can_be_cleared() {
        let d = dir("file");
        let now = 1_900_000_000;
        let mut h = PerfHistory::load(&d, now);
        h.record(origin_of("https://secret-site.example/path?q=token").as_deref().unwrap(), LinkClass::WiFi, Some(&clean(6, 12)), None, now);
        h.save().unwrap();
        let text = std::fs::read_to_string(d.join(PROFILE_FILE)).unwrap();
        for leak in ["secret-site", "example", "path", "token", "https"] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
        let again = PerfHistory::load(&d, now + 60);
        assert_eq!(start(&again, "https://secret-site.example:443", LinkClass::WiFi, now + 60), Some(6));
        // Expired records are dropped on load.
        assert_eq!(PerfHistory::load(&d, now + 31 * DAY).remembered(), 0);
        let mut h = again;
        h.clear();
        h.save().unwrap();
        let h = PerfHistory::load(&d, now);
        assert_eq!(h.remembered(), 0);
        // A damaged file is a fresh start, not an error.
        std::fs::write(d.join(PROFILE_FILE), b"{not json").unwrap();
        assert_eq!(PerfHistory::load(&d, now).remembered(), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_refusal_is_remembered_from_one_judged_level_until_run_above_or_stale() {
        let d = dir("refused");
        let mut h = PerfHistory::load(&d, 0);
        let o = "https://busy.example:443";
        let refused = LearnedLevel { refused_above: Some(4), clean: None, ..clean(4, 4) };
        // An origin that took four and refused more: its refusal is an answer.
        assert!(h.record(o, LinkClass::Wired, Some(&refused), None, 0));
        let hint = h.hint(o, LinkClass::Wired, DAY).unwrap();
        assert_eq!((hint.connections, hint.ceiling, hint.throttled), (Some(4), Some(4), true));
        // A later download held under it, unrefused, has not tested it.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(4, 4)), None, DAY));
        assert_eq!(h.hint(o, LinkClass::Wired, DAY).unwrap().ceiling, Some(4));
        // One that ran above it unrefused has.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(8, 16)), None, 2 * DAY));
        assert_eq!(h.hint(o, LinkClass::Wired, 2 * DAY).unwrap().ceiling, None);
        // A stale refusal bounds nothing.
        assert!(h.record(o, LinkClass::Wired, Some(&refused), None, 3 * DAY));
        assert_eq!(h.hint(o, LinkClass::Wired, 11 * DAY).and_then(|h| h.ceiling), None);
        std::fs::remove_dir_all(&d).ok();
    }

    /// Profiles written by c18 and earlier still load, read as the facts; a
    /// profile written now still tells a c18 build no higher a start than it
    /// may take, held where this build holds.
    #[test]
    fn profiles_from_c18_load_and_c18_reads_new_ones() {
        let d = dir("legacy");
        let h = PerfHistory::load(&d, 0);
        let (hex, open) = ("https://hexaqa.example:443", "https://open.example:443");
        let (k_hex, k_open) = (h.key(hex, LinkClass::Wired), h.key(open, LinkClass::Wired));
        h.save().unwrap();
        let salt = h.salt.clone();
        // n76a's record after r2, and an open origin's, as c18 wrote them.
        let text = format!(
            r#"{{"version":1,"salt":"{salt}","entries":{{"{k_hex}":{{"connections":32,"band":24,"throttled":true,"samples":1,"updated":100}},"{k_open}":{{"connections":24,"band":23,"throttled":false,"samples":2,"updated":100}}}}}}"#
        );
        std::fs::write(d.join(PROFILE_FILE), text).unwrap();
        let mut h = PerfHistory::load(&d, 200);
        let hint = h.hint(hex, LinkClass::Wired, 200).unwrap();
        assert_eq!((hint.connections, hint.unsafe_at, hint.throttled), (Some(32), Some(33), true), "held where c18 held it, and no higher");
        let hint = h.hint(open, LinkClass::Wired, 200).unwrap();
        assert_eq!((hint.connections, hint.throttled), (Some(24), false));
        // What a c18 build reads from a record written now.
        let r2 = LearnedLevel { connections: 32, levels_judged: 3, unsafe_at: Some(17), ..clean(16, 16) };
        assert!(h.record(hex, LinkClass::Wired, Some(&r2), None, 300));
        h.save().unwrap();
        #[derive(Deserialize)]
        struct C18Entry {
            connections: u8,
            throttled: bool,
            refused_above: Option<u8>,
        }
        #[derive(Deserialize)]
        struct C18 {
            entries: BTreeMap<String, C18Entry>,
        }
        let c18: C18 = serde_json::from_slice(&std::fs::read(d.join(PROFILE_FILE)).unwrap()).unwrap();
        let e = &c18.entries[&k_hex];
        assert_eq!((e.connections, e.throttled, e.refused_above), (16, true, None));
        std::fs::remove_dir_all(&d).ok();
    }

    /// An origin that paces requests is remembered with its pace, which is
    /// applied for `PACE_FRESH_SECS` from when it was first set and then
    /// dropped, so the origin is approached afresh; it never becomes a
    /// one-connection ceiling.
    #[test]
    fn a_pace_is_remembered_for_a_while_and_is_never_a_ceiling() {
        let d = dir("pace");
        let mut h = PerfHistory::load(&d, 0);
        let o = "https://paced.example:443";
        let pace = PaceHint { interval: Duration::from_millis(2500), burst: 3 };
        // Recorded even when no level was judged.
        assert!(h.record(o, LinkClass::Wired, None, Some(pace), 0));
        let hint = h.hint(o, LinkClass::Wired, 60).unwrap();
        assert_eq!((hint.pace, hint.ceiling), (Some(pace), None));
        // Refreshed within its freshness: the first setting still counts.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(3, 3)), Some(pace), PACE_FRESH_SECS - 60));
        assert_eq!(h.hint(o, LinkClass::Wired, PACE_FRESH_SECS - 30).unwrap().pace, Some(pace));
        assert_eq!(h.hint(o, LinkClass::Wired, PACE_FRESH_SECS + 1).unwrap().pace, None, "applied for a while, not for ever");
        assert_eq!(h.hint(o, LinkClass::Wired, PACE_FRESH_SECS + 1).unwrap().connections, Some(3), "the level stays");
        // A download that ended unpaced drops it.
        assert!(h.record(o, LinkClass::Wired, Some(&clean(8, 16)), None, PACE_FRESH_SECS + 100));
        assert_eq!(h.hint(o, LinkClass::Wired, PACE_FRESH_SECS + 200).unwrap().pace, None);
        // Survives a reload.
        assert!(h.record(o, LinkClass::Wired, None, Some(pace), PACE_FRESH_SECS + 300));
        h.save().unwrap();
        let again = PerfHistory::load(&d, PACE_FRESH_SECS + 400);
        assert_eq!(again.hint(o, LinkClass::Wired, PACE_FRESH_SECS + 400).unwrap().pace, Some(pace));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_transfer_learns_alone_on_what_no_other_shared_while_it_ran() {
        let (eth, wifi) = (InterfaceId::new(1), InterfaceId::new(2));
        let on = |links: &[InterfaceId]| Some(links.iter().copied().collect::<BTreeSet<_>>());
        let origin = |o: &str| Fetching::Origin(o.into());
        let running = Running::default();

        // Alone.
        let a = running.start(origin("https://a.example:443"), on(&[eth, wifi]));
        assert!(a.alone_on(eth) && a.alone_on(wifi));
        // Another origin over another adapter shares nothing.
        let b = running.start(origin("https://b.example:443"), on(&[eth]));
        assert!(!a.alone_on(eth) && a.alone_on(wifi), "the Ethernet line was shared, Wi-Fi was not");
        assert!(!b.alone_on(eth));
        // A share is remembered after the other transfer ends.
        drop(b);
        assert!(!a.alone_on(eth) && a.alone_on(wifi));
        drop(a);

        // The same origin, over any adapter, shares the origin's limit.
        let c = running.start(origin("https://c.example:443"), on(&[eth]));
        let d = running.start(origin("https://c.example:443"), on(&[wifi]));
        assert!(!c.alone_on(eth) && !d.alone_on(wifi));
        drop((c, d));

        // An adapter that joins later is shared from then on.
        let e = running.start(origin("https://e.example:443"), on(&[eth]));
        let f = running.start(origin("https://f.example:443"), on(&[wifi]));
        assert!(e.alone_on(eth) && f.alone_on(wifi));
        e.using([wifi]);
        assert!(e.alone_on(eth) && !e.alone_on(wifi) && !f.alone_on(wifi));
        drop((e, f));

        // An origin that cannot be named may be anyone's; a torrent may be
        // on any link, though it shares no origin.
        let g = running.start(origin("https://g.example:443"), on(&[eth]));
        let stream = running.start(Fetching::Unknown, on(&[wifi]));
        assert!(!g.alone_on(eth), "a stream's segment host may be this origin");
        drop(stream);
        let h = running.start(origin("https://h.example:443"), on(&[wifi]));
        let torrent = running.start(Fetching::Peers, None);
        assert!(!h.alone_on(wifi), "a torrent may be on this link");
        drop((g, h, torrent));

        // Nothing left running: alone again.
        let i = running.start(origin("https://a.example:443"), on(&[eth]));
        assert!(i.alone_on(eth));
    }

    #[test]
    fn the_profile_is_bounded() {
        let d = dir("bound");
        let mut h = PerfHistory::load(&d, 0);
        for i in 0..(MAX_ENTRIES + 25) {
            h.record(&format!("https://h{i}.example:443"), LinkClass::Wired, Some(&clean(4, 8)), None, i as i64);
        }
        assert_eq!(h.remembered(), MAX_ENTRIES);
        assert_eq!(start(&h, "https://h0.example:443", LinkClass::Wired, 2_000), None, "the oldest went first");
        assert!(h.hint(&format!("https://h{}.example:443", MAX_ENTRIES + 24), LinkClass::Wired, 2_000).is_some());
        std::fs::remove_dir_all(&d).ok();
    }
}
