// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end tests driven **only** through the public Core API.
//!
//! Every test here talks to [`VoltGetCore`] the way a desktop shell does:
//! `create_download`, `start_download`, `pause`, `resume`, `cancel`, plus the
//! event stream. Nothing reaches into the scheduler, the ledger or the session.
//! If a test needs an engine internal to make its point, the API is missing
//! something a UI will also need.
//!
//! The origin is the in-process misbehaving test server, reached over loopback,
//! and the adapter list is pinned with [`InterfaceSource::Fixed`] so the result
//! does not depend on which NICs this machine happens to have up.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreApiError, CoreConfig, CoreEvent, CreateDownloadRequest, DownloadErrorKind, DownloadId,
    DownloadState, InterfaceSource, VoltGetCore, Acceleration, VoltBoostState,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};
use sha2::{Digest, Sha256};

/// A synthetic adapter sourcing from loopback.
///
/// The socket binding is real — this is the same source address the test origin
/// records — but it says nothing about physical links, and no test here claims
/// otherwise.
fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(901),
        ipv6_if_index: 901,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for Core API tests".into(),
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

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(f: impl FnOnce(&mut CoreConfig)) -> Self {
        // A counter, not only the clock: the Windows clock ticks in 100 ns
        // steps, and two tests sharing a state directory corrupt each other
        // (one of them deliberately replaces its directory with a file).
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-api-test-{}-{}-{:?}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        // Short intervals so pause/resume tests have a checkpoint to resume
        // from without sleeping for seconds.
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);
        f(&mut cfg);

        tokio::fs::create_dir_all(&cfg.default_download_dir)
            .await
            .unwrap();
        let core = VoltGetCore::start(cfg).await.expect("core starts");
        Self { core, dir }
    }

    fn download_dir(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.join("state")
    }

    /// Poll the public API until the download reaches a terminal state.
    async fn wait_terminal(&self, id: DownloadId, within: Duration) -> DownloadState {
        let deadline = Instant::now() + within;
        loop {
            let d = self.core.get_download(id).await.expect("download exists");
            if d.summary.state.is_terminal() {
                return d.summary.state;
            }
            if Instant::now() > deadline {
                panic!(
                    "download did not finish within {within:?}; last state {:?}, {} of {:?} bytes",
                    d.summary.state, d.summary.downloaded_bytes, d.summary.total_bytes
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for(
        &self,
        id: DownloadId,
        within: Duration,
        pred: impl Fn(&voltget_app_api::DownloadDetails) -> bool,
    ) {
        let deadline = Instant::now() + within;
        loop {
            let d = self.core.get_download(id).await.expect("download exists");
            if pred(&d) {
                return;
            }
            assert!(
                Instant::now() <= deadline,
                "condition not met within {within:?}; state {:?}, {} bytes",
                d.summary.state,
                d.summary.downloaded_bytes
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn sha256_of(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

async fn sha256_file(path: &Path) -> String {
    sha256_of(&tokio::fs::read(path).await.expect("read downloaded file"))
}

// ── the vertical slice ─────────────────────────────────────────────────────

/// The whole point of Phase 1: a real HTTP download, driven entirely through
/// the API a shell will use, verified by hash against what the origin served.
#[tokio::test]
async fn a_download_completes_through_the_public_api() {
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let h = Harness::start().await;

    let mut events = h.core.subscribe_events();

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("payload.bin".into());
    let id = h.core.create_download(req).await.expect("created");

    let state = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(state, DownloadState::Completed, "download did not complete");

    let details = h.core.get_download(id).await.unwrap();
    assert_eq!(details.summary.total_bytes, Some(body.len() as u64));
    assert_eq!(details.summary.downloaded_bytes, body.len() as u64);
    assert_eq!(details.summary.file_name, "payload.bin");
    assert!(details.range_capable, "the test origin does serve ranges");

    // The file on disk is the file the origin served, byte for byte.
    let path = PathBuf::from(&details.summary.destination);
    assert_eq!(path, h.download_dir().join("payload.bin"));
    assert_eq!(
        sha256_file(&path).await,
        sha256_of(&body),
        "downloaded bytes differ from what the origin served"
    );

    // At least one adapter is credited, and the total matches the file. A
    // summary that claims nothing contributed is the bug this catches.
    let credited: u64 = details.per_interface.iter().map(|c| c.bytes).sum();
    assert!(
        !details.per_interface.is_empty(),
        "no adapter was credited for a completed download"
    );
    assert_eq!(credited, body.len() as u64);

    // The event stream told the same story the polled state did.
    let mut saw_created = false;
    let mut saw_progress = false;
    let mut saw_completed = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            CoreEvent::DownloadCreated(s) => {
                assert_eq!(s.id, id);
                saw_created = true;
            }
            CoreEvent::DownloadProgress(p) if p.id == id => saw_progress = true,
            CoreEvent::DownloadCompleted { id: done, .. } if done == id => saw_completed = true,
            _ => {}
        }
    }
    assert!(saw_created, "no download_created event");
    assert!(saw_progress, "no download_progress event");
    assert!(saw_completed, "no download_completed event");
}

/// An expected hash the origin does not match must fail the download rather
/// than quietly hand the user the wrong file.
#[tokio::test]
async fn a_wrong_expected_hash_fails_the_download() {
    let body = Behaviour::pseudo_random(256 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("wrong-hash.bin".into());
    req.expected_sha256 = Some("00".repeat(32));
    let id = h.core.create_download(req).await.unwrap();

    let state = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(state, DownloadState::Failed);
    let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert_eq!(err.kind, DownloadErrorKind::Integrity);
    assert!(!err.retryable, "retrying will not change the hash");
}

// ── lifecycle ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn pause_keeps_progress_and_resume_finishes_the_same_file() {
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut behaviour = Behaviour::serving(body.clone());
    // Slow enough to pause mid-transfer without racing the whole download.
    behaviour.throttle_bps = Some(600 * 1024);
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("resumable.bin".into());
    let id = h.core.create_download(req).await.unwrap();

    // Wait until real bytes are on disk, then pause.
    h.wait_for(id, Duration::from_secs(30), |d| {
        d.summary.downloaded_bytes > 256 * 1024
    })
    .await;
    h.core.pause(id).await.expect("pause accepted");

    h.wait_for(id, Duration::from_secs(15), |d| {
        d.summary.state == DownloadState::Paused
    })
    .await;

    let paused = h.core.get_download(id).await.unwrap();
    assert!(
        paused.summary.downloaded_bytes > 0,
        "pausing discarded every byte"
    );
    assert_eq!(paused.summary.speed_bps, 0, "a paused download has no speed");

    // Let it run at full speed now that the pause has been proven.
    origin.set(|b| b.throttle_bps = None);
    h.core.resume(id).await.expect("resume accepted");

    let state = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(state, DownloadState::Completed);

    let details = h.core.get_download(id).await.unwrap();
    assert!(
        details.resumed_bytes > 0,
        "resume restarted from zero instead of reusing the checkpoint"
    );
    assert_eq!(
        sha256_file(Path::new(&details.summary.destination)).await,
        sha256_of(&body),
        "resumed file does not match the origin — ranges were spliced wrongly"
    );
}

#[tokio::test]
async fn cancel_is_terminal_and_discards_the_partial_file() {
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let mut behaviour = Behaviour::serving(body);
    behaviour.throttle_bps = Some(400 * 1024);
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("doomed.bin".into());
    let id = h.core.create_download(req).await.unwrap();

    h.wait_for(id, Duration::from_secs(30), |d| {
        d.summary.downloaded_bytes > 64 * 1024
    })
    .await;

    h.core.cancel(id).await.expect("cancel accepted");
    h.wait_for(id, Duration::from_secs(15), |d| {
        d.summary.state == DownloadState::Cancelled
    })
    .await;

    // Cancel means gone — on its own, before any `remove`. This assertion used
    // to sit *after* `remove(id, true)`, which deletes the file itself, so it
    // proved nothing about cancel: the running-cancel path returned early and
    // never discarded anything.
    let dest = h.download_dir().join("doomed.bin");
    assert!(
        !dest.exists(),
        "cancel left the partial file behind at {dest:?}"
    );
    let manifest = h
        .download_dir()
        .join(format!("doomed.bin{}", voltget_core::resume::MANIFEST_SUFFIX));
    assert!(
        !manifest.exists(),
        "cancel left resume state that a later attempt could resume from"
    );

    h.core.remove(id, true).await.expect("removed");
    assert!(h.core.get_download(id).await.is_none());
    assert!(
        !h.download_dir().join("doomed.bin").exists(),
        "the partial file outlived a cancel-and-remove"
    );
}

#[tokio::test]
async fn a_cancelled_download_is_never_reported_as_completed() {
    // Guards a real defect from the previous engine, where the internal
    // wind-down flag and user cancellation were the same bit, so every
    // successful download reported Cancelled — and the inverse was equally
    // possible.
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut behaviour = Behaviour::serving(body.clone());
    behaviour.throttle_bps = Some(500 * 1024);
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("cancelled.bin".into());
    let id = h.core.create_download(req).await.unwrap();

    h.wait_for(id, Duration::from_secs(30), |d| {
        d.summary.downloaded_bytes > 0
    })
    .await;
    h.core.cancel(id).await.unwrap();

    let state = h.wait_terminal(id, Duration::from_secs(20)).await;
    assert_eq!(state, DownloadState::Cancelled);

    // And a download left alone reaches Completed, not Cancelled.
    origin.set(|b| b.throttle_bps = None);
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("finished.bin".into());
    let id2 = h.core.create_download(req).await.unwrap();
    assert_eq!(
        h.wait_terminal(id2, Duration::from_secs(60)).await,
        DownloadState::Completed
    );
}

// ── the boundary ───────────────────────────────────────────────────────────

#[tokio::test]
async fn the_rust_boundary_refuses_what_the_frontend_should_not_be_able_to_ask_for() {
    let h = Harness::start().await;

    // Only http and https reach the engine. A shell bug — or a hostile page
    // feeding the shell a URL — must not turn into a local file read.
    for bad in [
        "file:///C:/Windows/System32/config/SAM",
        "gopher://example.invalid/x",
        "sftp://example.invalid/x",
        "javascript:alert(1)",
        "data:text/plain,hello",
        "",
        "   ",
        "not a url at all",
    ] {
        let err = h
            .core
            .create_download(CreateDownloadRequest::new(bad, ""))
            .await
            .expect_err(&format!("{bad:?} should have been refused"));
        assert!(
            matches!(err, CoreApiError::InvalidRequest(_)),
            "{bad:?} gave {err:?}, expected InvalidRequest"
        );
    }

    // Nothing hostile was registered.
    assert!(h.core.list_downloads().await.is_empty());
}

#[tokio::test]
async fn a_hostile_file_name_stays_inside_the_destination_directory() {
    let body = Behaviour::pseudo_random(64 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("../../../../../../Windows/Temp/escaped.bin".into());
    let id = h.core.create_download(req).await.unwrap();

    let details = h.core.get_download(id).await.unwrap();
    let dest = PathBuf::from(&details.summary.destination);
    assert_eq!(
        dest.parent().unwrap(),
        h.download_dir(),
        "the file landed outside the chosen directory: {}",
        dest.display()
    );

    assert_eq!(
        h.wait_terminal(id, Duration::from_secs(30)).await,
        DownloadState::Completed
    );
    assert_eq!(sha256_file(&dest).await, sha256_of(&body));
}

#[tokio::test]
async fn invalid_transitions_are_refused_rather_than_silently_ignored() {
    let body = Behaviour::pseudo_random(32 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("transitions.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(
        h.wait_terminal(id, Duration::from_secs(30)).await,
        DownloadState::Completed
    );

    // A completed download cannot be paused, resumed or restarted.
    for res in [
        h.core.pause(id).await,
        h.core.resume(id).await,
        h.core.start_download(id).await,
    ] {
        assert!(
            matches!(res, Err(CoreApiError::InvalidTransition { .. })),
            "expected InvalidTransition, got {res:?}"
        );
    }

    // And an id that never existed is an error, not a panic.
    let missing = DownloadId(999_999);
    assert!(h.core.get_download(missing).await.is_none());
    assert!(matches!(
        h.core.cancel(missing).await,
        Err(CoreApiError::UnknownDownload(_))
    ));
}

// ── state ownership ────────────────────────────────────────────────────────

#[tokio::test]
async fn the_core_restores_its_own_jobs_across_a_restart() {
    // The shell is a cache. Everything the UI shows after a relaunch has to
    // come back from the Core, or the two will disagree about what exists.
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("persisted.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(
        h.wait_terminal(id, Duration::from_secs(30)).await,
        DownloadState::Completed
    );

    let queued = CreateDownloadRequest {
        start_immediately: false,
        file_name: Some("waiting.bin".into()),
        ..CreateDownloadRequest::new(origin.file_url(), "")
    };
    let queued_id = h.core.create_download(queued).await.unwrap();

    h.core.set_global_limit(Some(1_500_000)).await.unwrap();
    h.core.shutdown().await.unwrap();

    // A second Core over the same state directory, as a relaunch would be.
    let mut cfg = CoreConfig::new(h.state_dir(), h.download_dir());
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let reopened = VoltGetCore::start(cfg).await.unwrap();

    let snap = reopened.snapshot().await;
    assert_eq!(snap.downloads.len(), 2);
    assert_eq!(snap.settings.global_limit_bps, Some(1_500_000));

    let done = reopened.get_download(id).await.expect("completed job kept");
    assert_eq!(done.summary.state, DownloadState::Completed);
    assert_eq!(done.summary.file_name, "persisted.bin");

    let waiting = reopened
        .get_download(queued_id)
        .await
        .expect("queued job kept");
    assert_eq!(waiting.summary.state, DownloadState::Queued);

    // Ids are not reused after a restart.
    let fresh = reopened
        .create_download(CreateDownloadRequest::new(origin.file_url(), ""))
        .await
        .unwrap();
    assert!(fresh > queued_id, "{fresh:?} should follow {queued_id:?}");
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_interrupted_download_comes_back_as_paused_not_downloading() {
    // A process that dies mid-transfer leaves a record saying Downloading. On
    // the next launch nothing is running, so showing Downloading would be a
    // permanently stuck progress bar.
    let body = Behaviour::pseudo_random(8 * 1024 * 1024);
    let mut behaviour = Behaviour::serving(body);
    behaviour.throttle_bps = Some(300 * 1024);
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("interrupted.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    h.wait_for(id, Duration::from_secs(30), |d| {
        d.summary.state == DownloadState::Downloading
    })
    .await;

    let state_dir = h.state_dir();
    let download_dir = h.download_dir();

    // Stop cleanly first so the store is flushed and there is no race with the
    // session task still writing.
    h.core.pause(id).await.ok();
    h.wait_for(id, Duration::from_secs(15), |d| {
        d.summary.state == DownloadState::Paused
    })
    .await;
    h.core.shutdown().await.unwrap();

    // Then rewrite the persisted state to claim it was still downloading —
    // exactly what a hard kill leaves behind, which is the case under test.
    let store = state_dir.join("voltget-jobs.json");
    let raw = tokio::fs::read_to_string(&store).await.unwrap();
    let crashed = raw.replace("\"paused\"", "\"downloading\"");
    assert_ne!(raw, crashed, "expected a paused job in the store");
    tokio::fs::write(&store, crashed).await.unwrap();

    let mut cfg = CoreConfig::new(&state_dir, &download_dir);
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let reopened = VoltGetCore::start(cfg).await.unwrap();
    let recovered = reopened.get_download(id).await.unwrap();
    assert_eq!(
        recovered.summary.state,
        DownloadState::Paused,
        "an interrupted download must come back resumable, not stuck"
    );
    assert_eq!(recovered.summary.speed_bps, 0);
    reopened.shutdown().await.unwrap();

    // Android ends the app's process when it wants the memory, so there the
    // same record goes on by itself (`CoreConfig::resume_interrupted`), from
    // the bytes it had, to the whole file.
    let raw = tokio::fs::read_to_string(&store).await.unwrap();
    tokio::fs::write(&store, raw.replace("\"paused\"", "\"downloading\"")).await.unwrap();
    let mut cfg = CoreConfig::new(&state_dir, &download_dir);
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.resume_interrupted = true;
    let reopened = VoltGetCore::start(cfg).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let done = loop {
        let d = reopened.get_download(id).await.unwrap();
        if d.summary.state == DownloadState::Completed {
            break d;
        }
        assert_ne!(d.summary.state, DownloadState::Paused, "nobody paused it");
        assert!(std::time::Instant::now() < deadline, "still {:?}", d.summary.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(done.summary.downloaded_bytes, 8 * 1024 * 1024);
    reopened.shutdown().await.unwrap();

    // One the user paused stays paused whatever the setting: only what was
    // running is taken up again.
    let raw = tokio::fs::read_to_string(&store).await.unwrap();
    tokio::fs::write(&store, raw.replace("\"completed\"", "\"paused\"")).await.unwrap();
    let mut cfg = CoreConfig::new(&state_dir, &download_dir);
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.resume_interrupted = true;
    let reopened = VoltGetCore::start(cfg).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(reopened.get_download(id).await.unwrap().summary.state, DownloadState::Paused);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_saves_neither_corrupt_nor_lose_the_job_store() {
    // Session tasks persist when they finish, while API calls persist on
    // demand, so two saves overlapping is routine rather than exotic. With a
    // single fixed temp-file name the loser's rename failed with "file not
    // found" and that save was simply lost.
    let body = Behaviour::pseudo_random(128 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let h = Harness::start().await;

    let make = |n: usize| {
        let mut req = CreateDownloadRequest::new(origin.file_url(), "");
        req.file_name = Some(format!("concurrent-{n}.bin"));
        h.core.create_download(req)
    };

    // Eight downloads created at once, with settings writes interleaved.
    let (a, b, c, d, e, f, g, i, _, _) = tokio::join!(
        make(0),
        make(1),
        make(2),
        make(3),
        make(4),
        make(5),
        make(6),
        make(7),
        h.core.set_global_limit(Some(2_000_000)),
        h.core.set_interface_policy(voltget_app_api::InterfacePolicy {
            allowed: vec![901],
            exclude_metered: true,
            ..Default::default()
        }),
    );

    let ids = [a, b, c, d, e, f, g, i].map(|r| r.expect("created"));
    for id in ids {
        assert_eq!(
            h.wait_terminal(id, Duration::from_secs(60)).await,
            DownloadState::Completed
        );
    }
    h.core.shutdown().await.unwrap();

    // No temp files left behind for the next launch to trip over.
    let debris: Vec<_> = std::fs::read_dir(h.state_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(debris.is_empty(), "left temp files behind: {debris:?}");

    // Everything survived, and the settings writes were not lost either.
    let mut cfg = CoreConfig::new(h.state_dir(), h.download_dir());
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let reopened = VoltGetCore::start(cfg).await.expect("store is readable");
    let snap = reopened.snapshot().await;
    assert_eq!(snap.downloads.len(), 8, "a save was lost");
    assert!(snap
        .downloads
        .iter()
        .all(|d| d.state == DownloadState::Completed));
    assert_eq!(snap.settings.global_limit_bps, Some(2_000_000));
    assert_eq!(snap.settings.default_interfaces.allowed, vec![901]);
    reopened.shutdown().await.unwrap();
}

/// Poll every future at once until all are done (no `futures` dependency).
async fn join_all<F: std::future::Future + Unpin>(futs: Vec<F>) -> Vec<F::Output> {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_changes_is_all_on_disk_although_saves_coalesce() {
    // Saves coalesce (a save whose changes a later write already holds
    // returns at once): forty changes at once must still all be on disk.
    let h = Harness::start().await;
    let adds: Vec<_> = (0..40u64)
        .map(|i| {
            let mut req = CreateDownloadRequest::new(format!("https://example.invalid/burst-{i}.bin"), "");
            req.start_immediately = false;
            Box::pin(h.core.create_download(req))
        })
        .collect();
    let ids: Vec<_> = join_all(adds).await.into_iter().map(|r| r.expect("added")).collect();
    assert_eq!(ids.len(), 40);
    h.core.shutdown().await.unwrap();
    let mut cfg = CoreConfig::new(h.state_dir(), h.download_dir());
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let reopened = VoltGetCore::start(cfg).await.expect("store is readable");
    let mut names: Vec<String> = reopened.snapshot().await.downloads.iter().map(|d| d.file_name.clone()).collect();
    names.sort();
    let mut want: Vec<String> = (0..40).map(|i| format!("burst-{i}.bin")).collect();
    want.sort();
    assert_eq!(names, want, "a change was lost");
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_snapshot_is_the_authority_a_shell_resynchronises_against() {
    let h = Harness::start().await;
    let snap = h.core.snapshot().await;

    assert_eq!(snap.contract_version, voltget_app_api::CONTRACT_VERSION);
    assert!(snap.downloads.is_empty());
    assert_eq!(snap.aggregate_speed_bps, 0);

    // The pinned adapter is offered to the UI with its reachability explained.
    assert_eq!(snap.interfaces.len(), 1);
    let iface = &snap.interfaces[0];
    assert_eq!(iface.name, "TestLink");
    assert!(iface.usable);
    assert!(iface.unusable_reason.is_none());
    assert_eq!(iface.kind, "ethernet");
    assert_eq!(iface.ipv4, vec!["127.0.0.1".to_string()]);
}

#[tokio::test]
async fn an_adapter_that_cannot_reach_an_origin_is_reported_with_a_reason() {
    // The UI has to be able to say *why* a link is unavailable rather than
    // silently listing fewer adapters than the user can see in Windows.
    let mut no_gateway = loopback_adapter();
    no_gateway.name = "Disconnected".into();
    no_gateway.id = InterfaceId::new(902);
    no_gateway.has_gateway = false;

    let h = Harness::start_with(|cfg| {
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter(), no_gateway]);
    })
    .await;

    let ifaces = h.core.list_interfaces();
    let dead = ifaces.iter().find(|i| i.name == "Disconnected").unwrap();
    assert!(!dead.usable);
    assert!(!dead.eligible_by_default);
    let reason = dead.unusable_reason.as_deref().unwrap();
    assert!(
        reason.contains("gateway"),
        "unhelpful reason for an unusable adapter: {reason:?}"
    );
}

/// No usable adapter at all, and the download is pinned to none: it waits
/// for one, as a download waits for the network, keeping the reason, and is
/// never given up (N-NET-09). A download pinned to an adapter that is gone
/// fails instead (`adapters.rs`).
#[tokio::test]
async fn a_download_with_no_usable_adapter_waits_for_one_with_a_clear_reason() {
    let mut dead = loopback_adapter();
    dead.has_gateway = false;
    let h = Harness::start_with(|cfg| {
        cfg.interfaces = InterfaceSource::Fixed(vec![dead]);
    })
    .await;

    let id = h
        .core
        .create_download(CreateDownloadRequest::new(
            "https://origin.invalid/file.bin",
            "",
        ))
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = h.core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Queued && s.waiting == Some(voltget_app_api::WaitReason::Offline) && s.error.is_some() {
            break;
        }
        assert_ne!(s.state, DownloadState::Failed, "given up: {:?}", s.error);
        assert!(Instant::now() < deadline, "never waited for an adapter: {:?} {:?}", s.state, s.waiting);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert_eq!(err.kind, DownloadErrorKind::NoInterface);
    assert!(err.message.contains("no usable network adapter"), "{}", err.message);
    // Still waiting through many retry ticks: no adapter, no attempt.
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let s = h.core.get_download(id).await.unwrap().summary;
        assert_eq!((s.state, s.waiting), (DownloadState::Queued, Some(voltget_app_api::WaitReason::Offline)));
    }
}

// ── honest reporting ───────────────────────────────────────────────────────

#[tokio::test]
async fn an_origin_that_ignores_ranges_is_reported_not_papered_over() {
    let body = Behaviour::pseudo_random(512 * 1024);
    let mut behaviour = Behaviour::serving(body.clone());
    behaviour.support_ranges = false;
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("single-stream.bin".into());
    let id = h.core.create_download(req).await.unwrap();

    assert_eq!(
        h.wait_terminal(id, Duration::from_secs(30)).await,
        DownloadState::Completed
    );

    let details = h.core.get_download(id).await.unwrap();
    // It still downloads correctly — it just cannot be segmented, and the UI is
    // given the sentence to show instead of an implied speedup.
    assert_eq!(
        sha256_file(Path::new(&details.summary.destination)).await,
        sha256_of(&body)
    );
    assert!(!details.range_capable);
    assert!(!details.multi_link_active);
    let note = details
        .segmentation_note
        .as_deref()
        .expect("a non-segmentable download must explain itself");
    assert!(
        note.contains("byte-range") || note.contains("content length"),
        "unhelpful segmentation note: {note:?}"
    );
}

#[tokio::test]
async fn a_download_that_finishes_between_progress_samples_still_credits_its_adapter() {
    // Per-adapter credit used to come only from the sampled progress callback,
    // which runs on a cadence and takes the lock with try_lock. A download that
    // finished between samples therefore reported that no adapter contributed
    // anything — while also reporting the file as complete. Credit now comes
    // from the engine's own totals at completion.
    //
    // A small file with a deliberately slow sampling interval reproduces it.
    let body = Behaviour::pseudo_random(32 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let h = Harness::start_with(|cfg| {
        // Long enough that a 32 KiB loopback transfer finishes before the
        // first sample, short enough not to slow the session loop itself —
        // progress_interval is passed through as the engine's telemetry
        // cadence, which also paces that loop.
        cfg.progress_interval = Duration::from_secs(3);
    })
    .await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("quick.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(
        h.wait_terminal(id, Duration::from_secs(30)).await,
        DownloadState::Completed
    );

    let details = h.core.get_download(id).await.unwrap();
    assert!(
        !details.per_interface.is_empty(),
        "a completed download reported no contributing adapter"
    );
    let credited: u64 = details.per_interface.iter().map(|c| c.bytes).sum();
    assert_eq!(
        credited,
        body.len() as u64,
        "credited bytes do not reconcile with the file size"
    );
    assert_eq!(details.per_interface[0].interface_name, "TestLink");
}

#[tokio::test]
async fn multi_link_is_not_claimed_when_one_adapter_did_the_work() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let h = Harness::start().await; // exactly one adapter

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("one-link.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(
        h.wait_terminal(id, Duration::from_secs(30)).await,
        DownloadState::Completed
    );

    let details = h.core.get_download(id).await.unwrap();
    assert!(
        !details.multi_link_active,
        "a single-adapter download must never be shown as multi-link"
    );
    assert_eq!(details.per_interface.len(), 1);
}

// ── Content-Disposition ────────────────────────────────────────────────────
//
// The parser has its own unit tests in `voltget-core::probe::content_disposition`.
// These prove the part those cannot: that the name the origin suggests is the
// name the bytes actually land under, that the record the UI reads agrees with
// the disk, and — the reason any of this is security-relevant — that a hostile
// header cannot put a file anywhere except the directory the user chose.

/// Download to completion and return the path the file actually landed at.
async fn download_with_disposition(
    h: &Harness,
    disposition: Option<&str>,
    file_name: Option<&str>,
    url_path: &str,
    body: &[u8],
) -> PathBuf {
    let mut behaviour = Behaviour::serving(bytes::Bytes::copy_from_slice(body));
    behaviour.content_disposition = disposition.map(str::to_string);
    let origin = TestOrigin::start(behaviour).await.unwrap();

    let req = CreateDownloadRequest {
        file_name: file_name.map(str::to_string),
        ..CreateDownloadRequest::new(origin.url(url_path), "")
    };
    let id = h.core.create_download(req).await.unwrap();
    let state = h.wait_terminal(id, Duration::from_secs(20)).await;
    assert_eq!(state, DownloadState::Completed, "download should finish");

    let d = h.core.get_download(id).await.unwrap();
    let path = PathBuf::from(&d.summary.destination);

    // The record the shell reads must agree with the disk, or "open containing
    // folder", resume and delete all point at a file that is not there.
    assert!(path.exists(), "record points at {path:?}, which does not exist");
    assert_eq!(
        d.summary.file_name,
        path.file_name().unwrap().to_string_lossy(),
        "summary file_name disagrees with the destination path"
    );
    assert_eq!(
        tokio::fs::read(&path).await.unwrap(),
        body,
        "content is wrong"
    );
    path
}

#[tokio::test]
async fn the_origin_can_name_the_file_when_the_user_did_not() {
    let h = Harness::start().await;
    let body = b"a quarterly report".to_vec();

    // Without the header the URL path decides, as before.
    let plain = download_with_disposition(&h, None, None, "/file", &body).await;
    assert_eq!(plain.file_name().unwrap(), "file");

    // With it, the header wins: this is the whole point of the feature, and
    // the reason the URL-derived name is only ever a placeholder.
    let named = download_with_disposition(
        &h,
        Some(r#"attachment; filename="report.pdf""#),
        None,
        "/file",
        &body,
    )
    .await;
    assert_eq!(named.file_name().unwrap(), "report.pdf");
    assert_eq!(named.parent(), plain.parent(), "the directory must not move");
}

#[tokio::test]
async fn an_origin_cannot_overrule_a_name_the_user_chose() {
    let h = Harness::start().await;
    let body = b"user knows best".to_vec();

    let path = download_with_disposition(
        &h,
        Some(r#"attachment; filename="origin-picked.pdf""#),
        Some("i-chose-this.bin"),
        "/file",
        &body,
    )
    .await;
    assert_eq!(
        path.file_name().unwrap(),
        "i-chose-this.bin",
        "an explicit user filename is authoritative"
    );
}

#[tokio::test]
async fn a_percent_encoded_unicode_name_arrives_decoded() {
    let h = Harness::start().await;
    let body = b"cafe au lait".to_vec();

    let path = download_with_disposition(
        &h,
        Some(r#"attachment; filename="cafe.pdf"; filename*=UTF-8''caf%C3%A9.pdf"#),
        None,
        "/file",
        &body,
    )
    .await;
    assert_eq!(
        path.file_name().unwrap(),
        "café.pdf",
        "filename* must win, and must be decoded"
    );
}

#[tokio::test]
async fn a_hostile_disposition_cannot_escape_the_destination_directory() {
    let h = Harness::start().await;
    let body = b"nice try".to_vec();
    let expected_dir = h.download_dir();

    // Each of these is a real attempt seen in the wild: traversal in both
    // separator styles, an absolute Windows path, an absolute POSIX path, and
    // the same traversal hidden inside percent-encoding — which a sanitiser
    // running *before* the decode would not see at all.
    for (disposition, why) in [
        (r#"attachment; filename="../../../../evil.exe""#, "posix traversal"),
        (r#"attachment; filename="..\..\evil.exe""#, "windows traversal"),
        (r#"attachment; filename="C:\Windows\System32\evil.dll""#, "absolute windows path"),
        (r#"attachment; filename="/etc/passwd""#, "absolute posix path"),
        (r#"attachment; filename*=UTF-8''..%2F..%2Fevil.exe"#, "encoded traversal"),
        (r#"attachment; filename*=UTF-8''..%5C..%5Cevil.exe"#, "encoded windows traversal"),
    ] {
        let path = download_with_disposition(&h, Some(disposition), None, "/file", &body).await;
        assert_eq!(
            path.parent(),
            Some(expected_dir.as_path()),
            "{why}: landed outside the chosen directory at {path:?}"
        );
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            !name.contains('/') && !name.contains('\\') && name != ".." && name != ".",
            "{why}: unsafe component {name:?}"
        );
    }
}

#[tokio::test]
async fn a_hostile_disposition_cannot_produce_a_windows_device_name() {
    let h = Harness::start().await;
    let body = b"not a device".to_vec();

    // Writing to "NUL" or "CON" opens a device, not a file: the download would
    // report success with nothing on disk. An extension does not save you —
    // "NUL.txt" is still NUL.
    for (disposition, expected) in [
        (r#"attachment; filename="CON""#, "_CON"),
        (r#"attachment; filename="NUL.txt""#, "_NUL.txt"),
        // Windows drops trailing dots and spaces itself, so doing it here is
        // what keeps the name the user is shown equal to the name on disk.
        (r#"attachment; filename="trailing.exe. . ""#, "trailing.exe"),
        // Characters Windows refuses outright.
        (r#"attachment; filename="file<bad>.zip""#, "file_bad_.zip"),
    ] {
        let path = download_with_disposition(&h, Some(disposition), None, "/file", &body).await;
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            expected,
            "for {disposition}"
        );
    }
}

#[tokio::test]
async fn a_malformed_disposition_falls_back_instead_of_failing() {
    let h = Harness::start().await;
    let body = b"fallback".to_vec();

    // None of these is a usable suggestion. The download must still succeed
    // under the URL-derived name — a broken header is the origin's problem,
    // not a reason to fail a download the user asked for.
    for disposition in [
        "attachment",
        "attachment; filename",
        r#"attachment; filename="""#,
        r#"attachment; filename="..""#,
        "attachment; filename*=UTF-8''bad%ZZ.pdf",
        "attachment; filename*=SHIFT_JIS''x.pdf",
        "inline",
        ";;;",
    ] {
        let path =
            download_with_disposition(&h, Some(disposition), None, "/named.bin", &body).await;
        assert_eq!(
            path.file_name().unwrap(),
            "named.bin",
            "for {disposition:?}: should have fallen back to the URL name"
        );
        // Each case starts clean: while a download (or its record) holds
        // `named.bin`, the next one is numbered rather than pointed at it.
        for d in h.core.list_downloads().await {
            h.core.remove(d.id, true).await.unwrap();
        }
        assert!(!path.exists());
    }
}

// ── Pause / resume / cancel edges ──────────────────────────────────────────
//
// The happy path is covered by `pause_keeps_progress_and_resume_finishes_the_
// same_file`. These are the edges a UI produces by accident: a double-click on
// pause, a pause while nothing is in flight, and the two orders of pause and
// cancel arriving close enough together that the session has not finalised yet.

/// Start a throttled download and wait until it is genuinely running.
async fn start_slow(h: &Harness, origin: &TestOrigin) -> DownloadId {
    let id = h
        .core
        .create_download(CreateDownloadRequest::new(origin.file_url(), ""))
        .await
        .unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| {
        d.summary.downloaded_bytes > 0 || d.summary.state == DownloadState::Downloading
    })
    .await;
    id
}

fn slow_origin_behaviour(len: usize) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len));
    b.max_range_len = Some(32 * 1024);
    b.throttle_bps = Some(512 * 1024);
    b
}

#[tokio::test]
async fn pausing_twice_is_idempotent() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow_origin_behaviour(4 * 1024 * 1024))
        .await
        .unwrap();
    let id = start_slow(&h, &origin).await;

    h.core.pause(id).await.expect("first pause");
    // A second pause may be accepted or refused as an invalid transition, but
    // it must never move the download somewhere else or lose progress.
    let _ = h.core.pause(id).await;

    h.wait_for(id, Duration::from_secs(10), |d| {
        d.summary.state == DownloadState::Paused
    })
    .await;

    let after = h.core.get_download(id).await.unwrap();
    assert_eq!(after.summary.state, DownloadState::Paused);

    // And it still resumes to a correct file.
    origin.set(|b| b.throttle_bps = None);
    h.core.resume(id).await.unwrap();
    let state = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(state, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(
        tokio::fs::read(&d.summary.destination).await.unwrap(),
        origin.body().as_ref()
    );
}

#[tokio::test]
async fn cancel_outranks_a_pause_that_arrives_just_after_it() {
    // Both clicks land before the session task has finalised anything, so both
    // see the job as still `Downloading`. Cancellation is terminal: the later
    // pause must not resurrect the download or keep the partial file.
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow_origin_behaviour(8 * 1024 * 1024))
        .await
        .unwrap();
    let id = start_slow(&h, &origin).await;

    h.core.cancel(id).await.unwrap();
    let _ = h.core.pause(id).await;

    let state = h.wait_terminal(id, Duration::from_secs(20)).await;
    assert_eq!(
        state,
        DownloadState::Cancelled,
        "a pause after a cancel must not turn a cancelled download into a paused one"
    );

    let d = h.core.get_download(id).await.unwrap();
    assert!(
        !Path::new(&d.summary.destination).exists(),
        "a cancelled download must not leave its partial file behind"
    );
}

#[tokio::test]
async fn a_pause_that_arrives_first_still_loses_to_a_cancel() {
    // The other order. Pausing then cancelling must also end cancelled — this
    // is the direction that already worked, and it has to keep working.
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow_origin_behaviour(8 * 1024 * 1024))
        .await
        .unwrap();
    let id = start_slow(&h, &origin).await;

    h.core.pause(id).await.unwrap();
    h.core.cancel(id).await.unwrap();

    let state = h.wait_terminal(id, Duration::from_secs(20)).await;
    assert_eq!(state, DownloadState::Cancelled);
}

#[tokio::test]
async fn a_download_that_was_never_started_pauses_and_resumes_cleanly() {
    // `start_immediately: false` means there is no session to signal, so pause
    // is a pure state change. Resuming must still run the real download.
    let h = Harness::start().await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024)))
        .await
        .unwrap();

    let id = h
        .core
        .create_download(CreateDownloadRequest {
            start_immediately: false,
            ..CreateDownloadRequest::new(origin.file_url(), "")
        })
        .await
        .unwrap();

    h.core.pause(id).await.unwrap();
    assert_eq!(
        h.core.get_download(id).await.unwrap().summary.state,
        DownloadState::Paused
    );

    h.core.resume(id).await.unwrap();
    assert_eq!(
        h.wait_terminal(id, Duration::from_secs(30)).await,
        DownloadState::Completed
    );
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(
        tokio::fs::read(&d.summary.destination).await.unwrap(),
        origin.body().as_ref()
    );
}

#[tokio::test]
async fn resume_after_a_restart_continues_from_the_checkpoint() {
    // The pause survives the process, not just the session. A second Core over
    // the same state directory must be able to finish what the first started,
    // and the bytes it produces must match the origin exactly.
    let origin = TestOrigin::start(slow_origin_behaviour(4 * 1024 * 1024))
        .await
        .unwrap();

    let h = Harness::start().await;
    let id = start_slow(&h, &origin).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| {
        d.summary.state == DownloadState::Paused
    })
    .await;
    let paused_at = h.core.get_download(id).await.unwrap().summary.downloaded_bytes;
    assert!(paused_at > 0, "the test needs real progress to be meaningful");
    h.core.shutdown().await.unwrap();

    let mut cfg = CoreConfig::new(h.state_dir(), h.download_dir());
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let reopened = VoltGetCore::start(cfg).await.unwrap();

    assert_eq!(
        reopened.get_download(id).await.unwrap().summary.state,
        DownloadState::Paused,
        "a paused download must come back paused"
    );

    origin.set(|b| b.throttle_bps = None);
    reopened.resume(id).await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let d = reopened.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            assert_eq!(d.summary.state, DownloadState::Completed);
            assert_eq!(
                tokio::fs::read(&d.summary.destination).await.unwrap(),
                origin.body().as_ref(),
                "the file finished across a restart must still be byte-exact"
            );
            break;
        }
        assert!(Instant::now() < deadline, "resume after restart did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    reopened.shutdown().await.unwrap();
}

// ── Volt Boost through the public API ──────────────────────────────────────
//
// The engine's own tests prove the controller. These prove what a shell sees:
// that the mode it asks for is the mode that runs, that "Active" is only ever
// claimed while acceleration is really happening, and that nothing live
// survives into a record that is no longer running.

/// Collect every progress event's Volt Boost telemetry for one download.
async fn boost_events(
    events: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
    id: DownloadId,
) -> Vec<voltget_app_api::VoltBoostTelemetry> {
    let mut out = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let CoreEvent::DownloadProgress(p) = ev {
            if p.id == id {
                if let Some(b) = p.volt_boost {
                    out.push(b);
                }
            }
        }
    }
    out
}

fn throttled(size: usize, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.throttle_bps = Some(bps);
    b
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn volt_boost_telemetry_is_truthful_and_does_not_outlive_the_transfer() {
    // Per-connection limited, so several connections are genuinely in use.
    let origin = TestOrigin::start(throttled(12 * 1024 * 1024, 2 * 1024 * 1024))
        .await
        .unwrap();
    let h = Harness::start().await;
    let mut events = h.core.subscribe_events();

    let id = h
        .core
        .create_download(CreateDownloadRequest::new(origin.file_url(), ""))
        .await
        .unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);

    let seen = boost_events(&mut events, id).await;
    assert!(!seen.is_empty(), "progress events must carry Volt Boost telemetry");
    assert!(seen.iter().all(|b| b.mode == Acceleration::Automatic), "Auto is the default");

    // Every Active claim is backed by the numbers in the same event.
    for b in &seen {
        if b.state == VoltBoostState::Active {
            assert!(
                b.active_connections > 1 || b.active_interfaces > 1,
                "Active with one connection on one adapter: {b:?}"
            );
        }
        // Adapters are named as the OS names them, never "Router 1".
        for i in &b.interfaces {
            assert_eq!(i.name, "TestLink");
        }
    }
    assert!(
        seen.iter().any(|b| b.state == VoltBoostState::Active),
        "a 12 MiB per-connection-limited download should have been accelerated"
    );

    // Over: no live telemetry left on the record.
    let d = h.core.get_download(id).await.unwrap();
    assert!(d.volt_boost.is_none(), "a finished download must not report live Volt Boost state");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_download_never_claims_volt_boost_is_active() {
    let origin = TestOrigin::start(throttled(512 * 1024, 512 * 1024))
        .await
        .unwrap();
    let h = Harness::start().await;
    let mut events = h.core.subscribe_events();

    let id = h
        .core
        .create_download(CreateDownloadRequest::new(origin.file_url(), ""))
        .await
        .unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Completed);

    let seen = boost_events(&mut events, id).await;
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|b| b.state != VoltBoostState::Active),
        "one connection is not acceleration: {seen:?}"
    );
    assert_eq!(origin.stats().peak_concurrency(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_global_default_applies_and_a_per_download_choice_overrides_it() {
    let origin = TestOrigin::start(throttled(6 * 1024 * 1024, 2 * 1024 * 1024))
        .await
        .unwrap();
    let h = Harness::start().await;

    // Global default Off.
    h.core.set_acceleration(Acceleration::SingleConnection).await.unwrap();
    assert_eq!(h.core.settings().await.acceleration, Acceleration::SingleConnection);

    let mut events = h.core.subscribe_events();
    let off_id = h
        .core
        .create_download(CreateDownloadRequest::new(origin.file_url(), ""))
        .await
        .unwrap();
    assert_eq!(h.wait_terminal(off_id, Duration::from_secs(60)).await, DownloadState::Completed);
    let seen = boost_events(&mut events, off_id).await;
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|b| b.mode == Acceleration::SingleConnection && b.state == VoltBoostState::SingleConnection),
        "the global default must reach the engine: {seen:?}"
    );
    assert_eq!(origin.stats().peak_concurrency(), 1, "Off means one connection");

    // This download chooses Auto despite the global Off.
    let origin = TestOrigin::start(throttled(6 * 1024 * 1024, 2 * 1024 * 1024))
        .await
        .unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.policy.acceleration = Some(Acceleration::Automatic);
    let auto_id = h.core.create_download(req).await.unwrap();
    assert_eq!(h.wait_terminal(auto_id, Duration::from_secs(60)).await, DownloadState::Completed);
    let seen = boost_events(&mut events, auto_id).await;
    assert!(
        seen.iter().all(|b| b.mode == Acceleration::Automatic),
        "a per-download choice outranks the global default: {seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_acceleration_survives_a_restart() {
    let h = Harness::start().await;
    h.core.set_acceleration(Acceleration::SingleConnection).await.unwrap();
    h.core.shutdown().await.unwrap();

    let mut cfg = CoreConfig::new(h.state_dir(), h.download_dir());
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let reopened = VoltGetCore::start(cfg).await.unwrap();
    assert_eq!(reopened.settings().await.acceleration, Acceleration::SingleConnection);
    reopened.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_a_downloads_mode_applies_when_it_next_starts() {
    let origin = TestOrigin::start(throttled(16 * 1024 * 1024, 1024 * 1024))
        .await
        .unwrap();
    let h = Harness::start().await;
    let id = h
        .core
        .create_download(CreateDownloadRequest::new(origin.file_url(), ""))
        .await
        .unwrap();
    h.wait_for(id, Duration::from_secs(20), |d| d.summary.downloaded_bytes > 0).await;

    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(20), |d| d.summary.state == DownloadState::Paused).await;
    h.core.set_download_acceleration(id, Acceleration::SingleConnection).await.unwrap();

    let mut events = h.core.subscribe_events();
    h.core.resume(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(20), |d| d.volt_boost.is_some()).await;
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(d.volt_boost.as_ref().unwrap().mode, Acceleration::SingleConnection);
    let seen = boost_events(&mut events, id).await;
    assert!(seen.iter().all(|b| b.mode == Acceleration::SingleConnection), "{seen:?}");

    h.core.cancel(id).await.unwrap();
    assert!(
        h.core
            .set_download_acceleration(DownloadId(9_999_999), Acceleration::Automatic)
            .await
            .is_err(),
        "an unknown download must be refused"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_origin_without_ranges_reports_volt_boost_unavailable() {
    let mut b = throttled(4 * 1024 * 1024, 512 * 1024);
    b.support_ranges = false;
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;

    let id = h
        .core
        .create_download(CreateDownloadRequest::new(origin.file_url(), ""))
        .await
        .unwrap();
    // Said at the start by the Core, then by the engine's every reading: the
    // same words both times (102). The engine's used to be Multi-Link's, so
    // the reason changed once the first reading arrived.
    for reading in [false, true] {
        h.wait_for(id, Duration::from_secs(20), |d| {
            d.volt_boost.is_some() && (!reading || d.multi_link_reason.is_some())
        })
        .await;
        let d = h.core.get_download(id).await.unwrap();
        let vb = d.volt_boost.unwrap();
        assert_eq!(vb.state, VoltBoostState::Unavailable);
        assert_eq!(
            vb.reason.as_deref(),
            Some("This server doesn't support segmented downloads."),
            "after an engine reading: {reading}"
        );
        assert!(!d.multi_link_active);
    }
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(
        d.multi_link_reason.as_deref(),
        Some("Multi-Link unavailable: server does not support resumable byte-range requests"),
        "Multi-Link keeps its own reason"
    );
    h.core.cancel(id).await.unwrap();
}

// ── Browser handoff support: idempotency, durability, cookies at rest ─────

async fn reopen(h: &Harness) -> VoltGetCore {
    let mut cfg = CoreConfig::new(h.state_dir(), h.download_dir());
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    VoltGetCore::start(cfg).await.unwrap()
}

fn browser_request(url: String, key: &str, private: bool) -> CreateDownloadRequest {
    CreateDownloadRequest {
        start_immediately: false,
        idempotency_key: Some(key.into()),
        source: Some(voltget_app_api::DownloadSource {
            kind: voltget_app_api::DownloadSourceKind::BrowserHandoff,
            browser: Some("Brave".into()),
            private,
        }),
        ..CreateDownloadRequest::new(url, "")
    }
}

#[tokio::test]
async fn the_same_idempotency_key_never_creates_two_downloads() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024)))
        .await
        .unwrap();
    let h = Harness::start().await;
    let key = "3f1c2d0e-9a8b-4c7d-8e6f-5a4b3c2d1e0f";

    // Concurrent retries of one handoff, as a reconnecting extension could send.
    let results = futures_join_all((0..8).map(|_| h.core.create_download_keyed(browser_request(origin.file_url(), key, false)))).await;
    let ids: std::collections::BTreeSet<_> = results.iter().map(|r| r.as_ref().unwrap().0).collect();
    assert_eq!(ids.len(), 1, "every retry must resolve to one download: {results:?}");
    assert_eq!(results.iter().filter(|r| !r.as_ref().unwrap().1).count(), 1, "exactly one creation");
    assert_eq!(h.core.list_downloads().await.len(), 1);

    // And across a restart: the key is part of the durable record.
    let id = *ids.iter().next().unwrap();
    h.core.shutdown().await.unwrap();
    let reopened = reopen(&h).await;
    assert_eq!(reopened.find_by_idempotency_key(key).await.map(|s| s.id), Some(id));
    let (again, duplicate) = reopened
        .create_download_keyed(browser_request(origin.file_url(), key, false))
        .await
        .unwrap();
    assert_eq!((again, duplicate), (id, true));
    reopened.shutdown().await.unwrap();
}

/// Minimal join_all so the tests need no extra crate.
async fn futures_join_all<F: std::future::Future>(futs: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let handles: Vec<_> = futs.into_iter().map(Box::pin).collect();
    let mut out = Vec::with_capacity(handles.len());
    // Poll all concurrently by racing them through a JoinSet-free select loop.
    let mut pending: Vec<Option<std::pin::Pin<Box<F>>>> = handles.into_iter().map(Some).collect();
    let mut results: Vec<Option<F::Output>> = (0..pending.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut done = true;
        for (i, slot) in pending.iter_mut().enumerate() {
            if let Some(f) = slot {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => {
                        results[i] = Some(v);
                        *slot = None;
                    }
                    std::task::Poll::Pending => done = false,
                }
            }
        }
        if done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    out.extend(results.into_iter().map(|r| r.unwrap()));
    out
}

#[tokio::test]
async fn a_download_that_could_not_be_persisted_does_not_exist() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024)))
        .await
        .unwrap();
    let h = Harness::start().await;

    // Make the job store unwritable: replace the state directory with a file.
    tokio::fs::remove_dir_all(h.state_dir()).await.unwrap();
    tokio::fs::write(h.state_dir(), b"not a directory").await.unwrap();

    let key = "0b9c8d7e-6f5a-4b3c-9d2e-1f0a9b8c7d6e";
    let err = h
        .core
        .create_download_keyed(browser_request(origin.file_url(), key, false))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreApiError::Store(_)), "{err:?}");
    assert!(h.core.list_downloads().await.is_empty(), "an unsaved job must be rolled back");
    assert!(h.core.find_by_idempotency_key(key).await.is_none(), "a retry must not find a phantom job");

    // Once the store is writable again the same key creates it for real.
    tokio::fs::remove_file(h.state_dir()).await.unwrap();
    tokio::fs::create_dir_all(h.state_dir()).await.unwrap();
    let (_, duplicate) = h
        .core
        .create_download_keyed(browser_request(origin.file_url(), key, false))
        .await
        .unwrap();
    assert!(!duplicate);
}

#[tokio::test]
async fn cookies_are_sealed_on_disk_and_still_authorise_after_a_restart() {
    let body = Behaviour::pseudo_random(64 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.require_cookie = Some("sid=abc123-secret".into());
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;

    let mut req = browser_request(origin.file_url(), "7a6b5c4d-3e2f-4a1b-8c9d-0e1f2a3b4c5d", false);
    // Sealing applies to every non-private cookie. The origin is on loopback,
    // which a browser-sourced download may not reach, so this job is not
    // marked as coming from a browser.
    req.source = None;
    req.cookie = Some("sid=abc123-secret".into());
    req.file_name = Some("authed.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    h.core.shutdown().await.unwrap();

    let stored = tokio::fs::read_to_string(h.state_dir().join("voltget-jobs.json")).await.unwrap();
    assert!(!stored.contains("abc123-secret"), "a cookie was written to the job store in plaintext");

    let reopened = reopen(&h).await;
    reopened.start_download(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let d = reopened.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
            break;
        }
        assert!(Instant::now() < deadline, "download did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let path = reopened.get_download(id).await.unwrap().summary.destination;
    assert_eq!(tokio::fs::read(path).await.unwrap(), body.as_ref());
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_browser_sourced_download_may_not_reach_this_machine_but_a_user_one_may() {
    let body = Behaviour::pseudo_random(16 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let h = Harness::start().await;

    let mut from_page = browser_request(origin.file_url(), "1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f", false);
    from_page.start_immediately = true;
    let blocked = h.core.create_download(from_page).await.unwrap();
    let user = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut blocked_done, mut user_done) = (None, None);
    while blocked_done.is_none() || user_done.is_none() {
        for (id, slot) in [(blocked, &mut blocked_done), (user, &mut user_done)] {
            let d = h.core.get_download(id).await.unwrap();
            if d.summary.state.is_terminal() {
                *slot = Some(d.summary);
            }
        }
        assert!(Instant::now() < deadline, "downloads did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let blocked = blocked_done.unwrap();
    assert_eq!(blocked.state, DownloadState::Failed);
    let err = blocked.error.unwrap();
    assert_eq!(err.kind, DownloadErrorKind::Rejected);
    assert!(!err.retryable, "retrying cannot change where the host points");
    assert!(err.message.contains("points at this computer"), "{}", err.message);
    assert_eq!(user_done.unwrap().state, DownloadState::Completed);
}

#[tokio::test]
async fn a_private_window_cookie_is_never_written_to_disk() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.require_cookie = Some("sid=incognito-only".into());
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;

    let mut req = browser_request(origin.file_url(), "1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5e", true);
    req.cookie = Some("sid=incognito-only".into());
    let id = h.core.create_download(req).await.unwrap();
    h.core.shutdown().await.unwrap();

    let stored = tokio::fs::read_to_string(h.state_dir().join("voltget-jobs.json")).await.unwrap();
    assert!(!stored.contains("incognito-only"));
    assert!(!stored.contains("sealed_cookie"), "not even sealed");

    // After a restart the private download has no cookie, so the origin
    // refuses it: the session did not survive the private window.
    let reopened = reopen(&h).await;
    reopened.start_download(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let d = reopened.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            assert_eq!(d.summary.state, DownloadState::Failed);
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    reopened.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_download_tells_subscribers_it_is_gone() {
    // A shell keeps its own list; without this event a removed download stayed
    // on screen as "failed" until something else forced a resync.
    let origin = TestOrigin::start(slow_origin_behaviour(4 * 1024 * 1024)).await.unwrap();
    let h = Harness::start().await;
    let mut events = h.core.subscribe_events();
    let id = start_slow(&h, &origin).await;
    h.core.remove(id, true).await.unwrap();
    let removed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(voltget_app_api::CoreEvent::DownloadRemoved { id: gone }) = events.recv().await {
                break gone;
            }
        }
    })
    .await
    .expect("a DownloadRemoved event");
    assert_eq!(removed, id);
    assert!(h.core.snapshot().await.downloads.iter().all(|d| d.id != id));
}

#[tokio::test]
async fn removing_a_running_download_with_its_file_leaves_nothing_on_disk() {
    // remove() used to drop the record while the cancelled session still had
    // the partial file open, so neither the delete nor the session's clean-up
    // removed it.
    let origin = TestOrigin::start(slow_origin_behaviour(8 * 1024 * 1024)).await.unwrap();
    let h = Harness::start().await;
    // Removed straight away, while the session is still probing: the race in
    // which the session went on to create the file after its record was gone.
    let id = start_slow(&h, &origin).await;
    h.core.remove(id, true).await.unwrap();
    assert!(h.core.get_download(id).await.is_none());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let leftovers: Vec<_> = std::fs::read_dir(h.download_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect();
    assert!(leftovers.is_empty(), "resume state or data left behind: {leftovers:?}");
}

// ── Remove never destroys what the user has ────────────────────────────────

/// A download that finished, and the path its file is at.
async fn completed(h: &Harness) -> (DownloadId, PathBuf, Vec<u8>, TestOrigin) {
    let body = Behaviour::pseudo_random(96 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Completed);
    let dest = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert!(dest.is_file());
    (id, dest, body.to_vec(), origin)
}

#[tokio::test]
async fn removing_a_completed_download_from_the_list_keeps_its_file() {
    // Remove and Remove Completed used to run the cancel clean-up, which
    // deletes whatever is at the destination: the finished file itself.
    let h = Harness::start().await;
    let (id, dest, body, _origin) = completed(&h).await;
    h.core.remove(id, false).await.unwrap();
    assert!(h.core.get_download(id).await.is_none(), "the record is gone");
    assert_eq!(std::fs::read(&dest).expect("the file is still there"), body, "and untouched");
}

#[tokio::test]
async fn removing_every_completed_download_keeps_every_file() {
    // What Remove Completed from List does: one remove per completed row.
    let h = Harness::start().await;
    let mut done = Vec::new();
    for _ in 0..3 {
        done.push(completed(&h).await);
    }
    for (id, ..) in &done {
        h.core.remove(*id, false).await.unwrap();
    }
    assert!(h.core.list_downloads().await.is_empty());
    for (_, dest, body, _) in &done {
        assert_eq!(&std::fs::read(dest).unwrap(), body);
    }
}

#[tokio::test]
async fn a_completed_download_cannot_be_cancelled_into_deleting_its_file() {
    let h = Harness::start().await;
    let (id, dest, body, _origin) = completed(&h).await;
    let err = h.core.cancel(id).await.expect_err("cancelling a finished download is refused");
    assert!(matches!(err, CoreApiError::InvalidTransition { action: "cancel", .. }), "{err:?}");
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Completed);
    assert_eq!(std::fs::read(&dest).unwrap(), body);
}

#[tokio::test]
async fn removing_a_completed_download_with_its_file_deletes_only_that_file() {
    let h = Harness::start().await;
    let (keep, keep_dest, keep_body, _o1) = completed(&h).await;
    let (id, dest, _, _o2) = completed(&h).await;
    h.core.remove(id, true).await.unwrap();
    assert!(!dest.exists(), "asked for, so deleted");
    assert_eq!(std::fs::read(&keep_dest).unwrap(), keep_body, "and nothing else");
    assert!(h.core.get_download(keep).await.is_some());
}

#[tokio::test]
async fn removing_a_download_whose_file_is_already_gone_just_forgets_it() {
    let h = Harness::start().await;
    let (id, dest, _, _origin) = completed(&h).await;
    std::fs::remove_file(&dest).unwrap();
    h.core.remove(id, false).await.expect("remove does not need the file");
    let (id, dest, _, _origin) = completed(&h).await;
    std::fs::remove_file(&dest).unwrap();
    h.core.remove(id, true).await.expect("nor does remove-and-delete");
    assert!(h.core.list_downloads().await.is_empty());
}

/// B-37: the finished file was deleted outside VoltGet and a person saved a
/// file of their own under that name since. Remove and delete must leave it.
#[tokio::test]
async fn removing_a_completed_download_with_its_file_leaves_a_file_put_at_its_name_since() {
    let h = Harness::start().await;
    let (id, dest, _, _origin) = completed(&h).await;
    std::fs::remove_file(&dest).unwrap();
    std::fs::write(&dest, b"a person keeps this").unwrap();
    h.core.remove(id, true).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"a person keeps this", "a file VoltGet never wrote was deleted");
    assert!(h.core.get_download(id).await.is_none());
}

/// Round 97 (E4): Remove and delete on an unfinished download leaves a file
/// another program saved under its planned name since; only its own staged
/// data goes.
#[tokio::test]
async fn removing_an_unfinished_download_with_its_file_leaves_a_file_it_never_published() {
    let origin = TestOrigin::start(slow_origin_behaviour(4 * 1024 * 1024)).await.unwrap();
    let h = Harness::start().await;
    let id = start_slow(&h, &origin).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.state == DownloadState::Paused).await;
    let dest = std::path::PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert!(!dest.exists(), "an unfinished download's bytes are staged");
    std::fs::write(&dest, b"theirs").unwrap();
    h.core.remove(id, true).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"theirs", "a file VoltGet never wrote was deleted");
    assert!(h.core.get_download(id).await.is_none());
}

#[tokio::test]
async fn removing_a_paused_download_forgets_it_and_its_resume_state() {
    let origin = TestOrigin::start(slow_origin_behaviour(4 * 1024 * 1024)).await.unwrap();
    let h = Harness::start().await;
    let id = start_slow(&h, &origin).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.state == DownloadState::Paused).await;
    h.core.remove(id, false).await.unwrap();
    assert!(h.core.get_download(id).await.is_none());
    // Unfinished data is VoltGet's own, useless without the record.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left: Vec<_> = std::fs::read_dir(h.download_dir()).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

#[tokio::test]
async fn removing_a_failed_download_forgets_it() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.force_status = Some(404);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Failed);
    h.core.remove(id, false).await.unwrap();
    assert!(h.core.get_download(id).await.is_none());
}

// ── unfinished data lives in a part file ────────────────────────────────────

#[tokio::test]
async fn an_unfinished_download_never_has_a_file_with_its_final_name() {
    let origin = TestOrigin::start(slow_origin_behaviour(2 * 1024 * 1024)).await.unwrap();
    let h = Harness::start().await;
    let id = start_slow(&h, &origin).await;
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.downloaded_bytes > 64 * 1024).await;
    let dest = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    let part = h.core.partial_file(id).await.unwrap();
    assert!(!dest.exists() && part.exists(), "downloading: only the part file");
    assert_ne!(part.parent(), dest.parent(), "and it is staged, not beside the file");
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.state == DownloadState::Paused).await;
    assert!(!dest.exists() && part.exists(), "paused: still only the part file");
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    assert!(dest.exists() && !part.exists(), "finished: the file has its name, the part file is gone");
    assert_eq!(sha256_file(&dest).await, sha256_of(&Behaviour::pseudo_random(2 * 1024 * 1024)));
}

