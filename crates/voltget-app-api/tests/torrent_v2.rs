// SPDX-License-Identifier: AGPL-3.0-only
//! v1, v2 and hybrid torrents at the Core (Torrent program S11, prep/09
//! "v2 / hybrid"): each format, given each way it can be given — a .torrent
//! file, a magnet link by its v1 identity (btih), by its v2 identity (btmh),
//! or by both — downloads whole; one torrent is one job whichever of its
//! forms arrives; a v2 torrent carries on over a restart; a hybrid whose two
//! descriptions disagree is refused before anything is kept.
//!
//! The torrents are made by VoltGet's own creator and seeded by a second
//! libtorrent engine (librqbit, the other test peer, does not do v2).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::TorrentInfo;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tv2-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(61).wrapping_add(seed)).collect()
}

/// A folder of two files (neither piece-aligned), made into a torrent of `format`.
async fn made(dir: &Path, format: TorrentFormat, size: usize) -> (PathBuf, bytes::Bytes, TorrentInfo) {
    let src = dir.join(format!("{format:?} pack"));
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.bin"), body(1, size)).unwrap();
    std::fs::write(src.join("sub").join("b.bin"), body(2, size / 3 + 7)).unwrap();
    let m = create_torrent(CreateOptions { source: src.clone(), format, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default()))
        .await
        .unwrap();
    (src, m.bytes, m.info)
}

/// A libtorrent engine seeding `src`; its address.
async fn seeder(dir: &Path, bytes: &bytes::Bytes, src: &Path, upload_bps: Option<u64>) -> (TorrentEngine, SocketAddr) {
    let e = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("seeder-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let id = e
        .add(AddSpec {
            torrent_bytes: bytes.clone(),
            output_dir: src.to_path_buf(),
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: upload_bps,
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
    let deadline = Instant::now() + Duration::from_secs(60);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the seeder never checked its files");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let port = e.listen_addr().expect("listening").port();
    (e, SocketAddr::from(([127, 0, 0, 1], port)))
}

async fn core(dir: &Path, peer: SocketAddr) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = vec![peer];
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {} {:?}", s.state, s.downloaded_bytes, s.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The ways a torrent can be given.
#[derive(Debug, Clone, Copy)]
enum Given {
    File,
    Btih,
    Btmh,
    Both,
}

fn request(given: Given, bytes: &bytes::Bytes, info: &TorrentInfo) -> CreateDownloadRequest {
    let h = info.hashes();
    let btih = h.v1.map(|v| format!("xt=urn:btih:{}", hex::encode(v)));
    let btmh = h.v2.map(|v| format!("xt=urn:btmh:1220{}", hex::encode(v)));
    let link = match given {
        Given::File | Given::Btih => format!("magnet:?{}", btih.clone().or(btmh.clone()).unwrap()),
        Given::Btmh => format!("magnet:?{}", btmh.clone().unwrap()),
        Given::Both => format!("magnet:?{}&{}", btih.unwrap(), btmh.unwrap()),
    };
    let mut req = CreateDownloadRequest::new(link, "");
    req.torrent = Some(TorrentRequest { torrent_file: matches!(given, Given::File).then(|| bytes.to_vec()), files: None });
    req
}

fn same_files(src: &Path, got: &Path) {
    for rel in ["a.bin", "sub/b.bin"] {
        assert!(std::fs::read(src.join(rel)).unwrap() == std::fs::read(got.join(rel)).unwrap(), "{} differs", rel);
    }
}

/// Every format, every way of giving it: each downloads whole, under the
/// identity VoltGet files it by (v1 when it has one, else v2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_format_downloads_whole_however_it_is_given() {
    let dir = scratch("matrix");
    for (format, ways) in [
        (TorrentFormat::V1, vec![Given::File, Given::Btih]),
        (TorrentFormat::V2, vec![Given::File, Given::Btmh]),
        (TorrentFormat::Hybrid, vec![Given::File, Given::Btih, Given::Btmh, Given::Both]),
    ] {
        let (src, bytes, info) = made(&dir.0, format, 300_001).await;
        let (seed, addr) = seeder(&dir.0.join(format!("{format:?}-seed")), &bytes, &src, None).await;
        for given in ways {
            let here = dir.0.join(format!("{format:?}-{given:?}"));
            let core = core(&here, addr).await;
            let id = core.create_download(request(given, &bytes, &info)).await.unwrap();
            let s = until(&core, id, &format!("{format:?} {given:?} complete"), |s| s.state == DownloadState::Completed).await;
            same_files(&src, Path::new(&s.destination));
            let t = core.get_download(id).await.unwrap().torrent.unwrap();
            assert_eq!(t.info_hash, info.info_hash.to_hex(), "{format:?} {given:?}: filed under its canonical identity");
            let kept = here.join("state").join("torrents").join(format!("{}.torrent", info.info_hash.to_hex()));
            assert!(kept.exists(), "{format:?} {given:?}: its metadata is kept under that key");
            core.shutdown().await.unwrap();
        }
        seed.shutdown().await;
    }
}

/// One torrent is one job, whichever of its forms arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_torrent_is_one_job_whichever_form_arrives() {
    let dir = scratch("dupes");
    for (format, forms) in [(TorrentFormat::Hybrid, vec![Given::Btih, Given::Btmh, Given::Both]), (TorrentFormat::V2, vec![Given::Btmh])] {
        let (_, bytes, info) = made(&dir.0, format, 100_000).await;
        let here = dir.0.join(format!("{format:?}"));
        let core = core(&here, "127.0.0.1:9".parse().unwrap()).await;
        let mut first = request(Given::File, &bytes, &info);
        first.start_immediately = false;
        let id = core.create_download(first).await.unwrap();
        for given in forms {
            let mut again = request(given, &bytes, &info);
            again.start_immediately = false;
            assert_eq!(core.create_download(again).await.unwrap(), id, "{format:?} {given:?}: the same torrent");
        }
        assert_eq!(core.list_downloads().await.len(), 1);
        core.shutdown().await.unwrap();
    }
}

/// A v2 torrent stopped part-way by a restart carries on and completes whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_v2_torrent_carries_on_over_a_restart() {
    let dir = scratch("restart");
    let (src, bytes, info) = made(&dir.0, TorrentFormat::V2, 6 * 1024 * 1024 + 1).await;
    let (seed, addr) = seeder(&dir.0.join("seed"), &bytes, &src, Some(1024 * 1024)).await;
    let here = dir.0.join("core");
    let core1 = core(&here, addr).await;
    let id = core1.create_download(request(Given::File, &bytes, &info)).await.unwrap();
    let total = info.total_bytes;
    until(&core1, id, "part-way", |s| s.downloaded_bytes >= total / 4).await;
    core1.shutdown().await.unwrap();
    let core2 = core(&here, addr).await;
    let t = core2.get_download(id).await.unwrap().torrent.unwrap();
    assert_eq!(t.info_hash.len(), 64, "kept under its v2 identity");
    // A shutdown pauses what was running (as for v1); the user starts it again.
    if core2.get_download(id).await.unwrap().summary.state == DownloadState::Paused {
        core2.resume(id).await.unwrap();
    }
    let s = until(&core2, id, "complete after the restart", |s| s.state == DownloadState::Completed).await;
    same_files(&src, Path::new(&s.destination));
    core2.shutdown().await.unwrap();
    seed.shutdown().await;
}

