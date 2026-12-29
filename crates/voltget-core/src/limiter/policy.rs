// SPDX-License-Identifier: AGPL-3.0-only
//! The shared traffic policy: product-level budgets per direction, shared
//! between jobs by priority.
//!
//! # Model
//!
//! * **Direction.** Download and upload are separate budgets. A byte charged
//!   to one never touches the other.
//! * **Job, not connection.** Every charge names the job it belongs to (a
//!   [`Flow`]). A budget shares its rate between *jobs*; a job's sixteen
//!   connections, or its two network links, queue as one job and get one
//!   job's share. How many workers a transfer engine runs is its own
//!   business.
//! * **Priority is a weight.** High, Normal and Low weigh 4, 2 and 1. Under
//!   contention, jobs that are all asking for bytes get rate in proportion to
//!   their weights.
//! * **Shares are not reservations.** Only jobs with bytes waiting compete.
//!   A High job that asks for less than its share (its own limit caps it, or
//!   its server is slow) leaves the rest to the others, at once. One job
//!   alone gets the whole budget whatever its priority.
//! * **Nothing starves.** Low always has a positive share, and its waiting
//!   requests are served in turn.
//!
//! # Algorithm
//!
//! Start-time fair queuing (Goyal, Vin and Cheng, 1996) over a token bucket.
//! A request of `L` bytes from a job of weight `w` gets a start tag
//! `S = max(V, F_prev)` and a finish tag `F = S + L / w`, where `F_prev` is
//! that job's previous finish tag and `V` the start tag of the last request
//! served. When the bucket holds enough tokens, the waiting request with the
//! smallest start tag is served. Each job's requests keep their order.
//!
//! It fits because it is work-conserving (a job with nothing waiting holds
//! nothing back), needs no knowledge of how fast anything could go, and
//! costs one scan of the jobs with waiting requests per grant — tens of
//! jobs, not thousands of packets. A priority change re-tags that job's
//! waiting requests, so it applies from the next grant.
//!
//! # What stays outside
//!
//! A per-download limit is a hard cap charged before this (see
//! [`super::RateLimits`]); a queue's limit is a budget of this same kind. A
//! protocol's own throttling — a torrent engine's per-peer choking, say — is
//! its business; VoltGet's product-level budgets are charged here, by job,
//! direction and byte count.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{clamp, MAX_WAIT};

const MIN_WAIT: Duration = Duration::from_millis(1);

/// Which way bytes move, from VoltGet's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Download,
    Upload,
}

/// A job's standing when budgets are contended, and in its queue's start
/// order. Not a connection count: see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

impl Priority {
    /// Relative share under contention.
    pub fn weight(self) -> u32 {
        match self {
            Priority::High => 4,
            Priority::Normal => 2,
            Priority::Low => 1,
        }
    }
}

/// A job as the budgets see it: an identity and a weight that can change
/// while the job runs. Clones share the weight.
#[derive(Debug, Clone)]
pub struct Flow {
    id: u64,
    weight: Arc<AtomicU32>,
}

impl Flow {
    pub fn new(id: u64, priority: Priority) -> Self {
        Self {
            id,
            weight: Arc::new(AtomicU32::new(priority.weight())),
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Takes effect at the next grant in every budget this job charges.
    pub fn set_priority(&self, priority: Priority) {
        self.weight.store(priority.weight(), Ordering::Relaxed);
    }

    fn weight(&self) -> u32 {
        self.weight.load(Ordering::Relaxed).max(1)
    }
}

/// `rate` split by weight: `mine` of `mine + others`, at least 1 byte/s.
pub(crate) fn share(rate: u64, mine: u64, others: u64) -> u64 {
    let mine = mine.max(1);
    (u128::from(rate) * u128::from(mine) / u128::from(mine + others)).max(1) as u64
}

/// One budget shared fairly between jobs. `rate == 0` means unlimited.
#[derive(Debug)]
pub struct SharedBudget {
    rate: AtomicU64,
    state: Mutex<State>,
    wake: Notify,
    charged: AtomicU64,
}

#[derive(Debug)]
struct State {
    tokens: f64,
    last: Instant,
    /// Start tag of the request served last.
    vtime: f64,
    next_request: u64,
    flows: HashMap<u64, FlowState>,
}

#[derive(Debug)]
struct FlowState {
    weight: Arc<AtomicU32>,
    /// The weight the waiting requests were tagged with.
    tagged_weight: u32,
    /// Finish tag of the job's latest request.
    finish: f64,
    waiting: VecDeque<Request>,
}

#[derive(Debug)]
struct Request {
    id: u64,
    bytes: f64,
    start: f64,
    finish: f64,
    granted: Arc<AtomicBool>,
}

impl SharedBudget {
    pub fn new(bps: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            rate: AtomicU64::new(clamp(bps)),
            state: Mutex::new(State {
                tokens: 0.0,
                last: Instant::now(),
                vtime: 0.0,
                next_request: 0,
                flows: HashMap::new(),
            }),
            wake: Notify::new(),
            charged: AtomicU64::new(0),
        })
    }

