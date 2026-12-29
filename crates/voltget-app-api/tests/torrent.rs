// SPDX-License-Identifier: AGPL-3.0-only
//! Torrents as Core jobs: created, started, paused, resumed, finished, and
//! found again after a restart.
//!
//! Every test runs its own swarm on loopback — a seeder with the data and a
//! Core that can only reach it — so nothing here depends on a tracker, the
//! DHT or the Internet. What is under test is the Core's part: identity,
//! destinations, selection, progress, state and persistence. The engine's own
//! part is tested in `voltget-torrent`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentPhase, TorrentRequest,
    VoltGetCore,
};
use voltget_torrent::testing::{MadeTorrent, SeedOptions, Seeder, free_port, make_torrent, make_torrent_with, seed, seed_with};
use voltget_torrent::TorrentInfo;

/// A directory the test owns; it goes when the test ends, passed or failed.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "voltget-torrent-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed)).collect()
}

/// A Core that can reach exactly one peer, with everything else switched off.
async fn core_reaching(peer: SocketAddr, dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![peer];
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

/// The magnet link for a torrent, as a user would paste it.
fn magnet_for(t: &TorrentInfo) -> String {
    format!("magnet:?xt=urn:btih:{}&dn={}", t.info_hash, t.name.replace(' ', "%20"))
}

fn request(url: &str, torrent: TorrentRequest) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(url.to_string(), "");
    req.torrent = Some(torrent);
    req
}

/// Wait for a download to reach `want`, or fail saying where it got to.
async fn until(core: &VoltGetCore, id: DownloadId, want: DownloadState) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.expect("the download exists").summary;
        if s.state == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "never reached {want:?}: it is {:?} ({} of {:?} bytes){}",
            s.state,
            s.downloaded_bytes,
            s.total_bytes,
            s.error.map(|e| format!(", error: {}", e.message)).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Set up a seeded torrent and a Core that can reach it.
async fn swarm(dir: &Scratch, name: &str, files: &[(&str, Vec<u8>)]) -> (MadeTorrent, Seeder, VoltGetCore, TorrentInfo) {
    let made = make_torrent(&dir.0.join("seed"), name, files).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    (made, seeder, core, info)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_file_downloads_into_its_own_folder_and_verifies() {
    let dir = scratch("file");
    let content = body(1, 200_000);
    let (made, _seeder, core, info) =
        swarm(&dir, "Season 1", &[("ep01.mkv", content.clone()), ("notes.txt", body(2, 4_000))]).await;

    let id = core
        .create_download(request(
            &magnet_for(&info),
            TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None },
        ))
        .await
        .unwrap();

    until(&core, id, DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    // Several files bring their own folder, inside the chosen one.
    let root = dir.0.join("downloads").join("Season 1");
    assert_eq!(Path::new(&d.summary.destination), root);
    assert_eq!(std::fs::read(root.join("ep01.mkv")).unwrap(), content);
    assert_eq!(d.summary.downloaded_bytes, d.summary.total_bytes.unwrap());
    let t = d.torrent.expect("a torrent has torrent details");
    assert_eq!(t.info_hash, info.info_hash.to_hex());
    assert_eq!(t.files.len(), 2);
    assert!(t.files.iter().all(|f| f.selected));
    assert_eq!(d.summary.torrent.unwrap().phase, TorrentPhase::Complete);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_file_torrent_lands_in_the_folder_like_any_download() {
    let dir = scratch("single");
    let content = body(3, 120_000);
    let (made, _seeder, core, info) = swarm(&dir, "solo", &[("ubuntu.iso", content.clone())]).await;
    assert!(!info.single_file, "a folder of one file is still a folder");

    let id = core
        .create_download(request(
            &magnet_for(&info),
            TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None },
        ))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("solo").join("ubuntu.iso")).unwrap(), content);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_link_finds_its_details_before_it_downloads_anything() {
    let dir = scratch("magnet");
    let content = body(4, 150_000);
    let (_made, _seeder, core, info) = swarm(&dir, "from magnet", &[("movie.mkv", content.clone())]).await;

    // Only the link: no file list, no size, not even a real name yet.
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: None, files: None }))
        .await
        .unwrap();
    let before = core.get_download(id).await.unwrap();
    assert_eq!(before.summary.total_bytes, None, "no size is invented before the metadata arrives");
    assert_eq!(before.summary.torrent.unwrap().phase, TorrentPhase::FetchingMetadata);

    until(&core, id, DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.total_bytes, Some(info.total_bytes));
    assert_eq!(d.summary.file_name, "from magnet", "the real name replaced the link's");
    assert_eq!(std::fs::read(dir.0.join("downloads").join("from magnet").join("movie.mkv")).unwrap(), content);
    assert_eq!(d.torrent.unwrap().files.len(), 1);
    core.shutdown().await.unwrap();
}

/// S14.5 (MS-05): a magnet link whose only peer is the one it names (`x.pe`),
/// with no peer given to the Core at all: the details and then the file both
/// come from that peer, through the job's own path (search, then download).
/// Before S14.5 the download started with no peer and stayed at 0 bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_link_whose_only_peer_is_named_in_it_downloads_from_that_peer() {
    let dir = scratch("magnet-xpe");
    let content = body(6, 300_000);
    let made = make_torrent(&dir.0.join("seed"), "named peer", &[("clip.mkv", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    let link = format!("{}&x.pe={}", magnet_for(&info), seeder.addr);
    let id = core.create_download(request(&link, TorrentRequest { torrent_file: None, files: None })).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("named peer").join("clip.mkv")).unwrap(), content);
    // The job's own link (history, exports) carries no peer address.
    let url = core.get_download(id).await.unwrap().summary.url;
    assert!(!url.contains("x.pe"), "a peer address in the job's link: {url}");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_chosen_files_are_downloaded_and_counted() {
    let dir = scratch("select");
    let wanted = body(5, 200_000);
    let (made, _seeder, core, info) = swarm(
        &dir,
        "pack",
        &[("skip.bin", body(6, 200_000)), ("want.bin", wanted.clone()), ("skip2.bin", body(7, 200_000))],
    )
    .await;
    let want = info.files.iter().position(|f| f.display_path() == "want.bin").unwrap();

    let id = core
        .create_download(request(
            &magnet_for(&info),
            TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: Some(vec![want]) },
        ))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;

    let d = core.get_download(id).await.unwrap();
    let root = dir.0.join("downloads").join("pack");
    assert_eq!(std::fs::read(root.join("want.bin")).unwrap(), wanted);
    // Progress counts the selection, not the torrent.
    assert!(d.summary.total_bytes.unwrap() < info.total_bytes);
    let t = d.torrent.unwrap();
    assert_eq!(t.total_bytes, info.total_bytes, "the whole torrent is still described");
    assert_eq!(t.files.iter().filter(|f| f.selected).count(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_torrent_cannot_be_added_twice() {
    let dir = scratch("dup");
    let (made, _seeder, core, info) = swarm(&dir, "once", &[("a.bin", body(8, 40_000))]).await;

    let first = core
        .create_download(request(
            &magnet_for(&info),
            TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None },
        ))
        .await
        .unwrap();
    // The same torrent as a bare link, with different trackers and no name:
    // a different string, the same torrent.
    let again = core
        .create_download(request(
            &format!("magnet:?xt=urn:btih:{}&tr=udp%3A%2F%2Fsomewhere.example%3A80", info.info_hash),
            TorrentRequest { torrent_file: None, files: None },
        ))
        .await
        .unwrap();
    assert_eq!(again, first, "one torrent is one job");
    assert_eq!(core.list_downloads().await.len(), 1);

    // A `.torrent` file that does not match the link it came with is refused.
    let other = make_torrent(&dir.0.join("other"), "other", &[("b.bin", body(9, 1_000))]).await.unwrap();
    let mismatch = core
        .create_download(request(
            &magnet_for(&info),
            TorrentRequest { torrent_file: Some(other.bytes.to_vec()), files: None },
        ))
        .await;
    assert!(mismatch.is_err(), "the file and the link must be the same torrent");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_pauses_resumes_and_keeps_what_it_had() {
    let dir = scratch("pause");
    let content = body(10, 300_000);
    // A seeder slow enough to pause in the middle (TD-19).
    let made = make_torrent(&dir.0.join("seed"), "pausable", &[("big.bin", content.clone())]).await.unwrap();
    let _seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: 0, upload_bps: Some(60_000) }).await.unwrap();
    let core = core_reaching(_seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();

    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();
    assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Queued);

    core.start_download(id).await.unwrap();
    // Part-way: paused, it stops, and what it had stays.
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes < 64 * 1024 {
        assert!(Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // RC2 issue 04: the first run is timed while it runs.
    let running = core.get_download(id).await.unwrap();
    if running.summary.state == DownloadState::Downloading {
        assert!(running.run_started_unix_ms.is_some() && running.transfer_millis.is_some(), "{:?} {:?}", running.run_started_unix_ms, running.transfer_millis);
    }
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let had = core.get_download(id).await.unwrap().summary.downloaded_bytes;
    assert!(had > 0 && had < content.len() as u64, "paused part-way: {had}");
    let paused = core.get_download(id).await.unwrap();
    assert_eq!(paused.run_started_unix_ms, None, "a paused torrent has no run going on");
    let paused_millis = paused.transfer_millis.expect("the first run was timed");
    assert!(paused.transfer_bytes.is_some_and(|b| b <= content.len() as u64), "{:?}", paused.transfer_bytes);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let still = core.get_download(id).await.unwrap().summary;
    assert_eq!(still.state, DownloadState::Paused);
    assert!(still.downloaded_bytes >= had, "nothing it had is lost: {} < {had}", still.downloaded_bytes);

    // Resumed, it carries on from there and completes.
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("pausable").join("big.bin")).unwrap(), content);
    // Both runs: their time, the pieces they fetched (each once, never what
    // was already on disk), the fastest they went, and the throughput the
    // torrent path now records as the HTTP one does.
    let done = core.get_download(id).await.unwrap();
    assert!(done.transfer_millis.is_some_and(|m| m > paused_millis), "{:?} after {paused_millis}", done.transfer_millis);
    let bytes = done.transfer_bytes.expect("a torrent run counts what it fetched");
    assert!(bytes > 0 && bytes <= content.len() as u64, "fetched {bytes} of {}", content.len());
    assert!(done.peak_bps.is_some_and(|p| p > 0), "{:?}", done.peak_bps);
    assert!(!done.throughput.is_empty(), "a torrent's throughput is recorded");
    core.shutdown().await.unwrap();
}

/// Kept details that are there but cannot be read (too many files open, a
/// scanner holding the file) were taken for details never kept: the torrent
/// asked the swarm for them and began again in a second folder, `held (1)`,
/// beside its own. A folder in the file's place stands in for that here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_whose_kept_details_cannot_be_read_starts_no_second_copy() {
    let dir = scratch("unreadable");
    let content = body(12, 300_000);
    let made = make_torrent(&dir.0.join("seed"), "held", &[("big.bin", content.clone())]).await.unwrap();
    let seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: 0, upload_bps: Some(60_000) }).await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = core.create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None })).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes < 64 * 1024 {
        assert!(Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;

    let kept = dir.0.join("state").join("torrents").join(format!("{}.torrent", info.info_hash));
    let aside = kept.with_extension("aside");
    std::fs::rename(&kept, &aside).expect("the details are kept there");
    std::fs::create_dir(&kept).unwrap();
    core.start_download(id).await.unwrap();
    let own = dir.0.join("downloads").join("held");
    let deadline = Instant::now() + Duration::from_secs(30);
    let error = loop {
        let s = core.get_download(id).await.unwrap().summary;
        assert_eq!(Path::new(&s.destination), own, "it stays with its own files");
        if let Some(e) = s.error {
            break e;
        }
        assert!(Instant::now() < deadline, "it never said so: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(error.code, voltget_app_api::ErrorCode::StorageFailed, "{error:?}");

    // Readable again, it carries on in its own folder.
    std::fs::remove_dir(&kept).unwrap();
    std::fs::rename(&aside, &kept).unwrap();
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(own.join("big.bin")).unwrap(), content);
    let folders: Vec<_> = std::fs::read_dir(dir.0.join("downloads")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(folders, ["held"], "one copy");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_survives_a_restart_without_downloading_it_again() {
    let dir = scratch("restart");
    let content = body(11, 250_000);
    let made = make_torrent(&dir.0.join("seed"), "keeper", &[("film.mkv", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();

    let id = {
        let core = core_reaching(seeder.addr, &dir.0).await;
        let id = core
            .create_download(request(
                &magnet_for(&info),
                TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None },
            ))
            .await
            .unwrap();
        until(&core, id, DownloadState::Completed).await;
        core.shutdown().await.unwrap();
        id
    };

    // A new Core over the same state directory: the torrent is still there,
    // still complete, and still knows what it is.
    let core = core_reaching(seeder.addr, &dir.0).await;
    let d = core.get_download(id).await.expect("the torrent survived");
    assert_eq!(d.summary.state, DownloadState::Completed);
    assert_eq!(d.summary.total_bytes, Some(info.total_bytes));
    let t = d.torrent.expect("its details survived too");
    assert_eq!(t.info_hash, info.info_hash.to_hex());
    assert_eq!(t.files.len(), 1);
    assert_eq!(t.files[0].path, "film.mkv");
    core.shutdown().await.unwrap();
}

/// A-12: resume data that cannot be saved was only written to the log. It is
/// told once with why, not at every try; the torrent finishes all the same;
/// and it is saved, and told so, by itself once it can be. Read as JSON, as
/// the shells of Android read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_data_that_cannot_be_saved_is_told_once_and_so_is_its_end() {
    use std::sync::{Arc, Mutex};
    let dir = scratch("resume-unsaved");
    let content = body(31, 200_000);
    let (made, _seeder, core, info) = swarm(&dir, "unsaved", &[("a.bin", content.clone())]).await;
    // A folder where the resume data goes: its temporary file is written, and
    // the rename to its name is what fails.
    let blob = voltget_torrent::engine::engine_state_dir(&dir.0.join("state")).join("lt").join(format!("{}.resume", info.info_hash.to_hex()));
    std::fs::create_dir_all(&blob).unwrap();
    let told: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let (mut events, heard) = (core.subscribe_events(), told.clone());
    let listening = tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(e) => {
                    let e = serde_json::to_value(&e).unwrap();
                    if e["event"] == "torrent_resume_failing" {
                        heard.lock().unwrap().push(e["why"].as_str().map(str::to_string));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return,
            }
        }
    });

    let id = core
        .create_download(request(
            &magnet_for(&info),
            TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None },
        ))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("unsaved").join("a.bin")).unwrap(), content, "nothing is lost of the pieces");

    let failing = || async { serde_json::to_value(core.snapshot().await).unwrap()["torrent_resume_failing"].as_str().map(str::to_string) };
    let deadline = Instant::now() + Duration::from_secs(30);
    while failing().await.is_none() {
        assert!(Instant::now() < deadline, "nobody is told that the torrent's resume data cannot be saved");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Longer than it takes to be tried again.
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(told.lock().unwrap().len(), 1, "said once, whatever the tries");
    assert!(told.lock().unwrap()[0].as_deref().is_some_and(|why| !why.is_empty()), "and with why");

    std::fs::remove_dir(&blob).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while told.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "it can be saved again and nobody is told");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(told.lock().unwrap()[1], None);
    assert_eq!(failing().await, None);
    assert!(blob.is_file(), "the resume data is on disk now");
    core.shutdown().await.unwrap();
    listening.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_torrent_takes_its_folder_only_when_asked() {
    let dir = scratch("remove");
    let (made, _seeder, core, info) = swarm(&dir, "removable", &[("a.bin", body(12, 50_000)), ("b.bin", body(13, 50_000))]).await;

    let make = || request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    let id = core.create_download(make()).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    let root = dir.0.join("downloads").join("removable");

    core.remove(id, false).await.unwrap();
    assert!(root.join("a.bin").is_file(), "removing the job is not deleting the data");

    // Added again, it gets a folder of its own beside the kept one — the
    // engine writes where the record says — and that is what goes when the
    // user asks for it.
    let id = core.create_download(make()).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    let second = std::path::PathBuf::from(core.get_download(id).await.unwrap().summary.destination);
    assert_eq!(second, dir.0.join("downloads").join("removable (1)"));
    assert!(second.join("a.bin").is_file(), "the data is where the record says");
    core.remove(id, true).await.unwrap();
    assert!(!second.exists(), "and the folder goes when the user asks for it");
    assert!(root.join("a.bin").is_file(), "only that one");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_never_writes_into_a_file_or_folder_that_is_already_there() {
    let dir = scratch("collide");
    let content = body(41, 70_000);
    let made = voltget_torrent::testing::make_single_file_torrent(&dir.0.join("seed"), "film.mkv", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    // Somebody else's file of the same name.
    let theirs = dir.0.join("downloads").join("film.mkv");
    std::fs::write(&theirs, b"the user's own film").unwrap();

    // As a .torrent file: the details are known when it is added.
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    let landed = std::path::PathBuf::from(core.get_download(id).await.unwrap().summary.destination);
    assert_eq!(std::fs::read(&theirs).unwrap(), b"the user's own film", "their file is untouched");
    assert_ne!(landed, theirs);
    assert_eq!(std::fs::read(&landed).unwrap(), content, "and the torrent is where the record says");
    core.remove(id, false).await.unwrap();

    // As a magnet: the name is only known when the swarm answers.
    let id = core.create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: None, files: None })).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    let landed2 = std::path::PathBuf::from(core.get_download(id).await.unwrap().summary.destination);
    assert_eq!(std::fs::read(&theirs).unwrap(), b"the user's own film");
    assert!(landed2 != theirs && landed2 != landed, "{landed2:?}");
    assert_eq!(std::fs::read(&landed2).unwrap(), content);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_single_file_torrent_keeps_its_file() {
    // One file is not a folder: the cancel clean-up's remove_file found the
    // content itself, where for several files it only failed on the folder.
    let dir = scratch("remove-one");
    let content = body(21, 120_000);
    let made = voltget_torrent::testing::make_single_file_torrent(&dir.0.join("seed"), "film.mkv", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    assert!(info.single_file);
    let make = || request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });

    let id = core.create_download(make()).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    let file = dir.0.join("downloads").join("film.mkv");
    assert_eq!(std::fs::read(&file).unwrap(), content);
    assert!(core.cancel(id).await.is_err(), "a finished torrent is not cancelled");
    core.remove(id, false).await.unwrap();
    assert!(core.get_download(id).await.is_none());
    assert_eq!(std::fs::read(&file).expect("the file stays"), content);
    core.shutdown().await.unwrap();
}

