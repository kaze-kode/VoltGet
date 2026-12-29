// SPDX-License-Identifier: AGPL-3.0-only
//! Which adapters a Multi-WAN torrent's peer connections leave from, and in
//! what proportion.
//!
//! libtorrent hands new connections out in turn over a list of addresses, so
//! a share is a number of slots in that list. The scheduler moves slots by
//! what each adapter's connections actually deliver:
//!
//! * **Productivity per connection.** An adapter's worth is the useful rate
//!   per connection it carries. While one adapter's connections deliver
//!   clearly more than another's (`shift_ratio`), one slot moves from the
//!   weaker to the stronger per decision. That stops where per-connection
//!   rates meet. With two saturated links of 500 and 100 Mbit/s it leaves
//!   about five times the connections on the first. With scarce peers it
//!   moves connections off a saturated link until it is just full.
//! * **Exploration.** Every eligible adapter keeps at least one slot, so a
//!   weak or new one is still measured.
//! * **Failure is immediate.** An adapter that is no longer eligible (gone,
//!   excluded, metered by policy) leaves the list at once and every
//!   connection is remade without it ([`Plan::reconnect`]). libtorrent would
//!   otherwise keep its existing connections (measured in G3).
//! * **Return is gradual.** An adapter that comes back starts at one slot and
//!   gains at most one per decision, and only while it proves more productive.
//!   If no connection has come its way after two decisions (every peer is
//!   already connected elsewhere), one reconnect gives it one to measure: a
//!   probe ([`PlanReason::Probe`]), once per return.
//! * **Rebalancing is rare, and must pay.** Slots steer new connections
//!   only. When the connections already open stay at least one away from the
//!   slots for `rebalance_after` decisions, one reconnect redistributes them,
//!   at most once per `rebalance_every`. A reconnect costs about a second of
//!   transfer (measured in G3), and moving connections helps only when the
//!   stronger link has room, which the per-connection rates alone cannot
//!   show: with both links saturated, a rebalance cost 1.25 s and gained
//!   nothing (G4, "rich"). So a reconnect (a rebalance or a probe) is tried
//!   only with at least `min_payback` of transfer left, and a rebalance is an
//!   experiment: unless the total rate after it beats the rate before by
//!   `rebalance_gain`, rebalancing stops for `backoff`. An adapter that is
//!   lost is dropped at once regardless.
//!
//! It is pure: [`WanScheduler::decide`] takes readings and returns a plan.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// One reading of one adapter: what its connections delivered.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdapterReading {
    /// Useful (payload) bytes per second over this adapter's connections.
    pub download_bps: u64,
    /// Connections open over this adapter.
    pub connections: u32,
}

/// What to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Slots per adapter, in a stable order; written to libtorrent as the
    /// adapter repeated that many times.
    pub slots: Vec<(IpAddr, u32)>,
    /// Drop every connection and dial again under `slots`.
    pub reconnect: bool,
    /// Why, for diagnostics.
    pub reason: PlanReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanReason {
    /// The first plan: equal shares.
    Start,
    /// The eligible set lost an adapter.
    AdapterLost,
    /// The eligible set gained an adapter.
    AdapterAdded,
    /// A slot moved to a more productive adapter.
    Reweighted,
    /// Open connections were redistributed.
    Rebalanced,
    /// Connections were remade so a returned adapter gets one to measure.
    Probe,
    /// Nothing changed.
    Unchanged,
}

