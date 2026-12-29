// SPDX-License-Identifier: AGPL-3.0-only
//! The policy's promises, on virtual time: every number here is arithmetic
//! on a paused clock, not a timing race.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::limiter::{JobTraffic, Level, RateLimiter, RateLimits, MIN_LIMIT_BPS};

const K: u64 = 1024;
const KF: f64 = 1024.0;

/// `workers` tasks charging `limits` as fast as it lets them.
fn run(limits: RateLimits, workers: usize) -> (Arc<AtomicU64>, Vec<tokio::task::JoinHandle<()>>) {
    let got = Arc::new(AtomicU64::new(0));
    let tasks = (0..workers)
        .map(|_| {
            let (limits, got) = (limits.clone(), got.clone());
            tokio::spawn(async move {
                loop {
                    let n = limits.slice().min(64 * K);
                    limits.acquire(n).await;
                    got.fetch_add(n, Ordering::Relaxed);
                }
            })
        })
        .collect();
    (got, tasks)
}

fn shared(budget: &Arc<SharedBudget>, flow: &Flow) -> RateLimits {
    RateLimits::from_levels(vec![Level::Shared(budget.clone(), flow.clone())])
}

fn stop(tasks: Vec<tokio::task::JoinHandle<()>>) {
    for t in tasks {
        t.abort();
    }
}

/// Bytes per second each counter gained over `secs`.
async fn over(counters: &[&Arc<AtomicU64>], secs: u64) -> Vec<f64> {
    let before: Vec<u64> = counters.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    counters
        .iter()
        .zip(before)
        .map(|(c, b)| (c.load(Ordering::Relaxed) - b) as f64 / secs as f64)
        .collect()
}

fn near(got: f64, want: f64, tolerance: f64) -> bool {
    (got - want).abs() <= want * tolerance
}

#[test]
fn a_share_is_split_by_weight_and_never_zero() {
    assert_eq!(share(4096 * K, 2, 0), 4096 * K, "alone: the whole budget");
    assert_eq!(share(4096 * K, 2, 6), 1024 * K);
    assert_eq!(share(4096 * K, 4, 4), 2048 * K);
    assert_eq!(share(1, 1, 1_000_000), 1);
    assert_eq!(share(u64::MAX, 4, 4), u64::MAX / 2, "no overflow");
}

/// IDM-REA feature 4: what a job of a shared budget can expect is its share
/// among the jobs charging it now, which a download sizes its connections
/// by; alone, it is the whole budget again.
#[tokio::test(start_paused = true)]
async fn a_jobs_share_is_its_weight_among_the_jobs_charging_now() {
    let budget = SharedBudget::new(Some(800 * K));
    let (h, n, l) = (Flow::new(1, Priority::High), Flow::new(2, Priority::Normal), Flow::new(3, Priority::Low));
    assert_eq!(budget.share_of(&n), Some(800 * K), "nobody charging: the whole budget");
    let (_gh, th) = run(shared(&budget, &h), 4);
    let (_gl, tl) = run(shared(&budget, &l), 4);
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Normal (2) beside High (4) and Low (1), not yet charging itself.
    assert_eq!(budget.share_of(&n), Some(800 * K * 2 / 7));
    assert_eq!(shared(&budget, &n).tightest_share(), Some(800 * K * 2 / 7));
    assert_eq!(shared(&budget, &n).tightest(), Some(800 * K), "the most any level allows is unchanged");
    stop(th);
    stop(tl);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(budget.share_of(&n), Some(800 * K), "alone again");
    // A cap below its share is what the job can expect.
    let capped = RateLimits::from_levels(vec![Level::Cap(RateLimiter::new(Some(100 * K))), Level::Shared(budget.clone(), n.clone())]);
    assert_eq!(capped.tightest_share(), Some(100 * K));
}

// A, B
#[tokio::test(start_paused = true)]
async fn under_contention_high_gets_more_than_normal_more_than_low_and_low_still_moves() {
    let budget = SharedBudget::new(Some(700 * K));
    let (h, n, l) = (Flow::new(1, Priority::High), Flow::new(2, Priority::Normal), Flow::new(3, Priority::Low));
    let (gh, th) = run(shared(&budget, &h), 4);
    let (gn, tn) = run(shared(&budget, &n), 4);
    let (gl, tl) = run(shared(&budget, &l), 4);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let r = over(&[&gh, &gn, &gl], 20).await;
    // Weights 4:2:1 of 700 KiB/s.
    assert!(near(r[0], 400.0 * KF, 0.05), "{r:?}");
    assert!(near(r[1], 200.0 * KF, 0.05), "{r:?}");
    assert!(near(r[2], 100.0 * KF, 0.05), "Low must keep a real share: {r:?}");
    assert!(near(r.iter().sum(), 700.0 * KF, 0.03), "the budget is used, not held back: {r:?}");
    stop(th);
    stop(tn);
    stop(tl);
}