/// Wait until a torrent is past asking for its metadata, or fail saying so.
async fn past_metadata(core: &VoltGetCore, id: DownloadId) -> TorrentPhase {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let phase = core.get_download(id).await.unwrap().summary.torrent.unwrap().phase;
        if phase != TorrentPhase::FetchingMetadata {
            return phase;
        }
        assert!(Instant::now() < deadline, "still asking the swarm for metadata the .torrent file already gave");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_file_is_its_own_metadata_even_with_no_peer_to_ask() {
    let dir = scratch("offline");
    let made = make_torrent(&dir.0.join("seed"), "offline", &[("a.bin", body(31, 90_000))]).await.unwrap();
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    // A peer address nothing listens on: the swarm cannot answer anything.
    let nobody: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let id = {
        let core = core_reaching(nobody, &dir.0).await;
        let id = core
            .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
            .await
            .unwrap();
        let phase = past_metadata(&core, id).await;
        assert!(matches!(phase, TorrentPhase::WaitingForPeers | TorrentPhase::Checking | TorrentPhase::Downloading), "{phase:?}");
        assert_eq!(core.get_download(id).await.unwrap().torrent.unwrap().files.len(), 1, "the file list is known");
        core.shutdown().await.unwrap();
        id
    };

    // The bytes are kept as the torrent's metadata, not inside the job
    // store, which is JSON and written on every save.
    let kept = dir.0.join("state").join("torrents").join(format!("{}.torrent", info.info_hash.to_hex()));
    assert_eq!(std::fs::read(&kept).expect("kept as metadata"), made.bytes.to_vec());
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains("torrent_file"), "the .torrent bytes are not in the job store");

    // After a restart, still nothing is asked of the swarm.
    let core = core_reaching(nobody, &dir.0).await;
    core.resume(id).await.unwrap();
    past_metadata(&core, id).await;
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_malformed_or_oversized_torrent_file_is_refused_before_anything_is_kept() {
    let dir = scratch("malformed");
    let core = core_reaching("127.0.0.1:9".parse().unwrap(), &dir.0).await;
    let link = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
    for (bytes, why) in [
        (b"d8:announce".to_vec(), "truncated bencode"),
        (b"not a torrent at all".to_vec(), "not bencode"),
        (Vec::new(), "empty"),
        (vec![b'd'; voltget_app_api::MAX_TORRENT_FILE + 1], "too large"),
    ] {
        let err = core
            .create_download(request(link, TorrentRequest { torrent_file: Some(bytes), files: None }))
            .await
            .expect_err(why);
        assert!(matches!(err, voltget_app_api::CoreApiError::InvalidRequest(_)), "{why}: {err:?}");
    }
    assert!(core.list_downloads().await.is_empty());
    assert!(!dir.0.join("state").join("torrents").exists() || std::fs::read_dir(dir.0.join("state").join("torrents")).unwrap().next().is_none());
    core.shutdown().await.unwrap();
}

/// A torrent is one job, and a queue counts it as one — not as one per peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_runs_one_torrent_at_a_time_when_that_is_what_it_allows() {
    let dir = scratch("queue");
    let first = make_torrent(&dir.0.join("seed-a"), "First", &[("a.bin", body(20, 300_000))]).await.unwrap();
    let second = make_torrent(&dir.0.join("seed-b"), "Second", &[("b.bin", body(21, 300_000))]).await.unwrap();
    let seeder_a = seed(first.bytes.clone(), &first.data_dir).await.unwrap();
    let seeder_b = seed(second.bytes.clone(), &second.data_dir).await.unwrap();

    // One Core that can reach both peers.
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![seeder_a.addr, seeder_b.addr];
    // Two peers on one address (127.0.0.1): without this, libtorrent rightly
    // takes them for one peer and keeps the first.
    cfg.torrent.local_test_swarm = true;
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_queue_max_active(voltget_app_api::QueueId::MAIN, 1).await.unwrap();

    let info_a = TorrentInfo::from_bytes(&first.bytes).unwrap();
    let info_b = TorrentInfo::from_bytes(&second.bytes).unwrap();
    let a = core
        .create_download(request(&magnet_for(&info_a), TorrentRequest { torrent_file: Some(first.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    let b = core
        .create_download(request(&magnet_for(&info_b), TorrentRequest { torrent_file: Some(second.bytes.to_vec()), files: None }))
        .await
        .unwrap();

    // One of them waits for the other, and says why.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list = core.list_downloads().await;
        let waiting: Vec<_> = list.iter().filter(|d| d.waiting.is_some()).collect();
        let active = list.iter().filter(|d| d.state.is_active()).count();
        if active <= 1 && waiting.len() == 1 {
            assert_eq!(waiting[0].waiting, Some(voltget_app_api::WaitReason::QueueFull));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the queue let {active} torrents run at once: {:?}",
            list.iter().map(|d| (d.id, d.state, d.waiting)).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // And when the first finishes, the second gets its turn.
    until(&core, a, DownloadState::Completed).await;
    until(&core, b, DownloadState::Completed).await;
    core.shutdown().await.unwrap();
}

/// Found by hand, in the running app: pausing a magnet while the swarm was
/// being asked for its details reported it as failed, because the stop came
/// back from the engine as an error like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pausing_a_magnet_while_it_looks_for_its_details_pauses_it() {
    let dir = scratch("stop-metadata");
    // A link to a torrent nothing here has: it will still be looking when
    // the user gets bored.
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.schedule_ticks = false;
    cfg.progress_interval = Duration::from_millis(50);
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    // A tracker it can try, so it keeps looking rather than giving up at
    // once: nothing is listening on that port.
    cfg.torrent.disable_trackers = false;
    cfg.torrent.metadata_timeout = Duration::from_secs(120);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();

    let id = core
        .create_download(request(
            &format!("magnet:?xt=urn:btih:{hash}&tr=http%3A%2F%2F127.0.0.1%3A1%2Fannounce"),
            TorrentRequest { torrent_file: None, files: None },
        ))
        .await
        .unwrap();
    // It is asking, and says so.
    let deadline = Instant::now() + Duration::from_secs(10);
    while core.get_download(id).await.unwrap().summary.torrent.unwrap().phase != TorrentPhase::FetchingMetadata {
        assert!(Instant::now() < deadline, "it never started looking");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let d = core.get_download(id).await.unwrap();
    assert!(d.summary.error.is_none(), "pausing is not a failure: {:?}", d.summary.error);

    // And it can be asked again later.
    core.start_download(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state.is_active() {
            assert_eq!(s.torrent.unwrap().phase, TorrentPhase::FetchingMetadata, "it is looking again");
            break;
        }
        assert!(Instant::now() < deadline, "it did not start looking again: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_that_cannot_be_read_is_refused_before_anything_is_created() {
    let dir = scratch("refuse");
    let cfg = {
        let mut c = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
        c.interfaces = InterfaceSource::Fixed(Vec::new());
        c.schedule_ticks = false;
        c
    };
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();

    let hash = "4d479660992273955aa9d4dd047eb04f80164d9a";
    for (what, req) in [
        ("not a magnet link", request("https://example.com/a.torrent", TorrentRequest { torrent_file: None, files: None })),
        ("a magnet with no hash", request("magnet:?dn=nothing", TorrentRequest { torrent_file: None, files: None })),
        (
            "a torrent file that is not one",
            request(
                &format!("magnet:?xt=urn:btih:{hash}"),
                TorrentRequest { torrent_file: Some(b"not bencode".to_vec()), files: None },
            ),
        ),
        (
            "no files chosen",
            request(&format!("magnet:?xt=urn:btih:{hash}"), TorrentRequest { torrent_file: None, files: Some(Vec::new()) }),
        ),
    ] {
        assert!(core.create_download(req).await.is_err(), "{what} must be refused");
    }
    assert!(core.list_downloads().await.is_empty(), "nothing was created");
    core.shutdown().await.unwrap();
}

/// Wait for a torrent's phase, or fail saying where it got to.
async fn until_phase(core: &VoltGetCore, id: DownloadId, want: TorrentPhase) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.expect("the download exists").summary;
        let phase = s.torrent.as_ref().map(|t| t.phase);
        if phase == Some(want) {
            return;
        }
        assert!(Instant::now() < deadline, "never reached {want:?}: it is {phase:?} ({:?})", s.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A peer that can only reach VoltGet, and downloads the torrent from it.
async fn leecher(port: u16, made: &MadeTorrent, dir: &Path) -> (voltget_torrent::engine::TorrentEngine, usize) {
    use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig};
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("leecher-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        fast_resume: false,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        ..Default::default()
    })
    .await
    .unwrap();
    let out = dir.join("leecher");
    std::fs::create_dir_all(&out).unwrap();
    let id = engine
        .add(AddSpec {
            torrent_bytes: made.bytes.clone(),
            output_dir: out,
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    (engine, id)
}

/// By default a finished torrent stops sharing. With a ratio, it seeds
/// until it has given back that much — to a real peer — and then stops by
/// itself, staying Completed throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeding_stops_by_default_and_by_ratio_after_sharing_with_a_peer() {
    let dir = scratch("seedratio");
    let content = body(21, 300_000);
    let (made, seeder, core, info) = swarm(&dir, "shared", &[("shared.bin", content.clone())]).await;
    assert_eq!(core.settings().await.seeding.mode, voltget_app_api::SeedMode::Stop, "the default");

    let make = || request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    let id = core.create_download(make()).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    until_phase(&core, id, TorrentPhase::Complete).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.torrent.unwrap().phase, TorrentPhase::Complete, "not seeding");
    core.shutdown().await.unwrap();
    drop(seeder);

    // Seed until half its size has gone back out: a swarm of its own.
    let dir = scratch("seedratio2");
    let (made, _seeder, core, info) = swarm(&dir, "shared2", &[("shared2.bin", content.clone())]).await;
    for bad in [0.0, 1000.0, f64::NAN] {
        assert!(core.set_seeding_policy(voltget_app_api::SeedPolicy { mode: voltget_app_api::SeedMode::Ratio, ratio: bad, minutes: 60, max_active: None }).await.is_err());
    }
    core.set_seeding_policy(voltget_app_api::SeedPolicy { mode: voltget_app_api::SeedMode::Ratio, ratio: 0.5, minutes: 60, max_active: None }).await.unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    until_phase(&core, id, TorrentPhase::Seeding).await;
    // Another peer that can reach only VoltGet downloads from it.
    let port = core.torrent_listen_port().await.expect("the engine is listening");
    let (peer, _pid) = leecher(port, &made, &dir.0).await;
    // Having shared at least half its size, VoltGet stops by itself. Whether
    // that peer has the whole file by then is a race VoltGet does not owe it:
    // the rule is met at half, and the peer can reach nobody else. Waiting
    // for the peer to finish made this test fail whenever VoltGet noticed the
    // ratio first (about 1 run in 4 under the full suite's load).
    until_phase(&core, id, TorrentPhase::Complete).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Completed);
    assert!(d.summary.torrent.unwrap().uploaded_bytes as f64 >= 0.5 * content.len() as f64);
    peer.shutdown().await;
    core.shutdown().await.unwrap();
}

/// With a time, a finished torrent seeds for that long and then stops by
/// itself, staying Completed (S10: the time rule had no test of its own).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeding_for_a_time_stops_by_itself_when_the_time_is_up() {
    let dir = scratch("seedtime");
    let (made, _seeder, core, info) = swarm(&dir, "timed", &[("timed.bin", body(23, 200_000))]).await;
    core.set_seeding_policy(voltget_app_api::SeedPolicy { mode: voltget_app_api::SeedMode::Time, ratio: 1.0, minutes: 1, max_active: None }).await.unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    until_phase(&core, id, TorrentPhase::Seeding).await;
    let seeding_from = Instant::now();
    // Still seeding well before the minute is up.
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.torrent.unwrap().phase, TorrentPhase::Seeding, "stopped early");
    let deadline = seeding_from + Duration::from_secs(90);
    loop {
        let d = core.get_download(id).await.unwrap();
        if d.summary.torrent.as_ref().unwrap().phase == TorrentPhase::Complete {
            assert_eq!(d.summary.state, DownloadState::Completed);
            break;
        }
        assert!(Instant::now() < deadline, "still seeding {:?} after a one-minute rule", seeding_from.elapsed());
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(seeding_from.elapsed() >= Duration::from_secs(55), "stopped after {:?}, before its minute", seeding_from.elapsed());
    core.shutdown().await.unwrap();
}

/// Seeding by hand, or by "keep seeding", runs beside the job: it takes no
/// queue slot, stops when asked, and a shutdown carries it to the next start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeding_by_hand_takes_no_slot_stops_on_request_and_survives_a_restart() {
    let dir = scratch("seedhand");
    let (made, seeder, core, info) = swarm(&dir, "handseed", &[("a.bin", body(22, 120_000))]).await;
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(core.stop_seeding(id).await.is_err(), "not seeding");
    core.seed_torrent(id).await.unwrap();
    until_phase(&core, id, TorrentPhase::Seeding).await;
    // A queue of one still has its slot: seeding is not downloading.
    core.set_queue_max_active(voltget_app_api::QueueId::MAIN, 1).await.unwrap();
    assert!(core.snapshot().await.downloads.iter().all(|d| d.waiting.is_none()));
    // It carries across a restart.
    core.shutdown().await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    until_phase(&core, id, TorrentPhase::Seeding).await;
    core.stop_seeding(id).await.unwrap();
    until_phase(&core, id, TorrentPhase::Complete).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Completed);
    core.shutdown().await.unwrap();
    // Stopped by the user: not seeding after the next start.
    let core = core_reaching(seeder.addr, &dir.0).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.torrent.unwrap().phase, TorrentPhase::Complete);
    core.shutdown().await.unwrap();
}

/// "Check again" verifies a finished torrent from nothing: damage found on
/// disk is downloaded again and the torrent completes whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_again_finds_damage_and_repairs_it() {
    let dir = scratch("recheck");
    let content = body(23, 200_000);
    let (made, _seeder, core, info) = swarm(&dir, "checked", &[("data.bin", content.clone())]).await;
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    let file = dir.0.join("downloads").join("checked").join("data.bin");
    // Damage it behind VoltGet's back.
    let mut bytes = std::fs::read(&file).unwrap();
    for b in bytes.iter_mut().skip(1000).take(64) {
        *b ^= 0xFF;
    }
    std::fs::write(&file, &bytes).unwrap();
    core.recheck_torrent(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(&file).unwrap(), content, "repaired from the swarm");
    core.shutdown().await.unwrap();
}

