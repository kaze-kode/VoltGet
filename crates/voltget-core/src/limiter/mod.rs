// SPDX-License-Identifier: AGPL-3.0-only
//! Bandwidth limits: token buckets that pace useful bytes.
//!
//! # What is limited
//!
//! Bytes a download accepts from the network, charged as they are received
//! and before they are written. A worker that has to wait for tokens stops
//! reading its socket, TCP flow control slows the sender, and nothing is
//! buffered or dropped — so the limit is on real throughput, not on a number
//! shown in the UI.
//!
//! # Levels
//!
//! A byte is charged to every level that applies to it, most specific
//! first: the download's own limit, its queue's, then the global one. The
//! effective rate is the smallest of them.
//!
//! * A download's own limit is a hard cap, a plain [`RateLimiter`].
//! * A queue's limit and the global limit are [`policy::SharedBudget`]s,
//!   shared between *jobs* by priority rather than between connections by
//!   arrival. See [`policy`] for the model; a job's workers and links count
//!   as one job there.
//!
//! # Working with Volt Boost
//!
//! The limiter never tells Volt Boost what to do. Volt Boost keeps a
//! connection level only when it commits more bytes per second than the
//! level below; under a limit, extra connections cannot, so the controller
//! walks down to the smallest level that reaches the ceiling by itself.
//! Charges are made in slices (see [`RateLimiter::slice`]) so a throttled
//! worker still commits steadily, and a paced connection is never mistaken
//! for a stalled one.
//!
//! # Fairness and changes
//!
//! Within one level a job's own waiters are served in arrival order and none
//! starves. A rate change applies within one wait slice (at most 100 ms),
//! including for a worker already waiting.

pub mod policy;

pub use policy::{Direction, Flow, Priority, SharedBudget, TrafficPolicy};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// The smallest limit accepted. Lower rates make a single TCP segment take
/// many seconds, which reads as a dead connection to every timeout in the
/// engine and to most servers.
pub const MIN_LIMIT_BPS: u64 = 16 * 1024;
/// The largest limit accepted: 100 Gbit/s. Anything above is "unlimited".
pub const MAX_LIMIT_BPS: u64 = 12_500_000_000;

/// Longest single sleep, so a rate change or a cancellation is seen quickly.
pub(crate) const MAX_WAIT: Duration = Duration::from_millis(100);

/// One bucket. `rate == 0` means unlimited.
#[derive(Debug)]
pub struct RateLimiter {
    rate: AtomicU64,
    state: Mutex<Bucket>,
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Why a limit was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("a speed limit must be at least {MIN_LIMIT_BPS} bytes per second")]
    TooLow,
    #[error("a speed limit must be at most {MAX_LIMIT_BPS} bytes per second")]
    TooHigh,
}

/// Check a limit from outside the engine. `None` is unlimited.
pub fn validate_limit(bps: Option<u64>) -> Result<Option<u64>, LimitError> {
    match bps {
        None => Ok(None),
        Some(v) if v < MIN_LIMIT_BPS => Err(LimitError::TooLow),
        Some(v) if v > MAX_LIMIT_BPS => Err(LimitError::TooHigh),
        Some(v) => Ok(Some(v)),
    }
}

impl RateLimiter {
    /// A bucket at `bps` (`None` = unlimited). Out-of-range values are
    /// clamped; callers facing users validate with [`validate_limit`] first.
    pub fn new(bps: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            rate: AtomicU64::new(clamp(bps)),
            state: Mutex::new(Bucket {
                tokens: 0.0,
                last: Instant::now(),
            }),
        })
    }

    pub fn set_rate(&self, bps: Option<u64>) {
        self.rate.store(clamp(bps), Ordering::Relaxed);
    }

    pub fn rate(&self) -> Option<u64> {
        match self.rate.load(Ordering::Relaxed) {
            0 => None,
            r => Some(r),
        }
    }

    /// How many bytes to charge at once: about a tenth of a second's worth,
    /// between 4 KiB and 1 MiB. Charging a large read in one go would let a
    /// low limit hold a worker for seconds without committing anything.
    pub fn slice(&self) -> u64 {
        match self.rate() {
            None => u64::MAX,
            Some(r) => (r / 10).clamp(4 * 1024, 1024 * 1024),
        }
    }

    /// Wait until `n` bytes may pass. Returns at once when unlimited.
    pub async fn acquire(&self, n: u64) {
        if self.rate.load(Ordering::Relaxed) == 0 {
            return;
        }
        // The whole charge is paid under the lock. Releasing it between
        // waits handed the tokens this waiter had just waited for to the next
        // one in line, and two of four workers got four times the others.
        let mut b = self.state.lock().await;
        let mut left = n as f64;
        loop {
            let rate = self.rate.load(Ordering::Relaxed);
            if rate == 0 {
                return;
            }
            let now = Instant::now();
            let rate_f = rate as f64;
            // Burst capacity: a quarter second. Enough to absorb scheduling
            // jitter, too little to overshoot a limit visibly.
            let cap = (rate_f / 4.0).max(self.slice() as f64);
            let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
            b.tokens = (b.tokens + elapsed * rate_f).min(cap);
            b.last = now;
            if b.tokens >= left {
                b.tokens -= left;
                return;
            }
            left -= b.tokens.max(0.0);
            b.tokens = 0.0;
            tokio::time::sleep(Duration::from_secs_f64(left / rate_f).min(MAX_WAIT)).await;
        }
    }
}