#[tokio::test]
async fn a_name_taken_while_downloading_is_never_overwritten() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(slow_origin_behaviour(1024 * 1024)).await.unwrap();
    let h = Harness::start().await;
    let id = start_slow(&h, &origin).await;
    let dest = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    // Something else writes a file with that name while VoltGet downloads.
    std::fs::write(&dest, b"another program's file").unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    assert_eq!(std::fs::read(&dest).unwrap(), b"another program's file");
    let landed = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    assert_ne!(landed, dest, "the record says where it really finished");
    assert_eq!(sha256_file(&landed).await, sha256_of(&body));
}

// ── origins without ranges, or without a length ─────────────────────────────

/// An origin that answers every request with the whole body and `200`.
fn rangeless(len: usize, send_length: bool, throttle: Option<u64>) -> (Behaviour, Vec<u8>) {
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.support_ranges = false;
    b.send_length = send_length;
    b.throttle_bps = throttle;
    (b, body.to_vec())
}

#[tokio::test]
async fn a_rangeless_download_paused_and_resumed_starts_over_and_is_intact() {
    // Reported by the audit as suspected: the restored ledger said the first
    // bytes were committed, and the single stream wrote from byte 0 again.
    let (b, body) = rangeless(1536 * 1024, true, Some(256 * 1024));
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    // This path used to report no progress at all: the row never left
    // Probing until it was finished.
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.downloaded_bytes > 256 * 1024).await;
    assert_eq!(h.core.get_download(id).await.unwrap().summary.total_bytes, Some(body.len() as u64));
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.state == DownloadState::Paused).await;
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(sha256_file(Path::new(&d.summary.destination)).await, sha256_of(&body));
    assert_eq!(d.summary.total_bytes, Some(body.len() as u64));
}

