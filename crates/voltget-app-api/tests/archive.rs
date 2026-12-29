// SPDX-License-Identifier: AGPL-3.0-only
//! Extraction as a Core job: detected, queued, run, cancelled, restarted.
//!
//! Every test here drives a scripted engine rather than 7-Zip, on purpose.
//! What is under test is VoltGet's half — when extraction starts and when it
//! does not, what a restart makes of one that was running, where a password
//! goes and how long it stays, which slot an extraction occupies, and what
//! the download's own numbers do while it runs (nothing). None of that
//! should depend on a process being installed, and none of it should take
//! seconds to find out.
//!
//! The other half — that 7-Zip is driven correctly and that a real archive
//! comes out the way it went in — is `voltget-archive`'s own test suite,
//! against real 7-Zip and real archives.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{
    ArchiveConflict, ArchivePolicy, ArchiveSettings, ArchiveState, CoreConfig, CreateDownloadRequest, DownloadId,
    DownloadState, InterfaceSource, VoltGetCore,
};
use voltget_archive::testing::{FakeEngine, Item, Script};
use voltget_archive::{ArchiveEntry, ArchiveError, ArchiveInfo, Availability};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

// ── the harness ────────────────────────────────────────────────────────────

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(932),
        ipv6_if_index: 932,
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

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        // Not a plain `remove_dir_all`: a Core that is still finishing a save
        // holds its state file open, and one already under way recreates the
        // directory behind us. See `voltget_testserver::scratch`.
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "voltget-archive-core-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

struct Harness {
    core: VoltGetCore,
    engine: Arc<FakeEngine>,
    dir: PathBuf,
}

impl Harness {
    async fn new(tag: &'static str) -> (Harness, Scratch) {
        Self::scripted(tag, Script::ok()).await
    }

    async fn scripted(tag: &'static str, script: Script) -> (Harness, Scratch) {
        Self::with_engine(tag, Arc::new(FakeEngine::new(script))).await
    }