impl Plan {
    /// libtorrent's `outgoing_interfaces`: each adapter repeated by its slots.
    pub fn outgoing(&self) -> Vec<IpAddr> {
        self.slots.iter().flat_map(|(a, n)| std::iter::repeat_n(*a, *n as usize)).collect()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SchedulerConfig {
    /// Slots shared out among the adapters.
    pub total_slots: u32,
    /// Weight of a new reading in the smoothed rates (0–1).
    pub smoothing: f64,
    /// Readings an adapter needs before its rate counts.
    pub warmup_readings: u32,
    /// How much more one adapter's connections must deliver, each, than
    /// another's before a slot moves to it.
    pub shift_ratio: f64,
    /// Decisions in a row with a connection on the wrong adapter before a
    /// rebalance.
    pub rebalance_after: u32,
    pub rebalance_every: Duration,
    /// Transfer left (at the current rate) below which no optional reconnect
    /// is tried: a fruitless one must cost little.
    pub min_payback: Duration,
    /// How much a rebalance must raise the total rate to count as useful.
    pub rebalance_gain: f64,
    /// Decisions after a rebalance before it is judged (the first is the
    /// reconnect's own dip and is not counted).
    pub judge_after: u32,
    /// How long rebalancing stays off after a useless one.
    pub backoff: Duration,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            total_slots: 8,
            smoothing: 0.4,
            warmup_readings: 2,
            shift_ratio: 1.25,
            rebalance_after: 2,
            rebalance_every: Duration::from_secs(30),
            min_payback: Duration::from_secs(30),
            rebalance_gain: 1.10,
            judge_after: 3,
            backoff: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Adapter {
    /// Smoothed useful rate and connection count.
    rate: f64,
    conns: f64,
    readings: u32,
    slots: u32,
    /// Came back (or was added) after the start and has not carried a
    /// connection yet.
    unprobed: bool,
}

impl Adapter {
    /// Useful bytes per second per connection, once measured.
    fn productivity(&self, warmup: u32) -> Option<f64> {
        (self.readings >= warmup && self.conns >= 0.5).then(|| self.rate / self.conns)
    }
}

/// The scheduler for one Multi-WAN session.
#[derive(Debug)]
pub struct WanScheduler {
    config: SchedulerConfig,
    adapters: BTreeMap<IpAddr, Adapter>,
    started: bool,
    misplaced: u32,
    last_rebalance: Option<Instant>,
    /// A rebalance being judged: the raw total rate before it, and the raw
    /// totals since.
    trial: Option<(f64, Vec<f64>)>,
    /// Rebalancing is off until then (a useless one was tried).
    blocked_until: Option<Instant>,
    /// The last raw totals: what a rebalance is judged against. (Smoothed
    /// rates lag, and would make an unchanged rate look like a gain.)
    recent: std::collections::VecDeque<f64>,
}

impl WanScheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            config,
            adapters: BTreeMap::new(),
            started: false,
            misplaced: 0,
            last_rebalance: None,
            trial: None,
            blocked_until: None,
            recent: std::collections::VecDeque::new(),
        }
    }

