// SPDX-License-Identifier: AGPL-3.0-only
//! Origin coordination: the downloads that share an origin over one network
//! share what that origin has said about how many connections it takes.
//!
//! Each link's Volt Boost controller judges its own level from its own
//! throughput (`boost.rs`), and that stays so. What a single controller
//! cannot know is that the origin's limit is a *total*: four downloads from
//! an origin that serves four connections in all each learned it alone,
//! each was refused, and a refusal parks the whole link for its
//! `Retry-After` (measured, MP3 Phase C: 32–35 refusals and 0.75–0.85 of the
//! origin for four such downloads; 56 refusals and 0.87 for eight).
//!
//! The coordinator adds only that:
//!
//! * **A shared limit.** When a member is refused, the origin's total is
//!   what it was then serving: the level the refused link keeps plus every
//!   other member's connections. Held for a hold (8 s, doubling up to 240 s
//!   while the origin gives the same answer).
//! * **Fair shares of it**, through each controller's budget
//!   ([`super::boost::ConnectionController::set_budget`]): one connection
//!   each at least (no download is starved), a download wanting the start
//!   of its file for a preview served first, the rest evenly, and never more
//!   than a member wants.
//! * **One question for everyone.** When the hold ends the origin is asked
//!   for one connection more, then two, four… each raise taken up by a
//!   member and left a settle period to be refused before the next, until
//!   the origin refuses (the limit stands, the hold doubles) or nobody wants
//!   more (the limit is dropped). A limit that was lifted is found again in
//!   seconds, and a standing one costs one refusal per hold, not one per
//!   download. (A raise is never stacked on one not yet tried: measured,
//!   raising every settle period regardless let three members probe at once
//!   and be refused together.)
//!
//! A download alone on its origin and network is unaffected (its own
//! controller handles refusals exactly as before; a limit it met is kept for
//! one that joins), and origins with no known limit are not touched: the coordinator only shares what an
//! origin has said. Keys are the origin (scheme, host, port) and the
//! network, because a limit is per client address. The origin is the one
//! each link downloads from, after redirects.
//!
//! A limit also outlives the last download that knew it, for its hold
//! (ENG-013): downloads that follow one another from the same origin (a
//! queue working through a list) start within it rather than each batch
//! learning it again from refusals. Not longer, and for at most
//! [`MAX_IDLE_ORIGINS`] origins: after a hold the origin may have changed
//! its mind, and the next download asks it as the first did.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::interfaces::InterfaceId;

/// How the coordinator holds and re-asks a limit.
#[derive(Debug, Clone, Copy)]
pub struct CoordinatorConfig {
    /// How long a limit an origin gave is held before it is asked again.
    pub hold: Duration,
    /// The longest hold, reached by doubling while the answer is the same.
    pub max_hold: Duration,
    /// How long a step up is given to be refused before the next.
    pub settle: Duration,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        // The same cadence a single link uses for a refusal
        // (`ControllerConfig::throttle_hold`, `max_ceiling_hold`).
        Self { hold: Duration::from_secs(8), max_hold: Duration::from_secs(240), settle: Duration::from_secs(2) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    origin: String,
    iface: InterfaceId,
}

#[derive(Debug, Clone, Copy)]
struct Member {
    /// The level the member's own controller chose.
    want: usize,
    /// Connections it has running.
    active: usize,
    /// It wants the start of its file first (a preview).
    preview: bool,
}

#[derive(Debug, Clone, Copy)]
struct Limit {
    /// Connections the origin is held to serve in all.
    total: usize,
    /// The total at the last refusal, to tell the same answer from a new one.
    refused_total: usize,
    /// The current hold (doubles while the answer stays the same).
    hold: Duration,
    /// When the total is next raised; `None` while the last raise has not
    /// yet been taken up (the members' connections have not reached it).
    next_ask: Option<Instant>,
    /// How much the next raise adds (1, 2, 4 … while the origin says yes).
    step: usize,
}

#[derive(Debug, Default)]
struct Origin {
    members: BTreeMap<u64, Member>,
    limit: Option<Limit>,
    /// When the last member left an origin whose limit is kept for the
    /// next (ENG-013). `None` while it has members.
    idle_since: Option<Instant>,
}

/// The most origins whose limit is kept with no download on them.
pub const MAX_IDLE_ORIGINS: usize = 256;

/// The coordination shared by every download of one application.
#[derive(Debug, Default)]
pub struct OriginCoordinator {
    cfg: CoordinatorConfig,
    inner: Mutex<(HashMap<Key, Origin>, u64)>,
}

impl OriginCoordinator {
    pub fn new(cfg: CoordinatorConfig) -> Arc<Self> {
        Arc::new(Self { cfg, inner: Mutex::default() })
    }