/// A hybrid whose v1 and v2 descriptions disagree (here: one file's length)
/// is refused, and nothing is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hybrid_whose_descriptions_disagree_is_refused() {
    use voltget_torrent::bencode::write::{bytes as b, int};
    let dir = scratch("disagree");
    let mut info = vec![b'd'];
    b(&mut info, b"file tree");
    info.push(b'd');
    b(&mut info, b"a.bin");
    info.push(b'd');
    b(&mut info, b"");
    info.push(b'd');
    b(&mut info, b"length");
    int(&mut info, 20_000);
    b(&mut info, b"pieces root");
    b(&mut info, &[7u8; 32]);
    info.extend_from_slice(b"eee");
    b(&mut info, b"files");
    info.push(b'l');
    info.push(b'd');
    b(&mut info, b"length");
    int(&mut info, 20_001);
    b(&mut info, b"path");
    info.push(b'l');
    b(&mut info, b"a.bin");
    info.extend_from_slice(b"ee");
    info.push(b'e');
    b(&mut info, b"meta version");
    int(&mut info, 2);
    b(&mut info, b"name");
    b(&mut info, b"x");
    b(&mut info, b"piece length");
    int(&mut info, 16_384);
    b(&mut info, b"pieces");
    b(&mut info, &[1u8; 40]);
    info.push(b'e');
    let mut t = vec![b'd'];
    b(&mut t, b"info");
    t.extend_from_slice(&info);
    t.push(b'e');
    let e = TorrentInfo::from_bytes(&t).expect_err("disagreeing descriptions");
    assert!(e.to_string().contains("disagree"), "{e}");
    let core = core(&dir.0, "127.0.0.1:9".parse().unwrap()).await;
    let mut req = CreateDownloadRequest::new("magnet:?xt=urn:btih:0000000000000000000000000000000000000000", "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(t), files: None });
    assert!(core.create_download(req).await.is_err());
    assert!(core.list_downloads().await.is_empty());
    assert!(std::fs::read_dir(dir.0.join("state").join("torrents")).map(|d| d.count()).unwrap_or(0) == 0, "no metadata kept");
    core.shutdown().await.unwrap();
}