#[tokio::test]
async fn a_download_with_no_length_streams_to_the_end() {
    let (b, body) = rangeless(700 * 1024, false, None);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(sha256_file(Path::new(&d.summary.destination)).await, sha256_of(&body));
    assert_eq!(d.summary.total_bytes, Some(body.len() as u64), "known once it is finished");
    assert_eq!(d.summary.downloaded_bytes, body.len() as u64);
}

#[tokio::test]
async fn while_the_length_is_unknown_progress_counts_bytes_and_invents_no_total() {
    let (b, body) = rangeless(1024 * 1024, false, Some(512 * 1024));
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.downloaded_bytes > 64 * 1024).await;
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Downloading);
    assert_eq!(d.summary.total_bytes, None, "no total is invented while the length is unknown");
    assert!(d.summary.speed_bps > 0, "the speed is still shown");
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(sha256_file(Path::new(&d.summary.destination)).await, sha256_of(&body));
}

#[tokio::test]
async fn an_unknown_length_download_paused_resumes_from_the_start_and_cancel_cleans_up() {
    let (b, body) = rangeless(1024 * 1024, false, Some(512 * 1024));
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start().await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.downloaded_bytes > 128 * 1024).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.state == DownloadState::Paused).await;
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Completed);
    let dest = h.core.get_download(id).await.unwrap().summary.destination;
    assert_eq!(sha256_file(Path::new(&dest)).await, sha256_of(&body));

    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.downloaded_bytes > 64 * 1024).await;
    let dest = h.core.get_download(id).await.unwrap().summary.destination;
    h.core.cancel(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(10)).await, DownloadState::Cancelled);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!Path::new(&dest).exists(), "a cancelled stream leaves nothing behind");
}