    /// Applies to requests already waiting, within one wait slice.
    pub fn set_rate(&self, bps: Option<u64>) {
        self.rate.store(clamp(bps), Ordering::Relaxed);
        self.wake.notify_waiters();
    }

    pub fn rate(&self) -> Option<u64> {
        match self.rate.load(Ordering::Relaxed) {
            0 => None,
            r => Some(r),
        }
    }

    /// `flow`'s weighted share of the rate among the jobs contending for this
    /// budget now (with requests waiting), itself counted whether it is yet or
    /// not (IDM-REA feature 4): what one job can expect, for sizing what it
    /// asks for. Not a grant: what an idle job leaves, the others use. A job
    /// stopped or cancelled withdraws its requests and stops counting at once.
    /// `None` unlimited.
    pub fn share_of(&self, flow: &Flow) -> Option<u64> {
        let rate = self.rate()?;
        let others: u64 = {
            let st = self.state.lock().unwrap();
            st.flows
                .iter()
                .filter(|(id, f)| **id != flow.id && !f.waiting.is_empty())
                .map(|(_, f)| u64::from(f.weight.load(Ordering::Relaxed).max(1)))
                .sum()
        };
        Some(share(rate, u64::from(flow.weight()), others))
    }

    /// Bytes charged to this budget so far, limited or not.
    pub fn charged(&self) -> u64 {
        self.charged.load(Ordering::Relaxed)
    }

    /// About a hundredth of a second's worth, between 4 KiB and 1 MiB.
    ///
    /// Finer than a per-download cap's tenth, because a shared budget is
    /// split: a Low job among High and Normal ones gets a seventh of it, and
    /// with tenth-of-a-second grants it would receive one every 0.7 s. Every
    /// 400 ms progress sample in between would read zero, and its speed and
    /// time left would flicker even though its share is exact. At most
    /// about 100 grants a second per budget below 100 MiB/s.
    pub fn slice(&self) -> u64 {
        match self.rate() {
            None => u64::MAX,
            Some(r) => (r / 100).clamp(4 * 1024, 1024 * 1024),
        }
    }

    /// Wait until `n` bytes of `flow` may pass.
    pub async fn acquire(&self, flow: &Flow, n: u64) {
        self.charged.fetch_add(n, Ordering::Relaxed);
        let mut left = n;
        while left > 0 {
            if self.rate().is_none() {
                return;
            }
            let take = left.min(self.slice());
            self.acquire_one(flow, take).await;
            left -= take;
        }
    }