/// One download limit, whoever downloads: an HTTP download and a torrent
/// running together stay within it between them, and both make progress.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_and_a_torrent_share_one_download_limit() {
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
    let dir = scratch("sharedcap");
    let made = make_torrent(&dir.0.join("seed"), "capped", &[("capped.bin", body(31, 4 * 1024 * 1024))]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let origin = voltget_testserver::TestOrigin::start(voltget_testserver::Behaviour::serving(voltget_testserver::Behaviour::pseudo_random(16 * 1024 * 1024)))
        .await
        .unwrap();

    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![NetInterface {
        id: InterfaceId::new(931),
        ipv6_if_index: 931,
        name: "TestLink".into(),
        description: "synthetic loopback adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![seeder.addr];
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();

    const CAP: u64 = 400 * 1024;
    core.set_global_limit(Some(CAP)).await.unwrap();
    let t = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    let h = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();

    let bytes = |id| {
        let core = &core;
        async move { core.get_download(id).await.unwrap().summary.downloaded_bytes }
    };
    // Both running, and the broker has had its beat to split the limit.
    let deadline = Instant::now() + Duration::from_secs(30);
    while bytes(t).await == 0 || bytes(h).await == 0 {
        assert!(Instant::now() < deadline, "both never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (t0, h0, start) = (bytes(t).await, bytes(h).await, Instant::now());
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (t1, h1) = (bytes(t).await, bytes(h).await);
    let secs = start.elapsed().as_secs_f64();
    let together = ((t1 - t0) + (h1 - h0)) as f64 / secs;
    assert!(together <= CAP as f64 * 1.35, "together {together:.0} B/s over a {CAP} B/s limit (torrent {:.0}, HTTP {:.0})", (t1 - t0) as f64 / secs, (h1 - h0) as f64 / secs);
    assert!(t1 > t0 && h1 > h0, "both made progress: torrent {} B, HTTP {} B", t1 - t0, h1 - h0);
    let _ = core.cancel(h).await;
    core.shutdown().await.unwrap();
}

/// This process's UDP endpoints that are not loopback, from the kernel's own
/// tables: the sockets this process holds (`/proc/self/fd`), found by inode
/// in `/proc/net/udp` and `udp6`.
#[cfg(target_os = "linux")]
fn udp_endpoints_off_loopback() -> Vec<(String, u16)> {
    let mine: std::collections::BTreeSet<String> = std::fs::read_dir("/proc/self/fd")
        .expect("/proc/self/fd")
        .flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter_map(|l| l.to_str()?.strip_prefix("socket:[")?.strip_suffix(']').map(str::to_owned))
        .collect();
    // An address as the tables print it: 32-bit words in host order, then the port.
    let addr = |s: &str| -> Option<(std::net::IpAddr, u16)> {
        let (a, port) = s.split_once(':')?;
        let port = u16::from_str_radix(port, 16).ok()?;
        let mut bytes = Vec::new();
        for k in (0..a.len()).step_by(8) {
            bytes.extend(u32::from_str_radix(a.get(k..k + 8)?, 16).ok()?.to_ne_bytes());
        }
        let at: std::net::IpAddr = match bytes.len() {
            4 => <[u8; 4]>::try_from(bytes).ok()?.into(),
            16 => <[u8; 16]>::try_from(bytes).ok()?.into(),
            _ => return None,
        };
        Some((at, port))
    };
    let mut out = Vec::new();
    for table in ["udp", "udp6"] {
        let Ok(text) = std::fs::read_to_string(format!("/proc/net/{table}")) else { continue };
        for l in text.lines().skip(1) {
            // sl, local, remote, state, queues, timer, retransmits, uid, timeout, inode, ...
            let f: Vec<&str> = l.split_whitespace().collect();
            let (Some((at, port)), Some(inode)) = (f.get(1).and_then(|s| addr(s)), f.get(9)) else { continue };
            let loopback = match at {
                std::net::IpAddr::V4(a) => a.is_loopback(),
                std::net::IpAddr::V6(a) => a.is_loopback() || a.to_ipv4_mapped().is_some_and(|m| m.is_loopback()),
            };
            if mine.contains(*inode) && !loopback {
                out.push((at.to_string(), port));
            }
        }
    }
    out
}

/// This process's UDP endpoints that are not loopback (PowerShell, as in the
/// torrent privacy tests).
#[cfg(not(target_os = "linux"))]
fn udp_endpoints_off_loopback() -> Vec<(String, u16)> {
    let pid = std::process::id();
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &format!("Get-NetUDPEndpoint -OwningProcess {pid} -ErrorAction SilentlyContinue | ForEach-Object {{ \"$($_.LocalAddress) $($_.LocalPort)\" }}")])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (a, p) = l.trim().split_once(' ')?;
            let port: u16 = p.parse().ok()?;
            (a != "127.0.0.1" && a != "::1").then(|| (a.to_string(), port))
        })
        .collect()
}

/// Whether a UDP port of this machine stays deaf to a DHT ping and a uTP
/// connection request (the torrent privacy tests' probe).
async fn udp_port_is_deaf(port: u16) -> bool {
    let dht_ping = b"d1:ad2:id20:aaaaaaaaaaaaaaaaaaaae1:q4:ping1:t2:aa1:y1:qe".to_vec();
    let mut utp_syn = vec![0u8; 20];
    utp_syn[0] = 0x41;
    utp_syn[2..4].copy_from_slice(&0x1234u16.to_be_bytes());
    for probe in [dht_ping, utp_syn] {
        let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        s.send_to(&probe, ("127.0.0.1", port)).await.unwrap();
        let mut buf = [0u8; 1500];
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(1), s.recv_from(&mut buf)).await {
            return false;
        }
    }
    true
}