    /// For the tests that need the engine settled before the Core reads it:
    /// availability is asked once, at startup.
    async fn with_engine(tag: &'static str, engine: Arc<FakeEngine>) -> (Harness, Scratch) {
        let dir = scratch(tag);
        let core = start(&dir.0, engine.clone()).await;
        (Harness { core, engine, dir: dir.0.clone() }, dir)
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    /// Stop this Core before its folder is removed.
    ///
    /// A test that makes several in one `#[tokio::test]` shares one runtime,
    /// so a Core merely dropped leaves tasks that go on saving and recreate
    /// the folder behind the clean-up.
    async fn close(&self) {
        let _ = self.core.shutdown().await;
    }

    /// A download that has already finished, with `files` on disk under a
    /// folder of its own. Registered through the Core and then completed
    /// by hand, because what is under test is what happens *after* that.
    async fn finished(&self, name: &str, files: &[(&str, &[u8])]) -> DownloadId {
        let folder = self.downloads().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        for (relative, body) in files {
            let path = folder.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        self.core.complete_for_test(&folder).await
    }

    async fn state(&self, id: DownloadId) -> Option<ArchiveState> {
        self.core.get_download(id).await?.summary.archive.map(|a| a.state)
    }

    async fn until(&self, id: DownloadId, want: ArchiveState) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let now = self.state(id).await;
            if now == Some(want) {
                return;
            }
            if Instant::now() >= deadline {
                let details = self.core.get_download(id).await.unwrap().archive;
                let scans: Vec<_> = self.core.list_downloads().await.into_iter().map(|d| (d.id, d.state, d.scan.map(|s| (s.state, s.fault)))).collect();
                panic!("never reached {want:?}: {details:?} after {} runs; scans {scans:?}", self.engine.extracts());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn start(dir: &Path, engine: Arc<FakeEngine>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(30);
    cfg.schedule_ticks = false;
    cfg.archive_engine = Some(engine);
    VoltGetCore::start(cfg).await.unwrap()
}

async fn set_policy(core: &VoltGetCore, policy: ArchivePolicy) {
    core.set_archive_settings(ArchiveSettings { policy, concurrency: 1, ..Default::default() })
        .await
        .unwrap();
}

/// A ZIP whose bytes are real, so detection has something to sniff.
fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    voltget_archive::testing::zip(&entries.iter().map(|(p, b)| Item::file(p, b)).collect::<Vec<_>>())
}

fn listing(paths: &[&str]) -> ArchiveInfo {
    ArchiveInfo {
        entries: paths
            .iter()
            .map(|p| ArchiveEntry { path: (*p).into(), is_dir: false, is_link: false, size: 16, encrypted: false })
            .collect(),
        ..ArchiveInfo::default()
    }
}

// ── detection ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_finished_download_that_holds_an_archive_says_so_and_one_that_does_not_says_nothing() {
    let (h, _dir) = Harness::new("detect").await;
    set_policy(&h.core, ArchivePolicy::Ask).await;

    let archive = h.finished("With", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    let details = h.core.get_download(archive).await.unwrap().archive.expect("an archive was found");
    assert_eq!(details.state, ArchiveState::Pending);
    assert_eq!(details.tasks.len(), 1);
    assert_eq!(details.tasks[0].name, "Release.zip");
    assert_eq!(details.tasks[0].format, "ZIP");
    assert_eq!(details.tasks[0].volumes, 1);

    let plain = h.finished("Without", &[("Movie.mkv", b"not an archive"), ("readme.txt", b"hello")]).await;
    assert!(h.core.get_download(plain).await.unwrap().archive.is_none());
    assert_eq!(h.engine.extracts(), 0, "Ask extracts nothing on its own");
}

#[tokio::test]
async fn a_torrents_multipart_set_is_one_task_and_its_other_files_are_left_alone() {
    let (h, _dir) = Harness::new("multipart").await;
    set_policy(&h.core, ArchivePolicy::Ask).await;

    let rar = b"Rar!\x1a\x07\x01\x00 and then some bytes";
    let id = h
        .finished(
            "Game",
            &[
                ("Game.part1.rar", rar),
                ("Game.part2.rar", rar),
                ("Game.part3.rar", rar),
                ("readme.nfo", b"nothing to see"),
                ("extras/cover.jpg", b"\xff\xd8\xff\xe0 jpeg"),
            ],
        )
        .await;

    let details = h.core.get_download(id).await.unwrap().archive.expect("found");
    assert_eq!(details.tasks.len(), 1, "three parts are one extraction, not three");
    assert_eq!(details.tasks[0].volumes, 3);
    assert_eq!(details.tasks[0].name, "Game.part1.rar");
    assert_eq!(details.tasks[0].format, "RAR");
}

#[tokio::test]
async fn a_set_whose_other_parts_are_still_downloading_waits_for_them() {
    // Found by running it: six parts of a RAR are six downloads, and the one
    // holding the archive finishes first. Extracting then reads files another
    // download is still writing — 7-Zip refuses with "the process cannot
    // access the file", and a set that got past that would be extracted from
    // a hole.
    let (h, _dir) = Harness::new("volumes").await;
    set_policy(&h.core, ArchivePolicy::Auto).await;

    let folder = h.downloads().join("Game");
    std::fs::create_dir_all(&folder).unwrap();
    let rar = b"Rar!  bytes";
    // Part 2 is on disk but its download has not finished: the engine writes
    // straight to the destination, so a part that is still arriving is a
    // file that already exists.
    for n in 1..=3 {
        std::fs::write(folder.join(format!("Game.part{n}.rar")), rar).unwrap();
    }
    let second = h.core.hold_for_test(&folder.join("Game.part2.rar")).await;
    // Part 4 has not arrived at all yet, which is the harder case: there is
    // no file to compare against, only a download that is going to write one.
    let fourth = h.core.hold_for_test(&folder.join("Game.part4.rar")).await;

    let first = h.core.complete_for_test(&folder.join("Game.part1.rar")).await;
    let details = h.core.get_download(first).await.unwrap().archive.expect("found");
    assert_eq!(details.tasks.len(), 1, "one set, read from the folder rather than from the job");
    assert_eq!(details.tasks[0].volumes, 3, "including the parts this job never saw");

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.state(first).await, Some(ArchiveState::Pending), "it waits");
    assert_eq!(h.engine.extracts(), 0, "and nothing was read while a part was still being written");

    // One of them finishing is not enough while the other is still going.
    h.core.finish_held_for_test(second).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.state(first).await, Some(ArchiveState::Pending), "one still to come");

    // The last one is what starts it.
    std::fs::write(folder.join("Game.part4.rar"), rar).unwrap();
    h.core.finish_held_for_test(fourth).await;
    h.until(first, ArchiveState::Complete).await;
    assert_eq!(h.engine.extracts(), 1);
}

// ── policy ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_set_whose_later_parts_are_not_downloads_yet_tries_again_when_they_land() {
    // The case `volumes_settled` cannot see, and the one a real run found.
    // Six parts of a RAR are six downloads; the one holding the archive can
    // finish before the others have even been *added*, so there is no job
    // to wait for and nothing on disk to notice. The set is allowed to try,
    // the engine says a volume is missing, and that verdict is revisited
    // whenever anything else finishes.
    let (h, _dir) = Harness::scripted(
        "late-parts",
        Script { fail_with: Some(ArchiveError::MissingVolume("Game.part3.rar".into())), ..Script::ok() },
    )
    .await;
    set_policy(&h.core, ArchivePolicy::Auto).await;

    let rar = b"Rar!  and then some bytes";
    let id = h.finished("Game", &[("Game.part1.rar", rar), ("Game.part2.rar", rar)]).await;
    h.until(id, ArchiveState::Failed).await;
    let fault = h.core.get_download(id).await.unwrap().archive.unwrap().fault.expect("a fault");
    assert_eq!(fault.code, voltget_app_api::ArchiveFaultCode::MissingVolume);
    assert_eq!(fault.detail.as_deref(), Some("Game.part3.rar"));
    assert_eq!(h.engine.extracts(), 1);

    // The rest arrive. Nothing about this download changed; the folder did.
    let folder = h.downloads().join("Game");
    for name in ["Game.part3.rar", "Game.part4.rar"] {
        std::fs::write(folder.join(name), rar).unwrap();
    }
    h.engine.set_script(Script::ok());

    // Any completion pumps the queue, which is the trigger in the real app
    // too: the part that was missing is itself a download that finishes.
    let _other = h.finished("Elsewhere", &[("notes.txt", b"x")]).await;

    h.until(id, ArchiveState::Complete).await;
    let archive = h.core.get_download(id).await.unwrap().archive.unwrap();
    assert!(archive.fault.is_none(), "the stale fault is gone: {archive:?}");
    assert_eq!(archive.tasks.len(), 1, "still one logical archive");
    assert_eq!(archive.tasks[0].volumes, 4, "and it knows about the parts that turned up");
    assert_eq!(h.engine.extracts(), 2, "tried, waited, tried once more — not once per part");

    h.close().await;
}

