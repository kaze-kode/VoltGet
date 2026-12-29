// SPDX-License-Identifier: AGPL-3.0-only
//! A server that takes the connection and never answers holds up its own
//! download and nothing else: not the start of VoltGet, not a call from a
//! window or a browser, not the next download in the queue, and not the slot
//! of a download the user has paused (RC4).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, RetryPolicy, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

/// How long the silent server keeps its answer back: far beyond what any
/// test here allows a call to take, so a pass cannot be luck.
const SILENT: Duration = Duration::from_secs(12);
/// What a call that waits for no server may take, on a loaded machine.
const AT_ONCE: Duration = Duration::from_secs(4);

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

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-slow-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn core(dir: &Path) -> Arc<VoltGetCore> {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    Arc::new(VoltGetCore::start(cfg).await.unwrap())
}

async fn silent() -> TestOrigin {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.response_delay = Some(SILENT);
    TestOrigin::start(b).await.unwrap()
}

async fn good() -> TestOrigin {
    TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap()
}

fn named(origin: &TestOrigin, name: &str) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some(name.into());
    req
}

async fn state(core: &VoltGetCore, id: DownloadId) -> DownloadState {
    core.get_download(id).await.unwrap().summary.state
}

async fn until(core: &VoltGetCore, id: DownloadId, want: DownloadState, within: Duration) {
    let began = Instant::now();
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == want {
            return;
        }
        assert!(began.elapsed() < within, "not {want:?} within {within:?}: {:?} waiting {:?} error {:?}", s.state, s.waiting, s.error);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Every request that can start a download returns once it is recorded. A
/// browser gives up its own download only on that answer, and a dialog stays
/// open until it comes.
#[tokio::test(flavor = "multi_thread")]
async fn adding_starting_and_resuming_do_not_wait_for_the_server() {
    let dir = scratch("calls");
    let origin = silent().await;
    let core = core(&dir.0).await;

    let began = Instant::now();
    let id = core.create_download(named(&origin, "a.bin")).await.unwrap();
    assert!(began.elapsed() < AT_ONCE, "create took {:?}", began.elapsed());
    assert_eq!(state(&core, id).await, DownloadState::Probing, "its start is under way");

    let mut later = named(&origin, "b.bin");
    later.start_immediately = false;
    let b = core.create_download(later).await.unwrap();
    let began = Instant::now();
    core.start_download(b).await.unwrap();
    assert!(began.elapsed() < AT_ONCE, "start took {:?}", began.elapsed());

    core.pause(b).await.unwrap();
    let began = Instant::now();
    core.resume(b).await.unwrap();
    assert!(began.elapsed() < AT_ONCE, "resume took {:?}", began.elapsed());

    let began = Instant::now();
    core.shutdown().await.unwrap();
    assert!(began.elapsed() < AT_ONCE, "shutdown took {:?}", began.elapsed());
}

/// The window opens only after the Core has started: a download that was
/// waiting for its turn when VoltGet closed starts again by itself, and must
/// not decide when the window opens.
#[tokio::test(flavor = "multi_thread")]
async fn voltget_starts_at_once_with_a_waiting_download_whose_server_is_silent() {
    let dir = scratch("boot");
    let origin = silent().await;
    let first = core(&dir.0).await;
    let queue = first.create_queue("One", 1).await.unwrap();
    let mut ids = Vec::new();
    for name in ["a.bin", "b.bin"] {
        let (c, mut req) = (first.clone(), named(&origin, name));
        req.queue = Some(queue);
        tokio::spawn(async move { c.create_download(req).await });
        let began = Instant::now();
        while first.list_downloads().await.len() == ids.len() {
            assert!(began.elapsed() < AT_ONCE);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ids = first.list_downloads().await.iter().map(|d| d.id).collect();
    }
    let waiting = *ids.iter().max().unwrap();
    until(&first, waiting, DownloadState::Queued, AT_ONCE).await;
    first.shutdown().await.unwrap();
    drop(first);

    let began = Instant::now();
    let second = core(&dir.0).await;
    let took = began.elapsed();
    assert_eq!(state(&second, waiting).await, DownloadState::Probing, "the waiting download starts again by itself");
    assert!(took < AT_ONCE, "VoltGet took {took:?} to start");
    second.shutdown().await.unwrap();
}

/// A slot that comes free is given to the next download at once, also while
/// another start of the same round is still waiting for its server.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_server_does_not_keep_the_next_download_in_the_queue_waiting() {
    let dir = scratch("queue");
    let (slow, quick) = (silent().await, good().await);
    let gone = TestOrigin::start({
        let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
        b.force_status = Some(404);
        b
    })
    .await
    .unwrap();
    let core = core(&dir.0).await;
    core.set_retry_policy(RetryPolicy { enabled: false, max_attempts: 1, indefinite: false }).await.unwrap();
    let queue = core.create_queue("Two", 2).await.unwrap();
    core.stop_queue(queue).await.unwrap();
    let mut ids = Vec::new();
    for (origin, name) in [(&slow, "slow.bin"), (&gone, "gone.bin"), (&quick, "good.bin")] {
        let mut req = named(origin, name);
        req.queue = Some(queue);
        ids.push(core.create_download(req).await.unwrap());
    }
    // The call may be answered late on the code this was written against:
    // what is judged is when the third download gets its turn.
    let c = core.clone();
    let starting = tokio::spawn(async move { c.start_queue(queue).await });
    until(&core, ids[1], DownloadState::Failed, AT_ONCE).await;
    until(&core, ids[2], DownloadState::Completed, AT_ONCE).await;
    assert_eq!(state(&core, ids[0]).await, DownloadState::Probing, "the silent one is still being asked");
    starting.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

/// Paused or cancelled while its server has not answered: it is stopped, its
/// slot goes to the next one, and nothing of it is left running.
#[tokio::test(flavor = "multi_thread")]
async fn pausing_or_cancelling_a_start_that_waits_for_its_server_frees_its_slot() {
    for cancel in [false, true] {
        let dir = scratch("slot");
        let (slow, quick) = (silent().await, good().await);
        let core = core(&dir.0).await;
        let queue = core.create_queue("One", 1).await.unwrap();
        let mut req = named(&slow, "slow.bin");
        req.queue = Some(queue);
        let c = core.clone();
        let adding = tokio::spawn(async move { c.create_download(req).await });
        let began = Instant::now();
        while slow.stats().total_requests.load(Ordering::Relaxed) == 0 {
            assert!(began.elapsed() < AT_ONCE, "the server was never asked");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let a = core.list_downloads().await[0].id;
        let mut req = named(&quick, "good.bin");
        req.queue = Some(queue);
        let b = core.create_download(req).await.unwrap();
        assert_eq!(state(&core, b).await, DownloadState::Queued, "one at a time");
        if cancel {
            core.cancel(a).await.unwrap();
        } else {
            core.pause(a).await.unwrap();
        }
        until(&core, b, DownloadState::Completed, AT_ONCE).await;
        let want = if cancel { DownloadState::Cancelled } else { DownloadState::Paused };
        assert_eq!(state(&core, a).await, want);
        adding.await.unwrap().unwrap();
        core.shutdown().await.unwrap();
    }
}

/// Stopping a queue stops what it is starting too: the download waits in its
/// place, its slot is free, and it runs once the queue is started again.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_queue_stops_a_start_that_waits_for_its_server() {
    let dir = scratch("stopq");
    let origin = silent().await;
    let core = core(&dir.0).await;
    let queue = core.create_queue("One", 1).await.unwrap();
    let mut req = named(&origin, "a.bin");
    req.queue = Some(queue);
    let id = core.create_download(req).await.unwrap();
    let began = Instant::now();
    while origin.stats().total_requests.load(Ordering::Relaxed) == 0 {
        assert!(began.elapsed() < AT_ONCE, "the server was never asked");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    core.stop_queue(queue).await.unwrap();
    until(&core, id, DownloadState::Queued, AT_ONCE).await;
    origin.set(|b| b.response_delay = None);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(state(&core, id).await, DownloadState::Queued, "nothing runs in a stopped queue");
    core.start_queue(queue).await.unwrap();
    until(&core, id, DownloadState::Completed, AT_ONCE).await;
    core.shutdown().await.unwrap();
}

/// A download removed while its server is silent leaves its slot to the next
/// one, and Undo brings it back able to start.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_removed_with_undo_frees_its_slot_and_starts_again_when_brought_back() {
    let dir = scratch("undo");
    let (slow, quick) = (silent().await, good().await);
    let core = core(&dir.0).await;
    let queue = core.create_queue("One", 1).await.unwrap();
    let mut req = named(&slow, "slow.bin");
    req.queue = Some(queue);
    let a = core.create_download(req).await.unwrap();
    let began = Instant::now();
    while slow.stats().total_requests.load(Ordering::Relaxed) == 0 {
        assert!(began.elapsed() < AT_ONCE, "the server was never asked");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut req = named(&quick, "good.bin");
    req.queue = Some(queue);
    let b = core.create_download(req).await.unwrap();
    core.remove_undoable(a).await.unwrap();
    until(&core, b, DownloadState::Completed, AT_ONCE).await;
    slow.set(|b| b.response_delay = None);
    core.restore_removed(a).await.unwrap();
    until(&core, a, DownloadState::Completed, AT_ONCE).await;
    core.shutdown().await.unwrap();
}

/// Pause and Resume in quick succession, again and again, while the server
/// is silent: the download runs once its server answers, as one session.
#[tokio::test(flavor = "multi_thread")]
async fn pause_and_resume_during_a_start_end_in_one_running_download() {
    let dir = scratch("toggle");
    let origin = silent().await;
    let core = core(&dir.0).await;
    let c = core.clone();
    let req = named(&origin, "a.bin");
    let adding = tokio::spawn(async move { c.create_download(req).await });
    while core.list_downloads().await.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let id = core.list_downloads().await[0].id;
    for n in 0..12u64 {
        tokio::time::sleep(Duration::from_millis(n * 7 % 40)).await;
        core.pause(id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(n * 5 % 30)).await;
        let c = core.clone();
        tokio::spawn(async move { c.resume(id).await });
        let began = Instant::now();
        while state(&core, id).await == DownloadState::Paused {
            assert!(began.elapsed() < AT_ONCE, "round {n}: Resume was taken but nothing started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    origin.set(|b| b.response_delay = None);
    core.pause(id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let c = core.clone();
    tokio::spawn(async move { c.resume(id).await });
    until(&core, id, DownloadState::Completed, AT_ONCE).await;
    adding.await.unwrap().unwrap();
    let files: Vec<_> = std::fs::read_dir(dir.0.join("downloads")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(files, ["a.bin"], "one file, whole");
    assert!(std::fs::read(dir.0.join("downloads").join("a.bin")).unwrap() == Behaviour::pseudo_random(64 * 1024));
    core.shutdown().await.unwrap();
}

/// Removed while its server has not answered: it goes at once and leaves
/// nothing behind that a later answer could bring back.
#[tokio::test(flavor = "multi_thread")]
async fn removing_a_start_that_waits_for_its_server_leaves_nothing() {
    let dir = scratch("remove");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.response_delay = Some(Duration::from_secs(2));
    let origin = TestOrigin::start(b).await.unwrap();
    let core = core(&dir.0).await;
    let c = core.clone();
    let req = named(&origin, "a.bin");
    let adding = tokio::spawn(async move { c.create_download(req).await });
    while origin.stats().total_requests.load(Ordering::Relaxed) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let id = core.list_downloads().await[0].id;
    let began = Instant::now();
    core.remove(id, true).await.unwrap();
    assert!(began.elapsed() < Duration::from_millis(1500), "remove took {:?}", began.elapsed());
    tokio::time::sleep(Duration::from_secs(3)).await;
    let _ = adding.await.unwrap();
    assert!(core.list_downloads().await.is_empty());
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), 1, "asked again after it was removed");
    assert_eq!(std::fs::read_dir(dir.0.join("downloads")).unwrap().count(), 0);
    core.shutdown().await.unwrap();
}

/// The same for a file server that is off, with Windows' own network code:
/// 42 s for one question about a file (RC4). Needs an address nothing
/// answers at, named in VOLTGET_SILENT_SHARE (`\\\\192.0.2.1\\x`); Windows
/// remembers one for a while, so each run wants another.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VOLTGET_SILENT_SHARE, and waits for Windows to give up on it"]
async fn a_real_file_server_that_is_off_holds_up_nothing_else() {
    let share = std::env::var("VOLTGET_SILENT_SHARE").expect("VOLTGET_SILENT_SHARE");
    let dir = scratch("share");
    let core = core(&dir.0).await;
    let mut req = CreateDownloadRequest::new("http://127.0.0.1:9/film.bin".to_string(), share);
    req.start_immediately = false;
    let c = core.clone();
    let began = Instant::now();
    let adding = tokio::spawn(async move { c.create_download(req).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let asked = Instant::now();
    core.list_downloads().await;
    let list = asked.elapsed();
    adding.await.unwrap().unwrap();
    println!("the list took {list:?}; adding the download took {:?}", began.elapsed());
    assert!(began.elapsed() > Duration::from_secs(3), "the server answered, or was remembered: this run shows nothing");
    assert!(list < AT_ONCE, "the list took {list:?}");
    core.shutdown().await.unwrap();
}

/// Linux: a mounted network folder whose server is off does not hold up the
/// start of VoltGet either. VOLTGET_SILENT_SHARE names a mount that answers
/// only after ten seconds or more, better through a link to it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs VOLTGET_SILENT_SHARE, a mount that does not answer"]
async fn a_real_mount_whose_server_is_off_does_not_hold_up_the_start() {
    let share = std::env::var("VOLTGET_SILENT_SHARE").expect("VOLTGET_SILENT_SHARE");
    let dir = scratch("mount");
    let first = core(&dir.0).await;
    let mut req = CreateDownloadRequest::new("http://127.0.0.1:9/film.bin".to_string(), share);
    req.start_immediately = false;
    let asked = Instant::now();
    let id = first.create_download(req).await.unwrap();
    assert!(asked.elapsed() > Duration::from_secs(8), "the mount answered: this run shows nothing");
    first.pause(id).await.unwrap();
    first.shutdown().await.unwrap();
    drop(first);
    let began = Instant::now();
    let second = core(&dir.0).await;
    println!("VoltGet took {:?} to start", began.elapsed());
    assert!(began.elapsed() < Duration::from_secs(5), "VoltGet took {:?} to start", began.elapsed());
    assert_eq!(second.list_downloads().await.len(), 1);
    second.shutdown().await.unwrap();
}

/// Downloads start beside each other, and the disk is asked about a name with
/// no lock held: each still gets a name, and a file, of its own.
#[tokio::test(flavor = "multi_thread")]
async fn downloads_that_start_together_under_one_name_keep_their_own_files() {
    let dir = scratch("names");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.content_disposition = Some("attachment; filename=\"report.pdf\"".into());
    let origin = TestOrigin::start(b).await.unwrap();
    let core = core(&dir.0).await;
    let making: Vec<_> = (0..12)
        .map(|_| {
            let (c, req) = (core.clone(), CreateDownloadRequest::new(origin.file_url(), ""));
            tokio::spawn(async move { c.create_download(req).await.unwrap() })
        })
        .collect();
    let mut ids = Vec::new();
    for m in making {
        ids.push(m.await.unwrap());
    }
    let mut files = std::collections::BTreeSet::new();
    for id in &ids {
        until(&core, *id, DownloadState::Completed, Duration::from_secs(60)).await;
        let d = core.get_download(*id).await.unwrap().summary;
        assert!(Path::new(&d.destination).is_file(), "{}", d.destination);
        files.insert(d.destination.to_lowercase());
    }
    assert_eq!(files.len(), ids.len(), "{files:?}");
    core.shutdown().await.unwrap();
}