#[tokio::test]
async fn a_stream_cut_short_fails_and_is_never_called_complete() {
    for send_length in [true, false] {
        let (mut b, _) = rangeless(512 * 1024, send_length, None);
        b.fail_after_bytes = Some(100 * 1024);
        let origin = TestOrigin::start(b).await.unwrap();
        let h = Harness::start().await;
        // One attempt: what a retry does is tests/retry.rs.
        h.core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
        let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
        assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Failed, "length sent: {send_length}");
        let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
        assert!(e.retryable, "a cut connection is worth another try: {e:?}");
    }
}

#[tokio::test]
async fn an_empty_file_is_a_finished_download_not_a_failure() {
    // Content-Length: 0. A range probe of it is answered 416 `bytes */0`.
    let origin = TestOrigin::start(Behaviour::serving(Vec::<u8>::new())).await.unwrap();
    let h = Harness::start().await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(std::fs::metadata(&d.summary.destination).unwrap().len(), 0);
    assert_eq!(d.summary.total_bytes, Some(0));
}

// ── the frozen contract ────────────────────────────────────────────────────

/// Version 3. Version 2 removed `max_concurrent_downloads` from
/// `GlobalSettings`; version 3 renamed Volt Boost's `auto`/`off` to
/// acceleration's `automatic`/`single_connection` and added the metered
/// policy. The rule this contract is written under is that removing a field or
/// changing its meaning bumps the version, so the shell can refuse a Core it
/// does not understand instead of quietly misreading it. Older stores still
/// load (the contract-2 case is `tests/acceleration.rs`).
#[tokio::test]
async fn the_contract_is_version_three_and_still_reads_a_version_one_store() {
    assert_eq!(voltget_app_api::CONTRACT_VERSION, 3);

    // A store written by the previous version: a real one from this build,
    // relabelled as version 1 and given back the field that was removed. That
    // is a truer fixture than a hand-written record, which would only prove
    // that the JSON someone typed matches today's struct.
    let h = Harness::start().await;
    let (state_dir, download_dir) = (h.state_dir(), h.download_dir());
    let mut req = CreateDownloadRequest::new("https://example.invalid/old.bin", "");
    req.file_name = Some("old.bin".into());
    req.start_immediately = false;
    let id = h.core.create_download(req).await.unwrap();
    h.core.shutdown().await.unwrap();

    let store = state_dir.join("voltget-jobs.json");
    // The store is written compact; indent it so the edits below read.
    let raw = tokio::fs::read_to_string(&store).await.unwrap();
    let current = serde_json::to_string_pretty(&serde_json::from_str::<serde_json::Value>(&raw).unwrap()).unwrap();
    assert!(current.contains("\"contract_version\": 3"), "this build should write version 3");
    let downgraded = current
        .replace("\"contract_version\": 3", "\"contract_version\": 1")
        .replace(
            "\"global_limit_bps\": null",
            "\"global_limit_bps\": null,
    \"max_concurrent_downloads\": 3",
        );
    tokio::fs::write(&store, downgraded).await.unwrap();

    let mut cfg = CoreConfig::new(&state_dir, &download_dir);
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let core = VoltGetCore::start(cfg).await.expect("a version 1 store must still load");
    let old = core.get_download(id).await.expect("the download from the old store");
    assert_eq!(old.summary.file_name, "old.bin");

    // It is re-saved at the current version, and the removed field is gone.
    assert_eq!(core.snapshot().await.contract_version, 3);
    core.shutdown().await.unwrap();
    let rewritten: serde_json::Value = serde_json::from_str(&tokio::fs::read_to_string(&store).await.unwrap()).unwrap();
    assert_eq!(rewritten["contract_version"], 3);
    assert!(!rewritten.to_string().contains("max_concurrent_downloads"));
}