#[tokio::test]
async fn off_and_ask_write_nothing_and_auto_writes_by_itself() {
    for (policy, expected) in [(ArchivePolicy::Off, 0), (ArchivePolicy::Ask, 0), (ArchivePolicy::Auto, 1)] {
        let (h, _dir) = Harness::new("policy").await;
        set_policy(&h.core, policy).await;
        let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
        if expected > 0 {
            h.until(id, ArchiveState::Complete).await;
        } else {
            // Long enough that an extraction would have happened.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(h.state(id).await, Some(ArchiveState::Pending), "{policy:?} waits");
        }
        assert_eq!(h.engine.extracts(), expected, "{policy:?}");
        h.close().await;
    }
}

#[tokio::test]
async fn off_still_recognises_an_archive_so_it_can_be_extracted_by_hand() {
    let (h, _dir) = Harness::new("manual").await;
    set_policy(&h.core, ArchivePolicy::Off).await;
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    assert_eq!(h.state(id).await, Some(ArchiveState::Pending));

    h.core.start_extraction(id, None).await.unwrap();
    h.until(id, ArchiveState::Complete).await;
    assert_eq!(h.engine.extracts(), 1);
}

#[tokio::test]
async fn the_default_settings_are_the_conservative_ones() {
    let (h, _dir) = Harness::new("defaults").await;
    let settings = h.core.settings().await.archive;
    assert_eq!(settings.policy, ArchivePolicy::Ask, "finishing a download never writes files unasked");
    assert_eq!(settings.conflict, ArchiveConflict::Rename, "and never replaces one");
    assert!(!settings.delete_after, "and never deletes one");
    assert_eq!(settings.concurrency, 1);
}

// ── running ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn extraction_leaves_the_downloads_own_numbers_exactly_where_they_were() {
    let (h, _dir) = Harness::scripted(
        "numbers",
        Script { steps: 6, step_ms: 30, ..Script::ok() },
    )
    .await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;

    let before = h.core.get_download(id).await.unwrap().summary;
    let mut saw_progress = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = h.core.get_download(id).await.unwrap().summary;
        // The download is finished and stays finished, whatever extraction
        // is doing. Nothing is ever added across the two.
        assert_eq!(s.state, DownloadState::Completed);
        assert_eq!(s.downloaded_bytes, before.downloaded_bytes);
        assert_eq!(s.total_bytes, before.total_bytes);
        let archive = s.archive.expect("an archive");
        assert!(archive.permille <= 1000, "extraction progress is its own scale");
        if archive.permille > 0 && archive.permille < 1000 {
            saw_progress = true;
        }
        if archive.state == ArchiveState::Complete {
            break;
        }
        assert!(Instant::now() < deadline, "extraction never finished");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(saw_progress, "the bar moved on its way");
}

#[tokio::test]
async fn what_was_extracted_lands_beside_the_archive_and_the_archive_stays() {
    let (h, _dir) = Harness::new("output").await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Complete).await;

    let folder = h.downloads().join("D");
    assert!(folder.join("Release.zip").is_file(), "the archive is never deleted by default");
    // The scripted engine writes `Release/a.txt` and `Release/b.bin`, which
    // is one root folder, so that folder is what appears.
    assert_eq!(std::fs::read(folder.join("Release").join("a.txt")).unwrap(), b"hello");
    assert!(folder.join("Release").join("b.bin").is_file());

    let details = h.core.get_download(id).await.unwrap().archive.unwrap();
    assert_eq!(details.output_dir.as_deref(), folder.join("Release").to_str());
    assert!(details.tasks[0].done);

    // No staging folder is left behind.
    let leftovers: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("vgextract"))
        .collect();
    assert!(leftovers.is_empty(), "staging was cleaned up: {leftovers:?}");
}

