// SPDX-License-Identifier: AGPL-3.0-only
//! Local analytics: what was downloaded, how it went, and where time went.
//!
//! Two sources. The **roll-up** is one small row per day (UTC), updated when
//! a download finishes, fails or is cancelled, and kept for years; it
//! outlives the downloads it counts, so removing a download never rewrites
//! history. The **Vault** (the downloads still listed) answers questions
//! about individual downloads: the largest, the ones that keep retrying.
//!
//! Nothing here runs while bytes move: rows change once per outcome, and
//! questions are answered when asked. Nothing leaves the machine. See
//! `docs/ANALYTICS.md`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Days kept in the roll-up: ten years.
pub const MAX_DAYS: usize = 3650;
/// Domains kept per day; the rest are added to `other`.
pub const DOMAINS_PER_DAY: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Failed,
    Cancelled,
}

/// One finished attempt, as the roll-up counts it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OutcomeFacts {
    pub at_unix: u64,
    pub outcome: Option<Outcome>,
    pub bytes: u64,
    /// Time spent transferring, summed over its runs: each run up to its
    /// last byte, its finishing work (the final save to disk, the checks, the
    /// publish; a media file's combining and converting) left out, so the
    /// averages below are the transfer's (RC2 issue 11; a run from before
    /// that has it in).
    pub transfer_millis: u64,
    /// `http`, `ftp`, `media`, `torrent`, `debrid`.
    pub kind: String,
    pub category: String,
    pub domain: Option<String>,
    /// Bytes each adapter carried.
    pub per_adapter: Vec<(String, u64)>,
    pub retries: u32,
    pub error_code: Option<String>,
    /// Waited in a queue before it first started, in milliseconds.
    pub queue_wait_millis: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DomainRow {
    pub bytes: u64,
    pub millis: u64,
    pub completed: u32,
    pub failed: u32,
}

/// One day.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DayRow {
    pub completed: u32,
    pub failed: u32,
    pub cancelled: u32,
    /// Bytes of completed downloads.
    pub bytes: u64,
    pub transfer_millis: u64,
    pub retries: u32,
    #[serde(default)]
    pub multi_link: u32,
    #[serde(default)]
    pub queue_wait_millis: u64,
    #[serde(default)]
    pub queue_waits: u32,
    #[serde(default)]
    pub by_kind: BTreeMap<String, u64>,
    #[serde(default)]
    pub by_category: BTreeMap<String, u32>,
    #[serde(default)]
    pub by_adapter: BTreeMap<String, u64>,
    #[serde(default)]
    pub failures: BTreeMap<String, u32>,
    #[serde(default)]
    pub domains: BTreeMap<String, DomainRow>,
}

/// The roll-up, persisted as its own small file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Rollup {
    /// `YYYY-MM-DD` → the day.
    pub days: BTreeMap<String, DayRow>,
}

pub fn day_key(at_unix: u64) -> String {
    chrono::DateTime::from_timestamp(at_unix as i64, 0).unwrap_or_default().format("%Y-%m-%d").to_string()
}

impl Rollup {
    pub fn record(&mut self, f: &OutcomeFacts) {
        let Some(outcome) = f.outcome else { return };
        let row = self.days.entry(day_key(f.at_unix)).or_default();
        match outcome {
            Outcome::Completed => {
                row.completed += 1;
                row.bytes += f.bytes;
                row.transfer_millis += f.transfer_millis;
                *row.by_kind.entry(f.kind.clone()).or_default() += f.bytes;
                for (adapter, b) in &f.per_adapter {
                    *row.by_adapter.entry(adapter.clone()).or_default() += b;
                }
                if f.per_adapter.iter().filter(|(_, b)| *b > 0).count() > 1 {
                    row.multi_link += 1;
                }
            }
            Outcome::Failed => {
                row.failed += 1;
                *row.failures.entry(f.error_code.clone().unwrap_or_else(|| "unspecified".into())).or_default() += 1;
            }
            Outcome::Cancelled => row.cancelled += 1,
        }
        row.retries += f.retries;
        *row.by_category.entry(f.category.clone()).or_default() += 1;
        if let Some(w) = f.queue_wait_millis {
            row.queue_wait_millis += w;
            row.queue_waits += 1;
        }
        if let Some(d) = &f.domain {
            let key = if row.domains.contains_key(d) || row.domains.len() < DOMAINS_PER_DAY { d.clone() } else { "other".to_string() };
            let dr = row.domains.entry(key).or_default();
            match outcome {
                Outcome::Completed => {
                    dr.completed += 1;
                    dr.bytes += f.bytes;
                    dr.millis += f.transfer_millis;
                }
                Outcome::Failed => dr.failed += 1,
                Outcome::Cancelled => {}
            }
        }
        while self.days.len() > MAX_DAYS {
            let first = self.days.keys().next().cloned().unwrap_or_default();
            self.days.remove(&first);
        }
    }