    /// Join an origin over one network. The membership leaves when dropped.
    pub fn join(self: &Arc<Self>, origin: &str, iface: InterfaceId) -> Membership {
        let key = Key { origin: origin.to_ascii_lowercase(), iface };
        let mut g = self.inner.lock().unwrap();
        Self::forget_idle(&mut g.0, Instant::now());
        g.1 += 1;
        let id = g.1;
        let o = g.0.entry(key.clone()).or_default();
        o.idle_since = None;
        o.members.insert(id, Member { want: 1, active: 0, preview: false });
        Membership { coord: self.clone(), key, id }
    }

    /// Let go of the limits kept for origins nobody downloads from once
    /// their hold is over, and of the longest-idle beyond
    /// [`MAX_IDLE_ORIGINS`].
    fn forget_idle(map: &mut HashMap<Key, Origin>, now: Instant) {
        map.retain(|_, o| match (o.idle_since, o.limit) {
            (Some(since), Some(l)) => now.saturating_duration_since(since) < l.hold,
            (Some(_), None) => false,
            (None, _) => true,
        });
        let mut idle: Vec<(Instant, Key)> = map.iter().filter_map(|(k, o)| o.idle_since.map(|t| (t, k.clone()))).collect();
        if idle.len() > MAX_IDLE_ORIGINS {
            idle.sort_by_key(|(t, _)| *t);
            let extra = idle.len() - MAX_IDLE_ORIGINS;
            for (_, k) in idle.into_iter().take(extra) {
                map.remove(&k);
            }
        }
    }

    /// The share each member gets of `total`: one each at least, previews
    /// first, the rest evenly, never more than a member wants.
    fn shares(members: &BTreeMap<u64, Member>, total: usize) -> BTreeMap<u64, usize> {
        let mut out: BTreeMap<u64, usize> = members.keys().map(|id| (*id, 1)).collect();
        let mut left = total.saturating_sub(members.len());
        for pass in [true, false] {
            loop {
                let mut gave = false;
                for (id, m) in members {
                    if left == 0 {
                        break;
                    }
                    if (pass && !m.preview) || out[id] >= m.want.max(1) {
                        continue;
                    }
                    *out.get_mut(id).unwrap() += 1;
                    left -= 1;
                    gave = true;
                }
                if !gave || left == 0 {
                    break;
                }
            }
        }
        out
    }
}

/// What a member says at each of its ticks.
#[derive(Debug, Clone, Copy)]
pub struct Report {
    pub now: Instant,
    /// The level its controller would run without a budget.
    pub want: usize,
    /// Connections it has running.
    pub active: usize,
    /// The origin refused it since the last tick: the level it keeps.
    pub refused_at: Option<usize>,
    /// It wants the start of its file first.
    pub preview: bool,
}

/// One link's membership of an origin.
#[derive(Debug)]
pub struct Membership {
    coord: Arc<OriginCoordinator>,
    key: Key,
    id: u64,
}

impl Membership {
    /// Record this tick and return the member's budget: `None` while the
    /// origin has said nothing about a limit.
    pub fn tick(&self, r: Report) -> Option<usize> {
        let cfg = self.coord.cfg;
        let mut g = self.coord.inner.lock().unwrap();
        let o = g.0.get_mut(&self.key)?;
        if let Some(m) = o.members.get_mut(&self.id) {
            *m = Member { want: r.want.max(1), active: r.active, preview: r.preview };
        }
        if let Some(kept) = r.refused_at {
            // The origin's answer: what it was serving when it said no.
            let others: usize = o.members.iter().filter(|(id, _)| **id != self.id).map(|(_, m)| m.active).sum();
            let total = (kept.max(1) + others).max(1);
            let hold = match o.limit {
                Some(l) if l.refused_total == total => (l.hold * 2).min(cfg.max_hold),
                _ => cfg.hold,
            };
            o.limit = Some(Limit { total, refused_total: total, hold, next_ask: Some(r.now + hold), step: 1 });
        } else if let Some(l) = o.limit.as_mut() {
            let running: usize = o.members.values().map(|m| m.active).sum();
            let wanted: usize = o.members.values().map(|m| m.want).sum();
            if l.next_ask.is_none() && running >= l.total.min(wanted) {
                // The last raise is in use (or everyone has what they want):
                // it has a settle to be refused.
                l.next_ask = Some(r.now + cfg.settle);
            } else if l.next_ask.is_some_and(|at| r.now >= at) {
                if wanted <= l.total {
                    // Nobody wants more than the origin already serves: the
                    // limit no longer says anything; it is found again if
                    // they climb into it.
                    o.limit = None;
                } else {
                    l.total += l.step;
                    l.step = (l.step * 2).min(64);
                    l.next_ask = None;
                }
            }
        }
        // Alone, a link's own controller handles the origin's refusals as it
        // always has (its ceiling, hold and re-ask); the limit is only kept
        // for a download that joins.
        let limit = o.limit.filter(|_| o.members.len() > 1)?;
        Some(OriginCoordinator::shares(&o.members, limit.total).get(&self.id).copied().unwrap_or(1))
    }

