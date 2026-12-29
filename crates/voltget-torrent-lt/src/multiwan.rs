// SPDX-License-Identifier: AGPL-3.0-only
//! Driving a session from the scheduler: read what each adapter delivers,
//! decide, apply.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use crate::scheduler::{AdapterReading, Plan, PlanReason, SchedulerConfig, WanScheduler};
use crate::{LtError, LtId, LtSession};

/// What every torrent's connections delivered, per local address. From the
/// session's cache: never waits on libtorrent.
pub fn readings(lt: &LtSession, torrents: &[LtId]) -> BTreeMap<IpAddr, AdapterReading> {
    let mut out: BTreeMap<IpAddr, AdapterReading> = BTreeMap::new();
    for id in torrents {
        for a in lt.adapters(*id) {
            let Some(local) = a.local else { continue };
            if a.connections == 0 {
                continue;
            }
            let e = out.entry(local).or_insert(AdapterReading { download_bps: 0, connections: 0 });
            e.download_bps += a.download_bps;
            e.connections += a.connections;
        }
    }
    out
}

/// How long every torrent together has to go at the current rate; `None`
/// with nothing moving.
pub fn time_left(lt: &LtSession, torrents: &[LtId]) -> Option<Duration> {
    let (mut left, mut rate) = (0u64, 0u64);
    for id in torrents {
        if let Some(s) = lt.status(*id) {
            if !s.paused {
                left += s.total_wanted.saturating_sub(s.total_wanted_done);
                rate += s.download_bps;
            }
        }
    }
    (rate > 0).then(|| Duration::from_secs_f64(left as f64 / rate as f64))
}

/// Where a session with no eligible adapter is moved: this machine's own
/// loopback address. Not an empty list — to libtorrent that means every
/// adapter and Windows' own route.
pub const PARKED: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// One session's Multi-WAN control.
pub struct MultiWan {
    scheduler: WanScheduler,
    /// Torrents this driver paused because no adapter was eligible.
    held: Vec<LtId>,
    last: Option<Plan>,
    /// The session listens and dials only on [`PARKED`]: no adapter was
    /// eligible when it was last applied.
    parked: bool,
}

impl MultiWan {
    pub fn new(config: SchedulerConfig) -> Self {
        Self { scheduler: WanScheduler::new(config), held: Vec::new(), last: None, parked: false }
    }

    /// Whether the session is moved off every adapter now.
    pub fn parked(&self) -> bool {
        self.parked
    }

    /// The plan applied last.
    pub fn plan(&self) -> Option<&Plan> {
        self.last.as_ref()
    }

    /// Read, decide and apply. `torrents` are the torrents the caller wants
    /// running now; `eligible` is every adapter address the user's policy
    /// allows now. With none, every running torrent is paused (nothing may
    /// fall back to Windows' own route) until one returns. A torrent this
    /// driver paused is resumed only if the caller still wants it running:
    /// one the user paused (or removed) meanwhile stays as the user left it.
    ///
    /// Before anything is paused the session is moved to [`PARKED`]: its
    /// listeners close on every adapter, and what pausing sends — the
    /// trackers' "stopped" announces — cannot leave over an adapter the
    /// policy no longer allows (TOR-D3). The adapters come back with the
    /// next plan that has any.
    pub fn tick(&mut self, lt: &LtSession, torrents: &[LtId], eligible: &[IpAddr], now: Instant) -> Result<Plan, LtError> {
        let plan = self.scheduler.decide(eligible, &readings(lt, torrents), time_left(lt, torrents), now);
        if plan.slots.is_empty() {
            if !self.parked {
                // Nothing is paused while the session may still be on an
                // adapter: a failure here is the caller's to see, and the
                // next tick tries again.
                lt.set_interfaces(&[SocketAddr::new(PARKED, 0)], &[PARKED], true)?;
                self.parked = true;
            }
            for id in torrents {
                if lt.status(*id).is_some_and(|s| !s.paused) && lt.pause(*id).is_ok() && !self.held.contains(id) {
                    self.held.push(*id);
                }
            }
            self.last = Some(plan.clone());
            return Ok(plan);
        }
        if plan.reason != PlanReason::Unchanged || !self.held.is_empty() || self.parked {
            let listen: Vec<SocketAddr> = eligible.iter().map(|a| SocketAddr::new(*a, 0)).collect();
            lt.set_interfaces(&listen, &plan.outgoing(), plan.reconnect)?;
            self.parked = false;
        }
        for id in self.held.drain(..) {
            if torrents.contains(&id) {
                // A torrent removed meanwhile answers NoSuchTorrent: nothing to do.
                let _ = lt.resume(id);
            }
        }
        self.last = Some(plan.clone());
        Ok(plan)
    }

    /// Forget that this driver paused `id` (the caller paused or removed it).
    pub fn release(&mut self, id: LtId) {
        self.held.retain(|h| *h != id);
    }
}
