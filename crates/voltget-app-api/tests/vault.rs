// SPDX-License-Identifier: AGPL-3.0-only
//! The Vault through the public API (A+B Stage B): rules at creation and
//! the tester, tags and search, state history and the journal, analytics,
//! retries, advice, duplicates, export and import, backup and restore.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::journal::{EventKind, JournalQuery};
use voltget_app_api::organize::{DuplicateKind, GroupBy, SearchQuery};
use voltget_app_api::rules::{Action, Condition, Field, RuleInput};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, RetryTiming, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(961),
        ipv6_if_index: 961,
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
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-vault-{name}-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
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

async fn until(core: &VoltGetCore, id: DownloadId, want: impl Fn(DownloadState) -> bool) -> DownloadState {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary.state;
        if want(s) {
            return s;
        }
        assert!(Instant::now() < deadline, "stuck in {s:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// Wait for something the observer records in its own time.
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

fn rule(name: &str, priority: i32, conditions: Vec<Condition>, actions: Vec<Action>) -> RuleInput {
    RuleInput { name: name.into(), enabled: true, priority, match_all: true, conditions, actions, stop: false }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rule_places_a_download_and_the_download_says_which_rule_did() {
    let dir = scratch("rules");
    let core = start(&dir.0).await;
    let isos = dir.0.join("downloads").join("isos");
    let id_rule = core
        .add_rule(rule(
            "disk images",
            10,
            vec![Condition::Extension { values: vec!["iso".into()] }],
            vec![Action::SetFolder { path: isos.to_string_lossy().into_owned() }, Action::SetCategory { value: "archives".into() }, Action::AddTag { value: "images".into() }, Action::DontStart {}],
        ))
        .await
        .unwrap();

    // The tester says what would happen, and creates nothing.
    // A browser's hand-over: starting one is a default, which a rule may
    // change. (Download Now in VoltGet itself is the user's choice and wins.)
    let mut sample = CreateDownloadRequest::new("https://mirror.example.invalid/linux.iso", "");
    sample.source = Some(voltget_app_api::DownloadSource { kind: voltget_app_api::DownloadSourceKind::BrowserHandoff, browser: Some("Firefox".into()), private: false });
    let tested = core.test_rules(sample.clone()).await;
    assert_eq!(tested.folder.as_deref(), Some(isos.to_string_lossy().as_ref()));
    assert!(tested.trace[0].matched);
    assert!(core.snapshot().await.downloads.is_empty());

    let id = core.create_download(sample).await.unwrap();
    let d = core.get_download(id).await.unwrap();
    assert!(d.summary.destination.starts_with(isos.to_string_lossy().as_ref()), "{}", d.summary.destination);
    assert_eq!(d.summary.category, "archives");
    assert_eq!(d.summary.tags, vec!["images".to_string()]);
    assert_eq!(d.summary.state, DownloadState::Queued, "don't start");
    // Not started at all, rather than started and waiting to try again.
    assert!(d.summary.waiting.is_none() && d.summary.error.is_none() && d.history.len() <= 1, "{:?} {:?} {:?}", d.summary.waiting, d.summary.error, d.history);
    let folder = d.rules_applied.iter().find(|r| r.field == Field::Folder).expect("the folder's rule is named");
    assert_eq!((folder.rule, folder.version, folder.name.as_str()), (id_rule, 1, "disk images"));

    // What the user chose in the Add dialog wins.
    let mut mine = CreateDownloadRequest::new("https://mirror.example.invalid/other.iso", dir.0.join("downloads").to_string_lossy());
    mine.start_immediately = false;
    let id2 = core.create_download(mine).await.unwrap();
    let d2 = core.get_download(id2).await.unwrap();
    assert!(!d2.summary.destination.contains("isos"));
    assert!(d2.rules_applied.iter().all(|r| r.field != Field::Folder));

    // A rule sending downloads somewhere invalid is refused when it is made.
    assert!(core.add_rule(rule("bad", 1, vec![Condition::Extension { values: vec!["zip".into()] }], vec![Action::SetFolder { path: "..\\up".into() }])).await.is_err());

    // Rules survive a restart, and the journal says one applied.
    core.shutdown().await.unwrap();
    let core = start(&dir.0).await;
    assert_eq!(core.rules().await.len(), 1);
    let applied = core.journal(JournalQuery { download: Some(id.0), kinds: vec![EventKind::RuleApplied], ..Default::default() }).await;
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].detail.as_deref(), Some("disk images"));
    core.shutdown().await.unwrap();
}

/// Found by the B21 docs review: one download over the limit left the
/// downloads before it changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tagging_several_downloads_is_all_or_nothing() {
    let dir = scratch("tags-all");
    let core = start(&dir.0).await;
    let not_now = |url: &str| CreateDownloadRequest { start_immediately: false, ..CreateDownloadRequest::new(url, "") };
    let a = core.create_download(not_now("https://a.example.invalid/one.iso")).await.unwrap();
    let mut full = not_now("https://b.example.invalid/two.iso");
    full.tags = (0..voltget_app_api::organize::MAX_TAGS_PER_DOWNLOAD).map(|i| format!("t{i}")).collect();
    let b = core.create_download(full).await.unwrap();
    assert!(core.set_tags(&[a, b], vec!["more".into()], vec![]).await.is_err());
    assert!(core.get_download(a).await.unwrap().summary.tags.is_empty(), "the first download was left as it was");
    // And a tag change is not something that happened to the download.
    core.set_tags(&[a], vec!["fine".into()], vec![]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(core.get_download(a).await.unwrap().history.iter().all(|h| h.reason.as_deref() != Some("tags")));
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tags_search_and_grouping() {
    let dir = scratch("tags");
    let core = start(&dir.0).await;
    let mut ids = Vec::new();
    for (url, tags) in [
        ("https://dl.example.com/reports/q3.pdf", vec!["work"]),
        ("https://cdn.other.net/film.mkv", vec![]),
        ("https://files.example.com/q4.pdf", vec!["work", "later"]),
    ] {
        let mut req = CreateDownloadRequest::new(url, "");
        req.start_immediately = false;
        req.tags = tags.into_iter().map(String::from).collect();
        ids.push(core.create_download(req).await.unwrap());
    }
    let found = core.search(SearchQuery { tags: vec!["WORK".into()], ..Default::default() }, None).await.unwrap();
    assert_eq!(found.ids.len(), 2);
    let found = core.search(SearchQuery { domain: Some("example.com".into()), text: Some("q3".into()), ..Default::default() }, None).await.unwrap();
    assert_eq!(found.ids, vec![ids[0]]);
    let grouped = core.search(SearchQuery::default(), Some(GroupBy::Domain)).await.unwrap();
    assert_eq!(grouped.groups.len(), 3);

    core.set_tags(&[ids[1]], vec!["watch later".into()], vec![]).await.unwrap();
    core.set_tags(&[ids[2]], vec![], vec!["later".into()]).await.unwrap();
    assert_eq!(core.get_download(ids[1]).await.unwrap().summary.tags, vec!["watch later".to_string()]);
    assert_eq!(core.get_download(ids[2]).await.unwrap().summary.tags, vec!["work".to_string()]);
    let id_filter = core.save_filter(None, "Work", SearchQuery { tags: vec!["work".into()], ..Default::default() }, Some(GroupBy::Domain)).await.unwrap();

    core.shutdown().await.unwrap();
    let core = start(&dir.0).await;
    assert_eq!(core.get_download(ids[1]).await.unwrap().summary.tags, vec!["watch later".to_string()], "tags survive a restart");
    assert_eq!(core.saved_filters().await[0].id, id_filter);
    // An unknown id is refused, and nothing is half-applied.
    assert!(core.set_tags(&[ids[0], DownloadId(999)], vec!["x".into()], vec![]).await.is_err());
    assert_eq!(core.get_download(ids[0]).await.unwrap().summary.tags, vec!["work".to_string()]);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_leaves_its_history_in_the_record_the_journal_and_the_analytics() {
    let dir = scratch("history");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    // The observer runs in its own time; give it a moment.
    eventually!(core.analytics(1).await.completed == 1);
    let d = core.get_download(id).await.unwrap();
    let states: Vec<DownloadState> = d.history.iter().map(|h| h.state).collect();
    assert_eq!(states.first(), Some(&DownloadState::Queued));
    assert!(states.iter().any(|s| matches!(s, DownloadState::Probing | DownloadState::Downloading)), "{states:?}");
    assert_eq!(states.last(), Some(&DownloadState::Completed));
    assert!(d.started_at_unix.is_some());

    let events = core.journal(JournalQuery { download: Some(id.0), ..Default::default() }).await;
    let kinds: Vec<EventKind> = events.iter().rev().map(|e| e.kind).collect();
    assert_eq!(kinds.first(), Some(&EventKind::Created));
    assert!(kinds.contains(&EventKind::Started));
    assert_eq!(kinds.last(), Some(&EventKind::Completed));
    assert!(events.windows(2).all(|w| w[0].seq > w[1].seq), "newest first, strictly ordered");

    let a = core.analytics(1).await;
    assert_eq!(a.completed, 1);
    assert_eq!(a.bytes, 256 * 1024);
    assert_eq!(a.top_domains[0].domain, "127.0.0.1");

    // Everything is still there after a restart, and the journal goes on.
    let last = events[0].seq;
    core.shutdown().await.unwrap();
    let core = start(&dir.0).await;
    assert_eq!(core.get_download(id).await.unwrap().history.len(), d.history.len());
    assert_eq!(core.analytics(1).await.completed, 1, "the roll-up outlives a restart");
    core.remove(id, false).await.unwrap();
    // The observer records events in its own time.
    let deadline = Instant::now() + Duration::from_secs(5);
    let removed = loop {
        let newest = core.journal(JournalQuery { download: Some(id.0), limit: Some(1), ..Default::default() }).await;
        if newest[0].kind == EventKind::Removed {
            break newest;
        }
        assert!(Instant::now() < deadline, "the removal was never recorded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(removed[0].seq > last);
    assert_eq!(core.analytics(1).await.completed, 1, "removing a download never rewrites history");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_are_counted_retries_are_kept_and_advice_says_what_to_do() {
    let dir = scratch("advice");
    let mut gone = Behaviour::serving(Behaviour::pseudo_random(1024));
    gone.force_status = Some(404);
    let gone = TestOrigin::start(gone).await.unwrap();
    let mut busy = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    busy.force_status = Some(503);
    let busy = TestOrigin::start(busy).await.unwrap();
    let core = start(&dir.0).await;

    let lost = core.create_download(CreateDownloadRequest::new(gone.file_url(), "")).await.unwrap();
    until(&core, lost, |s| s == DownloadState::Failed).await;
    let advice = core.get_download(lost).await.unwrap().advice.unwrap();
    assert_eq!(advice.situation, voltget_app_api::advice::Situation::SourceGone);
    assert_eq!(advice.action, Some(voltget_app_api::advice::RecoveryAction::AddSource));

    // A server that keeps failing is retried, and each retry is kept.
    let flaky = core.create_download(CreateDownloadRequest::new(busy.file_url(), "")).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while core.get_download(flaky).await.unwrap().retries.len() < 2 {
        assert!(Instant::now() < deadline, "no retries were recorded");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let d = core.get_download(flaky).await.unwrap();
    assert!(d.retries.iter().all(|r| r.code == voltget_app_api::ErrorCode::HttpServerError));
    busy.set(|b| b.force_status = None);
    until(&core, flaky, |s| s == DownloadState::Completed).await;

    eventually!({ let a = core.analytics(1).await; a.completed == 1 && a.failed == 1 });
    let a = core.analytics(1).await;
    assert_eq!((a.completed, a.failed), (1, 1));
    assert_eq!(a.top_failures[0].0, "http_not_found");
    assert!(a.most_retried.iter().any(|v| v.id == flaky.0 && v.value >= 2));

    // Paused with progress: resume.
    let paused = core
        .create_download(CreateDownloadRequest { start_immediately: false, ..CreateDownloadRequest::new(busy.file_url(), "") })
        .await
        .unwrap();
    core.pause(paused).await.unwrap();
    let a = core.advice(paused).await.unwrap();
    assert_eq!(a.situation, voltget_app_api::advice::Situation::Paused);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicates_are_classified_before_anything_is_added() {
    let dir = scratch("dups");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let core = start(&dir.0).await;
    let done = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until(&core, done, |s| s == DownloadState::Completed).await;
    let sha = core.get_download(done).await.unwrap().sha256;
    let found = core.duplicates_of(&origin.file_url(), None, None, None).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, DuplicateKind::SameRequest);
    if let Some(sha) = sha {
        let found = core.duplicates_of("https://elsewhere.example.invalid/x.bin", None, None, Some(&sha)).await;
        assert_eq!(found[0].kind, DuplicateKind::ExactVerifiedDuplicate);
    }
    let waiting = core
        .create_download(CreateDownloadRequest { start_immediately: false, ..CreateDownloadRequest::new("https://example.invalid/big.iso", "") })
        .await
        .unwrap();
    let found = core.duplicates_of("https://EXAMPLE.invalid/big.iso#part", None, None, None).await;
    assert_eq!(found[0].id, waiting.0);
    assert_eq!(found[0].kind, DuplicateKind::UnfinishedCounterpart);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_imports_elsewhere_without_a_secret_and_with_its_rules_off() {
    let a_dir = scratch("export-a");
    let b_dir = scratch("export-b");
    let a = start(&a_dir.0).await;
    let mut req = CreateDownloadRequest::new("https://example.invalid/private/report.pdf", "");
    req.start_immediately = false;
    req.tags = vec!["work".into()];
    req.cookie = Some("session=supersecret".into());
    a.create_download(req).await.unwrap();
    a.add_rule(rule("pdfs", 1, vec![Condition::Extension { values: vec!["pdf".into()] }], vec![Action::AddTag { value: "docs".into() }])).await.unwrap();
    let doc = a.export().await;
    let bytes = serde_json::to_vec(&doc).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("supersecret"), "no secret in an export");
    assert!(doc.downloads[0].had_credentials);
    a.shutdown().await.unwrap();

    let b = start(&b_dir.0).await;
    let plan = b.plan_import(&bytes).await.unwrap();
    assert_eq!(plan.new.len(), 1);
    assert!(b.snapshot().await.downloads.is_empty(), "planning adds nothing");
    let report = b.import(&bytes).await.unwrap();
    assert_eq!((report.created.len(), report.rules), (1, 1));
    let d = b.get_download(report.created[0]).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Queued);
    assert!(d.summary.tags.contains(&"work".to_string()));
    assert!(!b.rules().await[0].enabled, "an imported rule waits to be read");
    // Importing again adds nothing.
    assert_eq!(b.import(&bytes).await.unwrap().created.len(), 0);
    b.shutdown().await.unwrap();
}

/// Off Windows, what a desktop runs or reads at sign-in is a hidden folder or
/// a hidden file in the home folder: an export made elsewhere puts nothing
/// there, while an ordinary folder it names is still used.
#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_from_elsewhere_puts_nothing_where_a_desktop_would_run_it() {
    let a_dir = scratch("hidden-a");
    let b_dir = scratch("hidden-b");
    let a = start(&a_dir.0).await;
    for n in ["update.desktop", "profile", "notes.txt", "cwd.desktop"] {
        let mut req = CreateDownloadRequest::new(format!("https://example.invalid/{n}"), "");
        req.start_immediately = false;
        a.create_download(req).await.unwrap();
    }
    let mut doc = a.export().await;
    a.shutdown().await.unwrap();
    let home = b_dir.0.join("home");
    let fine = home.join("Videos");
    let at = |n: &str| doc.downloads.iter().position(|d| d.url.ends_with(n)).unwrap();
    let (auto, prof, notes, cwd) = (at("update.desktop"), at("profile"), at("notes.txt"), at("cwd.desktop"));
    doc.downloads[auto].folder = home.join(".config/autostart").to_string_lossy().into_owned();
    doc.downloads[prof].folder = home.to_string_lossy().into_owned();
    doc.downloads[prof].file_name = ".xprofile".into();
    doc.downloads[notes].folder = fine.to_string_lossy().into_owned();
    doc.downloads[cwd].folder = "/proc/self/cwd/.config/autostart".into();
    let bytes = serde_json::to_vec(&doc).unwrap();

    let b = start(&b_dir.0).await;
    let report = b.import(&bytes).await.unwrap();
    assert_eq!((report.created.len(), report.failed), (4, 0));
    let downloads = b.snapshot().await.downloads;
    let of = |n: &str| downloads.iter().find(|d| d.url.ends_with(n)).unwrap().clone();
    let own = b_dir.0.join("downloads");
    assert_eq!(Path::new(&of("update.desktop").destination), own.join("update.desktop"));
    assert_eq!(Path::new(&of("cwd.desktop").destination), own.join("cwd.desktop"));
    assert_eq!(Path::new(&of("profile").destination), home.join("_xprofile"), "the folder is an ordinary one; the name is no longer hidden");
    assert_eq!(Path::new(&of("notes.txt").destination), fine.join("notes.txt"));
    for d in &downloads {
        assert!(!Path::new(&d.destination).components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')), "{}", d.destination);
        assert_ne!(d.state, DownloadState::Downloading);
    }
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backup_restores_at_the_next_start_and_the_old_state_is_kept_aside() {
    let dir = scratch("backup");
    let core = start(&dir.0).await;
    let mut ids = Vec::new();
    for n in ["one.bin", "two.bin"] {
        let mut req = CreateDownloadRequest::new(format!("https://example.invalid/{n}"), "");
        req.start_immediately = false;
        req.cookie = Some("session=supersecret".into());
        ids.push(core.create_download(req).await.unwrap());
    }
    let backup = core.backup(false, serde_json::json!({ "language": "ar" })).await.unwrap();
    assert!(!String::from_utf8_lossy(&backup).contains("sealed_cookie"), "no credentials unless asked for");
    // Change things after the backup.
    core.remove(ids[1], false).await.unwrap();
    let mut req = CreateDownloadRequest::new("https://example.invalid/three.bin", "");
    req.start_immediately = false;
    core.create_download(req).await.unwrap();

    // A bad backup is refused and nothing is staged.
    assert!(core.stage_restore(b"{\"format\":\"nope\"}").await.is_err());
    let plan = core.plan_restore(&backup).await.unwrap();
    assert_eq!((plan.downloads_now, plan.downloads_in_backup, plan.unreadable_downloads), (2, 2, 0));
    core.stage_restore(&backup).await.unwrap();
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    let applied = core.restore_applied().expect("the staged restore was applied");
    assert!(std::path::Path::new(applied.previous_store.as_deref().unwrap()).exists(), "the old store is kept aside");
    let names: Vec<String> = core.snapshot().await.downloads.iter().map(|d| d.file_name.clone()).collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"two.bin".to_string()) && !names.contains(&"three.bin".to_string()));
    assert!(dir.0.join("state").join("ui-restored.json").exists());
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checksums_in_every_algorithm_decide_whether_a_file_is_finished() {
    use sha2::Digest;
    use voltget_app_api::{ChecksumAlgorithm, ChecksumSpec, ChecksumTrust};
    let dir = scratch("checksum");
    let body = Behaviour::pseudo_random(300 * 1024);
    let sha512 = hex::encode(sha2::Sha512::digest(&body));
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let core = start(&dir.0).await;

    let mut good = CreateDownloadRequest::new(origin.file_url(), "");
    good.file_name = Some("good.bin".into());
    good.checksum = Some(ChecksumSpec { algorithm: ChecksumAlgorithm::Sha512, value: sha512.to_uppercase(), trust: ChecksumTrust::User });
    let id = core.create_download(good).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    eventually!(core.get_download(id).await.unwrap().checksum.unwrap().verified.is_some());
    let c = core.get_download(id).await.unwrap().checksum.unwrap();
    assert_eq!(c.verified, Some(true));
    assert_eq!(c.spec.value, sha512, "stored lower case");

    // A wrong MD5: never completed, the part file kept, the verdict recorded.
    let mut bad = CreateDownloadRequest::new(origin.file_url(), "");
    bad.file_name = Some("bad.bin".into());
    bad.checksum = Some(ChecksumSpec { algorithm: ChecksumAlgorithm::Md5, value: "0".repeat(32), trust: ChecksumTrust::User });
    let bad = core.create_download(bad).await.unwrap();
    until(&core, bad, |s| s == DownloadState::Failed).await;
    eventually!(core.get_download(bad).await.unwrap().checksum.unwrap().verified.is_some());
    let d = core.get_download(bad).await.unwrap();
    assert_eq!(d.summary.error.as_ref().unwrap().code, voltget_app_api::ErrorCode::IntegrityMismatch);
    let c = d.checksum.unwrap();
    assert_eq!(c.verified, Some(false));
    assert_eq!(c.actual.as_ref().map(String::len), Some(32), "what it hashed to is kept");
    assert!(!Path::new(&d.summary.destination).exists(), "a file that failed its checksum never takes its name");
    assert_eq!(d.advice.unwrap().situation, voltget_app_api::advice::Situation::IntegrityFailed);

    // Malformed, or for a transfer a checksum does not apply to: refused.
    let mut short = CreateDownloadRequest::new(origin.file_url(), "");
    short.checksum = Some(ChecksumSpec { algorithm: ChecksumAlgorithm::Sha256, value: "abc".into(), trust: ChecksumTrust::User });
    assert!(core.create_download(short).await.is_err());
    let mut stream = CreateDownloadRequest::new(origin.file_url(), "");
    stream.media = Some(voltget_app_api::MediaRequest::new(voltget_app_api::MediaKind::Stream, voltget_media::Quality::Best));
    stream.checksum = Some(ChecksumSpec { algorithm: ChecksumAlgorithm::Sha256, value: "a".repeat(64), trust: ChecksumTrust::User });
    assert!(core.create_download(stream).await.is_err());
    core.shutdown().await.unwrap();
}

/// What the primary serves, over all its connections together, before it
/// goes: half the 4 MiB file. A mirror that resumes then sends the other half
/// plus what proving it costs (compared samples, the end game's duplicate
/// tail requests: about half a MiB), which stays clearly below the whole file
/// that a mirror starting over would send.
const PRIMARY_SERVES: u64 = 2 * 1024 * 1024;

/// A primary that serves the first part of the file and then says it is
/// gone (404), and a download of it with `mirror` as a second address.
///
/// The origin itself counts what it sends: every connection draws from one
/// budget, the ones still sending are cut when it runs out, and only 404
/// follows. A 404 set from outside once the client had seen half a MiB
/// reached only new requests, so the connections already open could carry
/// the whole file and the download ended on the primary.
async fn failing_primary(body: &bytes::Bytes) -> TestOrigin {
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(1024 * 1024);
    b.gone_after_bytes = Some(PRIMARY_SERVES);
    TestOrigin::start(b).await.unwrap()
}

fn sent(o: &TestOrigin) -> u64 {
    o.stats().lives().iter().map(|l| l.sent).sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_moves_to_a_mirror_proven_by_its_validator_and_keeps_what_it_had() {
    use sha2::Digest;
    let dir = scratch("failover");
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let primary = failing_primary(&body).await;
    let mirror = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(primary.file_url(), "");
    req.mirrors = vec![mirror.file_url()];
    let id = core.create_download(req).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;

    let d = core.get_download(id).await.unwrap();
    let s = d.sources.unwrap();
    assert_eq!(s.active, 1, "on the mirror");
    assert_eq!(s.switches[0].because, Some(voltget_app_api::ErrorCode::HttpNotFound));
    assert!(s.switches[0].resumed);
    assert_eq!(s.list[1].compatibility, voltget_app_api::sources::Compatibility::SameByValidator);
    assert!(sent(&mirror) < body.len() as u64, "the mirror sent only what was missing: {} of {}", sent(&mirror), body.len());
    let file = std::fs::read(&d.summary.destination).unwrap();
    assert_eq!(hex::encode(sha2::Sha256::digest(&file)), hex::encode(sha2::Sha256::digest(&body)));
    let moved = core.journal(JournalQuery { download: Some(id.0), kinds: vec![EventKind::SourceChanged], ..Default::default() }).await;
    assert_eq!(moved.len(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_with_another_tag_but_the_same_bytes_is_proven_by_its_content_and_resumes() {
    use sha2::Digest;
    let dir = scratch("fingerprint");
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let primary = failing_primary(&body).await;
    let mut m = Behaviour::serving(body.clone());
    m.etag = Some("\"another-server\"".into());
    m.last_modified = None;
    let mirror = TestOrigin::start(m).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(primary.file_url(), "");
    req.mirrors = vec![mirror.file_url()];
    let id = core.create_download(req).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    // What each source delivered is credited by the observer, after the state.
    eventually!(core.get_download(id).await.unwrap().sources.unwrap().list[1].last_success_unix.is_some());
    let d = core.get_download(id).await.unwrap();
    let s = d.sources.unwrap();
    assert_eq!(s.active, 1, "on the mirror");
    assert_eq!(s.list[1].compatibility, voltget_app_api::sources::Compatibility::SameByFingerprint);
    assert!(s.switches[0].resumed, "kept what the first source wrote");
    assert!(sent(&mirror) < body.len() as u64, "the mirror sent less than the file: {}", sent(&mirror));
    let seen = s.list[1].seen.clone().expect("what the mirror was seen to be is kept");
    assert_eq!(seen.size, Some(body.len() as u64));
    // Each source is credited with what it delivered.
    assert!(s.list[0].bytes_delivered > 0 && s.list[1].bytes_delivered > 0);
    assert_eq!(s.list[0].bytes_delivered + s.list[1].bytes_delivered, body.len() as u64);
    let file = std::fs::read(&d.summary.destination).unwrap();
    assert_eq!(hex::encode(sha2::Sha256::digest(&file)), hex::encode(sha2::Sha256::digest(&body)));
    core.shutdown().await.unwrap();
}

/// Until the second source's comparison comes to `want`, however long that
/// takes here; what the Core then does with it is the test's to watch.
async fn compared(core: &VoltGetCore, id: DownloadId, want: voltget_app_api::sources::Compatibility) {
    let by = Instant::now() + Duration::from_secs(60);
    loop {
        let now = core.get_download(id).await.unwrap().sources.map(|s| s.list[1].compatibility);
        if now == Some(want) {
            return;
        }
        assert!(Instant::now() < by, "the mirror was found {now:?}, not {want:?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_of_the_same_size_with_other_bytes_is_a_different_file_and_never_used() {
    let dir = scratch("otherbytes");
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let primary = failing_primary(&body).await;
    // Same name and size, other content: another build of "the same" file.
    let mut other = body.to_vec();
    for b in other.iter_mut() {
        *b = b.wrapping_add(1);
    }
    let mut m = Behaviour::serving(other);
    m.etag = Some("\"another-server\"".into());
    let mirror = TestOrigin::start(m).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(primary.file_url(), "");
    req.mirrors = vec![mirror.file_url()];
    let id = core.create_download(req).await.unwrap();
    until(&core, id, |s| s == DownloadState::Failed).await;
    compared(&core, id, voltget_app_api::sources::Compatibility::Different).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Failed, "never moved to a different file");
    let s = d.sources.unwrap();
    assert_eq!(s.active, 0);
    assert_eq!(s.list[1].compatibility, voltget_app_api::sources::Compatibility::Different);
    // Looked at: the one-byte probe and at most the compared samples.
    assert!(sent(&mirror) <= 1 + 4 * 64 * 1024, "{} bytes taken from it", sent(&mirror));
    assert!(core.use_source(id, 1, true).await.is_err(), "a different file is refused even from the start");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_that_cannot_be_compared_is_never_used_by_itself() {
    use sha2::Digest;
    let dir = scratch("unproven");
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let primary = failing_primary(&body).await;
    // No ranges: nothing can be compared, so nothing proves it.
    let mut m = Behaviour::serving(body.clone());
    m.etag = Some("\"another-server\"".into());
    m.last_modified = None;
    m.support_ranges = false;
    let mirror = TestOrigin::start(m).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(primary.file_url(), "");
    req.mirrors = vec![mirror.file_url()];
    let id = core.create_download(req).await.unwrap();
    until(&core, id, |s| s == DownloadState::Failed).await;
    compared(&core, id, voltget_app_api::sources::Compatibility::Unproven).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Failed, "not moved to an unproven mirror");
    let s = d.sources.unwrap();
    assert_eq!(s.active, 0);
    assert_eq!(s.list[1].compatibility, voltget_app_api::sources::Compatibility::Unproven);
    // The user can choose it, from the start only.
    assert!(core.use_source(id, 1, false).await.is_err());
    core.use_source(id, 1, true).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert!(!d.sources.unwrap().switches[0].resumed);
    let file = std::fs::read(&d.summary.destination).unwrap();
    assert_eq!(hex::encode(sha2::Sha256::digest(&file)), hex::encode(sha2::Sha256::digest(&body)));
    core.shutdown().await.unwrap();
}

/// A mirror behind a login of its own: the login written into its address
/// is taken out (the address is kept without it, the password sealed), used
/// for that mirror only, and the original site's cookie never goes there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_signs_in_with_its_own_login_and_never_gets_the_first_sites() {
    use sha2::Digest;
    let dir = scratch("mirrorlogin");
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let primary = failing_primary(&body).await;
    let mut m = Behaviour::serving(body.clone());
    m.require_login = Some(voltget_testserver::TestLogin::new("mirroruser", "m1rror-pass", voltget_testserver::LoginScheme::Basic));
    m.forbid_cookie_containing = Some("first-site".into());
    let mirror = TestOrigin::start(m).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(primary.file_url(), "");
    req.cookie = Some("session=first-site-secret".into());
    let with_login = mirror.file_url().replacen("http://", "http://mirroruser:m1rror-pass@", 1);
    req.mirrors = vec![with_login];
    let id = core.create_download(req).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    let s = d.sources.unwrap();
    assert_eq!(s.active, 1);
    assert!(!s.list[1].url.contains("m1rror-pass") && !s.list[1].url.contains("mirroruser"), "the address is kept without its login: {}", s.list[1].url);
    assert!(mirror.stats().login.admitted.load(std::sync::atomic::Ordering::Relaxed) > 0, "the mirror admitted its own login");
    let file = std::fs::read(&d.summary.destination).unwrap();
    assert_eq!(hex::encode(sha2::Sha256::digest(&file)), hex::encode(sha2::Sha256::digest(&body)));
    core.shutdown().await.unwrap();
    // Nothing of the mirror's password in the store in plain text.
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains("m1rror-pass"));
    // ...and it comes back sealed after a restart.
    let core = start(&dir.0).await;
    assert!(core.get_download(id).await.unwrap().sources.unwrap().list[1].url == s.list[1].url);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checksum_the_user_gave_vouches_for_a_mirror_and_checks_the_result() {
    use sha2::Digest;
    let dir = scratch("vouched");
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let primary = failing_primary(&body).await;
    let mut m = Behaviour::serving(body.clone());
    m.etag = Some("\"another-server\"".into());
    let mirror = TestOrigin::start(m).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(primary.file_url(), "");
    req.mirrors = vec![mirror.file_url()];
    req.expected_sha256 = Some(hex::encode(sha2::Sha256::digest(&body)));
    let id = core.create_download(req).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    eventually!(core.get_download(id).await.unwrap().checksum.unwrap().verified.is_some());
    let d = core.get_download(id).await.unwrap();
    let s = d.sources.unwrap();
    // The checksum vouches for the mirror: it either fed the file beside the
    // first address and carried it on when that went away (MP3 Phase F, one
    // session), or the download failed over to it and resumed. Either way the
    // mirror is the same file by checksum, carried part of it, and nothing
    // was started over.
    assert_eq!(s.list[1].compatibility, voltget_app_api::sources::Compatibility::SameByChecksum);
    assert!(s.active == 0 || s.switches[0].resumed, "fed at once, or failed over and resumed: {s:?}");
    assert!(s.list[1].bytes_delivered > 0, "the mirror is credited");
    assert!(sent(&mirror) < body.len() as u64, "resumed, not started over");
    assert_eq!(d.checksum.unwrap().verified, Some(true));
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_security_center_gathers_what_voltget_already_knows() {
    use voltget_app_api::{ChecksumAlgorithm, ChecksumSpec, ChecksumTrust};
    let dir = scratch("security");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(32 * 1024));
    b.routes.push(voltget_testserver::Route::new("/invoice.pdf", "application/x-msdownload", Behaviour::pseudo_random(8 * 1024)));
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let disguised = core.create_download(CreateDownloadRequest::new(origin.url("/invoice.pdf"), "")).await.unwrap();
    until(&core, disguised, |s| s == DownloadState::Completed).await;
    let mut bad = CreateDownloadRequest::new(origin.file_url(), "");
    bad.checksum = Some(ChecksumSpec { algorithm: ChecksumAlgorithm::Sha256, value: "0".repeat(64), trust: ChecksumTrust::User });
    let bad = core.create_download(bad).await.unwrap();
    until(&core, bad, |s| s == DownloadState::Failed).await;
    eventually!(core.security_overview().await.checksum_failures.len() == 1);
    let o = core.security_overview().await;
    assert_eq!(o.disguised.iter().map(|i| i.id).collect::<Vec<_>>(), vec![disguised.0]);
    assert_eq!(o.checksum_failures[0].id, bad.0);
    // The mark of the web is Windows' own: elsewhere none is looked for.
    assert_eq!(o.marks_checked >= 1, cfg!(windows), "{}", o.marks_checked);
    assert!(o.unmarked.is_empty(), "every finished file carries the mark of the web: {:?}", o.unmarked);
    assert!(o.recent.iter().any(|e| e.kind == EventKind::VerificationFailed && e.download == Some(bad.0)));
    core.shutdown().await.unwrap();
}

/// SEC-01: a backup another Windows account made is untrusted input. Its
/// download records may name an "extracted archive" waiting to be deleted,
/// a staging folder and watch versions anywhere on this computer; restoring
/// it must never make this VoltGet delete those files. A dummy file only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_backup_cannot_make_voltget_delete_a_file_it_names() {
    let dir = scratch("foreign-restore");
    let elsewhere = dir.0.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let victim = elsewhere.join("victim.txt");
    std::fs::write(&victim, b"not VoltGet's to delete").unwrap();

    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new("https://example.invalid/game.zip", "");
    req.start_immediately = false;
    core.create_download(req).await.unwrap();
    let mut env: serde_json::Value = serde_json::from_slice(&core.backup(false, serde_json::json!({})).await.unwrap()).unwrap();
    // Made by someone else: no owner marker of this account.
    env["owner"] = serde_json::Value::Null;
    // Its file is the victim, in a folder a rule could use, so it is kept.
    let destination = victim.clone();
    let job = &mut env["store"]["jobs"][0];
    job["state"] = serde_json::json!("completed");
    job["destination"] = serde_json::json!(destination.to_string_lossy());
    job["archive"] = serde_json::json!({
        "state": "complete",
        "tasks": [{ "format": "zip", "volumes": [victim.to_string_lossy()], "stem": "game", "done": true }],
        "delete_pending": true
    });
    let bytes = serde_json::to_vec(&env).unwrap();
    let plan = core.stage_restore(&bytes).await.unwrap();
    assert_eq!(plan.downloads_in_backup, 1);
    core.shutdown().await.unwrap();

    // The restore is applied and what a pipeline left to remove is settled
    // before `start` returns.
    let core = start(&dir.0).await;
    assert!(core.restore_applied().is_some(), "the staged restore was applied");
    assert_eq!(core.snapshot().await.downloads.len(), 1);
    assert!(victim.exists(), "a foreign backup's archive record deleted a file outside the download");
    // Removing the restored download with its files keeps them too.
    let id = core.snapshot().await.downloads[0].id;
    core.remove(id, true).await.unwrap();
    assert!(victim.exists());
    core.shutdown().await.unwrap();
}

/// Audit run 3 (RC2 c374b0d0), lead
/// voltget-app-api/portable.rs:sanitise_restore/foreign-queued-retry-autostart.
/// A foreign backup's queued download that carries a due retry record must
/// not start by itself after the restore: the sanitiser promises nothing
/// starts. Two restored downloads differ only in that record; the one
/// without it is the control. A restored foreign download may not reach
/// this computer's own addresses (that guard is left as it is), so a start
/// shows as the run itself (Probing, an error, Failed), not as a request to
/// the origin. Written to fail on RC2 and pass once fixed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_backups_waiting_retry_never_starts_by_itself() {
    let dir = scratch("foreign-retry");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(8 * 1024))).await.unwrap();
    let core = start(&dir.0).await;
    let (with_retry, control) = (origin.url("/with-retry.bin"), origin.url("/control.bin"));
    for url in [&with_retry, &control] {
        let mut req = CreateDownloadRequest::new(url.clone(), "");
        req.start_immediately = false;
        core.create_download(req).await.unwrap();
    }
    let mut env: serde_json::Value = serde_json::from_slice(&core.backup(false, serde_json::json!({})).await.unwrap()).unwrap();
    // Made by someone else: no owner marker of this account.
    env["owner"] = serde_json::Value::Null;
    for job in env["store"]["jobs"].as_array_mut().unwrap() {
        job["state"] = serde_json::json!("queued");
        job["wanted"] = serde_json::json!(false);
        if job["request"]["url"] == serde_json::json!(with_retry) {
            job["retry"] = serde_json::json!({ "attempts": 1, "next_at_unix_ms": 1 });
        }
    }
    core.stage_restore(&serde_json::to_vec(&env).unwrap()).await.unwrap();
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    assert!(core.restore_applied().is_some(), "the staged restore was applied");
    let snapshot = core.snapshot().await;
    let id_of = |url: &str| snapshot.downloads.iter().find(|d| d.url == url).map(|d| d.id).expect("restored");
    let (a, b) = (id_of(&with_retry), id_of(&control));
    let first = core.get_download(a).await.unwrap().summary;
    // The test retry ticker runs every 50 ms: 1.5 s is 30 ticks.
    let deadline = Instant::now() + Duration::from_millis(1500);
    let (mut started_a, mut started_b) = (None, None);
    while Instant::now() < deadline && started_a.is_none() {
        for (id, slot) in [(a, &mut started_a), (b, &mut started_b)] {
            let s = core.get_download(id).await.unwrap().summary;
            let ran = matches!(s.state, DownloadState::Probing | DownloadState::Downloading | DownloadState::Verifying | DownloadState::Failed) || s.error.is_some();
            if ran && slot.is_none() {
                *slot = Some(format!("{:?} {:?}", s.state, s.error.map(|e| e.code)));
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let asked = origin.stats().requests().len();
    core.shutdown().await.unwrap();
    assert!(first.hold.is_none(), "precondition: the restored download has no hold ({:?})", first.hold);
    assert_eq!(started_b, None, "precondition: the control (no retry record) stays put");
    assert_eq!(asked, 0, "precondition: the guard on this computer's addresses still holds");
    assert_eq!(started_a, None, "the restored download with a retry record started with no click");
}

/// Audit run 3 (RC2 c374b0d0), lead
/// voltget-app-api/lib.rs:launch/foreign-superseded-cleared-before-write.
/// A foreign download whose destination names a file that was already
/// there, started once and failing before it wrote anything, must still
/// not make Remove and Delete delete that file. Dummy file only. Written to
/// fail on RC2 and pass once fixed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_download_that_never_wrote_cannot_delete_the_file_it_names() {
    let dir = scratch("foreign-superseded");
    let keep = dir.0.join("downloads").join("keep.txt");
    std::fs::write(&keep, b"the user's own file").unwrap();

    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new("https://example.invalid/keep.txt", "");
    req.start_immediately = false;
    core.create_download(req).await.unwrap();
    let mut env: serde_json::Value = serde_json::from_slice(&core.backup(false, serde_json::json!({})).await.unwrap()).unwrap();
    env["owner"] = serde_json::Value::Null;
    let job = &mut env["store"]["jobs"][0];
    job["state"] = serde_json::json!("failed");
    job["destination"] = serde_json::json!(keep.to_string_lossy());
    core.stage_restore(&serde_json::to_vec(&env).unwrap()).await.unwrap();
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    assert!(core.restore_applied().is_some(), "the staged restore was applied");
    let id = core.snapshot().await.downloads[0].id;
    // The user tries the restored download once; its address cannot be reached.
    core.resume(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Failed || s.error.is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "the run never ended: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.remove(id, true).await.unwrap();
    let survived = keep.exists();
    core.shutdown().await.unwrap();
    assert!(survived, "Remove and Delete deleted a file this computer's run never wrote");
}
