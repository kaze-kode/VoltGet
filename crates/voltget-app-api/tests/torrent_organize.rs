// SPDX-License-Identifier: AGPL-3.0-only
//! Categories and tags for torrents (Torrent program S11 row 10): the
//! Core's own organisation, used by torrents as by any download — kept over a
//! restart, changed in bulk with other downloads, searched — with what is
//! particular to torrents: a magnet's automatic category decided again from
//! its files, a torrent known by another identity keeping its one job and
//! its organisation, a relabel that never moves data, and a move of its data
//! (row 9) that keeps both.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::organize::SearchQuery;
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_testserver::{Behaviour, TestOrigin};
use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-torg-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

async fn start(dir: &Path, peers: Vec<SocketAddr>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = peers;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

/// A season of episodes (one large .mkv, a small .srt), made into a torrent
/// of `format`, seeded by VoltGet's engine on 127.0.0.1.
async fn season(dir: &Path, format: TorrentFormat) -> (TorrentEngine, SocketAddr, bytes::Bytes, voltget_torrent::TorrentInfo) {
    let src = dir.join("seed").join("Season 1");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("ep01.mkv"), body(1, 700_001)).unwrap();
    std::fs::write(src.join("ep01.srt"), body(2, 2_003)).unwrap();
    let made = create_torrent(CreateOptions { source: src.clone(), format, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default())).await.unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig { state_dir: dir.join("seed-state"), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, ..Default::default() })
        .await
        .unwrap();
    let id = e.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: src, ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], e.listen_addr().unwrap().port()));
    (e, addr, made.bytes, made.info)
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?}", s.state, s.error.as_ref().map(|e| &e.message));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn magnet(link: String, category: Option<&str>, tags: &[&str], file: Option<&[u8]>) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(link, "");
    req.torrent = Some(TorrentRequest { torrent_file: file.map(<[u8]>::to_vec), files: None });
    req.category = category.map(str::to_string);
    req.tags = tags.iter().map(|t| t.to_string()).collect();
    req
}

async fn search(core: &VoltGetCore, q: SearchQuery) -> Vec<DownloadId> {
    core.search(q, None).await.unwrap().ids
}

/// OR-01: a torrent's category and tags work as any download's: given when it
/// is added (its data lands in its category's folder), changed for it and an
/// HTTP download in one go, searched, kept over a restart; relabelled, its
/// data stays where it is and it still seeds; moved (row 9), it keeps both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_category_and_tags_work_as_any_downloads_and_survive_a_restart_and_a_move() {
    let dir = scratch("labels");
    let (seed, addr, torrent, info) = season(&dir.0, TorrentFormat::V1).await;
    let origin = TestOrigin::start(Behaviour::serving(body(3, 100_000))).await.unwrap();
    let core = start(&dir.0, vec![addr]).await;
    core.set_category_folders(true).await.unwrap();
    let tid = core.create_download(magnet(format!("magnet:?xt=urn:btih:{}", info.info_hash), Some("video"), &["series"], Some(&torrent))).await.unwrap();
    // An HTTP download beside it (kept queued: this test has no adapter to
    // download over; its labels are what is compared).
    let mut http = CreateDownloadRequest::new(origin.file_url(), "");
    http.tags = vec!["series".into()];
    http.start_immediately = false;
    let hid = core.create_download(http).await.unwrap();
    let t = until(&core, tid, "complete", |s| s.state == DownloadState::Completed).await;
    assert_eq!(t.category, "video");
    assert_eq!(PathBuf::from(&t.destination), dir.0.join("downloads").join("Video").join("Season 1"), "in its category's folder");
    core.set_tags(&[tid, hid], vec!["watch".into()], vec!["series".into()]).await.unwrap();
    for id in [tid, hid] {
        assert_eq!(core.get_download(id).await.unwrap().summary.tags, vec!["watch".to_string()]);
    }
    assert_eq!(search(&core, SearchQuery { tags: vec!["watch".into()], category: Some("video".into()), ..Default::default() }).await, vec![tid]);
    let mut both = search(&core, SearchQuery { tags: vec!["watch".into()], ..Default::default() }).await;
    both.sort();
    assert_eq!(both, { let mut v = vec![tid, hid]; v.sort(); v });
    core.shutdown().await.unwrap();

    let core = start(&dir.0, vec![addr]).await;
    let t = core.get_download(tid).await.unwrap().summary;
    assert_eq!((t.category.as_str(), t.tags.clone()), ("video", vec!["watch".to_string()]), "kept over a restart");
    let h = core.get_download(hid).await.unwrap().summary;
    assert_eq!(h.tags, vec!["watch".to_string()], "the HTTP download likewise");
    // Relabelled: the label changes, the data does not move, it still seeds.
    let before = PathBuf::from(&t.destination);
    core.set_download_category(tid, "audio").await.unwrap();
    assert_eq!(PathBuf::from(&core.get_download(tid).await.unwrap().summary.destination), before, "a relabel never moves data");
    assert!(before.join("ep01.mkv").exists());
    core.seed_torrent(tid).await.unwrap();
    until(&core, tid, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == voltget_app_api::TorrentPhase::Seeding)).await;
    // Moved: category and tags come along.
    core.move_torrent_data(tid, dir.0.join("library").to_string_lossy().into_owned()).await.unwrap();
    let t = core.get_download(tid).await.unwrap().summary;
    assert_eq!((t.category.as_str(), t.tags.clone()), ("audio", vec!["watch".to_string()]));
    assert_eq!(search(&core, SearchQuery { tags: vec!["watch".into()], category: Some("audio".into()), ..Default::default() }).await, vec![tid]);
    core.shutdown().await.unwrap();
    seed.shutdown().await;
}

