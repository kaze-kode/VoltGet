// SPDX-License-Identifier: AGPL-3.0-only
//! Migration (A+B program, B18): what an existing VoltGet user's data does
//! when this build, the first with the Vault, starts on it.
//!
//! Stage B added fields and files and changed none: a store written before
//! it is a store with those fields absent. These tests make one the honest
//! way (a real library of this build, with every Vault field then taken out,
//! journal and analytics gone) and check that nothing is lost, that the
//! Vault starts empty and works, and that a partial download carries on.
//! Then the other direction: Vault state that is damaged is left out, never
//! a reason to lose a download or to refuse to start.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::Digest;
use voltget_app_api::advice::Situation;
use voltget_app_api::categories::CategoryInput;
use voltget_app_api::journal::{EventKind, JournalQuery};
use voltget_app_api::organize::SearchQuery;
use voltget_app_api::providers::ProviderHealth;
use voltget_app_api::rules::{Action, Condition, RuleInput};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, QuotaInput, QuotaPeriod, QuotaScope, RetryTiming, VersionPolicy, VoltGetCore, WatchInput,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

/// Every field Stage B added to a download's record.
const VAULT_JOB_FIELDS: &[&str] = &["tags", "sources", "started_at_unix", "history", "retries", "rules_applied", "checksum"];
/// And to the store and its settings.
const VAULT_TOP_FIELDS: &[&str] = &["rules", "organization"];
const VAULT_SETTINGS_FIELDS: &[&str] = &["journal", "local_api_disabled", "providers_enabled"];

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(971),
        ipv6_if_index: 971,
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

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-migration-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(300), tick: Duration::from_millis(50) };
    cfg.network_probe = Some(std::sync::Arc::new(|| true));
    VoltGetCore::start(cfg).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, want: impl Fn(&voltget_app_api::DownloadDetails) -> bool) -> voltget_app_api::DownloadDetails {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let d = core.get_download(id).await.unwrap();
        if want(&d) {
            return d;
        }
        assert!(Instant::now() < deadline, "stuck in {:?} at {} bytes", d.summary.state, d.summary.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

macro_rules! eventually {
    ($cond:expr) => {{
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if $cond {
                break;
            }
            assert!(Instant::now() < deadline, "never happened: {}", stringify!($cond));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }};
}

fn store_path(dir: &Path) -> PathBuf {
    dir.join("state").join("voltget-jobs.json")
}

fn read_store(dir: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(store_path(dir)).unwrap()).unwrap()
}

fn write_store(dir: &Path, v: &serde_json::Value) {
    std::fs::write(store_path(dir), serde_json::to_vec(v).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_from_before_the_vault_keeps_everything_and_gains_the_vault() {
    let dir = scratch("before");
    let done_body = Behaviour::pseudo_random(512 * 1024);
    let done_origin = TestOrigin::start(Behaviour::serving(done_body.clone())).await.unwrap();
    let part_body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut slow = Behaviour::serving(part_body.clone());
    slow.throttle_bps = Some(600 * 1024);
    let part_origin = TestOrigin::start(slow).await.unwrap();

    // A library as an existing user has it: one finished, one paused half
    // way, one waiting; a queue, a category, a quota and a watch.
    let core = start(&dir.0).await;
    let done = core.create_download(CreateDownloadRequest::new(done_origin.file_url(), "")).await.unwrap();
    until(&core, done, |d| d.summary.state == DownloadState::Completed).await;
    let mut req = CreateDownloadRequest::new(part_origin.file_url(), "");
    req.file_name = Some("half.bin".into());
    let part = core.create_download(req).await.unwrap();
    until(&core, part, |d| d.summary.downloaded_bytes > 256 * 1024).await;
    core.pause(part).await.unwrap();
    let paused = until(&core, part, |d| d.summary.state == DownloadState::Paused).await;
    let waiting = core
        .create_download(CreateDownloadRequest { start_immediately: false, ..CreateDownloadRequest::new("https://files.example.invalid/later.zip", "") })
        .await
        .unwrap();
    let queue = core.create_queue("nightly", 2).await.unwrap();
    core.add_category(CategoryInput { name: "Disk images".into(), extensions: vec!["img".into()], folder: None }).await.unwrap();
    core.add_quota(QuotaInput { scope: QuotaScope::All, period: QuotaPeriod::Daily, limit_bytes: 5 << 30, enabled: true, action: Default::default(), warn_percent: None }).await.unwrap();
    core.add_watch(WatchInput {
        url: "https://nightly.example.invalid/build.zip".into(),
        folder: None,
        file_name: None,
        every_minutes: 60,
        policy: VersionPolicy::KeepLast(3),
        queue: None,
        enabled: false,
    })
    .await
    .unwrap();
    core.shutdown().await.unwrap();

    // Take the Vault out: what a build before Stage B wrote.
    let mut store = read_store(&dir.0);
    let mut stripped = 0;
    for job in store["jobs"].as_array_mut().unwrap() {
        let o = job.as_object_mut().unwrap();
        for f in VAULT_JOB_FIELDS {
            stripped += o.remove(*f).is_some() as usize;
        }
    }
    assert!(stripped > 0, "this build wrote no Vault fields to take out");
    let top = store.as_object_mut().unwrap();
    for f in VAULT_TOP_FIELDS {
        top.remove(*f);
    }
    let settings = top.get_mut("settings").unwrap().as_object_mut().unwrap();
    for f in VAULT_SETTINGS_FIELDS {
        settings.remove(*f);
    }
    write_store(&dir.0, &store);
    let _ = std::fs::remove_dir_all(dir.0.join("state").join("journal"));
    let _ = std::fs::remove_file(dir.0.join("state").join("voltget-analytics.json"));

    // This build starts on it with nothing to repair.
    let core = start(&dir.0).await;
    let recovery = core.store_recovery();
    assert!(recovery.as_ref().is_none_or(|r| !r.unreadable_store && r.unreadable_downloads == 0 && r.backup.is_none()), "{recovery:?}");
    let snap = core.snapshot().await;
    assert_eq!(snap.downloads.len(), 3);
    let state_of = |id: DownloadId| snap.downloads.iter().find(|d| d.id == id).unwrap().state;
    assert_eq!(state_of(done), DownloadState::Completed);
    assert_eq!(state_of(part), DownloadState::Paused);
    assert_eq!(state_of(waiting), DownloadState::Queued);
    assert!(snap.queues.iter().any(|q| q.id == queue && q.name == "nightly"));
    assert!(snap.categories.iter().any(|c| c.name == "Disk images"));
    assert_eq!(core.quotas().await.len(), 1);
    assert_eq!(core.watches().await.len(), 1);
    let half = core.get_download(part).await.unwrap();
    assert_eq!(half.summary.downloaded_bytes, paused.summary.downloaded_bytes, "progress kept");

    // The Vault is there, empty, and works.
    assert!(snap.downloads.iter().all(|d| d.tags.is_empty()));
    assert!(core.rules().await.is_empty());
    assert!(core.organization().await.tags.is_empty());
    assert_eq!(core.analytics(30).await.completed, 0);
    assert!(core.journal(JournalQuery::default()).await.is_empty());
    assert_eq!(core.search(SearchQuery { text: Some("half".into()), ..Default::default() }, None).await.unwrap().ids, vec![part]);
    assert_eq!(core.advice(part).await.unwrap().situation, Situation::Paused);
    core.add_rule(RuleInput {
        name: "images".into(),
        enabled: true,
        priority: 1,
        match_all: true,
        conditions: vec![Condition::Extension { values: vec!["img".into()] }],
        actions: vec![Action::AddTag { value: "disk".into() }],
        stop: false,
    })
    .await
    .unwrap();

    // The paused download carries on from its bytes to the same file.
    part_origin.set(|b| b.throttle_bps = None);
    core.resume(part).await.unwrap();
    let finished = until(&core, part, |d| d.summary.state == DownloadState::Completed).await;
    let file = std::fs::read(&finished.summary.destination).unwrap();
    assert_eq!(hex::encode(sha2::Sha256::digest(&file)), hex::encode(sha2::Sha256::digest(&part_body)));
    eventually!(core.get_download(part).await.unwrap().history.iter().any(|h| h.state == DownloadState::Completed));
    eventually!(!core.journal(JournalQuery { download: Some(part.0), kinds: vec![EventKind::Completed], ..Default::default() }).await.is_empty());
    eventually!(core.analytics(30).await.completed == 1);

    // And what the Vault now holds survives the next start.
    core.set_tags(&[done], vec!["kept".into()], vec![]).await.unwrap();
    core.shutdown().await.unwrap();
    let core = start(&dir.0).await;
    assert_eq!(core.get_download(done).await.unwrap().summary.tags, vec!["kept".to_string()]);
    assert_eq!(core.rules().await.len(), 1);
    assert_eq!(core.analytics(30).await.completed, 1);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_vault_state_is_left_out_and_never_costs_a_download() {
    let dir = scratch("damaged");
    let core = start(&dir.0).await;
    let not_now = |url: &str| CreateDownloadRequest { start_immediately: false, ..CreateDownloadRequest::new(url, "") };
    let a = core.create_download(not_now("https://a.example.invalid/one.iso")).await.unwrap();
    let b = core.create_download(not_now("https://b.example.invalid/two.zip")).await.unwrap();
    core.set_tags(&[a, b], vec!["work".into()], vec![]).await.unwrap();
    core.add_source(b, "https://mirror.example.invalid/two.zip").await.unwrap();
    core.shutdown().await.unwrap();

    // Every Vault field and file damaged in a different way.
    let mut store = read_store(&dir.0);
    for job in store["jobs"].as_array_mut().unwrap() {
        let o = job.as_object_mut().unwrap();
        if o["id"] == serde_json::json!(a.0) {
            o.insert("tags".into(), serde_json::json!(5));
            o.insert("history".into(), serde_json::json!("yesterday"));
            o.insert("checksum".into(), serde_json::json!({ "spec": { "algorithm": "crc32", "value": "x" } }));
        } else {
            o.insert("sources".into(), serde_json::json!({ "list": "nope", "active": -1 }));
            o.insert("retries".into(), serde_json::json!([{ "at_unix": "then" }]));
        }
    }
    store["rules"] = serde_json::json!("garbage");
    store["organization"] = serde_json::json!(42);
    store["settings"]["journal"] = serde_json::json!({ "max_days": "ninety" });
    write_store(&dir.0, &store);
    let state = dir.0.join("state");
    let journal = state.join("journal");
    std::fs::create_dir_all(&journal).unwrap();
    let today = chrono::Utc::now().format("%Y%m%d").to_string();
    let good = |seq: u64| format!("{{\"seq\":{seq},\"at_ms\":{},\"download\":{},\"kind\":\"created\"}}\n", chrono::Utc::now().timestamp_millis() - 1000, a.0);
    std::fs::write(journal.join(format!("events-{today}.jsonl")), format!("{}not json at all\n{}{{\"seq\":", good(1), good(2))).unwrap();
    std::fs::write(state.join("voltget-analytics.json"), b"{ half a roll-up").unwrap();
    let broken = state.join("providers").join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("provider.json"), b"{ \"id\": 7 }").unwrap();

    let core = start(&dir.0).await;
    let recovery = core.store_recovery().expect("the repairs are reported");
    assert!(!recovery.unreadable_store);
    assert_eq!(recovery.unreadable_downloads, 0, "{:?}", recovery.notes);
    assert!(recovery.backup.is_some(), "the store as it was is kept");
    let snap = core.snapshot().await;
    assert_eq!(snap.downloads.len(), 2, "both downloads kept");
    let da = core.get_download(a).await.unwrap();
    assert!(da.summary.tags.is_empty() && da.history.is_empty() && da.checksum.is_none());
    let db = core.get_download(b).await.unwrap();
    assert_eq!(db.summary.tags, vec!["work".to_string()], "what was not damaged is kept");
    assert!(db.retries.is_empty());
    assert!(core.rules().await.is_empty());
    assert!(core.organization().await.tags.is_empty());
    // The journal keeps its good lines; analytics start again; the provider
    // that cannot be read says so and hurts nothing else.
    let events = core.journal(JournalQuery { download: Some(a.0), ..Default::default() }).await;
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 1]);
    assert_eq!(core.analytics(30).await.completed, 0);
    let kept = std::fs::read_dir(&state).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("voltget-analytics.json.unreadable-")).expect("the damaged analytics are kept aside");
    assert_eq!(std::fs::read(kept.path()).unwrap(), b"{ half a roll-up");
    let providers = core.providers().await;
    let bad = providers.iter().find(|p| p.id == "broken").expect("listed");
    assert!(matches!(bad.health, ProviderHealth::Broken { .. }), "{:?}", bad.health);
    assert!(providers.iter().any(|p| p.builtin), "the built-in provider is still there");

    // It carries on: new work, a new event after the old ones, a clean store.
    let c = core.create_download(not_now("https://c.example.invalid/three.bin")).await.unwrap();
    core.set_tags(&[a], vec!["fixed".into()], vec![]).await.unwrap();
    eventually!(core.journal(JournalQuery { download: Some(c.0), ..Default::default() }).await.iter().any(|e| e.seq > 2));
    core.shutdown().await.unwrap();
    let store = read_store(&dir.0);
    let job_a = store["jobs"].as_array().unwrap().iter().find(|j| j["id"] == serde_json::json!(a.0)).unwrap();
    assert_eq!(job_a["tags"], serde_json::json!(["fixed"]));
    assert!(store.get("rules").is_none_or(|r| r.is_array() || r.is_null()), "{:?}", store.get("rules"));
}