#[tokio::test]
async fn deleting_the_archive_afterwards_happens_only_when_asked_and_only_on_success() {
    // Off: the archive survives a success.
    let (h, _dir) = Harness::new("keep").await;
    h.core
        .set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, concurrency: 1, ..Default::default() })
        .await
        .unwrap();
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Complete).await;
    assert!(h.downloads().join("D").join("Release.zip").is_file());
    h.close().await;

    // On, and it fails: the archive still survives.
    let (h, _dir) = Harness::scripted(
        "delete-failed",
        Script { fail_with: Some(ArchiveError::Corrupt), ..Script::ok() },
    )
    .await;
    h.core
        .set_archive_settings(ArchiveSettings {
            policy: ArchivePolicy::Auto,
            delete_after: true,
            concurrency: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Failed).await;
    assert!(
        h.downloads().join("D").join("Release.zip").is_file(),
        "nothing is deleted after a failure"
    );
    h.close().await;

    // On, and it succeeds: now it goes, and every volume of it goes.
    let (h, _dir) = Harness::new("delete-ok").await;
    h.core
        .set_archive_settings(ArchiveSettings {
            policy: ArchivePolicy::Auto,
            delete_after: true,
            concurrency: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    let rar = b"Rar!\x1a\x07\x01\x00 bytes";
    let id = h
        .finished("G", &[("G.part1.rar", rar), ("G.part2.rar", rar), ("keep.txt", b"mine")])
        .await;
    h.until(id, ArchiveState::Complete).await;
    let folder = h.downloads().join("G");
    // Once the rest of the pipeline (the scan of what came out) has settled.
    let deadline = Instant::now() + Duration::from_secs(30);
    while folder.join("G.part1.rar").exists() {
        if Instant::now() >= deadline {
            // This Core scans with the machine's own Defender (no scanner is
            // scripted here): a verdict that is not clean keeps the archive,
            // by design. Say which it was.
            let d = h.core.get_download(id).await.unwrap();
            panic!("the archive was never deleted: archive {:?}, scan {:?}", d.archive, d.summary.scan);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!folder.join("G.part1.rar").exists(), "every volume of the set");
    assert!(!folder.join("G.part2.rar").exists());
    assert!(folder.join("keep.txt").is_file(), "and nothing that was not part of it");
}

// ── passwords ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_password_is_asked_for_checked_and_never_written_down() {
    let (h, _dir) = Harness::scripted(
        "password",
        Script { password: Some("open sesame".into()), ..Script::ok() },
    )
    .await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Locked.zip", &zip(&[("a.txt", b"x")]))]).await;

    // No password: a question, not a failure.
    h.until(id, ArchiveState::WaitingForPassword).await;
    let details = h.core.get_download(id).await.unwrap().archive.unwrap();
    assert_eq!(details.fault.map(|f| f.code), Some(voltget_app_api::ArchiveFaultCode::PasswordRequired));

    // A wrong one is a wrong password, not corruption.
    h.core.start_extraction(id, Some("guess".into())).await.unwrap();
    h.until(id, ArchiveState::WaitingForPassword).await;
    assert_eq!(
        h.core.get_download(id).await.unwrap().archive.unwrap().fault.map(|f| f.code),
        Some(voltget_app_api::ArchiveFaultCode::WrongPassword)
    );

    // The right one works.
    h.core.start_extraction(id, Some("open sesame".into())).await.unwrap();
    h.until(id, ArchiveState::Complete).await;
    assert!(h.engine.passwords().contains(&"open sesame".to_string()), "it reached the engine");

    // And is nowhere afterwards: not in the job store, not in a snapshot,
    // not in the settings, not in the details.
    let store = std::fs::read_to_string(h.dir.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains("open sesame"), "the job store has no password in it");
    assert!(!store.contains("guess"));
    let snapshot = serde_json::to_string(&h.core.snapshot().await).unwrap();
    assert!(!snapshot.contains("open sesame"));
    let details = serde_json::to_string(&h.core.get_download(id).await.unwrap()).unwrap();
    assert!(!details.contains("open sesame"));
}

// ── failures ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn each_kind_of_failure_arrives_as_itself() {
    use voltget_app_api::ArchiveFaultCode as C;
    let cases = [
        (ArchiveError::Corrupt, C::Corrupt, ArchiveState::Failed),
        (ArchiveError::NotAnArchive, C::NotAnArchive, ArchiveState::Failed),
        (ArchiveError::Unavailable, C::Unavailable, ArchiveState::Failed),
        (ArchiveError::MissingVolume("Game.part3.rar".into()), C::MissingVolume, ArchiveState::Failed),
        (ArchiveError::AccessDenied, C::AccessDenied, ArchiveState::Failed),
        (ArchiveError::NotEnoughSpace { needed: 10, free: 1 }, C::NotEnoughSpace, ArchiveState::Failed),
        (ArchiveError::PasswordRequired, C::PasswordRequired, ArchiveState::WaitingForPassword),
    ];
    for (error, code, state) in cases {
        let (h, _dir) = Harness::scripted("faults", Script { fail_with: Some(error.clone()), ..Script::ok() }).await;
        set_policy(&h.core, ArchivePolicy::Auto).await;
        let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
        h.until(id, state).await;
        let fault = h.core.get_download(id).await.unwrap().archive.unwrap().fault.expect("a fault");
        assert_eq!(fault.code, code, "{error:?}");
        if code == C::MissingVolume {
            assert_eq!(fault.detail.as_deref(), Some("Game.part3.rar"));
        }
        if code == C::NotEnoughSpace {
            assert_eq!((fault.value, fault.limit), (Some(10), Some(1)));
        }
        h.close().await;
    }
}

#[tokio::test]
async fn an_archive_that_would_write_outside_its_folder_is_refused_before_it_runs() {
    // The listing is the hostile part; the engine would happily extract it.
    let (h, _dir) = Harness::scripted(
        "traversal",
        Script {
            info: Ok(listing(&["ok.txt", r"..\..\escaped.txt"])),
            writes: vec![("ok.txt".into(), b"x".to_vec())],
            ..Script::default()
        },
    )
    .await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Evil.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Failed).await;

    assert_eq!(
        h.core.get_download(id).await.unwrap().archive.unwrap().fault.map(|f| f.code),
        Some(voltget_app_api::ArchiveFaultCode::UnsafeEntry)
    );
    assert_eq!(h.engine.extracts(), 0, "the engine was never asked to run it");
    assert!(!h.downloads().join("escaped.txt").exists());
    assert!(!h.downloads().join("D").join("ok.txt").exists(), "and nothing of it was written");
}