    /// The share a link starts with, when the origin has a known limit.
    pub fn start_share(&self, want: usize) -> Option<usize> {
        let mut g = self.coord.inner.lock().unwrap();
        let o = g.0.get_mut(&self.key)?;
        if let Some(m) = o.members.get_mut(&self.id) {
            m.want = want.max(1);
        }
        let limit = o.limit?;
        Some(OriginCoordinator::shares(&o.members, limit.total).get(&self.id).copied().unwrap_or(1))
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        let mut g = self.coord.inner.lock().unwrap();
        if let Some(o) = g.0.get_mut(&self.key) {
            o.members.remove(&self.id);
            if o.members.is_empty() {
                if o.limit.is_some() {
                    // Kept for the next download from this origin, for the
                    // limit's hold (ENG-013).
                    o.idle_since = Some(Instant::now());
                } else {
                    g.0.remove(&self.key);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(now: Instant, want: usize, active: usize, refused_at: Option<usize>) -> Report {
        Report { now, want, active, refused_at, preview: false }
    }

    #[test]
    fn alone_or_without_a_limit_nothing_is_imposed() {
        let c = OriginCoordinator::new(CoordinatorConfig::default());
        let a = c.join("https://o.example", InterfaceId::new(1));
        let b = c.join("https://o.example", InterfaceId::new(1));
        let now = Instant::now();
        assert_eq!(a.tick(rep(now, 8, 8, None)), None);
        assert_eq!(b.tick(rep(now, 16, 16, None)), None);
        assert_eq!(a.start_share(8), None);
    }

    #[test]
    fn one_refusal_is_the_origins_limit_for_everyone_shared_fairly() {
        let c = OriginCoordinator::new(CoordinatorConfig::default());
        let ms: Vec<_> = (0..4).map(|_| c.join("https://o.example", InterfaceId::new(1))).collect();
        let now = Instant::now();
        for m in &ms[1..] {
            m.tick(rep(now, 8, 1, None));
        }
        // Member 0 refused while keeping one: the origin served four.
        let b0 = ms[0].tick(rep(now, 8, 1, Some(1)));
        assert_eq!(b0, Some(1));
        for m in &ms[1..] {
            assert_eq!(m.tick(rep(now, 8, 1, None)), Some(1), "every member is held to its share");
        }
        // A member that leaves gives its share back at once.
        let ms: Vec<_> = ms.into_iter().skip(1).collect();
        let shares: usize = ms.iter().map(|m| m.tick(rep(now, 8, 1, None)).unwrap()).sum();
        assert_eq!(shares, 4, "three members share the four");
    }

    #[test]
    fn a_preview_is_served_first_and_nobody_starves() {
        let mut members = BTreeMap::new();
        members.insert(1, Member { want: 8, active: 0, preview: false });
        members.insert(2, Member { want: 8, active: 0, preview: true });
        members.insert(3, Member { want: 8, active: 0, preview: false });
        let s = OriginCoordinator::shares(&members, 6);
        assert_eq!(s[&2], 4, "the preview takes what is left after one each");
        assert_eq!(s[&1], 1);
        assert_eq!(s[&3], 1);
        let s = OriginCoordinator::shares(&members, 2);
        assert!(s.values().all(|&v| v == 1), "one each even below the members' count");
        // Never more than a member wants.
        members.insert(4, Member { want: 1, active: 0, preview: false });
        let s = OriginCoordinator::shares(&members, 40);
        assert_eq!(s[&4], 1);
        assert_eq!(s.values().sum::<usize>(), 25);
    }

    #[test]
    fn the_origin_is_asked_again_once_for_everyone_and_a_lifted_limit_is_found_in_seconds() {
        let cfg = CoordinatorConfig::default();
        let c = OriginCoordinator::new(cfg);
        let a = c.join("https://o.example", InterfaceId::new(1));
        let b = c.join("https://o.example", InterfaceId::new(1));
        let t0 = Instant::now();
        b.tick(rep(t0, 8, 2, None));
        assert_eq!(a.tick(rep(t0, 8, 2, Some(2))), Some(2), "four in all, two each");
        // Within the hold: held.
        assert_eq!(a.tick(rep(t0 + Duration::from_secs(4), 8, 2, None)), Some(2));
        // The hold over: +1. A raise nobody has taken up is not raised again.
        let mut t = t0 + cfg.hold;
        let shares = |t: Instant, act: [usize; 2]| a.tick(rep(t, 8, act[0], None)).unwrap() + b.tick(rep(t, 8, act[1], None)).unwrap();
        assert_eq!(shares(t, [2, 2]), 5);
        t += cfg.settle * 3;
        assert_eq!(shares(t, [2, 2]), 5, "not raised again before the raise is used");
        // Taken up (and not refused for a settle): +2, +4 … while the origin says yes.
        let mut totals = vec![];
        let mut running = [3, 2];
        for _ in 0..3 {
            shares(t, running);
            t += cfg.settle;
            let x = shares(t, running);
            totals.push(x);
            running = [x - x / 2, x / 2];
        }
        assert_eq!(totals, vec![7, 11, 16], "grows fast once the origin says yes");
        // Everyone has what they want: at the next question the limit is dropped.
        a.tick(rep(t, 8, 8, None));
        b.tick(rep(t, 8, 8, None));
        assert_eq!(a.tick(rep(t + cfg.settle, 8, 8, None)), None);
    }

    #[test]
    fn the_same_answer_twice_doubles_the_hold() {
        let cfg = CoordinatorConfig::default();
        let c = OriginCoordinator::new(cfg);
        let a = c.join("https://o.example", InterfaceId::new(1));
        let b = c.join("https://o.example", InterfaceId::new(1));
        let t0 = Instant::now();
        // b runs one and wants no more; a is refused keeping four: five in all.
        b.tick(rep(t0, 1, 1, None));
        assert_eq!(a.tick(rep(t0, 8, 4, Some(4))), Some(4));
        // Asked again after the hold (a's share 5), refused at the same five.
        let t1 = t0 + cfg.hold;
        assert_eq!(a.tick(rep(t1, 8, 4, None)), Some(5));
        a.tick(rep(t1 + Duration::from_millis(250), 8, 5, None));
        a.tick(rep(t1 + Duration::from_millis(500), 8, 4, Some(4)));
        // Held twice as long now.
        assert_eq!(a.tick(rep(t1 + cfg.hold + Duration::from_secs(1), 8, 4, None)), Some(4));
        assert_eq!(a.tick(rep(t1 + cfg.hold * 2 + Duration::from_secs(1), 8, 4, None)), Some(5));
    }

    #[test]
    fn a_download_alone_is_never_held_but_one_that_joins_starts_within_the_limit() {
        let c = OriginCoordinator::new(CoordinatorConfig::default());
        let a = c.join("https://o.example", InterfaceId::new(1));
        let now = Instant::now();
        assert_eq!(a.tick(rep(now, 8, 4, Some(4))), None, "alone: its own controller's refusal handling only");
        let b = c.join("https://o.example", InterfaceId::new(1));
        assert_eq!(b.start_share(8), Some(2), "a joiner starts within the limit the first met");
        assert_eq!(a.tick(rep(now, 8, 4, None)), Some(2), "and from then both share it");
    }

    #[test]
    fn a_limit_outlives_its_last_download_for_its_hold() {
        let cfg = CoordinatorConfig { hold: Duration::from_millis(300), ..CoordinatorConfig::default() };
        let c = OriginCoordinator::new(cfg);
        {
            let a = c.join("https://o.example", InterfaceId::new(1));
            let b = c.join("https://o.example", InterfaceId::new(1));
            let now = Instant::now();
            b.tick(rep(now, 8, 2, None));
            assert_eq!(a.tick(rep(now, 8, 2, Some(2))), Some(2), "four in all");
        }
        // The batch is over; the next one starts within the four the origin
        // gave, without being refused for it again.
        let x = c.join("https://o.example", InterfaceId::new(1));
        let y = c.join("https://o.example", InterfaceId::new(1));
        assert!(x.start_share(8).is_some_and(|n| n <= 4), "held within the four");
        assert_eq!(y.start_share(8), Some(2));
        assert_eq!(y.tick(rep(Instant::now(), 8, 2, None)), Some(2), "and from then on they share it");
        drop((x, y));
        // Once the hold is over the origin is asked as if new.
        std::thread::sleep(Duration::from_millis(400));
        let z = c.join("https://o.example", InterfaceId::new(1));
        assert_eq!(z.start_share(8), None);
        // Another network never saw it.
        assert_eq!(c.join("https://o.example", InterfaceId::new(2)).start_share(8), None);
    }

    #[test]
    fn origins_without_a_limit_are_not_kept_and_kept_ones_are_bounded() {
        let c = OriginCoordinator::new(CoordinatorConfig::default());
        drop(c.join("https://free.example", InterfaceId::new(1)));
        assert!(c.inner.lock().unwrap().0.is_empty(), "nothing said, nothing kept");
        for i in 0..MAX_IDLE_ORIGINS + 40 {
            let m = c.join(&format!("https://o{i}.example"), InterfaceId::new(1));
            m.tick(rep(Instant::now(), 8, 2, Some(2)));
        }
        let live = c.join("https://live.example", InterfaceId::new(1));
        let g = c.inner.lock().unwrap();
        let idle = g.0.values().filter(|o| o.idle_since.is_some()).count();
        assert!(idle <= MAX_IDLE_ORIGINS, "{idle} idle origins kept");
        assert!(g.0.values().any(|o| o.members.contains_key(&live.id)), "an origin in use is never let go");
    }

    #[test]
    fn networks_and_origins_are_separate() {
        let c = OriginCoordinator::new(CoordinatorConfig::default());
        let a = c.join("https://o.example", InterfaceId::new(1));
        let b = c.join("https://o.example", InterfaceId::new(2));
        let x = c.join("https://other.example", InterfaceId::new(1));
        let now = Instant::now();
        a.tick(rep(now, 8, 2, Some(2)));
        assert_eq!(b.tick(rep(now, 8, 8, None)), None, "another network: its own address, its own limit");
        assert_eq!(x.tick(rep(now, 8, 8, None)), None, "another origin");
    }
}