/// A paused download shows the bytes its resume state holds, at once: not
/// the last progress sample, which can be behind by what the last moments
/// before the pause wrote. Before, the count caught up only when VoltGet
/// started again (`restore_paused_progress`), and the test above saw the
/// gap under load: 491,520 shown, 589,824 after the restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_download_shows_what_it_wrote_not_the_last_sample() {
    let dir = scratch("paused-count");
    let body = Behaviour::pseudo_random(8 * 1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let config = |dir: &Path| {
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        cfg.network_probe = Some(std::sync::Arc::new(|| true));
        // Samples far apart, so the pause lands well after the last one.
        cfg.progress_interval = Duration::from_secs(3);
        cfg
    };
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    // Half a megabyte a second: the 8 MiB file outlasts the test.
    core.set_download_limit(id, Some(512 * 1024)).await.unwrap();
    let sampled = until(&core, id, |d| d.summary.downloaded_bytes > 0).await.summary.downloaded_bytes;
    // A second of writing after that sample, none of it sampled yet.
    tokio::time::sleep(Duration::from_secs(1)).await;
    core.pause(id).await.unwrap();
    let shown = until(&core, id, |d| d.summary.state == DownloadState::Paused).await.summary.downloaded_bytes;
    core.shutdown().await.unwrap();

    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let after = core.get_download(id).await.unwrap().summary.downloaded_bytes;
    assert!(after > sampled, "bytes were written after the last sample ({sampled} then {after})");
    assert_eq!(shown, after, "the paused count is what the resume state holds");
    core.shutdown().await.unwrap();
}