/// A bomb's listing: too many entries, too much in all, or too much per byte
/// in. Each is refused as itself, with its numbers, before the engine runs.
#[tokio::test]
async fn an_archive_over_a_limit_is_refused_as_that_limit_before_it_runs() {
    use voltget_app_api::ArchiveFaultCode as C;
    let entries = |n: usize, size: u64| ArchiveInfo {
        entries: (0..n).map(|i| ArchiveEntry { path: format!("f{i}"), is_dir: false, is_link: false, size, encrypted: false }).collect(),
        ..ArchiveInfo::default()
    };
    let big = vec![7u8; 2 * 1024 * 1024];
    let cases = [
        (entries(200_001, 0), C::TooManyEntries, Some(200_001), Some(200_000)),
        (entries(17, 4 << 30), C::TooLarge, Some(68 << 30), Some(64 << 30)),
        (entries(1, 8 << 30), C::Suspicious, None, None),
    ];
    for (info, code, value, limit) in cases {
        let (h, _dir) = Harness::scripted("limits", Script { info: Ok(info), ..Script::ok() }).await;
        set_policy(&h.core, ArchivePolicy::Auto).await;
        let id = h.finished("D", &[("Bomb.zip", &zip(&[("a.bin", &big)]))]).await;
        h.until(id, ArchiveState::Failed).await;
        let fault = h.core.get_download(id).await.unwrap().archive.unwrap().fault.expect("a fault");
        assert_eq!(fault.code, code);
        if value.is_some() {
            assert_eq!((fault.value, fault.limit), (value, limit), "{code:?}");
        } else {
            assert!(fault.value.is_some_and(|r| r > 1000), "{fault:?}");
        }
        assert_eq!(h.engine.extracts(), 0, "{code:?}: the engine was never asked to run it");
        h.close().await;
    }
}

#[tokio::test]
async fn a_failed_extraction_leaves_the_users_folder_as_it_was() {
    let (h, _dir) = Harness::scripted(
        "clean",
        Script { fail_with: Some(ArchiveError::Corrupt), steps: 2, ..Script::ok() },
    )
    .await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Failed).await;

    let names: Vec<String> = std::fs::read_dir(h.downloads().join("D"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["Release.zip".to_string()], "only what the download put there");
}

// ── cancellation ───────────────────────────────────────────────────────────

#[tokio::test]
async fn cancelling_an_extraction_stops_it_and_leaves_the_download_alone() {
    let (h, _dir) = Harness::scripted(
        "cancel",
        Script { steps: 40, step_ms: 50, ..Script::ok() },
    )
    .await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Extracting).await;

    h.core.cancel_extraction(id).await.unwrap();
    h.until(id, ArchiveState::Cancelled).await;

    let summary = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(summary.state, DownloadState::Completed, "the download is untouched");
    let folder = h.downloads().join("D");
    assert!(folder.join("Release.zip").is_file(), "and so is the archive");
    assert!(!folder.join("Release").exists(), "nothing half-extracted was left in place");
    let staging: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("vgextract"))
        .collect();
    assert!(staging.is_empty(), "and no staging folder: {staging:?}");

    // And it can be run again afterwards.
    h.engine.set_script(Script::ok());
    h.core.start_extraction(id, None).await.unwrap();
    h.until(id, ArchiveState::Complete).await;
}

#[tokio::test]
async fn a_cancel_that_arrives_too_late_does_not_undo_what_already_happened() {
    // Found by running it: a small archive can finish between the user
    // pressing Stop and the flag being read. The work is done and the files
    // are in place, so the state must say so.
    let (h, _dir) = Harness::new("late-cancel").await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Complete).await;

    h.core.cancel_extraction(id).await.unwrap();
    assert_eq!(h.state(id).await, Some(ArchiveState::Complete), "it finished, and it stays finished");
    assert!(h.downloads().join("D").join("Release").join("a.txt").is_file());
    h.close().await;

    // The same for one that failed: a cancel does not rewrite the reason.
    let (h, _dir) = Harness::scripted("late-cancel-failed", Script { fail_with: Some(ArchiveError::Corrupt), ..Script::ok() }).await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("D", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Failed).await;
    h.core.cancel_extraction(id).await.unwrap();
    assert_eq!(h.state(id).await, Some(ArchiveState::Failed));
    assert_eq!(
        h.core.get_download(id).await.unwrap().archive.unwrap().fault.map(|f| f.code),
        Some(voltget_app_api::ArchiveFaultCode::Corrupt),
        "and the fault is still the one that happened"
    );
}

// ── queueing ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_extraction_never_occupies_a_download_slot_and_waits_its_own_turn() {
    let (h, _dir) = Harness::scripted(
        "slots",
        Script { steps: 30, step_ms: 40, ..Script::ok() },
    )
    .await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let first = h.finished("A", &[("A.zip", &zip(&[("a.txt", b"x")]))]).await;
    let second = h.finished("B", &[("B.zip", &zip(&[("b.txt", b"x")]))]).await;

    h.until(first, ArchiveState::Extracting).await;
    assert_eq!(
        h.state(second).await,
        Some(ArchiveState::Pending),
        "one at a time, which is the conservative default"
    );

    // Meanwhile a real download still starts: extraction took none of its
    // slots, because they are not the same slots.
    let mut req = CreateDownloadRequest::new("https://127.0.0.1:9/never".to_string(), "");
    req.start_immediately = true;
    let live = h.core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let s = h.core.get_download(live).await.unwrap().summary.state;
        if s != DownloadState::Queued {
            break;
        }
        assert!(Instant::now() < deadline, "the download never left the queue");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    h.until(first, ArchiveState::Complete).await;
    h.until(second, ArchiveState::Complete).await;
}

#[tokio::test]
async fn several_archives_in_one_download_run_one_after_another_as_one_job() {
    let (h, _dir) = Harness::new("sequence").await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h
        .finished(
            "Two",
            &[("First.zip", &zip(&[("a.txt", b"x")])), ("Second.zip", &zip(&[("b.txt", b"y")]))],
        )
        .await;
    h.until(id, ArchiveState::Complete).await;

    let details = h.core.get_download(id).await.unwrap().archive.unwrap();
    assert_eq!(details.tasks.len(), 2);
    assert!(details.tasks.iter().all(|t| t.done));
    assert_eq!(details.permille, 1000);
    assert_eq!(h.engine.extracts(), 2, "two archives, two runs, one job");
}