    async fn acquire_one(&self, flow: &Flow, bytes: u64) {
        let granted = Arc::new(AtomicBool::new(false));
        let id = self.enqueue(flow, bytes as f64, granted.clone());
        // Taken back out if this future is dropped before its turn — a
        // cancelled worker must not leave a request that eats tokens for
        // nobody and holds up everyone behind it.
        let pending = Pending { budget: self, flow: flow.id, request: id, granted: granted.clone() };
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (wait, any) = {
                let mut st = self.state.lock().unwrap();
                self.pump(&mut st)
            };
            if any {
                self.wake.notify_waiters();
            }
            if granted.load(Ordering::Acquire) {
                std::mem::forget(pending);
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = &mut notified => {}
            }
        }
    }

    fn enqueue(&self, flow: &Flow, bytes: f64, granted: Arc<AtomicBool>) -> u64 {
        let mut st = self.state.lock().unwrap();
        let vtime = st.vtime;
        st.next_request += 1;
        let id = st.next_request;
        let fs = st.flows.entry(flow.id).or_insert_with(|| FlowState {
            weight: flow.weight.clone(),
            tagged_weight: flow.weight(),
            finish: vtime,
            waiting: VecDeque::new(),
        });
        retag(fs);
        let start = vtime.max(fs.finish);
        let finish = start + bytes / f64::from(fs.tagged_weight);
        fs.finish = finish;
        fs.waiting.push_back(Request { id, bytes, start, finish, granted });
        id
    }

    /// Serve what the tokens allow. Returns how long until the next request
    /// could be served, and whether anything was.
    fn pump(&self, st: &mut State) -> (Duration, bool) {
        let rate = self.rate.load(Ordering::Relaxed);
        let mut any = false;
        if rate == 0 {
            // Unlimited: everyone waiting goes.
            for fs in st.flows.values_mut() {
                for r in fs.waiting.drain(..) {
                    r.granted.store(true, Ordering::Release);
                    any = true;
                }
            }
            st.flows.clear();
            return (MAX_WAIT, any);
        }
        let rate = rate as f64;
        let now = Instant::now();
        let cap = (rate / 4.0).max(self.slice() as f64);
        let elapsed = now.saturating_duration_since(st.last).as_secs_f64();
        st.tokens = (st.tokens + elapsed * rate).min(cap);
        st.last = now;
        // A priority changed since these were queued: re-tag them first.
        for fs in st.flows.values_mut() {
            retag(fs);
        }
        loop {
            let next = st
                .flows
                .iter()
                .filter_map(|(id, fs)| fs.waiting.front().map(|r| (r.start, r.finish, *id)))
                .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
            let Some((_, _, flow)) = next else {
                break;
            };
            let fs = st.flows.get_mut(&flow).expect("chosen from the map");
            let bytes = fs.waiting.front().expect("has a head").bytes;
            if st.tokens < bytes {
                // At least a millisecond: a shortfall of a fraction of a byte
                // rounds to a zero sleep, and a zero sleep never lets time
                // pass to refill the bucket.
                let wait = Duration::from_secs_f64((bytes - st.tokens) / rate).max(MIN_WAIT);
                return (wait.min(MAX_WAIT), any);
            }
            st.tokens -= bytes;
            let r = fs.waiting.pop_front().expect("has a head");
            st.vtime = st.vtime.max(r.start);
            r.granted.store(true, Ordering::Release);
            any = true;
        }
        // Forget jobs with nothing waiting whose tags are in the past.
        let vtime = st.vtime;
        st.flows.retain(|_, fs| !fs.waiting.is_empty() || fs.finish > vtime);
        (MAX_WAIT, any)
    }

    fn withdraw(&self, flow: u64, request: u64) {
        let mut st = self.state.lock().unwrap();
        if let Some(fs) = st.flows.get_mut(&flow) {
            fs.waiting.retain(|r| r.id != request);
        }
        drop(st);
        // Whoever was queued behind it may be able to go now.
        self.wake.notify_waiters();
    }

    /// Jobs with requests waiting, for tests and diagnostics.
    pub fn waiting_jobs(&self) -> usize {
        self.state.lock().unwrap().flows.values().filter(|f| !f.waiting.is_empty()).count()
    }
}

/// Re-tag a job's waiting requests after its weight changed, keeping their
/// order and the first one's start.
fn retag(fs: &mut FlowState) {
    let w = fs.weight.load(Ordering::Relaxed).max(1);
    if w == fs.tagged_weight {
        return;
    }
    fs.tagged_weight = w;
    let mut prev: Option<f64> = None;
    for r in fs.waiting.iter_mut() {
        if let Some(f) = prev {
            r.start = f;
        }
        r.finish = r.start + r.bytes / f64::from(w);
        prev = Some(r.finish);
    }
    if let Some(f) = prev {
        fs.finish = f;
    }
}

struct Pending<'a> {
    budget: &'a SharedBudget,
    flow: u64,
    request: u64,
    granted: Arc<AtomicBool>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.granted.load(Ordering::Acquire) {
            self.budget.withdraw(self.flow, self.request);
        }
    }
}

/// The product-level budgets: one per direction.
#[derive(Debug, Clone)]
pub struct TrafficPolicy {
    download: Arc<SharedBudget>,
    upload: Arc<SharedBudget>,
}

impl TrafficPolicy {
    pub fn new(download_bps: Option<u64>, upload_bps: Option<u64>) -> Self {
        Self {
            download: SharedBudget::new(download_bps),
            upload: SharedBudget::new(upload_bps),
        }
    }

    pub fn budget(&self, direction: Direction) -> &Arc<SharedBudget> {
        match direction {
            Direction::Download => &self.download,
            Direction::Upload => &self.upload,
        }
    }

    pub fn set_limit(&self, direction: Direction, bps: Option<u64>) {
        self.budget(direction).set_rate(bps);
    }

    pub fn limit(&self, direction: Direction) -> Option<u64> {
        self.budget(direction).rate()
    }
}

#[cfg(test)]
mod tests;