/// Every file of a partial download's data, by path, with its SHA-256: what
/// a migration must leave as it found it.
fn partial_data(dir: &Path) -> std::collections::BTreeMap<String, String> {
    fn walk(root: &Path, d: &Path, out: &mut std::collections::BTreeMap<String, String>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                // The download folder, and what the state folder keeps per
                // download in its subfolders (staging, resume records); not
                // the store, the journal or the roll-ups beside it.
                let rel = p.strip_prefix(root).unwrap();
                let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
                let wanted = parts[0] == "downloads" || (parts[0] == "state" && parts.len() >= 3 && parts[1] != "journal" && parts[1] != "logs");
                if wanted {
                    out.insert(rel.display().to_string(), hex::encode(sha2::Sha256::digest(std::fs::read(&p).unwrap())));
                }
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// MIG-1 (Program 07): a library an older contract wrote, with a download
/// paused half way, is migrated without touching that download's data: its
/// bytes and resume record are the same files after the first start, it
/// resumes to the right SHA-256, and the store as the older build left it is
/// kept beside the migrated one. Putting that copy back is a working
/// rollback: it loads, and no second copy is made of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_from_an_older_contract_keeps_its_partial_download_and_a_copy_to_go_back_to() {
    let dir = scratch("older-contract");
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut slow = Behaviour::serving(body.clone());
    slow.throttle_bps = Some(600 * 1024);
    let origin = TestOrigin::start(slow).await.unwrap();

    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("half.bin".into());
    let part = core.create_download(req).await.unwrap();
    until(&core, part, |d| d.summary.downloaded_bytes > 256 * 1024).await;
    core.pause(part).await.unwrap();
    let paused = until(&core, part, |d| d.summary.state == DownloadState::Paused).await;
    core.shutdown().await.unwrap();

    let mut store = read_store(&dir.0);
    assert_eq!(store["contract_version"], 3);
    store["contract_version"] = 2.into();
    write_store(&dir.0, &store);
    let old = std::fs::read(store_path(&dir.0)).unwrap();
    let data_before = partial_data(&dir.0);
    assert!(!data_before.is_empty(), "the paused download has data on disk");

    let core = start(&dir.0).await;
    assert!(core.store_recovery().is_none(), "an upgrade, not a repair");
    let half = core.get_download(part).await.unwrap();
    assert_eq!(half.summary.state, DownloadState::Paused);
    assert_eq!(half.summary.downloaded_bytes, paused.summary.downloaded_bytes, "progress kept");
    let copies: Vec<_> = std::fs::read_dir(dir.0.join("state")).unwrap().flatten().map(|e| e.path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("voltget-jobs.json.before-migration-contract-2-")).collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(std::fs::read(&copies[0]).unwrap(), old, "the store as the older build left it");
    assert_eq!(read_store(&dir.0)["contract_version"], 3, "migrated on disk at start");
    let data_after: std::collections::BTreeMap<_, _> = partial_data(&dir.0).into_iter().filter(|(k, _)| !k.contains("before-migration")).collect();
    assert_eq!(data_after, data_before, "the partial download's files are untouched by the migration");
    core.shutdown().await.unwrap();

    // Going back: the copy put back loads, the paused download with it.
    std::fs::copy(&copies[0], store_path(&dir.0)).unwrap();
    let core = start(&dir.0).await;
    assert_eq!(core.get_download(part).await.unwrap().summary.downloaded_bytes, paused.summary.downloaded_bytes);
    let again = std::fs::read_dir(dir.0.join("state")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("before-migration")).count();
    assert_eq!(again, 1, "no second copy of the same older store");

    // And it carries on from its bytes to the right file.
    origin.set(|b| b.throttle_bps = None);
    core.resume(part).await.unwrap();
    let finished = until(&core, part, |d| d.summary.state == DownloadState::Completed).await;
    let file = std::fs::read(&finished.summary.destination).unwrap();
    assert_eq!(hex::encode(sha2::Sha256::digest(&file)), hex::encode(sha2::Sha256::digest(&body)));
    core.shutdown().await.unwrap();
}