// ── restart ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_restart_finds_an_interrupted_extraction_and_does_not_resume_it_unasked() {
    let dir = scratch("restart");
    let engine = Arc::new(FakeEngine::new(Script { steps: 200, step_ms: 50, ..Script::ok() }));
    let id;
    {
        let core = start(&dir.0, engine.clone()).await;
        core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, concurrency: 1, ..Default::default() })
            .await
            .unwrap();
        let folder = dir.0.join("downloads").join("D");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Release.zip"), zip(&[("a.txt", b"x")])).unwrap();
        id = core.complete_for_test(&folder).await;

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let s = core.get_download(id).await.unwrap().summary.archive.map(|a| a.state);
            if s == Some(ArchiveState::Extracting) {
                break;
            }
            assert!(Instant::now() < deadline, "it never started: {s:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Closing mid-extraction.
        core.shutdown().await.unwrap();
        drop(core);
    }

    let before = engine.extracts();
    let core = start(&dir.0, engine.clone()).await;
    let details = core.get_download(id).await.unwrap().archive.expect("still known");
    assert_eq!(details.state, ArchiveState::Interrupted, "not complete, and not failed either");
    assert_eq!(details.fault.map(|f| f.code), Some(voltget_app_api::ArchiveFaultCode::Interrupted));
    assert_eq!(details.permille, 0, "a percentage from a process that is gone is not a fact");

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(engine.extracts(), before, "a restart does not start it again on its own");
    assert!(
        !dir.0.join("downloads").join("D").join("Release").exists(),
        "and nothing of the interrupted attempt is in place"
    );

    // The user can, and it works.
    engine.set_script(Script::ok());
    core.start_extraction(id, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if core.get_download(id).await.unwrap().archive.unwrap().state == ArchiveState::Complete {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.shutdown().await.unwrap();
    drop(core);
    drop(dir);
}

#[tokio::test]
async fn a_finished_extraction_survives_a_restart_and_is_not_run_a_second_time() {
    let dir = scratch("survive");
    let engine = Arc::new(FakeEngine::default());
    let id;
    {
        let core = start(&dir.0, engine.clone()).await;
        core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, concurrency: 1, ..Default::default() })
            .await
            .unwrap();
        let folder = dir.0.join("downloads").join("D");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Release.zip"), zip(&[("a.txt", b"x")])).unwrap();
        id = core.complete_for_test(&folder).await;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if core.get_download(id).await.unwrap().archive.unwrap().state == ArchiveState::Complete {
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        core.shutdown().await.unwrap();
        drop(core);
    }

    let before = engine.extracts();
    let core = start(&dir.0, engine.clone()).await;
    let details = core.get_download(id).await.unwrap().archive.expect("remembered");
    assert_eq!(details.state, ArchiveState::Complete);
    assert_eq!(details.permille, 1000);
    assert!(details.tasks[0].done);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(engine.extracts(), before, "no second extraction of the same archive");
    assert!(core.start_extraction(id, None).await.is_err(), "there is nothing left to extract");
    core.shutdown().await.unwrap();
    drop(core);
    drop(dir);
}

// ── settings ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_machine_without_7_zip_says_so_and_leaves_the_download_alone() {
    // What the adapter does when it found nothing: availability carries the
    // reason, and every call fails `Unavailable` without spawning anything.
    // Auto is the worst case -- nothing was asked, so VoltGet tries by itself.
    let engine = Arc::new(FakeEngine::new(Script {
        info: Err(ArchiveError::Unavailable),
        fail_with: Some(ArchiveError::Unavailable),
        ..Script::default()
    }));
    engine.set_availability(Availability { path: None, version: None, problem: Some("7-Zip was not found".into()) });
    let (h, _dir) = Harness::with_engine("no-engine", engine).await;
    set_policy(&h.core, ArchivePolicy::Auto).await;

    // The Core started. That is the first half of the claim: a missing
    // engine is not a failure to run.
    let settings = h.core.settings().await.archive;
    assert!(settings.engine_path.is_none(), "nothing is claimed to be there");
    assert!(settings.engine_version.is_none());
    assert_eq!(settings.engine_problem.as_deref(), Some("7-Zip was not found"), "and the UI is told why");

    let body = zip(&[("Release/a.txt", b"hello")]);
    let id = h.finished("Release", &[("Release.zip", &body)]).await;

    // Detection reads bytes, not an engine, so the user is still told what
    // the download holds.
    let archive = h.core.get_download(id).await.unwrap().archive.expect("still recognised as an archive");
    assert_eq!(archive.tasks.len(), 1);

    // It fails as itself rather than as a spawn error, and once.
    h.until(id, ArchiveState::Failed).await;
    let fault = h.core.get_download(id).await.unwrap().archive.unwrap().fault.expect("a fault");
    assert_eq!(fault.code, voltget_app_api::ArchiveFaultCode::Unavailable);
    assert!(fault.detail.is_none(), "no raw diagnostics leak out: {fault:?}");

    // And the download is exactly as it was: still complete, still an
    // archive on disk, byte for byte, with nothing else written beside it.
    let summary = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(summary.state, DownloadState::Completed);
    assert!(summary.error.is_none());
    let folder = h.downloads().join("Release");
    assert_eq!(std::fs::read(folder.join("Release.zip")).unwrap(), body, "the archive is untouched");
    let left: Vec<String> =
        std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(left, vec!["Release.zip".to_string()], "no staging folder was left behind");

    h.close().await;
}