pub(crate) fn clamp(bps: Option<u64>) -> u64 {
    match bps {
        None | Some(0) => 0,
        Some(v) => v.clamp(MIN_LIMIT_BPS, MAX_LIMIT_BPS),
    }
}

/// One level a job's bytes are charged to.
#[derive(Debug, Clone)]
pub enum Level {
    /// A hard cap for this job alone.
    Cap(Arc<RateLimiter>),
    /// A budget shared with other jobs, charged as `Flow`.
    Shared(Arc<SharedBudget>, Flow),
}

impl Level {
    fn rate(&self) -> Option<u64> {
        match self {
            Level::Cap(l) => l.rate(),
            Level::Shared(b, _) => b.rate(),
        }
    }

    fn slice(&self) -> u64 {
        match self {
            Level::Cap(l) => l.slice(),
            Level::Shared(b, _) => b.slice(),
        }
    }

    /// What this job can expect of this level: a cap's rate, or its share of
    /// a shared budget among the jobs charging it now.
    fn share(&self) -> Option<u64> {
        match self {
            Level::Cap(l) => l.rate(),
            Level::Shared(b, f) => b.share_of(f),
        }
    }

    async fn acquire(&self, n: u64) {
        match self {
            Level::Cap(l) => l.acquire(n).await,
            Level::Shared(b, f) => b.acquire(f, n).await,
        }
    }
}

/// Every level that applies to one job in one direction, most specific
/// first. What a transfer engine charges its bytes to.
#[derive(Debug, Clone, Default)]
pub struct RateLimits(Vec<Level>);

impl RateLimits {
    pub fn none() -> Self {
        Self(Vec::new())
    }

    /// Hard caps only, most specific first.
    pub fn new(limiters: Vec<Arc<RateLimiter>>) -> Self {
        Self(limiters.into_iter().map(Level::Cap).collect())
    }

    pub fn from_levels(levels: Vec<Level>) -> Self {
        Self(levels)
    }

    pub fn is_limited(&self) -> bool {
        self.0.iter().any(|l| l.rate().is_some())
    }

    /// The lowest active rate, if any level is limited.
    pub fn tightest(&self) -> Option<u64> {
        self.0.iter().filter_map(|l| l.rate()).min()
    }

    /// The least this job can expect of its levels: a cap's rate, or its
    /// weighted share of a shared (queue or global) budget among the jobs
    /// charging it now. `tightest` is the most any level allows anyone; this
    /// is what one job's connections should be sized for (IDM-REA feature 4).
    pub fn tightest_share(&self) -> Option<u64> {
        self.0.iter().filter_map(|l| l.share()).min()
    }

    /// The smallest slice among the active levels.
    pub fn slice(&self) -> u64 {
        self.0.iter().map(|l| l.slice()).min().unwrap_or(u64::MAX)
    }

    /// Charge `n` bytes to every level. Each level is a separate wait, never
    /// holding one while waiting on another, so levels cannot deadlock. A job
    /// capped below its share at its own level asks the shared ones for less,
    /// and the rest of their rate goes to other jobs.
    pub async fn acquire(&self, n: u64) {
        for l in &self.0 {
            l.acquire(n).await;
        }
    }
}

/// Everything one job charges, in both directions: what a transfer engine
/// — HTTP today, a torrent engine later — needs to take part in the
/// product's budgets. It names the job, the direction and the byte count;
/// the job's priority is in the [`Flow`] its levels were built with.
#[derive(Debug, Clone, Default)]
pub struct JobTraffic {
    pub download: RateLimits,
    pub upload: RateLimits,
}