    /// Decide from the adapters now eligible and their latest readings (an
    /// eligible adapter without a reading has carried nothing yet). `left` is
    /// how long the transfer has to go at its current rate; `None` when not
    /// known, which allows no optional reconnect.
    pub fn decide(
        &mut self,
        eligible: &[IpAddr],
        readings: &BTreeMap<IpAddr, AdapterReading>,
        left: Option<Duration>,
        now: Instant,
    ) -> Plan {
        let cfg = self.config;
        let raw_total: f64 = readings.iter().filter(|(a, _)| eligible.contains(a)).map(|(_, r)| r.download_bps as f64).sum();
        let pays = left.is_some_and(|l| l >= cfg.min_payback);

        // 1. The eligible set. A lost adapter's slots go to the strongest
        //    remaining one; a new adapter takes one slot from the largest.
        let lost: u32 = self.adapters.iter().filter(|(a, _)| !eligible.contains(a)).map(|(_, s)| s.slots).sum();
        let had_lost = self.adapters.keys().any(|a| !eligible.contains(a));
        self.adapters.retain(|a, _| eligible.contains(a));
        if self.adapters.is_empty() && eligible.is_empty() {
            self.started = true;
            return Plan { slots: Vec::new(), reconnect: had_lost, reason: PlanReason::AdapterLost };
        }
        if !self.started {
            for a in eligible {
                self.adapters.entry(*a).or_default();
            }
            let split = even(self.adapters.len() as u32, cfg.total_slots);
            for (st, n) in self.adapters.values_mut().zip(split) {
                st.slots = n;
            }
        } else {
            if lost > 0 {
                if let Some(best) = self.strongest() {
                    self.adapters.get_mut(&best).expect("present").slots += lost;
                }
            }
            for a in eligible {
                if !self.adapters.contains_key(a) {
                    if let Some(big) = self.adapters.iter().filter(|(_, s)| s.slots > 1).max_by_key(|(_, s)| s.slots).map(|(a, _)| *a) {
                        self.adapters.get_mut(&big).expect("present").slots -= 1;
                    }
                    self.adapters.insert(*a, Adapter { slots: 1, unprobed: true, ..Default::default() });
                }
            }
        }
        let added = self.started && eligible.iter().any(|a| self.adapters.get(a).is_some_and(|s| s.readings == 0));

        // 2. The readings.
        for (a, st) in self.adapters.iter_mut() {
            let r = readings.get(a).copied().unwrap_or(AdapterReading { download_bps: 0, connections: 0 });
            let k = if st.readings == 0 { 1.0 } else { cfg.smoothing };
            st.rate += k * (r.download_bps as f64 - st.rate);
            st.conns += k * (f64::from(r.connections) - st.conns);
            st.readings = st.readings.saturating_add(1);
        }

        // 3. One slot from the least to the most productive, while they
        //    differ by `shift_ratio`. An adapter without connections yet is
        //    not judged: it has not been tried.
        let mut shifted = false;
        if self.started && !added && !had_lost {
            let measured: Vec<(IpAddr, f64)> = self
                .adapters
                .iter()
                .filter_map(|(a, s)| s.productivity(cfg.warmup_readings).map(|p| (*a, p)))
                .collect();
            let best = measured.iter().copied().max_by(|x, y| x.1.total_cmp(&y.1));
            let worst = measured
                .iter()
                .copied()
                .filter(|(a, _)| self.adapters[a].slots > 1)
                .min_by(|x, y| x.1.total_cmp(&y.1));
            if let (Some((b, pb)), Some((w, pw))) = (best, worst) {
                if b != w && pb >= cfg.shift_ratio * pw.max(1.0) {
                    self.adapters.get_mut(&w).expect("present").slots -= 1;
                    self.adapters.get_mut(&b).expect("present").slots += 1;
                    shifted = true;
                }
            }
        }

        // 4. A returned adapter that no connection has reached yet is probed.
        let others_connected = self.adapters.values().any(|s| !s.unprobed && s.conns >= 0.5);
        let mut probe = false;
        for st in self.adapters.values_mut() {
            if !st.unprobed {
                continue;
            }
            if st.conns >= 0.5 {
                st.unprobed = false;
            } else if st.readings >= 2 && others_connected && !had_lost && pays {
                st.unprobed = false;
                probe = true;
            }
        }

        // 5. Whether open connections sit at least one away from the slots.
        let conns: f64 = self.adapters.values().map(|s| s.conns).sum();
        let slots: f64 = self.adapters.values().map(|s| f64::from(s.slots)).sum();
        let misplaced: f64 = if conns >= 1.0 {
            self.adapters.values().map(|s| (s.conns - conns * f64::from(s.slots) / slots).max(0.0)).sum()
        } else {
            0.0
        };
        self.misplaced = if misplaced >= 1.0 { self.misplaced + 1 } else { 0 };
        // A rebalance on trial is judged on the raw totals after its dip.
        if let Some((before, after)) = &mut self.trial {
            after.push(raw_total);
            if after.len() as u32 > cfg.judge_after {
                let judged = &after[1..];
                let mean = judged.iter().sum::<f64>() / judged.len() as f64;
                if mean < *before * cfg.rebalance_gain {
                    self.blocked_until = Some(now + cfg.backoff);
                }
                self.trial = None;
            }
        }
        let before = if self.recent.is_empty() { raw_total } else { self.recent.iter().sum::<f64>() / self.recent.len() as f64 };
        // The first decision has no readings yet: it is no rate.
        if self.started {
            if self.recent.len() == 3 {
                self.recent.pop_front();
            }
            self.recent.push_back(raw_total);
        }
        let may = self.last_rebalance.is_none_or(|t| now.duration_since(t) >= cfg.rebalance_every)
            && self.blocked_until.is_none_or(|t| now >= t)
            && self.trial.is_none();
        let rebalance = self.started && !had_lost && !probe && pays && self.misplaced >= cfg.rebalance_after && may;
        if rebalance {
            self.misplaced = 0;
            self.last_rebalance = Some(now);
            self.trial = Some((before, Vec::new()));
        }

        let reason = if !self.started {
            PlanReason::Start
        } else if had_lost {
            PlanReason::AdapterLost
        } else if probe {
            PlanReason::Probe
        } else if rebalance {
            PlanReason::Rebalanced
        } else if added {
            PlanReason::AdapterAdded
        } else if shifted {
            PlanReason::Reweighted
        } else {
            PlanReason::Unchanged
        };
        self.started = true;
        Plan {
            slots: self.adapters.iter().map(|(a, s)| (*a, s.slots)).collect(),
            reconnect: had_lost || rebalance || probe,
            reason,
        }
    }