// ── a store this build did not write, or a damaged one ─────────────────────

/// Two paused downloads in a real store, then the store's JSON as text.
async fn real_store() -> (Harness, PathBuf, Vec<DownloadId>, String) {
    let h = Harness::start().await;
    let mut ids = Vec::new();
    for name in ["one.bin", "two.bin"] {
        let mut req = CreateDownloadRequest::new(format!("https://example.invalid/{name}"), "");
        req.file_name = Some(name.into());
        req.start_immediately = false;
        ids.push(h.core.create_download(req).await.unwrap());
    }
    h.core.set_global_limit(Some(123_456)).await.unwrap();
    h.core.shutdown().await.unwrap();
    let store = h.state_dir().join("voltget-jobs.json");
    let text = tokio::fs::read_to_string(&store).await.unwrap();
    (h, store, ids, text)
}

async fn reopen_at(h: &Harness) -> VoltGetCore {
    reopen(h).await
}

fn backups(h: &Harness) -> Vec<String> {
    std::fs::read_dir(h.state_dir())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        // The copies kept of a store as it was; not the previous save every
        // save keeps (ENG-066), which is the store's own and always there.
        .filter(|n| n.ends_with(".bak") && n != "voltget-jobs.json.bak")
        .collect()
}

/// Without the store's previous save, as a store from before ENG-066 or one
/// whose previous save is gone: nothing to restore from.
fn without_previous_save(h: &Harness) {
    let _ = std::fs::remove_file(h.state_dir().join("voltget-jobs.json.bak"));
}