    /// Read from disk: rows with a malformed day are dropped.
    pub fn repaired(mut self) -> Self {
        self.days.retain(|k, _| chrono::NaiveDate::parse_from_str(k, "%Y-%m-%d").is_ok());
        while self.days.len() > MAX_DAYS {
            let first = self.days.keys().next().cloned().unwrap_or_default();
            self.days.remove(&first);
        }
        self
    }

    /// The questions, over the days `from..=to` (`YYYY-MM-DD`).
    pub fn summarize(&self, from: &str, to: &str) -> Summary {
        let mut s = Summary { from: from.to_string(), to: to.to_string(), ..Default::default() };
        let mut domains: BTreeMap<String, DomainRow> = BTreeMap::new();
        let mut failures: BTreeMap<String, u32> = BTreeMap::new();
        for (day, row) in self.days.range(from.to_string()..=to.to_string()) {
            s.per_day.push(DayPoint { day: day.clone(), completed: row.completed, failed: row.failed, bytes: row.bytes });
            s.completed += u64::from(row.completed);
            s.failed += u64::from(row.failed);
            s.cancelled += u64::from(row.cancelled);
            s.bytes += row.bytes;
            s.transfer_millis += row.transfer_millis;
            s.retries += u64::from(row.retries);
            s.multi_link_downloads += u64::from(row.multi_link);
            s.queue_wait_millis += row.queue_wait_millis;
            s.queue_waits += u64::from(row.queue_waits);
            for (k, v) in &row.by_kind {
                *s.bytes_by_kind.entry(k.clone()).or_default() += v;
            }
            for (k, v) in &row.by_category {
                *s.by_category.entry(k.clone()).or_default() += u64::from(*v);
            }
            for (k, v) in &row.by_adapter {
                *s.bytes_by_adapter.entry(k.clone()).or_default() += v;
            }
            for (k, v) in &row.failures {
                *failures.entry(k.clone()).or_default() += v;
            }
            for (k, v) in &row.domains {
                let d = domains.entry(k.clone()).or_default();
                d.bytes += v.bytes;
                d.millis += v.millis;
                d.completed += v.completed;
                d.failed += v.failed;
            }
        }
        let ended = s.completed + s.failed;
        s.success_rate = (ended > 0).then(|| s.completed as f64 / ended as f64);
        s.average_bps = (s.transfer_millis > 0).then(|| s.bytes as f64 * 1000.0 / s.transfer_millis as f64);
        s.average_completion_secs = (s.completed > 0).then(|| s.transfer_millis as f64 / 1000.0 / s.completed as f64);
        s.average_queue_wait_secs = (s.queue_waits > 0).then(|| s.queue_wait_millis as f64 / 1000.0 / s.queue_waits as f64);
        let mut top: Vec<DomainStat> = domains
            .into_iter()
            .map(|(domain, d)| DomainStat {
                domain,
                bytes: d.bytes,
                completed: d.completed,
                failed: d.failed,
                average_bps: (d.millis > 0).then(|| d.bytes as f64 * 1000.0 / d.millis as f64),
            })
            .collect();
        top.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.domain.cmp(&b.domain)));
        s.slowest_domains = {
            // Only domains with enough to judge by: three completed downloads.
            let mut slow: Vec<DomainStat> = top.iter().filter(|d| d.completed >= 3 && d.average_bps.is_some()).cloned().collect();
            slow.sort_by(|a, b| a.average_bps.partial_cmp(&b.average_bps).unwrap_or(std::cmp::Ordering::Equal));
            slow.truncate(10);
            slow
        };
        top.truncate(10);
        s.top_domains = top;
        let mut f: Vec<(String, u32)> = failures.into_iter().collect();
        f.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        f.truncate(10);
        s.top_failures = f;
        s
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DayPoint {
    pub day: String,
    pub completed: u32,
    pub failed: u32,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DomainStat {
    pub domain: String,
    pub bytes: u64,
    pub completed: u32,
    pub failed: u32,
    pub average_bps: Option<f64>,
}

/// Answers over a range of days.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub from: String,
    pub to: String,
    pub per_day: Vec<DayPoint>,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub bytes: u64,
    pub transfer_millis: u64,
    pub retries: u64,
    pub multi_link_downloads: u64,
    pub queue_wait_millis: u64,
    pub queue_waits: u64,
    /// Completed over completed plus failed.
    pub success_rate: Option<f64>,
    /// Useful bytes per second of transfer time (finishing work left out).
    pub average_bps: Option<f64>,
    pub average_completion_secs: Option<f64>,
    pub average_queue_wait_secs: Option<f64>,
    pub bytes_by_kind: BTreeMap<String, u64>,
    pub by_category: BTreeMap<String, u64>,
    pub bytes_by_adapter: BTreeMap<String, u64>,
    pub top_domains: Vec<DomainStat>,
    pub slowest_domains: Vec<DomainStat>,
    /// Error code and how often, most common first.
    pub top_failures: Vec<(String, u32)>,
    /// Filled in by the Core from the downloads still listed.
    #[serde(default)]
    pub largest: Vec<VaultItem>,
    #[serde(default)]
    pub most_retried: Vec<VaultItem>,
    #[serde(default)]
    pub longest_waiting: Vec<VaultItem>,
}