/// OR-02: a magnet that names nothing but its hash is filed "Other" when
/// added; once its files arrive (nothing written yet) its automatic category
/// is decided from them, and its data lands in that category's folder. A
/// category the user chose is never decided again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnets_automatic_category_is_decided_from_its_files_and_a_chosen_one_never_is() {
    let dir = scratch("magnet");
    let (seed, addr, _torrent, info) = season(&dir.0, TorrentFormat::V1).await;
    let core = start(&dir.0, vec![addr]).await;
    core.set_category_folders(true).await.unwrap();
    let auto = core.create_download(magnet(format!("magnet:?xt=urn:btih:{}", info.info_hash), None, &[], None)).await.unwrap();
    assert_eq!(core.get_download(auto).await.unwrap().summary.category, "other", "nothing to tell it by yet");
    let s = until(&core, auto, "complete", |s| s.state == DownloadState::Completed).await;
    assert_eq!(s.category, "video", "decided from its largest file");
    assert_eq!(PathBuf::from(&s.destination), dir.0.join("downloads").join("Video").join("Season 1"));
    assert!(PathBuf::from(&s.destination).join("ep01.mkv").exists());
    core.remove(auto, false).await.unwrap();

    let chosen = core.create_download(magnet(format!("magnet:?xt=urn:btih:{}", info.info_hash), Some("audio"), &[], None)).await.unwrap();
    let s = until(&core, chosen, "complete", |s| s.state == DownloadState::Completed).await;
    assert_eq!(s.category, "audio", "the user's choice stands");
    assert!(PathBuf::from(&s.destination).starts_with(dir.0.join("downloads").join("Audio")), "{}", s.destination);
    core.shutdown().await.unwrap();
    seed.shutdown().await;
}

/// OR-03: a hybrid torrent added by its v2 link (btmh) is re-keyed to its v1
/// identity when its metadata arrives — and keeps its category and tags.
/// Added again by its .torrent file (another identity, another category and
/// tag), it is the same one job, its organisation neither replaced nor
/// doubled; after a restart, the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_known_by_another_identity_keeps_one_job_and_its_organisation() {
    let dir = scratch("identity");
    let (seed, addr, torrent, info) = season(&dir.0, TorrentFormat::Hybrid).await;
    let v2 = info.info_hash_v2.expect("hybrid");
    let core = start(&dir.0, vec![addr]).await;
    let link = format!("magnet:?xt=urn:btmh:1220{}", v2.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let id = core.create_download(magnet(link.clone(), Some("video"), &["keep"], None)).await.unwrap();
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let s = core.get_download(id).await.unwrap();
    assert_eq!(s.torrent.as_ref().unwrap().info_hash, info.info_hash.to_hex(), "re-keyed to its v1 identity");
    assert_eq!((s.summary.category.as_str(), s.summary.tags.clone()), ("video", vec!["keep".to_string()]));
    let again = core.create_download(magnet(format!("magnet:?xt=urn:btih:{}", info.info_hash), Some("audio"), &["other"], Some(&torrent))).await.unwrap();
    assert_eq!(again, id, "the same one job");
    assert_eq!(core.list_downloads().await.iter().filter(|d| d.torrent.is_some()).count(), 1, "never a second job");
    // By its v2 link again, now that the job is known by its v1 identity:
    // only the torrent's identities can say it is the same one.
    let by_v2 = core.create_download(magnet(link.clone(), Some("audio"), &["other"], None)).await.unwrap();
    assert_eq!(by_v2, id, "the same one job, by its other identity");
    assert_eq!(core.list_downloads().await.iter().filter(|d| d.torrent.is_some()).count(), 1, "never a second job");
    let s = core.get_download(id).await.unwrap().summary;
    assert_eq!((s.category.as_str(), s.tags.clone()), ("video", vec!["keep".to_string()]), "neither replaced nor doubled");
    core.shutdown().await.unwrap();
    let core = start(&dir.0, vec![addr]).await;
    let s = core.get_download(id).await.unwrap().summary;
    assert_eq!((s.category.as_str(), s.tags.clone()), ("video", vec!["keep".to_string()]), "kept over a restart");
    core.shutdown().await.unwrap();
    seed.shutdown().await;
}