impl JobTraffic {
    pub fn limits(&self, direction: Direction) -> &RateLimits {
        match direction {
            Direction::Download => &self.download,
            Direction::Upload => &self.upload,
        }
    }

    /// Wait until `bytes` in `direction` may pass every level that applies.
    pub async fn charge(&self, direction: Direction, bytes: u64) {
        self.limits(direction).acquire(bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_outside_the_accepted_range_are_refused_not_coerced() {
        assert_eq!(validate_limit(None), Ok(None));
        assert_eq!(validate_limit(Some(0)), Err(LimitError::TooLow));
        assert_eq!(validate_limit(Some(MIN_LIMIT_BPS - 1)), Err(LimitError::TooLow));
        assert_eq!(validate_limit(Some(MIN_LIMIT_BPS)), Ok(Some(MIN_LIMIT_BPS)));
        assert_eq!(validate_limit(Some(u64::MAX)), Err(LimitError::TooHigh));
    }

    #[test]
    fn slices_stay_between_bounds_even_at_extreme_rates() {
        assert_eq!(RateLimiter::new(Some(MIN_LIMIT_BPS)).slice(), 4 * 1024);
        assert_eq!(RateLimiter::new(Some(MAX_LIMIT_BPS)).slice(), 1024 * 1024);
        assert_eq!(RateLimiter::new(None).slice(), u64::MAX);
        // Clamped, not overflowing.
        assert_eq!(RateLimiter::new(Some(u64::MAX)).rate(), Some(MAX_LIMIT_BPS));
    }

    #[tokio::test(start_paused = true)]
    async fn a_limit_paces_bytes_to_its_rate() {
        let l = RateLimiter::new(Some(100_000));
        let start = Instant::now();
        let mut sent = 0u64;
        while sent < 1_000_000 {
            l.acquire(l.slice()).await;
            sent += l.slice();
        }
        let secs = start.elapsed().as_secs_f64();
        // 1 MB at 100 kB/s is 10 s; the initial empty bucket gives no burst.
        assert!((9.5..=10.5).contains(&secs), "took {secs} s");
    }

    #[tokio::test(start_paused = true)]
    async fn waiters_share_a_limit_fairly() {
        let l = RateLimiter::new(Some(200_000));
        let counts: Vec<Arc<AtomicU64>> = (0..4).map(|_| Arc::new(AtomicU64::new(0))).collect();
        let mut tasks = Vec::new();
        for c in &counts {
            let (l, c) = (l.clone(), c.clone());
            tasks.push(tokio::spawn(async move {
                loop {
                    l.acquire(8 * 1024).await;
                    c.fetch_add(8 * 1024, Ordering::Relaxed);
                }
            }));
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
        let got: Vec<u64> = counts.iter().map(|c| c.load(Ordering::Relaxed)).collect();
        let total: u64 = got.iter().sum();
        assert!((3_800_000..=4_200_000).contains(&total), "total {total}");
        for g in &got {
            assert!(*g > total / 4 - 100_000, "a waiter starved: {got:?}");
        }
        for t in tasks {
            t.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn changing_or_removing_a_limit_applies_to_a_waiter_already_waiting() {
        let l = RateLimiter::new(Some(MIN_LIMIT_BPS));
        let waiter = {
            let l = l.clone();
            // 10 s worth at the starting rate.
            tokio::spawn(async move { l.acquire(MIN_LIMIT_BPS * 10).await })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        l.set_rate(None);
        tokio::time::timeout(Duration::from_millis(300), waiter)
            .await
            .expect("removing the limit releases the waiter")
            .unwrap();

        let l = RateLimiter::new(Some(MIN_LIMIT_BPS));
        let start = Instant::now();
        let waiter = {
            let l = l.clone();
            tokio::spawn(async move { l.acquire(1_600_000).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        l.set_rate(Some(1_600_000));
        waiter.await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(1600), "raised limit applied late: {:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn nested_levels_take_the_smallest_rate() {
        let download = RateLimiter::new(Some(500_000));
        let global = RateLimiter::new(Some(100_000));
        let limits = RateLimits::new(vec![download, global]);
        let start = Instant::now();
        let mut sent = 0;
        while sent < 500_000 {
            limits.acquire(limits.slice()).await;
            sent += limits.slice();
        }
        let secs = start.elapsed().as_secs_f64();
        assert!((4.5..=5.5).contains(&secs), "took {secs} s");
    }
}