// C, L
#[tokio::test(start_paused = true)]
async fn a_high_job_capped_below_its_share_leaves_the_rest_to_others() {
    let budget = SharedBudget::new(Some(700 * K));
    let (h, n, l) = (Flow::new(1, Priority::High), Flow::new(2, Priority::Normal), Flow::new(3, Priority::Low));
    // High's own hard limit: 100 KiB/s, well under its 400 KiB/s share.
    let cap = RateLimiter::new(Some(100 * K));
    let high = RateLimits::from_levels(vec![Level::Cap(cap), Level::Shared(budget.clone(), h.clone())]);
    let (gh, th) = run(high, 4);
    let (gn, tn) = run(shared(&budget, &n), 4);
    let (gl, tl) = run(shared(&budget, &l), 4);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let r = over(&[&gh, &gn, &gl], 20).await;
    assert!(near(r[0], 100.0 * KF, 0.05), "the hard cap holds whatever the priority: {r:?}");
    // The 300 KiB/s High cannot use goes to Normal and Low, 2:1.
    assert!(near(r[1], 400.0 * KF, 0.06), "{r:?}");
    assert!(near(r[2], 200.0 * KF, 0.06), "{r:?}");
    stop(th);
    stop(tn);
    stop(tl);
}

// D, J
#[tokio::test(start_paused = true)]
async fn when_a_job_ends_or_is_cancelled_the_others_take_its_share_at_once() {
    let budget = SharedBudget::new(Some(700 * K));
    let (h, n, l) = (Flow::new(1, Priority::High), Flow::new(2, Priority::Normal), Flow::new(3, Priority::Low));
    let (_gh, th) = run(shared(&budget, &h), 4);
    let (gn, tn) = run(shared(&budget, &n), 4);
    let (gl, tl) = run(shared(&budget, &l), 4);
    tokio::time::sleep(Duration::from_secs(3)).await;
    // High finishes or is cancelled mid-wait: its waiting requests are
    // withdrawn, not left to eat tokens.
    stop(th);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(budget.waiting_jobs(), 2, "nothing of the cancelled job is left waiting");
    let r = over(&[&gn, &gl], 10).await;
    assert!(near(r[0], 466.7 * KF, 0.05), "{r:?}");
    assert!(near(r[1], 233.3 * KF, 0.05), "{r:?}");
    stop(tn);
    stop(tl);
}

// E
#[tokio::test(start_paused = true)]
async fn a_priority_change_applies_to_a_running_job_without_restarting_it() {
    let budget = SharedBudget::new(Some(600 * K));
    let (a, b) = (Flow::new(1, Priority::Normal), Flow::new(2, Priority::Normal));
    let (ga, ta) = run(shared(&budget, &a), 4);
    let (gb, tb) = run(shared(&budget, &b), 4);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let r = over(&[&ga, &gb], 10).await;
    assert!(near(r[0], r[1], 0.05), "equal first: {r:?}");
    a.set_priority(Priority::High);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = over(&[&ga, &gb], 10).await;
    assert!(near(r[0] / r[1], 2.0, 0.08), "High:Normal is 4:2 now: {r:?}");
    a.set_priority(Priority::Low);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = over(&[&ga, &gb], 10).await;
    assert!(near(r[1] / r[0], 2.0, 0.08), "and back down: {r:?}");
    stop(ta);
    stop(tb);
}

// F
#[tokio::test(start_paused = true)]
async fn one_job_alone_gets_the_whole_budget_whatever_its_priority() {
    for p in [Priority::Low, Priority::Normal, Priority::High] {
        let budget = SharedBudget::new(Some(500 * K));
        let (g, t) = run(shared(&budget, &Flow::new(1, p)), 3);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let r = over(&[&g], 10).await;
        assert!(near(r[0], 500.0 * KF, 0.03), "{p:?}: {r:?}");
        stop(t);
    }
}