    fn strongest(&self) -> Option<IpAddr> {
        let w = self.config.warmup_readings;
        self.adapters
            .iter()
            .max_by(|x, y| {
                let px = x.1.productivity(w).unwrap_or(0.0);
                let py = y.1.productivity(w).unwrap_or(0.0);
                px.total_cmp(&py).then(x.1.slots.cmp(&y.1.slots))
            })
            .map(|(a, _)| *a)
    }
}

/// `total` slots split evenly over `n`, one each at least.
fn even(n: u32, total: u32) -> Vec<u32> {
    if n == 0 {
        return Vec::new();
    }
    let total = total.max(n);
    (0..n).map(|i| total / n + u32::from(i < total % n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const A: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
    const B: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 2));

    fn r(bps: u64, conns: u32) -> AdapterReading {
        AdapterReading { download_bps: bps, connections: conns }
    }

    fn readings(list: &[(IpAddr, AdapterReading)]) -> BTreeMap<IpAddr, AdapterReading> {
        list.iter().copied().collect()
    }

    fn slots(p: &Plan, a: IpAddr) -> u32 {
        p.slots.iter().find(|(x, _)| *x == a).map_or(0, |(_, n)| *n)
    }

    const LONG: Option<Duration> = Some(Duration::from_secs(3600));

    fn at(t: Instant, i: u64) -> Instant {
        t + Duration::from_secs(2 * i)
    }

    #[test]
    fn even_split_has_one_each_at_least() {
        assert_eq!(even(2, 8), vec![4, 4]);
        assert_eq!(even(3, 8), vec![3, 3, 2]);
        assert_eq!(even(3, 2), vec![1, 1, 1]);
        assert!(even(0, 8).is_empty());
    }

    #[test]
    fn it_starts_even_and_moves_one_slot_at_a_time_to_the_stronger_link() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        let p = s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        assert_eq!(p.reason, PlanReason::Start);
        assert_eq!((slots(&p, A), slots(&p, B)), (4, 4));
        // 500 vs 100 per connection: slots move to A, one per decision, down
        // to B's exploration slot.
        let mut prev = 4;
        let mut last = p;
        for i in 1..12 {
            last = s.decide(&[A, B], &readings(&[(A, r(2000, 4)), (B, r(400, 4))]), LONG, at(t, i));
            assert!(slots(&last, A) <= prev + 1);
            prev = slots(&last, A);
        }
        assert_eq!((slots(&last, A), slots(&last, B)), (7, 1), "{last:?}");
    }

    #[test]
    fn slots_stop_moving_where_per_connection_rates_meet() {
        // Six peers at 1 MB/s each; link B saturates at 1.5 MB/s. Readings
        // follow the connections the slots imply.
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        let mut p = s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        for i in 1..30 {
            let (sa, sb) = (slots(&p, A), slots(&p, B));
            let ca = (6 * sa).div_ceil(sa + sb).min(5);
            let cb = 6 - ca;
            let rb = (cb as u64 * 1_000_000).min(1_500_000);
            p = s.decide(&[A, B], &readings(&[(A, r(ca as u64 * 1_000_000, ca)), (B, r(rb, cb))]), LONG, at(t, i));
        }
        let (sa, sb) = (slots(&p, A), slots(&p, B));
        assert!(sa > sb, "{p:?}");
        assert!(sb >= 1);
        // It settles: no further moves.
        let before = p.clone();
        let ca = (6 * sa).div_ceil(sa + sb).min(5);
        let cb = 6 - ca;
        let p2 = s.decide(
            &[A, B],
            &readings(&[(A, r(ca as u64 * 1_000_000, ca)), (B, r((cb as u64 * 1_000_000).min(1_500_000), cb))]),
            LONG,
            at(t, 31),
        );
        assert_eq!(p2.slots, before.slots);
    }

    #[test]
    fn a_lost_adapter_leaves_at_once_and_everything_reconnects() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        s.decide(&[A, B], &readings(&[(A, r(1000, 2)), (B, r(1000, 2))]), LONG, at(t, 1));
        let p = s.decide(&[A], &readings(&[(A, r(1000, 2)), (B, r(1000, 2))]), LONG, at(t, 2));
        assert_eq!(p.reason, PlanReason::AdapterLost);
        assert!(p.reconnect);
        assert!(!p.outgoing().contains(&B));
        assert_eq!(slots(&p, A), 8);
    }

    #[test]
    fn a_returning_adapter_starts_at_one_slot_and_earns_more() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        s.decide(&[A], &BTreeMap::new(), LONG, t);
        for i in 1..4 {
            s.decide(&[A], &readings(&[(A, r(1000, 4))]), LONG, at(t, i));
        }
        let p = s.decide(&[A, B], &readings(&[(A, r(1000, 4))]), LONG, at(t, 4));
        assert_eq!(p.reason, PlanReason::AdapterAdded);
        assert!(!p.reconnect, "an added adapter needs no reconnect");
        assert_eq!((slots(&p, A), slots(&p, B)), (7, 1));
        // B proves twice as productive: it gains one slot a decision.
        let mut prev = 1;
        for i in 5..14 {
            let p = s.decide(&[A, B], &readings(&[(A, r(1000, 4)), (B, r(1000, 2))]), LONG, at(t, i));
            let b = slots(&p, B);
            assert!(b <= prev + 1, "B jumped from {prev} to {b}");
            prev = b;
        }
        assert!(prev > 4, "B earned its share: {prev}");
    }

    #[test]
    fn a_returned_adapter_no_connection_reaches_is_probed_once() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        s.decide(&[A], &BTreeMap::new(), LONG, t);
        s.decide(&[A], &readings(&[(A, r(1000, 6))]), LONG, at(t, 1));
        let p = s.decide(&[A, B], &readings(&[(A, r(1000, 6))]), LONG, at(t, 2));
        assert_eq!(p.reason, PlanReason::AdapterAdded);
        assert!(!p.reconnect, "the decision that admits it is not yet a verdict");
        let p = s.decide(&[A, B], &readings(&[(A, r(1000, 6))]), LONG, at(t, 3));
        assert_eq!(p.reason, PlanReason::Probe);
        assert!(p.reconnect);
        for i in 5..10 {
            let p = s.decide(&[A, B], &readings(&[(A, r(1000, 6))]), LONG, at(t, i));
            assert_ne!(p.reason, PlanReason::Probe, "probed once per return");
        }
    }

    #[test]
    fn equal_links_stay_where_they_are() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        for i in 1..10 {
            let p = s.decide(&[A, B], &readings(&[(A, r(1100, 4)), (B, r(1000, 4))]), LONG, at(t, i));
            assert_eq!((slots(&p, A), slots(&p, B)), (4, 4));
            assert!(!p.reconnect);
        }
    }

    #[test]
    fn a_dead_adapter_keeps_one_slot_for_exploration() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        let mut p = None;
        for i in 1..12 {
            p = Some(s.decide(&[A, B], &readings(&[(A, r(4000, 4)), (B, r(0, 4))]), LONG, at(t, i)));
        }
        let p = p.unwrap();
        assert_eq!((slots(&p, A), slots(&p, B)), (7, 1));
    }

    #[test]
    fn rebalancing_waits_for_a_persistent_misplacement_and_is_rate_limited() {
        let cfg = SchedulerConfig::default();
        let mut s = WanScheduler::new(cfg);
        let t = Instant::now();
        s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        // Connections stay 4/4 while the slots move to A.
        let mut rebalances = Vec::new();
        for i in 1..40u64 {
            let p = s.decide(&[A, B], &readings(&[(A, r(4000, 4)), (B, r(100, 4))]), LONG, at(t, i));
            if p.reconnect {
                assert_eq!(p.reason, PlanReason::Rebalanced);
                rebalances.push(at(t, i));
            }
        }
        assert!(!rebalances.is_empty(), "a persistent misplacement is rebalanced");
        for w in rebalances.windows(2) {
            assert!(w[1] - w[0] >= cfg.rebalance_every, "rebalances {:?} apart", w[1] - w[0]);
        }
    }

    /// Connections stay 4/4 while slots go to A; the readings after a
    /// rebalance say whether it helped.
    fn misplaced(s: &mut WanScheduler, t: Instant, from: u64, to: u64, total_after: u64, left: Option<Duration>) -> Vec<Plan> {
        (from..to)
            .map(|i| {
                let a = total_after * 9 / 10;
                s.decide(&[A, B], &readings(&[(A, r(a, 4)), (B, r(total_after - a, 4))]), left, at(t, i))
            })
            .collect()
    }

    #[test]
    fn no_reconnect_is_tried_when_too_little_is_left_to_pay_for_it() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        let plans = misplaced(&mut s, t, 1, 30, 4000, Some(Duration::from_secs(10)));
        assert!(plans.iter().all(|p| !p.reconnect), "a reconnect with 10 s left");
        let plans = misplaced(&mut s, t, 30, 40, 4000, None);
        assert!(plans.iter().all(|p| !p.reconnect), "a reconnect with no estimate");
        // A lost adapter is dropped whatever is left.
        let p = s.decide(&[A], &readings(&[(A, r(4000, 4))]), Some(Duration::from_secs(1)), at(t, 41));
        assert!(p.reconnect);
    }

    #[test]
    fn a_rebalance_that_gained_nothing_stops_rebalancing_for_a_while() {
        let cfg = SchedulerConfig::default();
        let mut s = WanScheduler::new(cfg);
        let t = Instant::now();
        s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        // The total stays 4000 after every rebalance: useless.
        let plans = misplaced(&mut s, t, 1, 120, 4000, LONG);
        let at_ = |i: usize| at(t, i as u64 + 1);
        let times: Vec<Instant> = plans.iter().enumerate().filter(|(_, p)| p.reconnect).map(|(i, _)| at_(i)).collect();
        assert!(!times.is_empty());
        for w in times.windows(2) {
            assert!(w[1] - w[0] >= cfg.backoff, "useless rebalances {:?} apart", w[1] - w[0]);
        }
    }

    #[test]
    fn a_rebalance_that_raised_the_rate_may_be_repeated_sooner() {
        let cfg = SchedulerConfig::default();
        let mut s = WanScheduler::new(cfg);
        let t = Instant::now();
        s.decide(&[A, B], &BTreeMap::new(), LONG, t);
        let mut total = 4000u64;
        let mut times = Vec::new();
        for i in 1..120u64 {
            let a = total * 9 / 10;
            let p = s.decide(&[A, B], &readings(&[(A, r(a, 4)), (B, r(total - a, 4))]), LONG, at(t, i));
            if p.reconnect {
                times.push(at(t, i));
                total = total * 13 / 10; // each one helps
            }
        }
        assert!(times.len() >= 2, "{times:?}");
        assert!(times[1] - times[0] < cfg.backoff);
    }

    #[test]
    fn no_eligible_adapter_means_no_slots() {
        let mut s = WanScheduler::new(SchedulerConfig::default());
        let t = Instant::now();
        s.decide(&[A], &BTreeMap::new(), LONG, t);
        let p = s.decide(&[], &BTreeMap::new(), LONG, at(t, 1));
        assert!(p.slots.is_empty());
        assert!(p.reconnect);
        assert!(p.outgoing().is_empty());
    }
}