/// Program 06 PM-13 (PX-13 on loopback): a SOCKS5 proxy set while a torrent
/// downloads leaves nothing of the torrent on UDP. Before the switch the
/// standard session announces to a UDP tracker directly, as it may; from the
/// switch on the tracker hears nothing, no datagram goes even through a proxy
/// that grants UDP, and every UDP socket the process keeps off loopback (the
/// proxy relay's) is deaf. The torrent finishes byte-exact through the proxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_switch_to_socks5_no_udp_leaves_the_torrent() {
    // The UDP census below is of the whole process, and another test's Core
    // (never proxied) may be running beside this one: it runs alone, in a
    // process of its own.
    const ALONE: &str = "VOLTGET_PX13_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let out = tokio::task::spawn_blocking(|| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "after_a_switch_to_socks5_no_udp_leaves_the_torrent", "--test-threads", "1"])
                .env(ALONE, "1")
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && text.contains("1 passed"), "in its own process:\n{text}");
        return;
    }
    use std::sync::atomic::Ordering;
    use voltget_testserver::{TestProxy, TestProxyKind};
    let dir = scratch("proxyudp");
    let content = body(43, 2_000_000);
    let made = make_torrent(&dir.0.join("seed"), "udp-quiet", &[("u.bin", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let decoy = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let socks = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    socks.stats.accept_udp.store(true, Ordering::Relaxed);

    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    // No DHT or local discovery: a test never asks the Internet or the LAN.
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = false;
    cfg.torrent.initial_peers = vec![seeder.addr];
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();

    let url = format!("{}&tr=udp://127.0.0.1:{}/announce", magnet_for(&info), decoy.local_addr().unwrap().port());
    let mut req = request(&url, TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.policy.limit_bps = Some(100_000);
    let id = core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes == 0 {
        assert!(Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Without a proxy the tracker is announced to directly: the UDP path is
    // live, so silence after the switch means something.
    let mut buf = [0u8; 2048];
    let heard_before = tokio::time::timeout(Duration::from_secs(15), decoy.recv_from(&mut buf)).await;
    assert!(matches!(heard_before, Ok(Ok(_))), "no UDP announce before the switch: the test would prove nothing");

    core.set_proxy(Some(voltget_app_api::ProxyInput { kind: voltget_app_api::ProxyKind::Socks5, host: "127.0.0.1".into(), port: socks.port(), username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    assert!(core.get_download(id).await.unwrap().torrent.unwrap().proxied);
    // Whatever reached the decoy before the switch is not the question.
    while let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(200), decoy.recv_from(&mut buf)).await {}

    // From here on, until it finishes: the decoy hears nothing.
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut heard = 0;
    loop {
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(250), decoy.recv_from(&mut buf)).await {
            heard += 1;
        }
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            break;
        }
        assert!(Instant::now() < deadline, "never finished through the proxy: {:?}", s.state);
    }
    assert_eq!(heard, 0, "the UDP tracker heard from VoltGet after the switch to SOCKS5");
    assert_eq!(socks.stats.udp_datagrams.load(Ordering::Relaxed), 0, "a datagram went through the proxy's UDP relay");
    for (addr, port) in udp_endpoints_off_loopback() {
        assert!(udp_port_is_deaf(port).await, "the UDP socket {addr}:{port} answered a probe under the proxy");
    }
    assert_eq!(std::fs::read(dir.0.join("downloads").join("udp-quiet").join("u.bin")).unwrap(), content);
    let targets = socks.stats.targets.lock().unwrap().clone();
    assert!(targets.iter().any(|t| t.ends_with(&format!(":{}", seeder.addr.port()))), "the peer through the proxy: {targets:?}");
    core.shutdown().await.unwrap();
}

/// A SOCKS5 proxy set while a torrent downloads: the engine restarts, the
/// torrent waits its turn and finishes — through the proxy. An HTTP proxy
/// cannot carry a torrent, and torrents then go direct (the settings say so).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_socks5_proxy_carries_torrents_from_the_moment_it_is_set() {
    use voltget_testserver::{TestProxy, TestProxyKind};
    let dir = scratch("torrentproxy");
    let content = body(41, 2_000_000);
    let (made, seeder, core, info) = swarm(&dir, "via-proxy", &[("v.bin", content.clone())]).await;
    let socks = TestProxy::start(TestProxyKind::Socks5, Some(("bob", "Pa55-w0rd!"))).await.unwrap();
    let http = TestProxy::start(TestProxyKind::Http, None).await.unwrap();

    // An HTTP proxy: torrents go direct.
    core.set_proxy(Some(voltget_app_api::ProxyInput {
        kind: voltget_app_api::ProxyKind::Http,
        host: "127.0.0.1".into(),
        port: http.port(),
        username: None,
        password: None,
        windows_sign_in: false,
        plain_http_via_get: false,
    }))
    .await
    .unwrap();
    // Slow enough to change the proxy while it runs.
    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.policy.limit_bps = Some(100_000);
    let id = core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes == 0 {
        assert!(Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(http.stats.tunnels.load(std::sync::atomic::Ordering::Relaxed), 0, "a torrent never goes through an HTTP proxy");
    // Properties lists the seeder, reached directly.
    let seeder_port = format!(":{}", seeder.addr.port());
    let peers = core.torrent_peers(id).await.unwrap();
    assert!(
        peers.iter().any(|p| p.address.ends_with(&seeder_port) && p.connection.as_deref() != Some("socks")),
        "the seeder, directly: {peers:?}"
    );
    assert!(!core.get_download(id).await.unwrap().torrent.unwrap().proxied);

    // Now a SOCKS5 proxy: the torrent carries on through it. The switch
    // waits for the old engine, never for a timeout, and the torrent is
    // requeued, not failed.
    let mut ev = core.subscribe_events();
    let switched = Instant::now();
    core.set_proxy(Some(voltget_app_api::ProxyInput {
        kind: voltget_app_api::ProxyKind::Socks5,
        host: "127.0.0.1".into(),
        port: socks.port(),
        username: Some("bob".into()),
        password: Some("Pa55-w0rd!".into()),
        windows_sign_in: false,
        plain_http_via_get: false,
    }))
    .await
    .unwrap();
    assert!(switched.elapsed() < Duration::from_secs(8), "the proxy switch took {:?}", switched.elapsed());
    while let Ok(e) = ev.try_recv() {
        if let voltget_app_api::CoreEvent::DownloadStateChanged { state, .. } = e {
            assert_ne!(state, DownloadState::Failed, "a proxy switch never fails a torrent");
        }
    }
    assert!(core.get_download(id).await.unwrap().torrent.unwrap().proxied, "Properties says torrents go through the proxy");
    // The peer list shows the same seeder, now through the proxy.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let peers = core.torrent_peers(id).await.unwrap();
        if peers.iter().any(|p| p.address.ends_with(&seeder_port) && p.connection.as_deref() == Some("socks")) {
            break;
        }
        assert!(Instant::now() < deadline, "never listed through the proxy: {peers:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("via-proxy").join("v.bin")).unwrap(), content);
    let targets = socks.stats.targets.lock().unwrap().clone();
    assert!(targets.iter().any(|t| t.ends_with(&format!(":{}", seeder.addr.port()))), "reached the peer through the proxy: {targets:?}");
    assert_eq!(socks.stats.auth_failures.load(std::sync::atomic::Ordering::Relaxed), 0, "the account was accepted");
    assert_eq!(core.torrent_listen_port().await, None, "nothing listens around the proxy");
    // Finished and not seeding: nobody to list.
    assert!(core.torrent_peers(id).await.unwrap().is_empty());
    // Port forwarding asked for while the engine runs: the engine, started
    // without it, is stopped, to start with it when next needed. (Only here
    // does a test turn it on with an engine running, and through a proxy,
    // where nothing listens: anywhere else it would ask this machine's real
    // router to forward a port. `listener` is unit-tested for the rest.)
    assert_eq!(core.torrent_port_forwarding().await, Some(false), "through a proxy, never");
    core.set_torrent_port_forwarding(true).await.unwrap();
    assert_eq!(core.torrent_port_forwarding().await, None, "stopped, to start again with the new setting");
    core.shutdown().await.unwrap();
}

/// Port forwarding is off by default, kept across a restart, and does not
/// start the torrent engine: a VoltGet that never downloads a torrent never
/// talks to the router.
#[tokio::test]
async fn port_forwarding_is_a_kept_choice_that_starts_nothing() {
    let dir = scratch("upnp");
    let core = core_reaching("127.0.0.1:9".parse().unwrap(), &dir.0).await;
    assert!(!core.settings().await.torrent_port_forwarding, "off by default");
    core.set_torrent_port_forwarding(true).await.unwrap();
    assert_eq!(core.torrent_port_forwarding().await, None, "no engine was started");
    core.shutdown().await.unwrap();
    let core = core_reaching("127.0.0.1:9".parse().unwrap(), &dir.0).await;
    assert!(core.settings().await.torrent_port_forwarding, "kept");
    core.set_torrent_port_forwarding(false).await.unwrap();
    assert!(!core.settings().await.torrent_port_forwarding);
    core.shutdown().await.unwrap();
}

/// A torrent that fails in a way that can pass is retried: it waits in its
/// queue as retrying, not as if its queue had been stopped (which the retry
/// ticker never restarts).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_that_fails_for_now_is_retried_rather_than_parked() {
    let dir = scratch("torrent-retry");
    let hash = "89abcdef0123456789abcdef0123456789abcdef";
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.schedule_ticks = false;
    cfg.progress_interval = Duration::from_millis(50);
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = false;
    // Nobody answers, so the details never come: a network failure.
    cfg.torrent.metadata_timeout = Duration::from_millis(600);
    cfg.retry_timing = voltget_app_api::RetryTiming {
        base: Duration::from_secs(3600),
        cap: Duration::from_secs(3600),
        tick: Duration::from_millis(20),
    };
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    let id = core
        .create_download(request(
            &format!("magnet:?xt=urn:btih:{hash}&tr=http%3A%2F%2F127.0.0.1%3A1%2Fannounce"),
            TorrentRequest { torrent_file: None, files: None },
        ))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Queued && s.waiting.is_some() {
            assert_eq!(s.waiting, Some(voltget_app_api::WaitReason::Retrying), "parked instead of retrying");
            break;
        }
        assert_ne!(s.state, DownloadState::Failed, "a failure that can pass was not retried");
        assert!(Instant::now() < deadline, "never failed: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.shutdown().await.unwrap();
}

/// A peer that drops out mid-transfer and comes back at the same address is
/// picked up again: the torrent waits for peers meanwhile — it does not fail
/// — and then finishes, verified.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_goes_away_and_comes_back_is_picked_up_again() {
    use voltget_torrent::testing::{seed_with, SeedOptions};
    let dir = scratch("reconnect");
    let content = body(41, 3 * 1024 * 1024);
    let made = make_torrent(&dir.0.join("seed"), "comeback", &[("comeback.bin", content.clone())]).await.unwrap();
    let seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: 0, upload_bps: Some(512 * 1024) }).await.unwrap();
    let addr = seeder.addr;
    let core = core_reaching(addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes < 256 * 1024 {
        assert!(Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The only peer goes away.
    seeder.session.stop().await;
    drop(seeder);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s = core.get_download(id).await.unwrap().summary;
    assert_ne!(s.state, DownloadState::Failed, "no peer for now is not a failure: {:?}", s.error);
    assert!(s.downloaded_bytes < content.len() as u64, "it cannot have finished without a peer");
    // And comes back where it was.
    let _back = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: addr.port(), upload_bps: None }).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    let file = dir.0.join("downloads").join("comeback").join("comeback.bin");
    assert_eq!(std::fs::read(&file).unwrap(), content);
    core.shutdown().await.unwrap();
}

/// A torrent's own upload limit holds what it gives back to a peer, whatever
/// the peer could take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_own_upload_limit_holds_what_it_gives_back() {
    let dir = scratch("uplimit");
    let content = body(42, 4 * 1024 * 1024);
    let (made, seeder, core, info) = swarm(&dir, "given", &[("given.bin", content.clone())]).await;
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    // Only VoltGet can serve the next peer.
    seeder.session.stop().await;
    drop(seeder);
    const LIMIT: u64 = 256 * 1024;
    core.set_torrent_upload_limit(id, Some(LIMIT)).await.unwrap();
    core.seed_torrent(id).await.unwrap();
    until_phase(&core, id, TorrentPhase::Seeding).await;
    let port = core.torrent_listen_port().await.expect("the engine is listening");
    let (peer, pid) = leecher(port, &made, &dir.0).await;
    // Measured at the peer, which can only have it from VoltGet: from its
    // first verified byte, over six seconds. Uncapped, the whole 4 MiB
    // arrives in under a second (the A14 gate found exactly that: the cap was
    // set on a torrent the engine already held, which ignores caps).
    let got = || peer.snapshot(pid).map(|s| s.downloaded_bytes).unwrap_or(0);
    let first = Instant::now() + Duration::from_secs(20);
    let start_bytes = loop {
        let g = got();
        if g > 0 {
            break g;
        }
        assert!(Instant::now() < first, "the peer was given nothing");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(6)).await;
    let given = got() - start_bytes;
    let secs = t0.elapsed().as_secs_f64();
    eprintln!("the peer got {given} bytes in {secs:.1} s against a {LIMIT} B/s cap");
    assert!(given > 0, "still giving");
    // The engine's limiter allows one second's burst; a piece is verified
    // whole, so allow one piece more.
    let ceiling = LIMIT as f64 * (secs + 1.0) + 32.0 * 1024.0;
    assert!((given as f64) <= ceiling, "{given} bytes in {secs:.1} s is over the {LIMIT} B/s cap (at most {ceiling:.0})");
    assert!(given < content.len() as u64 - start_bytes, "everything arrived: the cap did nothing");
    peer.shutdown().await;
    core.shutdown().await.unwrap();
}


/// A running torrent's own download limit changes at once (S10: the engine
/// was told a torrent's limits only when it was added, so a change waited
/// for the next start while the download said it applied).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_torrents_own_download_limit_changes_at_once() {
    let dir = scratch("dllive");
    let content = body(61, 4 * 1024 * 1024 + 99);
    let (made, _seeder, core, info) = swarm(&dir, "Live", &[("live.bin", content.clone())]).await;
    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.policy.limit_bps = Some(96 * 1024);
    let id = core.create_download(req).await.unwrap();
    let first = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes == 0 {
        assert!(Instant::now() < first, "nothing arrived");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let held = core.get_download(id).await.unwrap().summary.downloaded_bytes;
    assert!(held < 1024 * 1024, "its own limit held while it ran: {held} bytes");
    // Lifted while it runs: the rest arrives now (at the old limit it would
    // take some forty seconds more).
    core.set_download_limit(id, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            break;
        }
        assert!(Instant::now() < deadline, "the lifted limit did not reach the running torrent: {} of {} bytes", s.downloaded_bytes, content.len());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read(dir.0.join("downloads").join("Live").join("live.bin")).unwrap(), content);
    core.shutdown().await.unwrap();
}

/// A limit set while a magnet is still asking for its details: the engine
/// holds nothing yet, so there was nothing to change, and the torrent was
/// added with the limits from before (103). It holds from the first byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_limit_set_while_a_magnet_starts_is_kept() {
    let dir = scratch("dlstart");
    let content = body(67, 4 * 1024 * 1024 + 99);
    let (_made, _seeder, core, info) = swarm(&dir, "Start", &[("start.bin", content.clone())]).await;
    let id = core.create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: None, files: None })).await.unwrap();
    core.set_download_limit(id, Some(96 * 1024)).await.unwrap();
    let first = Instant::now() + Duration::from_secs(60);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes == 0 {
        assert!(Instant::now() < first, "nothing arrived");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s = core.get_download(id).await.unwrap().summary;
    assert!(s.state != DownloadState::Completed && s.downloaded_bytes < 1024 * 1024, "the limit set as it started did nothing: {} of {} bytes", s.downloaded_bytes, content.len());
    core.shutdown().await.unwrap();
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// A torrent's own download limit is given to the engine again when the app
/// was stopped without a shutdown (killed, crashed, power lost) while it ran.
/// The state the next start finds is the one on disk at that moment: a copy
/// taken mid-run, before any shutdown could write it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_own_limit_is_applied_again_after_an_unclean_stop() {
    const LIMIT: u64 = 96 * 1024;
    let dir = scratch("killlim");
    let content = body(63, 4 * 1024 * 1024 + 7);
    let (made, seeder, core, info) = swarm(&dir, "Kept", &[("kept.bin", content.clone())]).await;
    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.policy.limit_bps = Some(LIMIT);
    let id = core.create_download(req).await.unwrap();
    let first = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes == 0 {
        assert!(Instant::now() < first, "nothing arrived");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(core.torrent_applied_rates(id).await.map(|r| r.0), Some(Some(LIMIT)), "applied when added");
    // The disk as a kill would leave it, then the first instance gone.
    let killed = dir.0.join("killed");
    copy_tree(&dir.0.join("state"), &killed.join("state"));
    core.shutdown().await.unwrap();

    let mut cfg = CoreConfig::new(killed.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![seeder.addr];
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    let again = VoltGetCore::start(cfg).await.unwrap();
    assert_eq!(again.get_download(id).await.unwrap().summary.limit_bps, Some(LIMIT), "the record kept it");
    // Its run was on record: an interrupted download waits for the user
    // (`CoreConfig::resume_interrupted`).
    assert_eq!(again.get_download(id).await.unwrap().summary.state, DownloadState::Paused);
    again.resume(id).await.unwrap();
    until(&again, id, DownloadState::Downloading).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while again.torrent_applied_rates(id).await.map(|r| r.0) != Some(Some(LIMIT)) {
        assert!(Instant::now() < deadline, "the engine was not given the limit again: {:?}", again.torrent_applied_rates(id).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // And it paces: unlimited, the rest of 4 MiB on loopback takes well under a second.
    let from = again.get_download(id).await.unwrap().summary.downloaded_bytes;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let s = again.get_download(id).await.unwrap().summary;
    assert_ne!(s.state, DownloadState::Completed, "finished at once: the limit did nothing");
    let gained = s.downloaded_bytes.saturating_sub(from);
    assert!(gained <= LIMIT * 4 + 64 * 1024, "{gained} bytes in 3 s is over the {LIMIT} B/s limit");
    again.shutdown().await.unwrap();
}

/// A seeding torrent's own upload limit changes at once, measured at the
/// one peer that can only have the data from VoltGet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seeding_torrents_own_upload_limit_changes_at_once() {
    let dir = scratch("uplive");
    let content = body(62, 4 * 1024 * 1024);
    let (made, seeder, core, info) = swarm(&dir, "given", &[("given.bin", content.clone())]).await;
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    seeder.session.stop().await;
    drop(seeder);
    core.set_torrent_upload_limit(id, Some(64 * 1024)).await.unwrap();
    core.seed_torrent(id).await.unwrap();
    until_phase(&core, id, TorrentPhase::Seeding).await;
    let port = core.torrent_listen_port().await.expect("the engine is listening");
    let (peer, pid) = leecher(port, &made, &dir.0).await;
    let got = || peer.snapshot(pid).map(|s| s.downloaded_bytes).unwrap_or(0);
    let first = Instant::now() + Duration::from_secs(20);
    while got() == 0 {
        assert!(Instant::now() < first, "the peer was given nothing");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(got() < 1024 * 1024, "the cap held while it seeded: {} bytes", got());
    // Lifted while it seeds: the peer has the rest within seconds (at 64 KiB/s
    // it would take a minute).
    core.set_torrent_upload_limit(id, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while got() < content.len() as u64 {
        assert!(Instant::now() < deadline, "the lifted cap did not reach the seeding torrent: the peer has {} of {}", got(), content.len());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    peer.shutdown().await;
    core.shutdown().await.unwrap();
}

/// The torrent port can be fixed (S10: a new port each start made forwarding
/// it on the router by hand impossible), and the status says which port is in
/// use and what the router said about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_torrent_port_can_be_fixed_and_its_status_read() {
    let dir = scratch("port");
    let (made, _seeder, core, info) = swarm(&dir, "porty", &[("p.bin", body(71, 50_000))]).await;
    assert!(core.set_torrent_listen_port(Some(80)).await.is_err(), "below 1024");
    let busy = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let taken = busy.local_addr().unwrap().port();
    assert!(core.set_torrent_listen_port(Some(taken)).await.is_err(), "in use by another program");
    let free = free_port();
    core.set_torrent_listen_port(Some(free)).await.unwrap();
    assert_eq!(core.settings().await.torrent_listen_port, Some(free), "kept");
    // The engine starts with the first torrent, on that port.
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    let status = core.torrent_port_status().await.expect("the engine runs");
    assert_eq!((status.listen_port, status.configured_port), (Some(free), Some(free)));
    assert!(!status.forwarding_requested, "off unless turned on");
    assert!(status.answers.is_empty(), "nothing was asked of the router");
    // Changed while the engine runs: it is restarted, and runs on the new port.
    let again = (0..50).map(|_| free_port()).find(|p| *p != free).expect("another free port");
    core.set_torrent_listen_port(Some(again)).await.unwrap();
    let now = core.torrent_port_status().await.map(|s| s.listen_port);
    assert!(now.is_none() || now == Some(Some(again)), "the running engine kept the old port: {now:?}");
    core.remove(id, false).await.unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(core.torrent_port_status().await.expect("the engine runs").listen_port, Some(again));
    // Back to a new port each start.
    core.set_torrent_listen_port(None).await.unwrap();
    assert_eq!(core.settings().await.torrent_listen_port, None);
    drop(busy);
    core.shutdown().await.unwrap();
}

/// Windows keeps blocks of UDP ports for itself (Hyper-V, WSL, Docker), ports
/// TCP can still use. On such a port libtorrent opens no listener at all, and
/// its torrents reach no peer. VoltGet takes another port, as when the port
/// set in Options is in use, and does not let one be set.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_port_the_system_keeps_for_itself_stops_no_torrent() {
    use std::net::{TcpListener, UdpSocket};
    let kept = |p: &u16| {
        UdpSocket::bind(("0.0.0.0", *p)).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            && TcpListener::bind(("0.0.0.0", *p)).is_ok()
    };
    let Some(port) = (1024..=65_535).find(kept) else {
        println!("nothing to test: this system keeps no UDP port for itself");
        return;
    };
    let dir = scratch("kept-port");
    let (made, seeder, core, info) = swarm(&dir, "kept", &[("k.bin", body(72, 50_000))]).await;
    // Set while it was free, and kept by Windows since.
    let free = UdpSocket::bind(("0.0.0.0", 0)).unwrap().local_addr().unwrap().port();
    core.set_torrent_listen_port(Some(free)).await.unwrap();
    core.shutdown().await.unwrap();
    let store = dir.0.join("state").join("voltget-jobs.json");
    let mut list: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    assert_eq!(list["settings"]["torrent_listen_port"], free);
    list["settings"]["torrent_listen_port"] = port.into();
    std::fs::write(&store, serde_json::to_vec(&list).unwrap()).unwrap();

    let core = core_reaching(seeder.addr, &dir.0).await;
    assert_eq!(core.settings().await.torrent_listen_port, Some(port));
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    let status = core.torrent_port_status().await.expect("the engine runs");
    assert_eq!(status.configured_port, Some(port));
    assert!(status.listen_port.is_some_and(|p| p != port), "{status:?}");
    core.set_torrent_listen_port(None).await.unwrap();
    assert!(core.set_torrent_listen_port(Some(port)).await.is_err(), "a port torrents cannot use was accepted");
    core.shutdown().await.unwrap();
}

/// Two adapters, Ethernet (5) and a metered phone (6), and a route that the
/// test moves between them.
fn two_adapters() -> Vec<voltget_core::interfaces::NetInterface> {
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
    let make = |id: u32, name: &str, kind| NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: name.into(),
        description: format!("{name} (test)"),
        kind,
        oper_state: OperState::Up,
        ipv4: vec![std::net::Ipv4Addr::new(127, 0, 0, 1)],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(100_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    };
    vec![make(5, "Ethernet", InterfaceKind::Ethernet), make(6, "Phone", InterfaceKind::Mobile)]
}

/// An excluded adapter that is not Windows' best route still gets no listen
/// socket of the standard session (O-TOR-D1): libtorrent announces to
/// trackers and runs a DHT node from every listen socket, each from its own
/// adapter's address, so listening on every adapter while the route guard
/// looked only at the best route let an excluded adapter (Wi-Fi beside a VPN)
/// carry tracker and DHT traffic. libtorrent expands "every adapter" into
/// the machine's own addresses, so the excluded adapter here is this machine's
/// real network address and the allowed one is loopback: the excluded one's
/// address takes no connection on the torrent port, loopback does; with the
/// exclusion lifted, both do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_excluded_adapter_off_windows_route_gets_no_torrent_listener() {
    use std::sync::Arc;
    use voltget_app_api::InterfacePolicy;
    use voltget_core::interfaces::DefaultRoutes;

    let dir = scratch("listen-only");
    let made = make_torrent(&dir.0.join("seed"), "listened", &[("a.bin", body(4, 64 * 1024))]).await.unwrap();
    // A real address of this machine, which listening on every adapter binds.
    let real = voltget_core::interfaces::enumerate()
        .unwrap()
        .into_iter()
        .filter(|i| i.is_usable())
        .flat_map(|i| i.ipv4)
        .find(|a| !a.is_loopback())
        .expect("this test needs one network adapter with an IPv4 address");
    let mut adapters = two_adapters();
    adapters[1].ipv4 = vec![real];
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(adapters);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    // Windows routes over Ethernet (5); the phone (6) is excluded.
    cfg.route_probe = Some(Arc::new(|| DefaultRoutes { v4: Some(5), v6: None }));
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_interface_policy(InterfacePolicy { excluded: vec![6], ..Default::default() }).await.unwrap();
    let id = core
        .create_download(request(&format!("magnet:?xt=urn:btih:{}", TorrentInfo::from_bytes(&made.bytes).unwrap().info_hash), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Downloading).await;
    let port = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(p) = core.torrent_port_status().await.and_then(|s| s.listen_port).filter(|p| *p != 0) {
                break p;
            }
            assert!(Instant::now() < deadline, "the engine never reported its port");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let accepts = |ip: std::net::Ipv4Addr| std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from((ip, port)), Duration::from_secs(2)).is_ok();
    // libtorrent reopens its sockets on its own network thread: wait for it.
    let deadline = Instant::now() + Duration::from_secs(20);
    while accepts(real) {
        assert!(Instant::now() < deadline, "the excluded adapter's address {real} still takes connections on the torrent port {port}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(accepts(std::net::Ipv4Addr::LOCALHOST), "the allowed adapter's address must still take peers on {port}");
    // No exclusion left: every adapter listens again, on the same port.
    core.set_interface_policy(InterfacePolicy::default()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !accepts(real) {
        assert!(Instant::now() < deadline, "with no exclusion the second adapter never listened again");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    core.shutdown().await.unwrap();
}

/// Two adapters with addresses of their own (loopback aliases), so what a
/// torrent is bound to says which adapter carries it.
fn two_distinct_adapters() -> Vec<voltget_core::interfaces::NetInterface> {
    let mut a = two_adapters();
    a[0].ipv4 = vec![std::net::Ipv4Addr::new(127, 0, 0, 2)];
    a[1].ipv4 = vec![std::net::Ipv4Addr::new(127, 0, 0, 3)];
    a
}

/// The adapters the Multi-WAN (adapter-bound) session gives slots to now.
async fn bound_to(core: &VoltGetCore) -> Vec<std::net::IpAddr> {
    core.torrent_multi_wan_plan().await.unwrap_or_default().into_iter().filter(|(_, n)| *n > 0).map(|(a, _)| a).collect()
}

/// A torrent never runs over an adapter the user excluded (MASTER PROMPT 2,
/// A7). The standard session's outgoing connections follow Windows' route,
/// so when that route is an excluded adapter the torrent runs on the
/// adapter-bound session over the adapter it may use. Program 06: before,
/// it waited for ever there, and a user who chose Wi-Fi while Ethernet held
/// Windows' route could not download at all. With no adapter it may use, it
/// waits and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_never_runs_over_an_adapter_the_user_excluded() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use voltget_app_api::{InterfacePolicy, WaitReason};
    use voltget_core::interfaces::DefaultRoutes;

    let dir = scratch("route");
    // No peer answers: the torrent keeps running, looking for one.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let made = make_torrent(&dir.0.join("seed"), "routed", &[("a.bin", body(3, 64 * 1024))]).await.unwrap();
    let other = make_torrent(&dir.0.join("seed-2"), "waits", &[("b.bin", body(4, 64 * 1024))]).await.unwrap();
    let route = Arc::new(AtomicU32::new(5));
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(two_distinct_adapters());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = vec![dead];
    let r = route.clone();
    cfg.route_probe = Some(Arc::new(move || {
        let i = r.load(Ordering::Relaxed);
        DefaultRoutes { v4: Some(i), v6: None }
    }));
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_interface_policy(InterfacePolicy { excluded: vec![6], ..Default::default() }).await.unwrap();
    let ethernet: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    let phone: std::net::IpAddr = "127.0.0.3".parse().unwrap();

    // Windows routes over Ethernet, which it may use: the usual way.
    let id = core
        .create_download(request(&magnet_for(&TorrentInfo::from_bytes(&made.bytes).unwrap()), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Downloading).await;
    assert!(bound_to(&core).await.is_empty(), "the standard session carries it");

    // The route moves onto the excluded phone while it runs: it moves onto
    // the adapter it may use, and never onto the phone.
    route.store(6, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let on = bound_to(&core).await;
        assert!(!on.contains(&phone), "bound to the excluded phone: {on:?}");
        let s = core.get_download(id).await.unwrap().summary;
        if on == vec![ethernet] && s.state == DownloadState::Downloading {
            break;
        }
        assert!(Instant::now() < deadline, "never ran bound to Ethernet: {on:?} {:?} {:?}", s.state, s.waiting);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // No adapter it may use: a new torrent waits and says why, and the
    // bound session gives no adapter a slot.
    core.set_interface_policy(InterfacePolicy { excluded: vec![5, 6], ..Default::default() }).await.unwrap();
    let waiting = core
        .create_download(request(&magnet_for(&TorrentInfo::from_bytes(&other.bytes).unwrap()), TorrentRequest { torrent_file: Some(other.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = core.get_download(waiting).await.unwrap().summary;
        if s.state == DownloadState::Queued && s.waiting == Some(WaitReason::ExcludedRoute) && bound_to(&core).await.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "with no adapter allowed it ran: {:?} {:?} {:?}", s.state, s.waiting, bound_to(&core).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let s = core.get_download(waiting).await.unwrap().summary;
    assert_eq!((s.state, s.waiting, s.downloaded_bytes), (DownloadState::Queued, Some(WaitReason::ExcludedRoute), 0));

    // Ethernet allowed again: it starts by itself, bound to Ethernet.
    core.set_interface_policy(InterfacePolicy { excluded: vec![6], ..Default::default() }).await.unwrap();
    until(&core, waiting, DownloadState::Downloading).await;
    let on = bound_to(&core).await;
    assert!(on == vec![ethernet], "{on:?}");
    core.shutdown().await.unwrap();
}

/// Seeding is held to the same rule (TD-03): a seeding torrent never uploads
/// over an adapter the user excluded. When Windows moves the route onto one,
/// the standard session goes quiet (TD-04: its public listener closes; no
/// DHT, discovery or port mapping) and the torrent seeds on over the adapter
/// it may use (Program 06: before, it stopped until the route moved back).
/// With no adapter it may use, no adapter carries it; stopped by the user,
/// it stays stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seeding_torrent_never_seeds_over_an_excluded_route() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use voltget_app_api::InterfacePolicy;
    use voltget_core::interfaces::DefaultRoutes;

    let dir = scratch("seedroute");
    let made = make_torrent(&dir.0.join("seed"), "seedroute", &[("a.bin", body(9, 200_000))]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let route = Arc::new(AtomicU32::new(5));
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(two_distinct_adapters());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = vec![seeder.addr];
    let r = route.clone();
    cfg.route_probe = Some(Arc::new(move || DefaultRoutes { v4: Some(r.load(Ordering::Relaxed)), v6: None }));
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_interface_policy(InterfacePolicy { excluded: vec![6], ..Default::default() }).await.unwrap();
    core.set_seeding_policy(voltget_app_api::SeedPolicy { mode: voltget_app_api::SeedMode::Forever, ratio: 1.0, minutes: 60, max_active: None }).await.unwrap();
    let ethernet: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    let phone: std::net::IpAddr = "127.0.0.3".parse().unwrap();

    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    until_phase(&core, id, TorrentPhase::Seeding).await;
    let port = core.torrent_listen_port().await.expect("listening");

    // The route moves onto the excluded phone: the standard listener peers
    // know goes away, and it seeds on bound to Ethernet, never the phone.
    route.store(6, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(20);
    while core.torrent_listen_port().await == Some(port) {
        assert!(Instant::now() < deadline, "the standard session still listens where peers know it");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let on = bound_to(&core).await;
        assert!(!on.contains(&phone), "seeding bound to the excluded phone: {on:?}");
        let phase = core.get_download(id).await.unwrap().summary.torrent.unwrap().phase;
        if on == vec![ethernet] && phase == TorrentPhase::Seeding {
            break;
        }
        assert!(Instant::now() < deadline, "never seeded bound to Ethernet: {on:?} {phase:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Completed);

    // No adapter it may use: no adapter carries it.
    core.set_interface_policy(InterfacePolicy { excluded: vec![5, 6], ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !bound_to(&core).await.is_empty() {
        assert!(Instant::now() < deadline, "seeding still has an adapter: {:?}", bound_to(&core).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Stopped by the user: it does not come back when an adapter does.
    core.stop_seeding(id).await.unwrap();
    core.set_interface_policy(InterfacePolicy { excluded: vec![6], ..Default::default() }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.torrent.unwrap().phase, TorrentPhase::Complete, "stopped by the user");
    core.shutdown().await.unwrap();
}

/// TD-17: a torrent's verified bytes count against the quota of the adapter
/// that carried them (Windows' route here), not only the global one, and
/// a used-up adapter quota holds the next torrent on that route.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_bytes_count_against_the_quota_of_the_adapter_it_used() {
    use std::sync::Arc;
    use voltget_app_api::{QuotaInput, QuotaPeriod, QuotaScope};
    use voltget_core::interfaces::DefaultRoutes;

    let dir = scratch("adapterquota");
    let content = body(13, 3 * 1024 * 1024 + 11);
    let made = make_torrent(&dir.0.join("seed"), "counted", &[("a.bin", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(two_adapters());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![seeder.addr];
    // Windows routes over the phone.
    cfg.route_probe = Some(Arc::new(|| DefaultRoutes { v4: Some(6), v6: None }));
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    let monthly = |scope, limit| QuotaInput { scope, period: QuotaPeriod::Monthly(1), limit_bytes: limit, enabled: true, action: Default::default(), warn_percent: None };
    core.add_quota(monthly(QuotaScope::Adapter("phone".into()), 2 * 1024 * 1024)).await.unwrap();
    core.add_quota(monthly(QuotaScope::Adapter("ethernet".into()), 1024 * 1024 * 1024)).await.unwrap();

    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    // The phone's quota is smaller than the torrent: counted, it is used up
    // and the torrent waits for it (or it had already finished).
    let deadline = Instant::now() + Duration::from_secs(60);
    let (phone, ethernet) = loop {
        let q = core.quotas().await;
        let (p, e) = (q[0].used_bytes, q[1].used_bytes);
        if p >= 2 * 1024 * 1024 {
            break (p, e);
        }
        assert!(Instant::now() < deadline, "the phone's quota never saw the torrent: {p} (Ethernet {e})");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(ethernet, 0, "nothing went over Ethernet");
    assert!(phone <= content.len() as u64 + 256 * 1024, "counted once: {phone}");
    // Enforced at the next once-a-second sample (quota.rs), so allow a few.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed || s.waiting == Some(voltget_app_api::WaitReason::Quota) {
            break;
        }
        assert!(Instant::now() < deadline, "used up, it holds what it covers: {:?} {:?}", s.state, s.waiting);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.shutdown().await.unwrap();
}

/// A used-up adapter quota holds the next torrent Windows would route over
/// that adapter, as it holds any download that adapter would carry, and lets
/// it go when Windows routes elsewhere (O-TOR-D2). Before, only HTTP
/// downloads were held, and the torrent ran on over the spent adapter.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_used_up_adapter_quota_holds_the_next_torrent_on_its_route() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use voltget_app_api::{QuotaInput, QuotaPeriod, QuotaScope};
    use voltget_core::interfaces::DefaultRoutes;

    let dir = scratch("quotaroute");
    let first = body(14, 2 * 1024 * 1024 + 7);
    let second = body(15, 1024 * 1024 + 3);
    let made_a = make_torrent(&dir.0.join("seed-a"), "spends", &[("a.bin", first)]).await.unwrap();
    let made_b = make_torrent(&dir.0.join("seed-b"), "waits", &[("b.bin", second)]).await.unwrap();
    // Slow enough that the quota counts it while it runs.
    let seeder_a = seed_with(made_a.bytes.clone(), &made_a.data_dir, SeedOptions { upload_bps: Some(512 * 1024), ..Default::default() }).await.unwrap();
    let route = Arc::new(AtomicU32::new(6));
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(two_adapters());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![seeder_a.addr];
    // Windows routes over the phone (6) until the test moves it.
    let r = route.clone();
    cfg.route_probe = Some(Arc::new(move || DefaultRoutes { v4: Some(r.load(Ordering::Relaxed)), v6: None }));
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.add_quota(QuotaInput { scope: QuotaScope::Adapter("phone".into()), period: QuotaPeriod::Monthly(1), limit_bytes: 1024 * 1024, enabled: true, action: Default::default(), warn_percent: None })
        .await
        .unwrap();

    // The first torrent uses the phone's quota up.
    let info_a = TorrentInfo::from_bytes(&made_a.bytes).unwrap();
    let a = core.create_download(request(&magnet_for(&info_a), TorrentRequest { torrent_file: Some(made_a.bytes.to_vec()), files: None })).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while core.quotas().await[0].used_bytes < 1024 * 1024 {
        let s = core.get_download(a).await.unwrap().summary;
        assert!(Instant::now() < deadline, "the phone's quota never saw the torrent: {:?} {:?} {} bytes, quotas {:?}", s.state, s.waiting, s.downloaded_bytes, core.quotas().await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The next one on the phone's route waits for the quota, and stays.
    let info_b = TorrentInfo::from_bytes(&made_b.bytes).unwrap();
    let b = core.create_download(request(&magnet_for(&info_b), TorrentRequest { torrent_file: Some(made_b.bytes.to_vec()), files: None })).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let s = core.get_download(b).await.unwrap().summary;
        if s.state == DownloadState::Queued && s.waiting == Some(voltget_app_api::WaitReason::Quota) {
            break;
        }
        assert!(Instant::now() < deadline, "a torrent on a spent adapter's route ran: {:?} {:?}, {} bytes", s.state, s.waiting, s.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s = core.get_download(b).await.unwrap().summary;
    assert_eq!((s.state, s.waiting, s.downloaded_bytes), (DownloadState::Queued, Some(voltget_app_api::WaitReason::Quota), 0));

    // Windows routes over Ethernet now: it waits for the quota no more.
    route.store(5, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let s = core.get_download(b).await.unwrap().summary;
        if s.waiting != Some(voltget_app_api::WaitReason::Quota) && s.state != DownloadState::Queued {
            break;
        }
        assert!(Instant::now() < deadline, "still held after the route moved: {:?} {:?}", s.state, s.waiting);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.shutdown().await.unwrap();
}

/// File priorities (S10): one per file, checked, shown in the details, kept
/// across a restart, with the choice in step (Skip is not chosen and is
/// not downloaded).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_priorities_are_kept_and_skip_is_not_downloaded() {
    use voltget_app_api::FilePriority::{High, Low, Skip};
    let dir = scratch("priorities");
    let (wanted, other) = (body(51, 200_000), body(52, 150_000));
    let (made, seeder, core, info) = swarm(&dir, "Prio", &[("a.bin", wanted.clone()), ("b.bin", other)]).await;
    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();

    assert!(core.set_torrent_file_priorities(id, vec![High]).await.is_err(), "one per file");
    assert!(core.set_torrent_file_priorities(id, vec![Skip, Skip]).await.is_err(), "something to download");
    core.set_torrent_file_priorities(id, vec![High, Skip]).await.unwrap();
    let files = |d: voltget_app_api::DownloadDetails| d.torrent.unwrap().files.into_iter().map(|f| (f.priority, f.selected)).collect::<Vec<_>>();
    assert_eq!(files(core.get_download(id).await.unwrap()), vec![(High, true), (Skip, false)]);
    assert_eq!(core.get_download(id).await.unwrap().summary.total_bytes, Some(wanted.len() as u64));

    // Kept across a restart.
    core.shutdown().await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    assert_eq!(files(core.get_download(id).await.unwrap()), vec![(High, true), (Skip, false)]);

    // Downloaded: the chosen file whole, the skipped one never fetched.
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("Prio").join("a.bin")).unwrap(), wanted);
    let b = std::fs::read(dir.0.join("downloads").join("Prio").join("b.bin")).unwrap_or_default();
    assert!(b.iter().filter(|x| **x != 0).count() <= 32 * 1024, "the skipped file holds at most the piece it shares");
    // Changing it later (Low for the other) chooses it again.
    core.set_torrent_file_priorities(id, vec![High, Low]).await.unwrap();
    assert_eq!(files(core.get_download(id).await.unwrap()), vec![(High, true), (Low, true)]);
    core.shutdown().await.unwrap();
}

/// A torrent's download order (S10) is kept, shown in its details, kept across
/// a restart, and a torrent downloaded in order completes whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_download_order_is_kept_and_shown() {
    use voltget_app_api::PieceMode;
    let dir = scratch("order");
    let wanted = body(53, 300_000);
    let (made, seeder, core, info) = swarm(&dir, "Ordered", &[("film.mkv", wanted.clone())]).await;
    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();
    let mode = |d: voltget_app_api::DownloadDetails| d.torrent.unwrap().piece_mode;
    assert_eq!(mode(core.get_download(id).await.unwrap()), PieceMode::Rarest, "the default");
    core.set_torrent_piece_mode(id, PieceMode::Sequential).await.unwrap();
    assert_eq!(mode(core.get_download(id).await.unwrap()), PieceMode::Sequential);
    core.shutdown().await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    assert_eq!(mode(core.get_download(id).await.unwrap()), PieceMode::Sequential, "kept across a restart");
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("Ordered").join("film.mkv")).unwrap(), wanted);
    core.shutdown().await.unwrap();
}

/// A torrent's film can be previewed while the torrent downloads. Asked for
/// too early, the film's start is fetched before the rest; the preview is
/// the film's own start, verified, and it goes when the torrent finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_film_can_be_previewed_while_it_downloads() {
    const MIB: u64 = 1024 * 1024;
    let dir = scratch("preview");
    let film = body(41, 3 * MIB as usize + 777);
    let made = make_torrent(&dir.0.join("seed"), "Show", &[("a-extras.bin", body(40, 6 * MIB as usize + 12_345)), ("z-film.mkv", film.clone())])
        .await
        .unwrap();
    // 1 MiB/s: about nine seconds for the whole torrent, film last.
    let seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { upload_bps: Some(MIB as u32), ..Default::default() })
        .await
        .unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Downloading).await;
    assert!(core.get_download(id).await.unwrap().summary.previewable, "a running torrent with a film in it can be previewed");

    let deadline = Instant::now() + Duration::from_secs(60);
    let p = loop {
        match core.preview(id).await {
            Ok(p) => break p,
            Err(e) => {
                let e = e.to_string();
                assert!(e.contains("not enough has arrived") || e.contains("not running"), "{e}");
            }
        }
        assert!(Instant::now() < deadline, "the film's start never arrived");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let s = core.get_download(id).await.unwrap().summary;
    assert!(
        s.downloaded_bytes * 3 < s.total_bytes.unwrap() * 2,
        "the preview came early, not with the torrent nearly done ({} of {})",
        s.downloaded_bytes,
        s.total_bytes.unwrap()
    );
    assert!(p.bytes >= MIB, "{} bytes", p.bytes);
    assert_eq!(p.total, Some(film.len() as u64));
    let path = PathBuf::from(&p.path);
    assert_eq!(path.file_name().unwrap().to_string_lossy(), format!("{}-z-film.mkv", id.0), "named for the film, not the torrent");
    let copy = std::fs::read(&path).unwrap();
    assert_eq!(copy.len() as u64, p.bytes);
    assert!(copy == film[..copy.len()], "the preview is the film's own start, byte for byte");

    // Paused, the engine has nothing to read it through, so the row does
    // not offer what would only fail; running again, it does.
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    assert!(!core.get_download(id).await.unwrap().summary.previewable, "a paused torrent does not offer a preview");
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Downloading).await;
    assert!(core.get_download(id).await.unwrap().summary.previewable, "running again, it does");

    until(&core, id, DownloadState::Completed).await;
    assert!(core.preview(id).await.is_err(), "a finished torrent opens its files; it is not previewed");
    // Cleared just after the record says Completed, by the completion steps.
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() {
        assert!(Instant::now() < deadline, "the preview goes when the torrent finishes");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let root = dir.0.join("downloads").join("Show");
    assert_eq!(std::fs::read(root.join("z-film.mkv")).unwrap(), film);
    core.shutdown().await.unwrap();
}

// ── N-TOR-01: restarts and a peer that keeps leaving ───────────────────────

fn rounds() -> u64 {
    std::env::var("VOLTGET_TORRENT_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(20)
}

/// The download now; it never claims more than the torrent.
async fn look(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::DownloadSummary {
    let s = core.get_download(id).await.unwrap().summary;
    if let Some(total) = s.total_bytes {
        assert!(s.downloaded_bytes <= total, "counted {} of a {total}-byte torrent", s.downloaded_bytes);
    }
    s
}

async fn reach(core: &VoltGetCore, id: DownloadId, bytes: u64) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = look(core, id).await;
        if s.downloaded_bytes >= bytes || s.state == DownloadState::Completed {
            return s;
        }
        assert!(s.state != DownloadState::Failed, "failed: {:?}", s.error);
        if Instant::now() > deadline {
            let peers = core.torrent_peers(id).await;
            panic!("stuck {:?} at {} bytes; peers {peers:?}", s.state, s.downloaded_bytes);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An HTTP tracker on loopback that names one peer, `peer`, to every
/// announce: how a torrent brought back from the engine's store finds its
/// peer again (the configured `initial_peers` are a test knob given only
/// when a torrent is first added). Returns its announce URL.
async fn tracker_naming(peer: SocketAddr) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/announce", listener.local_addr().unwrap().port());
    let SocketAddr::V4(v4) = peer else { panic!("an IPv4 peer") };
    let mut body = b"d8:intervali2e5:peers6:".to_vec();
    body.extend_from_slice(&v4.ip().octets());
    body.extend_from_slice(&v4.port().to_be_bytes());
    body.push(b'e');
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 2048];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(&body).await;
            });
        }
    });
    url
}

/// A Core that finds peers through trackers only.
async fn core_with_trackers(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

/// N-TOR-01. The Core shut down and started again mid-download,
/// `VOLTGET_TORRENT_ROUNDS` times (20): the torrent comes back, carries on,
/// and the file is exact; what the peer sent in all (seen at a relay in
/// front of it) stays under twice the torrent, so what was kept is not
/// fetched again. The peer is found through a tracker, as a real torrent's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-TOR-01 loop: VOLTGET_TORRENT_ROUNDS"]
async fn a_torrent_restarted_mid_download_again_and_again_finishes_exact() {
    let rounds = rounds();
    let dir = scratch("restarts");
    let content = body(13, (rounds as usize + 4) * 320 * 1024 + 4321);
    let made = make_torrent(&dir.0.join("seed"), "restarts", &[("r.bin", content.clone())]).await.unwrap();
    let seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port: 0, upload_bps: Some(256 * 1024) }).await.unwrap();
    let relay = voltget_testserver::TcpRelay::start(seeder.addr).await.unwrap();
    let tracker = tracker_naming(relay.addr).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let magnet = format!("{}&tr={}", magnet_for(&info), tracker.replace(':', "%3A").replace('/', "%2F"));
    let mut id = None;
    let mut had = 0;
    for n in 1..=rounds {
        let core = core_with_trackers(&dir.0).await;
        let this = match id {
            Some(id) => id,
            None => core
                .create_download(request(&magnet, TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
                .await
                .unwrap(),
        };
        id = Some(this);
        let back = look(&core, this).await;
        if back.state == DownloadState::Paused {
            core.resume(this).await.unwrap();
        }
        let s = reach(&core, this, had + 128 * 1024).await;
        println!("restart {n}/{rounds}: came back {:?} showing {} of the {had} bytes it had, now {}", back.state, back.downloaded_bytes, s.downloaded_bytes);
        had = s.downloaded_bytes;
        core.shutdown().await.unwrap();
    }
    let core = core_with_trackers(&dir.0).await;
    let this = id.unwrap();
    if look(&core, this).await.state == DownloadState::Paused {
        core.resume(this).await.unwrap();
    }
    until(&core, this, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("restarts").join("r.bin")).unwrap(), content);
    assert_eq!(look(&core, this).await.downloaded_bytes, content.len() as u64);
    let sent: u64 = relay.connections().iter().map(|c| c.bytes_back).sum();
    println!("the peer sent {sent} bytes for a {}-byte torrent over {} connections", content.len(), relay.connections().len());
    assert!(sent < 2 * content.len() as u64, "{sent} bytes sent for {}: what was kept was fetched again", content.len());
    core.shutdown().await.unwrap();
}

/// N-TOR-01. The only peer leaves and comes back on its port
/// `VOLTGET_TORRENT_ROUNDS` times (20) during one download: never a failure,
/// never more counted than the torrent, and the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-TOR-01 loop: VOLTGET_TORRENT_ROUNDS"]
async fn a_peer_leaving_and_returning_again_and_again_does_not_fail_the_torrent() {
    let rounds = rounds();
    let dir = scratch("churn");
    let content = body(17, (rounds as usize + 4) * 256 * 1024 + 999);
    let made = make_torrent(&dir.0.join("seed"), "churn", &[("c.bin", content.clone())]).await.unwrap();
    let opts = SeedOptions { port: 0, upload_bps: Some(128 * 1024) };
    let mut seeder = seed_with(made.bytes.clone(), &made.data_dir, opts).await.unwrap();
    let port = seeder.addr.port();
    let core = core_reaching(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    for n in 1..=rounds {
        let before = reach(&core, id, (n - 1) * 128 * 1024 + 32 * 1024).await;
        seeder.session.stop().await;
        drop(seeder);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let away = look(&core, id).await;
        assert_ne!(away.state, DownloadState::Failed, "no peer for now is not a failure: {:?}", away.error);
        seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port, ..opts }).await.unwrap();
        let back = Instant::now();
        let s = reach(&core, id, away.downloaded_bytes + 32 * 1024).await;
        println!(
            "peer away {n}/{rounds}: {} bytes when it left, {} {:?} while away, {:?} to move again",
            before.downloaded_bytes,
            away.downloaded_bytes,
            away.state,
            back.elapsed()
        );
        if s.state == DownloadState::Completed {
            break;
        }
    }
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("churn").join("c.bin")).unwrap(), content);
    let s = look(&core, id).await;
    assert_eq!(s.downloaded_bytes, content.len() as u64);
    core.shutdown().await.unwrap();
}

/// A torrent's trackers (S10) can be set by the user: checked (http, https or
/// udp; blanks and repeats dropped; at most 50), shown in its details instead
/// of its own, kept across a restart, and cleared back to its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_trackers_can_be_set_kept_and_cleared() {
    let dir = scratch("trackers-set");
    let own = "http://own.example/announce".to_string();
    let made = make_torrent_with(&dir.0.join("seed"), "Listed", &[("a.bin", body(57, 200_000))], vec![own.clone()]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();
    let shown = |d: voltget_app_api::DownloadDetails| d.torrent.unwrap().trackers;
    assert_eq!(shown(core.get_download(id).await.unwrap()), vec![own.clone()], "its own at first");

    let given = vec![" udp://a.example:80 ".to_string(), String::new(), "udp://a.example:80".into(), "https://b.example/announce".into()];
    core.set_torrent_trackers(id, Some(given)).await.unwrap();
    let mine = vec!["udp://a.example:80".to_string(), "https://b.example/announce".into()];
    assert_eq!(shown(core.get_download(id).await.unwrap()), mine, "trimmed, blanks and repeats dropped, in order");

    for bad in [vec!["ftp://c.example/".to_string()], vec!["not a url".into()], (0..51).map(|i| format!("udp://t{i}.example:80")).collect()] {
        let e = core.set_torrent_trackers(id, Some(bad.clone())).await.expect_err("refused");
        assert!(matches!(e, voltget_app_api::CoreApiError::InvalidRequest(_)), "{bad:?}: {e}");
    }
    assert_eq!(shown(core.get_download(id).await.unwrap()), mine, "a refused list changes nothing");

    core.shutdown().await.unwrap();
    let core = core_reaching(seeder.addr, &dir.0).await;
    assert_eq!(shown(core.get_download(id).await.unwrap()), mine, "kept across a restart");
    assert!(core.reannounce_torrent(id).await.is_err(), "a torrent that is not running cannot announce");
    core.set_torrent_trackers(id, None).await.unwrap();
    assert_eq!(shown(core.get_download(id).await.unwrap()), vec![own], "cleared: its own again");
    core.shutdown().await.unwrap();
}

/// An HTTP tracker on loopback that answers every announce with `peer`;
/// returns its port and how many announces it has had.
async fn counting_tracker(port: u16, peer: SocketAddr) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>, tokio::task::JoinHandle<()>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let SocketAddr::V4(peer) = peer else { panic!("an IPv4 peer") };
    let mut answer = b"d8:intervali1800e5:peers6:".to_vec();
    answer.extend_from_slice(&peer.ip().octets());
    answer.extend_from_slice(&peer.port().to_be_bytes());
    answer.push(b'e');
    let task = tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let (seen, answer) = (seen.clone(), answer.clone());
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                seen.fetch_add(1, Ordering::SeqCst);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(&answer).await;
                let _ = conn.shutdown().await;
            });
        }
    });
    (port, count, task)
}

/// The user's trackers reach the engine (S10): a torrent whose own tracker
/// the user took out finds its peer through the user's, and never asks its
/// own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_asks_only_the_users_trackers() {
    use std::sync::atomic::Ordering;
    let dir = scratch("trackers-asked");
    let own_port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let wanted = body(59, 250_000);
    let made = make_torrent_with(&dir.0.join("seed"), "Asked", &[("a.bin", wanted.clone())], vec![format!("http://127.0.0.1:{own_port}/announce")])
        .await
        .unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let (_, own, own_task) = counting_tracker(own_port, seeder.addr).await;
    let (users_port, users, users_task) = counting_tracker(0, seeder.addr).await;

    // Trackers on: the only way to the seeder is a tracker.
    let start = || async {
        let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(Vec::new());
        cfg.progress_interval = Duration::from_millis(50);
        cfg.schedule_ticks = false;
        cfg.torrent.dht = false;
        cfg.torrent.local_discovery = false;
        cfg.torrent.metadata_timeout = Duration::from_secs(30);
        std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
        VoltGetCore::start(cfg).await.unwrap()
    };
    let core = start().await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let mut req = request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();
    core.set_torrent_trackers(id, Some(vec![format!("http://127.0.0.1:{users_port}/announce")])).await.unwrap();
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("Asked").join("a.bin")).unwrap(), wanted);
    assert!(users.load(Ordering::SeqCst) > 0, "the user's tracker was asked");
    assert_eq!(own.load(Ordering::SeqCst), 0, "the torrent's own tracker, taken out, was never asked");

    // Seeding (after a restart, so the torrent is added afresh) asks the same
    // trackers, and "announce now" reaches them.
    core.shutdown().await.unwrap();
    let core = start().await;
    let more_than = |before: usize, what: &'static str| {
        let users = users.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(30);
            while users.load(Ordering::SeqCst) <= before {
                assert!(Instant::now() < deadline, "{what}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };
    let before = users.load(Ordering::SeqCst);
    core.seed_torrent(id).await.unwrap();
    more_than(before, "seeding never announced to the user's tracker").await;
    let before = users.load(Ordering::SeqCst);
    core.reannounce_torrent(id).await.unwrap();
    more_than(before, "announce now never reached the user's tracker").await;
    assert_eq!(own.load(Ordering::SeqCst), 0, "nor while it seeds");
    core.shutdown().await.unwrap();
    own_task.abort();
    users_task.abort();
}

/// A magnet link's trackers are the user's to replace too, before its
/// metadata is known (S10): the metadata is fetched through the user's list,
/// and the link's own tracker is never asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnets_metadata_is_fetched_only_through_the_users_trackers() {
    use std::sync::atomic::Ordering;
    let dir = scratch("trackers-magnet");
    let wanted = body(61, 250_000);
    let made = make_torrent(&dir.0.join("seed"), "Linked", &[("a.bin", wanted.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let (own_port, own, own_task) = counting_tracker(0, seeder.addr).await;
    let (users_port, users, users_task) = counting_tracker(0, seeder.addr).await;

    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let link = format!("{}&tr=http%3A%2F%2F127.0.0.1%3A{own_port}%2Fannounce", magnet_for(&info));
    let mut req = request(&link, TorrentRequest { torrent_file: None, files: None });
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();
    core.set_torrent_trackers(id, Some(vec![format!("http://127.0.0.1:{users_port}/announce")])).await.unwrap();
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(dir.0.join("downloads").join("Linked").join("a.bin")).unwrap(), wanted);
    assert!(users.load(Ordering::SeqCst) > 0, "the user's tracker was asked");
    assert_eq!(own.load(Ordering::SeqCst), 0, "the link's own tracker, taken out, was never asked");
    core.shutdown().await.unwrap();
    own_task.abort();
    users_task.abort();
}

/// A magnet's row says how many peers its metadata search has found (S10),
/// before any of them has sent the details.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_row_shows_the_peers_its_search_has_found() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = scratch("search-row");
    // A peer that shakes hands, says it can send the metadata, and never does.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let peer = listener.local_addr().unwrap();
    // TCP only, as a client without uTP: a uTP SYN on its port is answered at
    // once with ST_RESET (otherwise libtorrent, which tries uTP first, waits out
    // uTP's connect timeout before it tries TCP).
    let udp = tokio::net::UdpSocket::bind(peer).await.unwrap();
    let utp_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = udp.recv_from(&mut buf).await {
            if n >= 20 && buf[0] == 0x41 {
                // ST_SYN (type 4, version 1): reset, same connection id, ack its sequence.
                let mut reset = [0u8; 20];
                reset[0] = 0x31;
                reset[2..4].copy_from_slice(&buf[2..4]);
                reset[18..20].copy_from_slice(&buf[16..18]);
                let _ = udp.send_to(&reset, from).await;
            }
        }
    });
    let task = tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut theirs = [0u8; 68];
                if conn.read_exact(&mut theirs).await.is_err() {
                    return;
                }
                // Not a plain BitTorrent handshake (an encrypted one, which
                // libtorrent may try first): closed at once, as a peer that
                // cannot encrypt does, so its plain retry comes straight away.
                // Answering garbage instead cost a slow failed attempt, and a
                // peer known only by address is given up after three (S11
                // fixture finding: the full suite under load hit it once).
                if theirs[0] != 19 || &theirs[1..20] != b"BitTorrent protocol" {
                    return;
                }
                let mut ours = theirs;
                ours[20..28].copy_from_slice(&[0, 0, 0, 0, 0, 0x10, 0, 0]);
                ours[48..68].copy_from_slice(b"-XX0000-silentpeer02");
                let ext = b"d1:md11:ut_metadatai1ee13:metadata_sizei4096ee";
                let mut msg = ((ext.len() + 2) as u32).to_be_bytes().to_vec();
                msg.extend_from_slice(&[20, 0]);
                msg.extend_from_slice(ext);
                if conn.write_all(&ours).await.is_err() || conn.write_all(&msg).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 4096];
                while matches!(conn.read(&mut buf).await, Ok(n) if n > 0) {}
            });
        }
    });
    let core = core_reaching(peer, &dir.0).await;
    let link = format!("magnet:?xt=urn:btih:{}&dn=Searching", "beef".repeat(10));
    let id = core.create_download(request(&link, TorrentRequest { torrent_file: None, files: None })).await.unwrap();
    // libtorrent reaches this peer in about a second. (The row once kept
    // "0 connected" for the whole 30 s search in about a third of runs: the
    // change was offered to the Core once, while its state was busy, and never
    // again. A change now counts as told only once the Core recorded it.)
    let deadline = Instant::now() + Duration::from_secs(20);
    let row = loop {
        let t = core.get_download(id).await.unwrap().summary.torrent.unwrap();
        if t.peers_connected >= 1 {
            break t;
        }
        assert!(Instant::now() < deadline, "the search never said it found a peer: {t:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(row.phase, TorrentPhase::FetchingMetadata, "still looking for the details");
    assert!(row.peers_known >= 1, "{row:?}");
    core.shutdown().await.unwrap();
    utp_task.abort();
    task.abort();
}

/// The peer list says more than numbers (S10): how much each peer has, that
/// it is a seed, who connected to whom, how it was found, and the adapter by
/// its name (never its address).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_peer_list_says_what_each_peer_has_and_how_it_was_reached() {
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
    const MIB: usize = 1024 * 1024;
    let dir = scratch("peer-detail");
    let made = make_torrent(&dir.0.join("seed"), "Detailed", &[("d.bin", body(63, 3 * MIB + 333))]).await.unwrap();
    // Slow enough to be listed while it downloads.
    let seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { upload_bps: Some(MIB as u32), ..Default::default() }).await.unwrap();
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![NetInterface {
        id: InterfaceId::new(932),
        ipv6_if_index: 932,
        name: "TestLink".into(),
        description: "synthetic loopback adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![seeder.addr];
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = core.create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None })).await.unwrap();
    let port = format!(":{}", seeder.addr.port());
    let deadline = Instant::now() + Duration::from_secs(20);
    let peer = loop {
        let peers = core.torrent_peers(id).await.unwrap();
        // Listed at once; a seed once it has said what it has.
        if let Some(p) = peers.into_iter().find(|p| p.address.ends_with(&port) && p.seed) {
            break p;
        }
        assert!(Instant::now() < deadline, "the seeder was never listed as a seed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(peer.progress_ppm, 1_000_000, "a seed has all of it: {peer:?}");
    assert!(!peer.incoming, "we connected to it: {peer:?}");
    assert_eq!(peer.found_via, vec!["resume".to_string()], "a peer it was given, as the config gives this one: {peer:?}");
    assert_eq!(peer.adapter.as_deref(), Some("TestLink"), "the adapter by name: {peer:?}");
    println!("PEER {peer:?}");
    until(&core, id, DownloadState::Completed).await;
    core.shutdown().await.unwrap();
}

/// The active-seed limit (S10): at most so many torrents seed by the rule at
/// once; the rest wait in the order they finished, take a slot as one frees,
/// keep their place across a restart, and all seed when the limit goes. One
/// seeded by hand is not counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeding_by_the_rule_waits_for_a_free_slot_in_the_order_torrents_finished() {
    use voltget_app_api::{SeedMode, SeedPolicy};
    let dir = scratch("seed-limit");
    let mut seeders = Vec::new();
    let mut made = Vec::new();
    for (i, name) in ["First", "Second", "Third"].into_iter().enumerate() {
        let m = make_torrent(&dir.0.join("seed"), name, &[("s.bin", body(70 + i as u8, 150_000 + i * 1_000))]).await.unwrap();
        seeders.push(seed(m.bytes.clone(), &m.data_dir).await.unwrap());
        made.push(m);
    }
    let start = || async {
        let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(Vec::new());
        cfg.progress_interval = Duration::from_millis(50);
        cfg.schedule_ticks = false;
        cfg.torrent.dht = false;
        cfg.torrent.local_discovery = false;
        cfg.torrent.disable_trackers = true;
        cfg.torrent.initial_peers = seeders.iter().map(|s| s.addr).collect();
        // Three seeders on 127.0.0.1, one per torrent.
        cfg.torrent.local_test_swarm = true;
        cfg.torrent.metadata_timeout = Duration::from_secs(30);
        std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
        let core = VoltGetCore::start(cfg).await.unwrap();
        // Why each changed, for a failure to show.
        let mut events = core.subscribe_events();
        tokio::spawn(async move {
            let t0 = Instant::now();
            loop {
                match events.recv().await {
                    Ok(voltget_app_api::CoreEvent::DownloadStateChanged { id, state, reason }) => println!("{:>7.2?} {id:?} {state:?} {reason:?}", t0.elapsed()),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    _ => {}
                }
            }
        });
        core
    };
    let core = start().await;
    let policy = SeedPolicy { mode: SeedMode::Forever, ratio: 1.0, minutes: 60, max_active: Some(1) };
    for bad in [0, 65] {
        assert!(core.set_seeding_policy(SeedPolicy { max_active: Some(bad), ..policy }).await.is_err(), "{bad} refused");
    }
    core.set_seeding_policy(policy).await.unwrap();

    // Where each stands: seeding, waiting for a slot, or neither.
    async fn stand(core: &VoltGetCore, id: DownloadId) -> (&'static str, DownloadState) {
        let s = core.get_download(id).await.unwrap().summary;
        let t = s.torrent.unwrap();
        let what = if t.phase == TorrentPhase::Seeding { "seeding" } else if t.seed_waiting { "waiting" } else { "neither" };
        (what, s.state)
    }
    async fn until_stands(core: &VoltGetCore, id: DownloadId, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (now, state) = stand(core, id).await;
            if now == want && state == DownloadState::Completed {
                return;
            }
            assert!(Instant::now() < deadline, "{id:?} never {want}: it is {now} ({state:?})");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    // One after another, so they finish in this order.
    let mut ids = Vec::new();
    for m in &made {
        let info = TorrentInfo::from_bytes(&m.bytes).unwrap();
        let id = core.create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(m.bytes.to_vec()), files: None })).await.unwrap();
        until(&core, id, DownloadState::Completed).await;
        ids.push(id);
    }
    let (first, second, third) = (ids[0], ids[1], ids[2]);
    until_stands(&core, first, "seeding").await;
    until_stands(&core, second, "waiting").await;
    until_stands(&core, third, "waiting").await;

    // The slot frees: the next in line takes it, the last still waits.
    core.stop_seeding(first).await.unwrap();
    until_stands(&core, first, "neither").await;
    until_stands(&core, second, "seeding").await;
    assert_eq!(stand(&core, third).await.0, "waiting");

    // A restart keeps the line.
    core.shutdown().await.unwrap();
    let core = start().await;
    until_stands(&core, second, "seeding").await;
    until_stands(&core, third, "waiting").await;
    assert_eq!(stand(&core, first).await.0, "neither", "stopped stays stopped");

    // Seeded by hand: the user's own choice, never held to the limit, and it
    // holds no slot: when the rule's one stops, the line moves on.
    core.seed_torrent(first).await.unwrap();
    until_stands(&core, first, "seeding").await;
    assert_eq!(stand(&core, third).await.0, "waiting", "a torrent seeded by hand took no slot from the line");
    core.stop_seeding(second).await.unwrap();
    until_stands(&core, second, "neither").await;
    until_stands(&core, third, "seeding").await;

    // Checked again and complete, the second is due to seed by the rule: it
    // waits. Stop Seeding takes it out of the line.
    core.recheck_torrent(second).await.unwrap();
    until(&core, second, DownloadState::Completed).await;
    until_stands(&core, second, "waiting").await;
    core.stop_seeding(second).await.unwrap();
    until_stands(&core, second, "neither").await;

    // Waiting again, it seeds the moment the limit goes.
    core.recheck_torrent(second).await.unwrap();
    until(&core, second, DownloadState::Completed).await;
    until_stands(&core, second, "waiting").await;
    core.set_seeding_policy(SeedPolicy { max_active: None, ..policy }).await.unwrap();
    until_stands(&core, second, "seeding").await;
    assert_eq!(stand(&core, third).await.0, "seeding");
    core.shutdown().await.unwrap();
}