/// A download named in an answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VaultItem {
    pub id: u64,
    pub name: String,
    pub value: u64,
}

/// The `n` largest by `value`, ties by id.
pub fn top_n(mut items: Vec<VaultItem>, n: usize) -> Vec<VaultItem> {
    items.retain(|i| i.value > 0);
    items.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.id.cmp(&b.id)));
    items.truncate(n);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;
    const T0: u64 = 1_758_758_400; // 2025-09-25 00:00 UTC

    fn done(at: u64, bytes: u64, millis: u64, domain: &str) -> OutcomeFacts {
        OutcomeFacts {
            at_unix: at,
            outcome: Some(Outcome::Completed),
            bytes,
            transfer_millis: millis,
            kind: "http".into(),
            category: "Video".into(),
            domain: Some(domain.into()),
            per_adapter: vec![("Ethernet".into(), bytes)],
            ..Default::default()
        }
    }

    #[test]
    fn a_day_counts_outcomes_bytes_and_failures() {
        let mut r = Rollup::default();
        r.record(&done(T0 + 10, 1000, 1000, "a.com"));
        r.record(&OutcomeFacts { at_unix: T0 + 20, outcome: Some(Outcome::Failed), error_code: Some("http_not_found".into()), domain: Some("a.com".into()), kind: "http".into(), category: "Video".into(), retries: 3, ..Default::default() });
        r.record(&OutcomeFacts { at_unix: T0 + DAY, outcome: Some(Outcome::Cancelled), kind: "http".into(), category: "Other".into(), ..Default::default() });
        let s = r.summarize(&day_key(T0), &day_key(T0 + DAY));
        assert_eq!((s.completed, s.failed, s.cancelled, s.bytes, s.retries), (1, 1, 1, 1000, 3));
        assert_eq!(s.success_rate, Some(0.5));
        assert_eq!(s.average_bps, Some(1000.0));
        assert_eq!(s.top_failures, vec![("http_not_found".to_string(), 1)]);
        assert_eq!(s.per_day.len(), 2);
        assert_eq!(s.by_category["Video"], 2);
        // Out of range: nothing.
        assert_eq!(r.summarize("2000-01-01", "2000-01-02").completed, 0);
    }

    #[test]
    fn slow_domains_need_three_downloads_to_be_judged() {
        let mut r = Rollup::default();
        for i in 0..3 {
            r.record(&done(T0 + i, 1000, 10_000, "slow.net"));
            r.record(&done(T0 + i, 1000, 100, "fast.net"));
        }
        r.record(&done(T0, 1, 100_000, "once.org"));
        let s = r.summarize(&day_key(T0), &day_key(T0));
        assert_eq!(s.slowest_domains.iter().map(|d| d.domain.as_str()).collect::<Vec<_>>(), vec!["slow.net", "fast.net"]);
        assert_eq!(s.top_domains[0].bytes, 3000);
    }

    #[test]
    fn a_day_keeps_at_most_fifty_domains() {
        let mut r = Rollup::default();
        for i in 0..80 {
            r.record(&done(T0, 1, 1, &format!("d{i}.com")));
        }
        let row = &r.days[&day_key(T0)];
        assert_eq!(row.domains.len(), DOMAINS_PER_DAY + 1);
        assert_eq!(row.domains["other"].completed, 30);
    }

    #[test]
    fn multi_link_and_adapter_bytes_are_counted() {
        let mut r = Rollup::default();
        let mut f = done(T0, 300, 1, "a.com");
        f.per_adapter = vec![("Ethernet".into(), 200), ("Wi-Fi".into(), 100)];
        r.record(&f);
        let s = r.summarize(&day_key(T0), &day_key(T0));
        assert_eq!(s.multi_link_downloads, 1);
        assert_eq!(s.bytes_by_adapter["Wi-Fi"], 100);
    }

    #[test]
    fn ten_years_is_the_most_kept() {
        let mut r = Rollup::default();
        for d in 0..(MAX_DAYS as u64 + 5) {
            r.record(&done(T0 + d * DAY, 1, 1, "a.com"));
        }
        assert_eq!(r.days.len(), MAX_DAYS);
        assert_eq!(r.days.keys().next().unwrap(), &day_key(T0 + 5 * DAY));
        let started = std::time::Instant::now();
        let s = r.summarize("0000-00-00", "9999-99-99");
        assert_eq!(s.completed, MAX_DAYS as u64);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn top_n_orders_and_drops_zeroes() {
        let v = |id, value| VaultItem { id, name: String::new(), value };
        assert_eq!(top_n(vec![v(1, 5), v(2, 0), v(3, 9), v(4, 5)], 2), vec![v(3, 9), v(1, 5)]);
    }
}
