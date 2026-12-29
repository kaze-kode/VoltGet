// SPDX-License-Identifier: AGPL-3.0-only
//! Realistic local scale (A+B program, B1.1 and B17): a library of 10,000
//! downloads, most of them finished history, and what it costs to start,
//! save, list and search it.
//!
//!   cargo test --release -p voltget-app-api --test scale -- --ignored --nocapture --test-threads=1
//!
//! Ignored by default: they write tens of megabytes and measure time, which
//! a busy CI runner would make noise of. `VOLTGET_SCALE_JOBS` sets the size
//! (default 10,000). The numbers go in `docs/PERSISTENCE.md` and
//! `docs/PERFORMANCE.md`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::batch::BatchRequest;
use voltget_app_api::{CoreConfig, InterfaceSource, QuotaInput, QuotaPeriod, QuotaScope, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(951),
        ipv6_if_index: 951,
        name: "Ethernet".into(),
        description: "synthetic loopback adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

fn config(dir: &Path) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg
}

fn jobs_wanted() -> usize {
    std::env::var("VOLTGET_SCALE_JOBS").ok().and_then(|s| s.parse().ok()).unwrap_or(10_000)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// A library of `n` downloads: created through the Core in batches (as the
/// Batch window does), then rewritten on disk as what years of use leave:
/// nine in ten finished, with their hash, size, times and adapter, the rest
/// failed or waiting.
pub async fn seed_library(dir: &Path, n: usize) -> Duration {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    let started = Instant::now();
    let core = VoltGetCore::start(config(dir)).await.unwrap();
    let names = ["ubuntu", "report", "video", "podcast", "archive", "setup", "dataset", "photos", "backup", "slides"];
    let exts = ["iso", "pdf", "mkv", "mp3", "zip", "exe", "csv", "jpg", "7z", "pptx"];
    let mut made = 0;
    while made < n {
        let k = (n - made).min(1000);
        let text: String = (made..made + k)
            .map(|i| format!("https://host{}.example.invalid/files/{}/{}-{i}.{}\n", i % 211, i % 37, names[i % names.len()], exts[i % exts.len()]))
            .collect();
        let batch = Instant::now();
        let r = core
            .create_batch(BatchRequest { text, destination_dir: String::new(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None })
            .await
            .unwrap();
        // The trend per added download: a batch's cost as the library grows.
        if std::env::var_os("VOLTGET_SCALE_BATCHES").is_some() {
            eprintln!("batch {made}..{} {:.1} ms", made + k, ms(batch.elapsed()));
        }
        made += r.items.len();
    }
    core.shutdown().await.unwrap();
    // Years of history: rewrite the records as finished ones.
    let path = dir.join("state").join("voltget-jobs.json");
    let mut store: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let base = 1_600_000_000u64;
    for (i, job) in store["jobs"].as_array_mut().unwrap().iter_mut().enumerate() {
        let size = 1_000_000 + (i as u64 * 7919) % 4_000_000_000;
        let o = job.as_object_mut().unwrap();
        let (state, done) = match i % 10 {
            0 => ("failed", false),
            1 => ("queued", false),
            _ => ("completed", true),
        };
        o.insert("state".into(), state.into());
        o.insert("total_bytes".into(), size.into());
        o.insert("downloaded_bytes".into(), (if done { size } else { size / 3 }).into());
        o.insert("created_at_unix".into(), (base + i as u64 * 9000).into());
        o.insert("content_type".into(), "application/octet-stream".into());
        o.insert("range_capable".into(), true.into());
        o.insert("validator".into(), format!("strong etag \"{i:08x}-{size:x}\"").into());
        o.insert("final_url".into(), o["request"]["url"].clone());
        if done {
            o.insert("sha256".into(), format!("{:064x}", i as u128 * 0x9e3779b97f4a7c15u128).into());
            o.insert("completed_at_unix".into(), (base + i as u64 * 9000 + 600).into());
            o.insert("active_millis".into(), (size / 20_000).into());
            o.insert(
                "per_interface".into(),
                serde_json::json!([{ "interface_id": 951, "interface_name": "Ethernet", "bytes": size, "speed_bps": 0 }]),
            );
        }
        if state == "failed" {
            o.insert("error".into(), serde_json::json!({ "kind": "rejected", "code": "http_not_found", "message": "The server answered 404", "retryable": false }));
        }
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&store).unwrap()).unwrap();
    started.elapsed()
}

// Linux: the nearest /proc/self counterparts (voltget_testserver::proc_stats).
#[cfg(not(windows))]
use voltget_testserver::proc_stats;
#[cfg(not(windows))]
pub fn private_mib() -> f64 {
    proc_stats::private_bytes() as f64 / 1048576.0
}

#[cfg(windows)]
pub fn private_mib() -> f64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    let mut pmc: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    pmc.cb = size;
    // SAFETY: `pmc` is sized and `cb` set as the API requires.
    let ok = unsafe {
        GetProcessMemoryInfo(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    };
    if ok != 0 { pmc.PrivateUsage as f64 / 1048576.0 } else { 0.0 }
}

/// Poll every future at once until all are done.
pub async fn join_all<F: std::future::Future + Unpin>(futs: Vec<F>) -> Vec<F::Output> {
    use std::task::Poll;
    let mut futs: Vec<Option<F>> = futs.into_iter().map(Some).collect();
    let mut out: Vec<Option<F::Output>> = (0..futs.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, slot) in futs.iter_mut().enumerate() {
            if let Some(f) = slot {
                match std::pin::Pin::new(f).poll(cx) {
                    Poll::Ready(v) => {
                        out[i] = Some(v);
                        *slot = None;
                    }
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending { Poll::Pending } else { Poll::Ready(()) }
    })
    .await;
    out.into_iter().map(|o| o.expect("every future finished")).collect()
}

fn scratch(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("voltget-scale-{name}-{}", std::process::id()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scale: cargo test --release -p voltget-app-api --test scale -- --ignored --nocapture --test-threads=1"]
async fn the_job_store_at_ten_thousand_downloads() {
    let n = jobs_wanted();
    let dir = scratch("store");
    let seeded = seed_library(&dir, n).await;
    let file = dir.join("state").join("voltget-jobs.json");
    let bytes = std::fs::metadata(&file).unwrap().len();
    eprintln!("seeded {n} downloads in {:.0} ms; store {:.1} MiB", ms(seeded), bytes as f64 / 1048576.0);

    // Start: read and repair the store.
    let before = private_mib();
    let t = Instant::now();
    let core = VoltGetCore::start(config(&dir)).await.unwrap();
    let start = t.elapsed();
    let after = private_mib();
    // The full snapshot the desktop reads on start and on every change of
    // configuration.
    let t = Instant::now();
    let snap = core.snapshot().await;
    let snapshot = t.elapsed();
    assert_eq!(snap.downloads.len(), n);
    // A save: every configuration change writes the whole store.
    let mut saves = Vec::new();
    for i in 0..10 {
        let t = Instant::now();
        let id = core.add_quota(QuotaInput { scope: QuotaScope::All, period: QuotaPeriod::Daily, limit_bytes: (i + 1) << 30, enabled: false, action: Default::default(), warn_percent: None }).await.unwrap();
        core.remove_quota(id).await.unwrap();
        saves.push(t.elapsed() / 2);
    }
    saves.sort();
    let save = saves[saves.len() / 2];
    // A burst: twenty changes at once. Each waits for its change to be on
    // disk; saves coalesce, so this is two or three writes, not twenty.
    let t = Instant::now();
    let burst: Vec<_> = (0..20u64)
        .map(|i| Box::pin(core.add_quota(QuotaInput { scope: QuotaScope::All, period: QuotaPeriod::Monthly(1 + i as u8), limit_bytes: 1 << 30, enabled: false, action: Default::default(), warn_percent: None })))
        .collect();
    for r in join_all(burst).await {
        r.unwrap();
    }
    let burst = t.elapsed();
    eprintln!("twenty changes at once, all on disk: {:.0} ms", ms(burst));
    let compact = std::fs::metadata(&file).unwrap().len();
    eprintln!("store as VoltGet writes it: {:.1} MiB", compact as f64 / 1048576.0);
    eprintln!(
        "start {:.0} ms, snapshot {:.0} ms, save (median of 10) {:.0} ms, private +{:.1} MiB ({:.1} → {:.1})",
        ms(start),
        ms(snapshot),
        ms(save),
        after - before,
        before,
        after
    );
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    // Budgets for a release build on a desktop; a debug build is much slower.
    if !cfg!(debug_assertions) {
        assert!(start < Duration::from_secs(5), "start took {start:?}");
        assert!(save < Duration::from_secs(2), "a save took {save:?}");
    }
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// B17: the Vault at the same scale. 10,000 downloads carrying 1,000
/// distinct tags, 200 rules, 500 watched addresses, three years of analytics
/// and a journal of about half a million events, and what searching,
/// testing rules, reading analytics, reading the journal and enforcing its
/// retention cost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scale: cargo test --release -p voltget-app-api --test scale -- --ignored --nocapture --test-threads=1"]
async fn the_vault_at_ten_thousand_downloads() {
    use voltget_app_api::analytics::{Outcome, OutcomeFacts, Rollup};
    use voltget_app_api::journal::{EventKind, JournalEvent, JournalQuery, Retention};
    use voltget_app_api::organize::{GroupBy, SearchQuery};
    use voltget_app_api::rules::{Action, Condition, RuleInput};
    use voltget_app_api::{CreateDownloadRequest, VersionPolicy, WatchInput};

    let n = jobs_wanted();
    let dir = scratch("vault");
    seed_library(&dir, n).await;
    let state = dir.join("state");

    // Tags: every download has two, from 1,000 distinct ones.
    let path = state.join("voltget-jobs.json");
    let mut store: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (i, job) in store["jobs"].as_array_mut().unwrap().iter_mut().enumerate() {
        let side = if i % 3 == 0 { "work" } else { "home" };
        job.as_object_mut().unwrap().insert("tags".into(), serde_json::json!([format!("project-{}", i % 1000), side]));
    }
    std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();

    // Three years of analytics: every day, sixty outcomes over fifty sites.
    let mut rollup = Rollup::default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    for day in 0..1095u64 {
        for k in 0..60u64 {
            rollup.record(&OutcomeFacts {
                at_unix: now - day * 86_400 - k * 60,
                outcome: Some(if k % 9 == 0 { Outcome::Failed } else { Outcome::Completed }),
                bytes: 10_000_000 + k * 1_000_003,
                transfer_millis: 4_000 + k * 17,
                kind: "http".into(),
                category: ["documents", "video", "music", "programs"][(k % 4) as usize].into(),
                domain: Some(format!("host{}.example.invalid", k % 50)),
                per_adapter: vec![("Ethernet".into(), 10_000_000 + k * 1_000_003)],
                retries: (k % 5) as u32,
                error_code: (k % 9 == 0).then(|| "http_not_found".into()),
                queue_wait_millis: Some(k * 1000),
            });
        }
    }
    std::fs::write(state.join("voltget-analytics.json"), serde_json::to_vec(&rollup).unwrap()).unwrap();

    // A journal of 60 days of 8,000 events each, laid out as the writer does.
    let journal = state.join("journal");
    std::fs::create_dir_all(&journal).unwrap();
    let mut seq = 1u64;
    let now_ms = now as i64 * 1000;
    for day in (0..60i64).rev() {
        let at0 = now_ms - day * 86_400_000;
        let name = chrono::DateTime::from_timestamp_millis(at0).unwrap().format("%Y%m%d").to_string();
        let mut out = Vec::with_capacity(8000 * 120);
        for k in 0..8000i64 {
            let e = JournalEvent {
                seq,
                at_ms: at0 - (8000 - k) * 10,
                download: Some(seq % n as u64 + 1),
                kind: if k % 7 == 0 { EventKind::Failed } else { EventKind::Completed },
                code: (k % 7 == 0).then(|| "http_server_error".into()),
                detail: None,
            };
            serde_json::to_writer(&mut out, &e).unwrap();
            out.push(b'\n');
            seq += 1;
        }
        std::fs::write(journal.join(format!("events-{name}.jsonl")), out).unwrap();
    }
    let journal_bytes: u64 = std::fs::read_dir(&journal).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum();

    // A retention wide enough that starting prunes nothing. Memory is
    // counted from here: the seeding above ran in this process too.
    let before = private_mib();
    let t = Instant::now();
    let core = VoltGetCore::start(config(&dir)).await.unwrap();
    let start = t.elapsed();
    core.set_journal_retention(Retention { max_days: 365, max_bytes: 1 << 30 }).await.unwrap();

    // 200 rules, only the last of which matches the sample.
    for i in 0..200 {
        core.add_rule(RuleInput {
            name: format!("rule {i}"),
            enabled: true,
            priority: i,
            match_all: true,
            conditions: vec![Condition::Domain { value: format!("site{i}.example.invalid") }, Condition::Extension { values: vec!["iso".into(), "zip".into()] }],
            actions: vec![Action::AddTag { value: format!("rule-{i}") }],
            stop: false,
        })
        .await
        .unwrap();
    }
    // 500 watches, the most VoltGet keeps, all off so nothing is fetched.
    for i in 0..500 {
        core.add_watch(WatchInput {
            url: format!("https://feeds{}.example.invalid/nightly-{i}.zip", i % 40),
            folder: None,
            file_name: None,
            every_minutes: 60,
            policy: VersionPolicy::KeepLast(3),
            queue: None,
            enabled: false,
        })
        .await
        .unwrap();
    }

    let time = |label: &str, d: Duration| eprintln!("{label}: {:.1} ms", ms(d));
    // Search: words, a tag, a domain, and grouping the lot by tag.
    let mut runs = Vec::new();
    let mut hits = 0;
    for _ in 0..10 {
        let t = Instant::now();
        hits = core.search(SearchQuery { text: Some("report".into()), ..Default::default() }, None).await.unwrap().ids.len();
        runs.push(t.elapsed());
    }
    let search_text = median(runs);
    assert!(hits > 0);
    let mut runs = Vec::new();
    for _ in 0..10 {
        let t = Instant::now();
        let r = core.search(SearchQuery { tags: vec!["project-7".into()], ..Default::default() }, None).await.unwrap();
        assert_eq!(r.ids.len(), n / 1000);
        runs.push(t.elapsed());
    }
    let search_tag = median(runs);
    let t = Instant::now();
    let grouped = core.search(SearchQuery::default(), Some(GroupBy::Tag)).await.unwrap();
    let group_tag = t.elapsed();
    assert!(grouped.groups.len() >= 1000);
    let t = Instant::now();
    let _ = core.search(SearchQuery { domain: Some("host7.example.invalid".into()), ..Default::default() }, Some(GroupBy::Month)).await.unwrap();
    let search_domain = t.elapsed();
    let t = Instant::now();
    let _ = core.duplicates_of("https://host5.example.invalid/files/5/ubuntu-5.iso", Some("ubuntu-5.iso"), None, None).await;
    let duplicates = t.elapsed();
    // Tag 1,000 downloads at once.
    let ids: Vec<_> = core.snapshot().await.downloads.iter().take(1000).map(|d| d.id).collect();
    let t = Instant::now();
    core.set_tags(&ids, vec!["batch-tag".into()], vec![]).await.unwrap();
    let tag_thousand = t.elapsed();

    // Rules: what 200 of them do with one address.
    let mut runs = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        let o = core.test_rules(CreateDownloadRequest::new("https://site199.example.invalid/a/big.iso", "")).await;
        assert_eq!(o.tags, vec!["rule-199".to_string()]);
        runs.push(t.elapsed());
    }
    let rules_one = median(runs);

    // Analytics over 30 days and over three years.
    let t = Instant::now();
    let month = core.analytics(30).await;
    let analytics_30 = t.elapsed();
    let t = Instant::now();
    let years = core.analytics(1095).await;
    let analytics_1095 = t.elapsed();
    assert!(years.completed > month.completed);

    // The journal: the newest page, one download's events, the stats.
    let t = Instant::now();
    let page = core.journal(JournalQuery { limit: Some(200), ..Default::default() }).await;
    let journal_page = t.elapsed();
    assert_eq!(page.len(), 200);
    let t = Instant::now();
    let _ = core.journal(JournalQuery { download: Some(42), limit: Some(5000), ..Default::default() }).await;
    let journal_one = t.elapsed();
    let t = Instant::now();
    let stats = core.journal_stats().await;
    let journal_stats = t.elapsed();
    // Retention: down to a week, then wait until the writer has pruned.
    let t = Instant::now();
    core.set_journal_retention(Retention { max_days: 7, max_bytes: 64 * 1024 * 1024 }).await.unwrap();
    let mut pruned = core.journal_stats().await;
    while pruned.segments > 8 && t.elapsed() < Duration::from_secs(30) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        pruned = core.journal_stats().await;
    }
    let retention = t.elapsed();

    // A save with all of it in the store.
    let mut saves = Vec::new();
    for i in 0..5 {
        let t = Instant::now();
        let id = core.add_quota(QuotaInput { scope: QuotaScope::All, period: QuotaPeriod::Daily, limit_bytes: (i + 1) << 30, enabled: false, action: Default::default(), warn_percent: None }).await.unwrap();
        core.remove_quota(id).await.unwrap();
        saves.push(t.elapsed() / 2);
    }
    let save = median(saves);
    let private = private_mib();
    core.shutdown().await.unwrap();

    eprintln!(
        "B17: {n} downloads, 1,000 tags, 200 rules, 500 watches, 1,095 days of analytics, journal {} segments / {:.1} MiB",
        stats.segments,
        journal_bytes as f64 / 1048576.0
    );
    time("start", start);
    time("search by words (median of 10)", search_text);
    time("search by tag (median of 10)", search_tag);
    time("everything grouped by tag", group_tag);
    time("search by domain, grouped by month", search_domain);
    time("duplicates of one address", duplicates);
    time("tag 1,000 downloads at once", tag_thousand);
    time("test 200 rules on one address (median of 20)", rules_one);
    time("analytics, 30 days", analytics_30);
    time("analytics, 1,095 days", analytics_1095);
    time("journal, newest 200", journal_page);
    time("journal, one download (all segments)", journal_one);
    time("journal stats", journal_stats);
    time("retention 60 to 7 days, pruned", retention);
    time("save (median of 5)", save);
    eprintln!("journal after retention: {} segments; private +{:.1} MiB from start to end ({:.1} MiB in all)", pruned.segments, private - before, private);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(pruned.segments <= 8, "retention left {} segments", pruned.segments);
    if !cfg!(debug_assertions) {
        assert!(search_text < Duration::from_millis(250), "search took {search_text:?}");
        assert!(rules_one < Duration::from_millis(50), "rules took {rules_one:?}");
        assert!(analytics_1095 < Duration::from_secs(1), "analytics took {analytics_1095:?}");
        assert!(journal_page < Duration::from_secs(1), "journal page took {journal_page:?}");
    }
}