/// Replace the first `"key": value` of a job with `to`, as text.
fn with_field(json: &str, key: &str, to: &str) -> String {
    let mut v: serde_json::Value = serde_json::from_str(json).unwrap();
    v["jobs"][0][key] = serde_json::from_str(to).unwrap();
    serde_json::to_string_pretty(&v).unwrap()
}

#[tokio::test]
async fn an_unknown_state_from_a_newer_build_does_not_stop_voltget_starting() {
    let (h, store, ids, text) = real_store().await;
    tokio::fs::write(&store, with_field(&text, "state", "\"hibernating\"")).await.unwrap();
    let core = reopen_at(&h).await;
    let d = core.get_download(ids[0]).await.expect("still there");
    assert_eq!(d.summary.state, DownloadState::Paused, "an unknown state reads as paused");
    assert!(core.get_download(ids[1]).await.is_some());
    let r = core.store_recovery().expect("reported");
    assert!(r.notes.iter().any(|n| n.contains("state")), "{r:?}");
    assert_eq!(backups(&h).len(), 1, "the store as it was is kept");
    core.shutdown().await.unwrap();

    // Written back in this build's form: the next start is clean and makes
    // no second copy.
    let core = reopen_at(&h).await;
    assert!(core.store_recovery().is_none());
    assert_eq!(backups(&h).len(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn one_unreadable_download_is_set_aside_and_the_rest_load() {
    let (h, store, ids, text) = real_store().await;
    without_previous_save(&h);
    tokio::fs::write(&store, with_field(&text, "destination", "{\"not\": \"a path\"}")).await.unwrap();
    let core = reopen_at(&h).await;
    assert!(core.get_download(ids[0]).await.is_none(), "the damaged one is set aside");
    assert!(core.get_download(ids[1]).await.is_some(), "the other one is not lost with it");
    let r = core.store_recovery().unwrap();
    assert_eq!(r.unreadable_downloads, 1);
    let backup = std::fs::read_to_string(r.backup.unwrap()).unwrap();
    assert!(backup.contains("one.bin"), "the damaged record is kept in the copy");
    // Its number is not given to the next download.
    let mut req = CreateDownloadRequest::new("https://example.invalid/new.bin", "");
    req.start_immediately = false;
    let new = core.create_download(req).await.unwrap();
    assert!(new.0 > ids[1].0.max(ids[0].0));
    assert_eq!(core.settings().await.global_limit_bps, Some(123_456), "settings unharmed");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_unknown_setting_falls_back_to_its_default_and_keeps_the_others() {
    let (h, store, ids, text) = real_store().await;
    let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["settings"]["metered_networks"] = serde_json::json!("only_on_tuesdays");
    tokio::fs::write(&store, serde_json::to_string(&v).unwrap()).await.unwrap();
    let core = reopen_at(&h).await;
    let s = core.settings().await;
    assert_eq!(s.global_limit_bps, Some(123_456), "the readable settings survive");
    assert_eq!(s.metered_networks, voltget_app_api::MeteredPolicy::default());
    assert_eq!(core.list_downloads().await.len(), ids.len());
    assert!(core.store_recovery().unwrap().notes.iter().any(|n| n.contains("metered_networks")));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_store_from_a_newer_contract_is_read_as_far_as_understood_and_kept() {
    let (h, store, ids, text) = real_store().await;
    let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["contract_version"] = serde_json::json!(voltget_app_api::CONTRACT_VERSION + 1);
    v["a_future_section"] = serde_json::json!({"anything": [1, 2, 3]});
    v["jobs"][1]["a_future_field"] = serde_json::json!(true);
    tokio::fs::write(&store, serde_json::to_string(&v).unwrap()).await.unwrap();
    let core = reopen_at(&h).await;
    assert_eq!(core.list_downloads().await.len(), ids.len(), "nothing lost");
    let r = core.store_recovery().unwrap();
    assert_eq!(r.newer_contract, Some(voltget_app_api::CONTRACT_VERSION + 1));
    let kept = std::fs::read_to_string(r.backup.unwrap()).unwrap();
    assert!(kept.contains("a_future_section"), "what the newer build wrote is kept for it");
    // And not only in the copy: this build writes it back when it saves, so
    // the newer build finds its own fields again after a downgrade and back.
    core.set_global_limit(Some(222_222)).await.unwrap();
    core.shutdown().await.unwrap();
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&store).unwrap()).unwrap();
    assert_eq!(saved["a_future_section"], serde_json::json!({"anything": [1, 2, 3]}));
    let job = saved["jobs"].as_array().unwrap().iter().find(|j| j["id"] == serde_json::json!(ids[1].0)).unwrap();
    assert_eq!(job["a_future_field"], serde_json::json!(true));
    assert_eq!(saved["settings"]["global_limit_bps"], serde_json::json!(222_222), "this build's own change is saved");
    assert_eq!(saved["contract_version"], serde_json::json!(voltget_app_api::CONTRACT_VERSION));
}

#[tokio::test]
async fn a_setting_added_by_a_later_build_survives_a_save_by_this_one() {
    let (h, store, _ids, text) = real_store().await;
    let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["settings"]["a_future_setting"] = serde_json::json!("on");
    tokio::fs::write(&store, serde_json::to_string(&v).unwrap()).await.unwrap();
    let core = reopen_at(&h).await;
    core.set_global_limit(Some(1_000_000)).await.unwrap();
    core.shutdown().await.unwrap();
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&store).unwrap()).unwrap();
    assert_eq!(saved["settings"]["a_future_setting"], serde_json::json!("on"));
    assert_eq!(saved["settings"]["global_limit_bps"], serde_json::json!(1_000_000));
}

#[tokio::test]
async fn a_download_whose_resume_state_is_unreadable_starts_over_intact() {
    let origin = TestOrigin::start(slow_origin_behaviour(2 * 1024 * 1024)).await.unwrap();
    let h = Harness::start().await;
    let id = start_slow(&h, &origin).await;
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.downloaded_bytes > 128 * 1024).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), |d| d.summary.state == DownloadState::Paused).await;
    let dest = h.core.get_download(id).await.unwrap().summary.destination;
    let state_files = h.core.resume_state_files(id).await;
    assert!(state_files.iter().any(|p| p.exists()), "there is resume state to damage");
    for p in state_files {
        if p.exists() {
            std::fs::write(&p, b"{ damaged").unwrap();
        }
    }
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed, "{:?}", h.core.get_download(id).await.unwrap().summary.error);
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    assert_eq!(sha256_file(Path::new(&dest)).await, sha256_of(&body));
}