#[tokio::test]
async fn the_engine_is_reported_and_never_taken_from_a_caller() {
    let (h, _dir) = Harness::new("engine").await;
    let settings = h.core.settings().await.archive;
    assert_eq!(settings.engine_version.as_deref(), Some("22.01"));
    assert!(settings.engine_problem.is_none());

    // A caller cannot tell VoltGet where its engine is.
    h.core
        .set_archive_settings(ArchiveSettings {
            policy: ArchivePolicy::Auto,
            concurrency: 99,
            engine_path: Some(r"C:\somewhere\else\evil.exe".into()),
            engine_version: Some("99.99".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let settings = h.core.settings().await.archive;
    assert_eq!(settings.engine_version.as_deref(), Some("22.01"), "still what was found");
    assert_eq!(settings.engine_path.as_deref(), Some(r"C:\fake\7z.exe"));
    assert_eq!(settings.concurrency, 4, "and the limit is a limit");
}

#[tokio::test]
async fn settings_survive_a_restart() {
    let dir = scratch("settings-restart");
    {
        let core = start(&dir.0, Arc::new(FakeEngine::default())).await;
        core.set_archive_settings(ArchiveSettings {
            policy: ArchivePolicy::Auto,
            conflict: ArchiveConflict::Overwrite,
            delete_after: true,
            concurrency: 3,
            ..Default::default()
        })
        .await
        .unwrap();
        core.shutdown().await.unwrap();
        drop(core);
    }
    let core = start(&dir.0, Arc::new(FakeEngine::default())).await;
    let settings = core.settings().await.archive;
    assert_eq!(settings.policy, ArchivePolicy::Auto);
    assert_eq!(settings.conflict, ArchiveConflict::Overwrite);
    assert!(settings.delete_after);
    assert_eq!(settings.concurrency, 3);
    core.shutdown().await.unwrap();
    drop(core);
    drop(dir);
}

/// The user can point VoltGet at a particular 7-Zip. What they choose is
/// checked first: anything that is not 7z.exe, or does not say it is a
/// 7-Zip VoltGet understands, is refused and the one in use stays. A real
/// 7-Zip is used, survives a restart, and "search automatically" goes back.
#[tokio::test]
async fn a_chosen_7zip_is_checked_before_it_is_used_and_is_remembered() {
    let dir = scratch("engine-path");
    let core = start(&dir.0, Arc::new(FakeEngine::default())).await;
    let before = core.settings().await.archive;

    // Not an absolute path, and not 7z.exe: refused on the name alone.
    let name = if cfg!(windows) { "7z.exe" } else { "7zz" };
    assert!(core.set_archive_engine_path(Some(Path::new("7-Zip").join(name).to_string_lossy().into_owned())).await.is_err());
    // Any real program that is not 7-Zip: on Windows one of its own tools.
    let other = if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        root.join("System32").join("where.exe")
    } else {
        std::env::current_exe().unwrap()
    };
    assert!(core.set_archive_engine_path(Some(other.to_string_lossy().into_owned())).await.is_err());

    // Called 7z.exe, but not 7-Zip: refused on what it says it is.
    let impostor = dir.0.join("impostor").join(name);
    std::fs::create_dir_all(impostor.parent().unwrap()).unwrap();
    std::fs::copy(&other, &impostor).unwrap();
    let refused = core.set_archive_engine_path(Some(impostor.to_string_lossy().into_owned())).await.unwrap_err();
    assert!(refused.to_string().contains("cannot be used"), "{refused}");
    let after = core.settings().await.archive;
    assert_eq!(after.custom_engine, None, "nothing changed");
    assert_eq!(after.engine_path, before.engine_path);

    // A real one, when this machine has it.
    let Some(real) = voltget_archive::sevenzip::locate() else {
        if std::env::var_os("VOLTGET_REQUIRE_SEVENZIP").is_some() {
            panic!("VOLTGET_REQUIRE_SEVENZIP is set, and there is no 7-Zip here");
        }
        eprintln!("skipped: no 7-Zip on this machine for the rest of this test");
        return;
    };
    let real = real.to_string_lossy().into_owned();
    let chosen = core.set_archive_engine_path(Some(real.clone())).await.unwrap();
    assert_eq!(chosen.custom_engine.as_deref(), Some(real.as_str()));
    assert_eq!(chosen.engine_path.as_deref(), Some(real.as_str()));
    assert!(chosen.engine_version.is_some());
    core.shutdown().await.unwrap();
    drop(core);

    // Remembered across a restart, and used rather than searched for.
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.schedule_ticks = false;
    let core = VoltGetCore::start(cfg).await.unwrap();
    let kept = core.settings().await.archive;
    assert_eq!(kept.custom_engine.as_deref(), Some(real.as_str()));
    assert_eq!(kept.engine_path.as_deref(), Some(real.as_str()));

    // Back to searching.
    let searched = core.set_archive_engine_path(None).await.unwrap();
    assert_eq!(searched.custom_engine, None);
    assert!(searched.engine_path.is_some(), "the search finds the same machine's 7-Zip");
    core.shutdown().await.unwrap();
}

/// What comes out of a marked archive carries the archive's mark, as
/// Windows does: a program inside a downloaded ZIP is as much from the
/// Internet as the ZIP itself. Windows' zone text (Linux: core's motw tests).
#[cfg(windows)]
#[tokio::test]
async fn what_is_extracted_carries_the_archives_mark_of_the_web() {
    let (h, _dir) = Harness::new("motw").await;
    set_policy(&h.core, ArchivePolicy::Auto).await;
    let id = h.finished("M", &[("Release.zip", &zip(&[("a.txt", b"x")]))]).await;
    h.until(id, ArchiveState::Complete).await;

    let folder = h.downloads().join("M");
    let archive = voltget_core::motw::read(&folder.join("Release.zip")).unwrap().expect("the download was marked");
    assert!(archive.contains("ZoneId=3"), "{archive}");
    assert!(archive.contains("HostUrl=https://example.invalid/"), "{archive}");
    for inner in ["a.txt", "b.bin"] {
        let mark = voltget_core::motw::read(&folder.join("Release").join(inner)).unwrap();
        assert_eq!(mark.as_deref(), Some(archive.as_str()), "{inner} came out unmarked");
    }
    h.close().await;
}

/// The staging folders beside `folder`'s archives: what an extraction is
/// writing, or what one that was ended left.
fn staging_in(folder: &Path) -> Vec<String> {
    std::fs::read_dir(folder)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.') && n.to_ascii_lowercase().ends_with(".vgextract"))
        .collect()
}

/// Shutdown aborts a running extraction and leaves its staging folder; a
/// killed process leaves it too. The code and `ARCHIVES.md` said it "is
/// cleaned up when the extraction is started again", but the next attempt
/// took `.Release (1).vgextract` and the old folder stayed in the user's
/// folder for good. Now the next extraction of that archive removes it.
#[tokio::test]
async fn what_an_ended_extraction_left_beside_the_archive_is_gone_after_the_next_one() {
    let dir = scratch("orphan-staging");
    let engine = Arc::new(FakeEngine::new(Script { steps: 200, step_ms: 50, ..Script::ok() }));
    let folder = dir.0.join("downloads").join("D");
    let id;
    {
        let core = start(&dir.0, engine.clone()).await;
        core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, concurrency: 1, ..Default::default() })
            .await
            .unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Release.zip"), zip(&[("a.txt", b"x")])).unwrap();
        id = core.complete_for_test(&folder).await;
        let deadline = Instant::now() + Duration::from_secs(20);
        while core.get_download(id).await.unwrap().summary.archive.map(|a| a.state) != Some(ArchiveState::Extracting) {
            assert!(Instant::now() < deadline, "it never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        core.shutdown().await.unwrap();
        drop(core);
    }
    // Whatever the abort managed to leave, a killed process leaves this: a
    // staging folder with part of the archive in it.
    std::fs::create_dir_all(folder.join(".Release.vgextract").join("Release")).unwrap();
    std::fs::write(folder.join(".Release.vgextract").join("Release").join("half.bin"), b"from the run that was ended").unwrap();
    assert_eq!(staging_in(&folder), [".Release.vgextract"]);

    let core = start(&dir.0, engine.clone()).await;
    engine.set_script(Script::ok());
    core.start_extraction(id, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while core.get_download(id).await.unwrap().archive.unwrap().state != ArchiveState::Complete {
        assert!(Instant::now() < deadline, "it never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(staging_in(&folder).is_empty(), "no staging folder of either run is left: {:?}", staging_in(&folder));
    assert!(folder.join("Release").join("a.txt").is_file(), "the extraction landed where it always does");
    assert!(!folder.join("Release").join("half.bin").exists(), "and nothing of the ended run came with it");
    assert!(!folder.join("Release (1)").exists());
    core.shutdown().await.unwrap();
    drop(core);
    drop(dir);
}

/// A restart clears what a killed extraction left beside its archive at
/// once, without waiting for that archive to be extracted again, and only
/// folders with exact staging names: the user's look-alikes stay (MP3
/// Phase L, IR-4).
#[tokio::test]
async fn a_restart_clears_what_a_killed_extraction_left_and_nothing_else() {
    let dir = scratch("orphan-restart");
    let engine = Arc::new(FakeEngine::new(Script { steps: 200, step_ms: 50, ..Script::ok() }));
    let folder = dir.0.join("downloads").join("D");
    let id;
    {
        let core = start(&dir.0, engine.clone()).await;
        core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, concurrency: 1, ..Default::default() })
            .await
            .unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Release.zip"), zip(&[("a.txt", b"x")])).unwrap();
        id = core.complete_for_test(&folder).await;
        let deadline = Instant::now() + Duration::from_secs(20);
        while core.get_download(id).await.unwrap().summary.archive.map(|a| a.state) != Some(ArchiveState::Extracting) {
            assert!(Instant::now() < deadline, "it never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        core.shutdown().await.unwrap();
        drop(core);
    }
    std::fs::create_dir_all(folder.join(".Release.vgextract").join("Release")).unwrap();
    std::fs::write(folder.join(".Release.vgextract").join("Release").join("half.bin"), b"from the run that was killed").unwrap();
    std::fs::create_dir_all(folder.join(".Release (2).vgextract")).unwrap();
    // The user's own folders that merely look alike.
    for keep in ["Release.vgextract", ".Other.vgextract", ".Release.vgextract.bak"] {
        std::fs::create_dir_all(folder.join(keep)).unwrap();
    }

    let core = start(&dir.0, engine.clone()).await;
    assert_eq!(core.get_download(id).await.unwrap().archive.unwrap().state, ArchiveState::Interrupted, "not extracted again unasked");
    assert!(!folder.join(".Release.vgextract").exists(), "the killed run's staging folder is gone");
    assert!(!folder.join(".Release (2).vgextract").exists(), "a numbered one too");
    for keep in ["Release.vgextract", ".Other.vgextract", ".Release.vgextract.bak"] {
        assert!(folder.join(keep).is_dir(), "{keep} is not this archive's staging folder and stays");
    }
    assert!(folder.join("Release.zip").is_file(), "the archive stays");
    core.shutdown().await.unwrap();
    drop(core);
    drop(dir);
}