// G, H
#[tokio::test(start_paused = true)]
async fn fairness_is_per_job_not_per_connection() {
    let budget = SharedBudget::new(Some(600 * K));
    let (many, one) = (Flow::new(1, Priority::Normal), Flow::new(2, Priority::Normal));
    // Sixteen workers — eight on Ethernet and eight on Wi-Fi, say — against
    // one: same priority, same share.
    let (gm, tm) = run(shared(&budget, &many), 16);
    let (go, to) = run(shared(&budget, &one), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let r = over(&[&gm, &go], 20).await;
    assert!(near(r[0], 300.0 * KF, 0.05), "{r:?}");
    assert!(near(r[1], 300.0 * KF, 0.05), "{r:?}");
    stop(tm);
    stop(to);
}

// I
#[tokio::test(start_paused = true)]
async fn a_paused_job_holds_nothing_and_resumes_into_its_share() {
    let budget = SharedBudget::new(Some(600 * K));
    let (a, b) = (Flow::new(1, Priority::High), Flow::new(2, Priority::Low));
    let (gb, tb) = run(shared(&budget, &b), 4);
    let (_ga, ta) = run(shared(&budget, &a), 4);
    tokio::time::sleep(Duration::from_secs(3)).await;
    stop(ta); // paused
    tokio::time::sleep(Duration::from_millis(200)).await;
    let r = over(&[&gb], 5).await;
    assert!(near(r[0], 600.0 * KF, 0.05), "Low alone takes it all: {r:?}");
    // Resumed: no credit for the time it was away, straight into its share.
    let (ga, ta) = run(shared(&budget, &a), 4);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = over(&[&ga, &gb], 10).await;
    assert!(near(r[0], 480.0 * KF, 0.06), "{r:?}");
    assert!(near(r[1], 120.0 * KF, 0.1), "{r:?}");
    stop(ta);
    stop(tb);
}

// K
#[tokio::test(start_paused = true)]
async fn a_queue_limit_and_the_global_limit_both_hold() {
    let global = SharedBudget::new(Some(1000 * K));
    let queue = SharedBudget::new(Some(200 * K));
    let (a, b, c) = (Flow::new(1, Priority::High), Flow::new(2, Priority::Low), Flow::new(3, Priority::Normal));
    let in_queue = |f: &Flow| RateLimits::from_levels(vec![Level::Shared(queue.clone(), f.clone()), Level::Shared(global.clone(), f.clone())]);
    let (ga, ta) = run(in_queue(&a), 4);
    let (gb, tb) = run(in_queue(&b), 4);
    let (gc, tc) = run(shared(&global, &c), 4);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let r = over(&[&ga, &gb, &gc], 20).await;
    assert!(near(r[0] + r[1], 200.0 * KF, 0.04), "the queue's 200 KiB/s holds: {r:?}");
    assert!(near(r[0] / r[1], 4.0, 0.1), "priority works inside the queue too: {r:?}");
    assert!(near(r[2], 800.0 * KF, 0.05), "the rest of the global budget: {r:?}");
    assert!(r.iter().sum::<f64>() <= 1000.0 * KF * 1.03, "{r:?}");
    stop(ta);
    stop(tb);
    stop(tc);
}

#[tokio::test(start_paused = true)]
async fn download_and_upload_are_separate_budgets() {
    let policy = TrafficPolicy::new(Some(400 * K), Some(100 * K));
    let job = Flow::new(1, Priority::Normal);
    let traffic = JobTraffic {
        download: shared(policy.budget(Direction::Download), &job),
        upload: shared(policy.budget(Direction::Upload), &job),
    };
    // 2 MiB each way at once: download at 400 KiB/s takes about 5 s, upload
    // at 100 KiB/s about 20 s. Neither slows the other.
    let t0 = tokio::time::Instant::now();
    let each_way = |dir: Direction| {
        let t = traffic.clone();
        tokio::spawn(async move {
            for _ in 0..32 {
                t.charge(dir, 64 * K).await;
            }
            t0.elapsed().as_secs_f64()
        })
    };
    let (down, up) = (each_way(Direction::Download), each_way(Direction::Upload));
    let (d, u) = (down.await.unwrap(), up.await.unwrap());
    assert!((4.8..=5.3).contains(&d), "download took {d} s");
    assert!((19.5..=20.5).contains(&u), "upload took {u} s");
    assert_eq!(policy.budget(Direction::Download).charged(), 2048 * K);
    assert_eq!(policy.budget(Direction::Upload).charged(), 2048 * K, "each direction counts only its own bytes");
    policy.set_limit(Direction::Upload, None);
    assert_eq!(policy.limit(Direction::Upload), None);
    assert_eq!(policy.limit(Direction::Download), Some(400 * K), "limits move independently");
}

// Progress under throttling: a job's speed is sampled every 400 ms, so a
// Low job must receive bytes in every sample, not a burst every few.
#[tokio::test(start_paused = true)]
async fn a_low_job_moves_in_every_progress_sample_not_in_bursts() {
    let budget = SharedBudget::new(Some(1536 * K));
    let got: Vec<Arc<AtomicU64>> = (0..3).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let mut tasks = Vec::new();
    for (i, p) in [Priority::High, Priority::Normal, Priority::Low].into_iter().enumerate() {
        let limits = shared(&budget, &Flow::new(i as u64, p));
        for _ in 0..4 {
            let (limits, got) = (limits.clone(), got[i].clone());
            tasks.push(tokio::spawn(async move {
                loop {
                    // As the HTTP engine does with a large read: a slice at a time.
                    let n = limits.slice();
                    limits.acquire(n).await;
                    got.fetch_add(n, Ordering::Relaxed);
                }
            }));
        }
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let low = &got[2];
    let fair = 1536.0 * KF / 7.0 * 0.4;
    let mut windows = Vec::new();
    for _ in 0..25 {
        let before = low.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(400)).await;
        windows.push((low.load(Ordering::Relaxed) - before) as f64);
    }
    let least = windows.iter().cloned().fold(f64::MAX, f64::min);
    assert!(least >= fair * 0.5, "Low's slowest 400 ms sample got {least} of a fair {fair}: {windows:?}");
    stop(tasks);
}

#[tokio::test(start_paused = true)]
async fn unlimited_costs_no_wait_and_a_removed_limit_releases_waiters() {
    let budget = SharedBudget::new(None);
    let t0 = tokio::time::Instant::now();
    budget.acquire(&Flow::new(1, Priority::Low), 100 * 1024 * K).await;
    assert_eq!(t0.elapsed(), Duration::ZERO);

    let budget = SharedBudget::new(Some(MIN_LIMIT_BPS));
    let waiter = {
        let b = budget.clone();
        tokio::spawn(async move { b.acquire(&Flow::new(1, Priority::Normal), 10 * 1024 * K).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    budget.set_rate(None);
    tokio::time::timeout(Duration::from_millis(300), waiter)
        .await
        .expect("removing the limit releases a waiting job")
        .unwrap();
}

/// Cost of the policy, not a pass/fail test: `cargo test --release -p
/// voltget-core --lib policy_cost -- --ignored --nocapture`.
/// Charges small enough that the scheduler, not the rate, is the limit.
/// Workers yield between charges as real ones do on I/O; without that an
/// always-granted loop never yields and starves the runtime's timer.
const CHARGE: u64 = 1024;

#[test]
#[ignore = "benchmark, not pass/fail: run with --release -- --ignored --nocapture"]
fn policy_cost() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    rt.block_on(async {
        // Unlimited: the path every download takes when no limit is set.
        let budget = SharedBudget::new(None);
        let f = Flow::new(1, Priority::Normal);
        let t = std::time::Instant::now();
        for _ in 0..1_000_000 {
            budget.acquire(&f, 64 * K).await;
        }
        println!("unlimited: {:.1} ns per charge", t.elapsed().as_nanos() as f64 / 1e6);

        // Limited so high that the scheduler, not the rate, is the bottleneck:
        // 10 jobs x 16 workers, and 100 jobs x 2.
        for (jobs, workers) in [(1usize, 16usize), (10, 16), (100, 2)] {
            let budget = SharedBudget::new(Some(crate::limiter::MAX_LIMIT_BPS));
            let got = Arc::new(AtomicU64::new(0));
            let mut tasks = Vec::new();
            for j in 0..jobs {
                let flow = Flow::new(j as u64, [Priority::High, Priority::Normal, Priority::Low][j % 3]);
                for _ in 0..workers {
                    let (b, f, got) = (budget.clone(), flow.clone(), got.clone());
                    tasks.push(tokio::spawn(async move {
                        loop {
                            b.acquire(&f, CHARGE).await;
                            got.fetch_add(1, Ordering::Relaxed);
                            // A real worker awaits the socket between charges.
                            tokio::task::yield_now().await;
                        }
                    }));
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (g0, t0) = (got.load(Ordering::Relaxed), std::time::Instant::now());
            tokio::time::sleep(Duration::from_secs(2)).await;
            let grants = (got.load(Ordering::Relaxed) - g0) as f64 / t0.elapsed().as_secs_f64();
            println!(
                "{jobs} jobs x {workers} workers at the {:.1} GB/s ceiling: {:.0} grants/s = {:.2} GiB/s of 1 KiB charges",
                crate::limiter::MAX_LIMIT_BPS as f64 / 1e9,
                grants,
                grants * CHARGE as f64 / (1024.0 * 1024.0 * 1024.0)
            );
            for t in tasks {
                t.abort();
            }
        }

        // The old path, for comparison: one FIFO bucket, same load.
        let bucket = RateLimiter::new(Some(crate::limiter::MAX_LIMIT_BPS));
        let got = Arc::new(AtomicU64::new(0));
        let tasks: Vec<_> = (0..160)
            .map(|_| {
                let (b, got) = (bucket.clone(), got.clone());
                tokio::spawn(async move {
                    loop {
                        b.acquire(CHARGE).await;
                        got.fetch_add(1, Ordering::Relaxed);
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (g0, t0) = (got.load(Ordering::Relaxed), std::time::Instant::now());
        tokio::time::sleep(Duration::from_secs(2)).await;
        let grants = (got.load(Ordering::Relaxed) - g0) as f64 / t0.elapsed().as_secs_f64();
        println!("old single bucket, 160 workers: {grants:.0} grants/s");
        for t in tasks {
            t.abort();
        }
    });
}