/// "Check again" charges a data quota only for what it fetches again (S10):
/// the damaged piece, which is real traffic, never the bytes it read from
/// disk to check them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_again_charges_only_the_piece_it_fetched_again() {
    use voltget_app_api::{QuotaInput, QuotaPeriod, QuotaScope};
    use voltget_torrent::testing::TEST_PIECE;
    let dir = scratch("recheck-charge");
    let content = body(29, 2 * 1024 * 1024 + 4321);
    let (made, _seeder, core, info) = swarm(&dir, "charged", &[("data.bin", content.clone())]).await;
    core.add_quota(QuotaInput {
        scope: QuotaScope::All,
        period: QuotaPeriod::Monthly(1),
        limit_bytes: 1024 * 1024 * 1024,
        enabled: true,
        action: Default::default(),
        warn_percent: None,
    })
    .await
    .unwrap();
    let id = core
        .create_download(request(&magnet_for(&info), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Completed).await;
    // The quota's count settles at its next once-a-second sample.
    let settled = |at_least: u64| {
        let core = &core;
        async move {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let used = core.quotas().await[0].used_bytes;
                if used >= at_least {
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                    return core.quotas().await[0].used_bytes;
                }
                assert!(Instant::now() < deadline, "the quota never counted {at_least} bytes: {used}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };
    let downloaded = settled(content.len() as u64).await;
    assert!(downloaded <= content.len() as u64 + 2 * TEST_PIECE as u64, "the download counted once: {downloaded}");

    // Damage 64 bytes inside one piece, then check again.
    let file = dir.0.join("downloads").join("charged").join("data.bin");
    let mut bytes = std::fs::read(&file).unwrap();
    let at = 5 * TEST_PIECE + 100;
    for b in bytes.iter_mut().skip(at).take(64) {
        *b ^= 0xFF;
    }
    std::fs::write(&file, &bytes).unwrap();
    core.recheck_torrent(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(std::fs::read(&file).unwrap(), content, "repaired from the swarm");
    let after = settled(downloaded + 1).await;
    let charged = after - downloaded;
    assert!(charged >= TEST_PIECE as u64 / 2, "the piece fetched again is real traffic and counted: {charged}");
    assert!(charged <= 2 * TEST_PIECE as u64, "only the damaged piece, not the {} bytes checked: {charged}", content.len());
    core.shutdown().await.unwrap();
}

/// Audit run 3 (RC2 c374b0d0), lead
/// voltget-app-api:lib.rs:torrent_listen_only-standard-session-listens-on-physical-under-vpn-route.
/// With default settings and a full-tunnel VPN holding Windows' route, the
/// standard session must not keep a listen socket on the physical adapter:
/// libtorrent announces and runs DHT from every listen socket, each from its
/// own adapter's address (O-TOR-D1). As in the test above, the physical
/// adapter is this machine's real address and the VPN is loopback. Written to
/// fail on RC2 and pass once the SEC-06 tunnel rule reaches torrents.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vpn_holding_the_route_leaves_the_physical_adapter_no_torrent_listener() {
    use std::sync::Arc;
    use voltget_core::interfaces::{DefaultRoutes, InterfaceKind};

    let dir = scratch("listen-vpn");
    let made = make_torrent(&dir.0.join("seed"), "listened-vpn", &[("a.bin", body(4, 64 * 1024))]).await.unwrap();
    let real = voltget_core::interfaces::enumerate()
        .unwrap()
        .into_iter()
        .filter(|i| i.is_usable())
        .flat_map(|i| i.ipv4)
        .find(|a| !a.is_loopback())
        .expect("this test needs one network adapter with an IPv4 address");
    let mut adapters = two_adapters();
    adapters[0].ipv4 = vec![real]; // Ethernet (5): the physical card
    adapters[1].kind = InterfaceKind::Vpn; // 6: the tunnel, on loopback
    adapters[1].name = "WireGuard Tunnel".into();
    adapters[1].has_gateway = false;
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(adapters);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    // The VPN (6) holds Windows' IPv4 route. No adapter rule is set.
    cfg.route_probe = Some(Arc::new(|| DefaultRoutes { v4: Some(6), v6: None }));
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    let id = core
        .create_download(request(&format!("magnet:?xt=urn:btih:{}", TorrentInfo::from_bytes(&made.bytes).unwrap().info_hash), TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None }))
        .await
        .unwrap();
    until(&core, id, DownloadState::Downloading).await;
    let port = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(p) = core.torrent_port_status().await.and_then(|s| s.listen_port).filter(|p| *p != 0) {
                break p;
            }
            assert!(Instant::now() < deadline, "the engine never reported its port");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let accepts = |ip: std::net::Ipv4Addr| std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from((ip, port)), Duration::from_secs(2)).is_ok();
    // libtorrent reopens its sockets on its own network thread: give it time.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut physical = accepts(real);
    while physical && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        physical = accepts(real);
    }
    let tunnel = accepts(std::net::Ipv4Addr::LOCALHOST);
    core.shutdown().await.unwrap();
    assert!(tunnel, "precondition: the tunnel's address takes peers on {port}");
    assert!(!physical, "the physical adapter's address {real} takes connections on the torrent port {port} while the VPN holds the route");
}