/// ENG-066: with the store's previous save beside it, a download that no
/// longer reads comes back from it instead of being set aside, and a store
/// that no longer reads at all is loaded from it; the damaged store is kept.
#[tokio::test]
async fn what_no_longer_reads_comes_back_from_the_previous_save() {
    let (h, store, ids, text) = real_store().await;
    assert!(h.state_dir().join("voltget-jobs.json.bak").exists(), "every save keeps the one before it");
    tokio::fs::write(&store, with_field(&text, "destination", "{\"not\": \"a path\"}")).await.unwrap();
    let core = reopen_at(&h).await;
    assert!(core.get_download(ids[0]).await.is_some(), "restored, not set aside");
    assert!(core.get_download(ids[1]).await.is_some());
    let r = core.store_recovery().unwrap();
    assert!(r.restored_from_previous_save && r.unreadable_downloads == 0, "{r:?}");
    assert!(std::fs::read_to_string(r.backup.unwrap()).unwrap().contains("\"a path\""), "the damaged store is kept as it was");
    core.shutdown().await.unwrap();

    tokio::fs::write(&store, b"\0\0garbage{{{").await.unwrap();
    let core = reopen_at(&h).await;
    assert_eq!(core.list_downloads().await.len(), 2, "loaded from the previous save");
    let r = core.store_recovery().unwrap();
    assert!(r.restored_from_previous_save && !r.unreadable_store, "{r:?}");
    assert_eq!(std::fs::read(r.backup.unwrap()).unwrap(), b"\0\0garbage{{{");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_store_that_is_not_json_at_all_is_kept_and_voltget_starts_empty() {
    let (h, store, _ids, _) = real_store().await;
    without_previous_save(&h);
    tokio::fs::write(&store, b"\0\0garbage{{{").await.unwrap();
    let core = reopen_at(&h).await;
    assert!(core.list_downloads().await.is_empty());
    let r = core.store_recovery().unwrap();
    assert!(r.unreadable_store);
    assert_eq!(std::fs::read(r.backup.unwrap()).unwrap(), b"\0\0garbage{{{");
    core.shutdown().await.unwrap();
}
