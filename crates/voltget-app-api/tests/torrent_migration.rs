// SPDX-License-Identifier: AGPL-3.0-only
//! Torrents from VoltGet 0.x, opened by this build (Torrent program S9,
//! MG-04/07/09/15 at the Core level; the engine-level cases are in
//! voltget-torrent's tests/migration.rs).
//!
//! VoltGet 0.x drove librqbit; this build drives libtorrent. What a 0.x user
//! has on disk is their store (jobs), each torrent's metadata, librqbit's own
//! session folder, and the files librqbit wrote. The store's torrent record
//! has not changed shape (a v1 hash is still 40 hex digits); the torrent
//! details inside it gained fields this program added, so those are taken
//! out here, the way the Vault migration test takes out its fields. The files
//! are laid down as the old engine left them: the first pieces written, the
//! rest absent. libtorrent's own state does not exist yet.
//!
//! What must hold: nothing runs that the user had not running; a paused
//! torrent carries on from what is valid on disk, fetching only what is
//! missing; a seeding torrent seeds again with its upload count; a torrent in
//! a "(1)" folder keeps writing there; one whose drive is gone fails and
//! creates nothing anywhere; librqbit's folder is left exactly as it was.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentPhase, TorrentRequest, VoltGetCore};
use voltget_testserver::TcpRelay;
use voltget_torrent::testing::{make_torrent, seed_with, MadeTorrent, SeedOptions, TEST_PIECE};
use voltget_torrent::TorrentInfo;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(53).wrapping_add(seed)).collect()
}

async fn start(dir: &Path, peer: SocketAddr) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = vec![peer];
    VoltGetCore::start(cfg).await.unwrap()
}

fn store_path(dir: &Path) -> PathBuf {
    dir.join("state").join("voltget-jobs.json")
}

fn sha(path: &Path) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(std::fs::read(path).unwrap_or_default()))
}

/// Every file under `root`, relative, sorted.
fn tree(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

/// A drive letter that is not there, for a destination whose drive is gone.
#[cfg(windows)]
fn missing_drive() -> PathBuf {
    for letter in ('M'..='Z').rev() {
        let root = PathBuf::from(format!("{letter}:\\"));
        if !root.exists() {
            return root;
        }
    }
    panic!("every drive letter M to Z is in use");
}

/// Off Windows there are no drive letters: a place that is not there and in
/// which nothing can be made, as on a volume that is gone.
#[cfg(not(windows))]
fn missing_drive() -> PathBuf {
    let root = PathBuf::from(format!("/proc/voltget-no-such-volume-{}", std::process::id()));
    assert!(!root.exists() && std::fs::create_dir(&root).is_err(), "{} can be made", root.display());
    root
}

/// The first `pieces` pieces of `content` written at `path`, the rest absent
/// (the file as long as what was written).
fn written_up_to(path: &Path, content: &[u8], pieces: usize) -> u64 {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let n = pieces.saturating_mul(TEST_PIECE).min(content.len());
    std::fs::write(path, &content[..n]).unwrap();
    n as u64
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?} {:?}", s.state, s.torrent.as_ref().map(|t| t.phase), s.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn request(made: &MadeTorrent) -> CreateDownloadRequest {
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.start_immediately = false;
    req
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrents_from_voltget_0x_carry_on_in_this_build() {
    let dir = Dir(std::env::temp_dir().join(format!("voltget-tmig-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    let downloads = dir.0.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    // Four torrents. Each that needs a peer gets its own seeder; the paused
    // one's is behind a counting relay, to measure what is fetched again.
    let a = body(1, 6 * 1024 * 1024 + 4_321);
    let made_a = make_torrent(&dir.0.join("seed-a"), "Paused", &[("a.bin", a.clone())]).await.unwrap();
    let b = body(2, 700_000);
    let made_b = make_torrent(&dir.0.join("seed-b"), "Seeding", &[("b.bin", b.clone())]).await.unwrap();
    let c = body(3, 900_000);
    let made_c = make_torrent(&dir.0.join("seed-c"), "Season 1", &[("e01.bin", c.clone())]).await.unwrap();
    let d = body(4, 300_000);
    let made_d = make_torrent(&dir.0.join("seed-d"), "Gone", &[("d.bin", d.clone())]).await.unwrap();

    // ---- VoltGet 0.x: the jobs as it stored them. ----
    let nobody: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let core = start(&dir.0, nobody).await;
    let ids: Vec<DownloadId> = {
        let mut v = Vec::new();
        for m in [&made_a, &made_b, &made_c, &made_d] {
            v.push(core.create_download(request(m)).await.unwrap());
        }
        v
    };
    core.shutdown().await.unwrap();
    let (id_a, id_b, id_c, id_d) = (ids[0], ids[1], ids[2], ids[3]);

    let gone_root = missing_drive();
    let mut store: serde_json::Value = serde_json::from_slice(&std::fs::read(store_path(&dir.0)).unwrap()).unwrap();
    for job in store["jobs"].as_array_mut().unwrap() {
        let id = job["id"].as_u64().unwrap();
        let o = job.as_object_mut().unwrap();
        // The torrent details as 0.x wrote them: none of this program's fields.
        if let Some(info) = o.get_mut("torrent").and_then(|t| t.get_mut("info")).and_then(|i| i.as_object_mut()) {
            for k in ["info_hash_v2", "private", "web_seeds"] {
                info.remove(k);
            }
            for f in info.get_mut("files").and_then(|f| f.as_array_mut()).into_iter().flatten() {
                f.as_object_mut().unwrap().remove("pad");
            }
        }
        if id == id_b.0 {
            o.insert("state".into(), "completed".into());
            o.insert("wanted".into(), false.into());
            o.insert("downloaded_bytes".into(), (b.len() as u64).into());
            let t = o.get_mut("torrent").unwrap().as_object_mut().unwrap();
            t.insert("seeding".into(), "manual".into());
            t.insert("uploaded_bytes".into(), 12_345.into());
            t.insert("phase".into(), "seeding".into());
        } else {
            o.insert("state".into(), "paused".into());
            o.insert("wanted".into(), false.into());
        }
        if id == id_c.0 {
            o.insert("destination".into(), downloads.join("Season 1 (1)").to_string_lossy().into_owned().into());
        }
        if id == id_d.0 {
            o.insert("destination".into(), gone_root.join("VoltGet").join("Gone").to_string_lossy().into_owned().into());
        }
    }
    std::fs::write(store_path(&dir.0), serde_json::to_vec(&store).unwrap()).unwrap();

    // The files as librqbit left them.
    let had_a = written_up_to(&downloads.join("Paused").join("a.bin"), &a, 100);
    written_up_to(&downloads.join("Seeding").join("b.bin"), &b, usize::MAX);
    let had_c = written_up_to(&downloads.join("Season 1 (1)").join("e01.bin"), &c, 10);
    // 0.x kept how far each had come with it (a 0.6 list has 2527457 of
    // 6295777 bytes of a paused torrent).
    for job in store["jobs"].as_array_mut().unwrap() {
        let had = if job["id"] == id_a.0 { had_a } else if job["id"] == id_c.0 { had_c } else { continue };
        job["downloaded_bytes"] = had.into();
    }
    std::fs::write(store_path(&dir.0), serde_json::to_vec(&store).unwrap()).unwrap();
    // Another folder of the same name the user has: never written into.
    std::fs::create_dir_all(downloads.join("Season 1")).unwrap();
    std::fs::write(downloads.join("Season 1").join("e01.bin"), b"the user's own file").unwrap();
    let theirs = sha(&downloads.join("Season 1").join("e01.bin"));
    let seeded = sha(&downloads.join("Seeding").join("b.bin"));
    // librqbit's own folder, and no libtorrent state yet.
    let legacy = dir.0.join("state").join("torrent").join("session");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("session.json"), br#"{"torrents":{"0":{"info_hash":"x","only_files":null}}}"#).unwrap();
    let _ = std::fs::remove_dir_all(dir.0.join("state").join("torrent").join("lt"));
    let downloads_before = tree(&downloads);

    // ---- This build. ----
    let seeder_a = seed_with(made_a.bytes.clone(), &made_a.data_dir, SeedOptions { upload_bps: Some(4 * 1024 * 1024), ..Default::default() }).await.unwrap();
    let relay = TcpRelay::start(seeder_a.addr).await.unwrap();
    let core = start(&dir.0, relay.addr).await;

    // Nothing the user had stopped runs; nothing is fetched.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for id in [id_a, id_c, id_d] {
        assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Paused, "{id:?} stays paused");
    }
    assert_eq!(relay.connections().iter().map(|c| c.bytes_back).sum::<u64>(), 0, "nothing fetched for a paused torrent");

    // MG-07: the seeding torrent seeds again, its upload count kept, its file untouched.
    let s = until(&core, id_b, "seeding again", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    assert_eq!(s.state, DownloadState::Completed);
    assert!(s.torrent.as_ref().unwrap().uploaded_bytes >= 12_345, "upload count kept");
    assert_eq!(sha(&downloads.join("Seeding").join("b.bin")), seeded, "a seeding torrent's file is never rewritten");
    // It really has the file, checked: a peer gets all of it from VoltGet.
    let port = core.torrent_listen_port().await.expect("listening");
    let leecher = voltget_torrent::engine::TorrentEngine::start(voltget_torrent::engine::TorrentEngineConfig {
        state_dir: dir.0.join("leecher-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        fast_resume: false,
        local_test_swarm: true,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        ..Default::default()
    })
    .await
    .unwrap();
    let lid = leecher
        .add(voltget_torrent::engine::AddSpec {
            torrent_bytes: made_b.bytes.clone(),
            output_dir: dir.0.join("leeched"),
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
    let deadline = Instant::now() + Duration::from_secs(60);
    while leecher.snapshot(lid).map(|s| s.phase) != Some(voltget_torrent::engine::TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the peer never got the file from the migrated seeder: {:?}", leecher.snapshot(lid));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(std::fs::read(dir.0.join("leeched").join("b.bin")).unwrap() == b);
    leecher.shutdown().await;

    // MG-09: resumed, it fetches only what is missing (plus protocol), exact.
    core.start_download(id_a).await.unwrap();
    until(&core, id_a, "complete", |s| s.state == DownloadState::Completed).await;
    assert!(std::fs::read(downloads.join("Paused").join("a.bin")).unwrap() == a);
    let fetched: u64 = relay.connections().iter().map(|c| c.bytes_back).sum();
    let missing = a.len() as u64 - had_a;
    assert!(fetched >= missing && fetched <= missing + missing / 20 + 64 * 1024, "fetched {fetched} for {missing} missing");

    // MG-04: it keeps writing into its "(1)" folder; the other is the user's.
    let seeder_c = seed_with(made_c.bytes.clone(), &made_c.data_dir, SeedOptions::default()).await.unwrap();
    core.shutdown().await.unwrap();
    let core = start(&dir.0, seeder_c.addr).await;
    core.start_download(id_c).await.unwrap();
    until(&core, id_c, "complete", |s| s.state == DownloadState::Completed).await;
    assert!(std::fs::read(downloads.join("Season 1 (1)").join("e01.bin")).unwrap() == c);
    assert_eq!(sha(&downloads.join("Season 1").join("e01.bin")), theirs, "the other folder is untouched");
    assert!(had_c > 0);

    // MG-15: its drive is gone: it fails, and nothing is created anywhere.
    core.start_download(id_d).await.unwrap();
    let s = until(&core, id_d, "failed", |s| s.state == DownloadState::Failed || s.error.is_some()).await;
    assert!(s.error.is_some(), "it says why");
    assert!(!gone_root.exists(), "nothing made where the drive was");
    let mut expected = downloads_before.clone();
    expected.retain(|p| !p.starts_with("Season 1 (1)") && !p.starts_with("Paused"));
    let mut now = tree(&downloads);
    now.retain(|p| !p.starts_with("Season 1 (1)") && !p.starts_with("Paused"));
    assert_eq!(now, expected, "nothing new in the downloads folder");

    // librqbit's folder is exactly as it was.
    assert_eq!(std::fs::read(legacy.join("session.json")).unwrap(), br#"{"torrents":{"0":{"info_hash":"x","only_files":null}}}"#);
    core.shutdown().await.unwrap();
    drop(seeder_a);
}

/// Every file under `root` with its SHA-256, relative paths with `/`.
fn hashed_tree(root: &Path) -> std::collections::BTreeMap<String, String> {
    tree(root).into_iter().map(|p| (p.replace('\\', "/"), sha(&root.join(&p)))).collect()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if src.is_dir() {
            copy_dir(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

/// The chosen files' bytes that lie in pieces whose bytes on disk are the
/// torrent's own: the truth the old engine left, whatever it claimed.
fn valid_on_disk(out: &Path, info: &TorrentInfo, truth: &[Vec<u8>], chosen: &[usize]) -> u64 {
    let (mut disk, mut real, mut spans) = (Vec::new(), Vec::new(), Vec::new());
    for (i, f) in info.files.iter().enumerate() {
        let start = disk.len();
        let mut bytes = if f.pad { Vec::new() } else { std::fs::read(f.path.iter().fold(out.to_path_buf(), |p, c| p.join(c))).unwrap_or_default() };
        bytes.resize(f.length as usize, 0);
        disk.extend_from_slice(&bytes);
        if f.pad {
            real.resize(disk.len(), 0);
        } else {
            real.extend_from_slice(&truth[i]);
        }
        spans.push((start, disk.len(), !f.pad && chosen.contains(&i)));
    }
    let plen = info.piece_length as usize;
    let mut valid = 0u64;
    for (k, (d, r)) in disk.chunks(plen).zip(real.chunks(plen)).enumerate() {
        if d == r {
            let (a, b) = (k * plen, k * plen + d.len());
            valid += spans.iter().filter(|s| s.2).map(|&(s0, s1, _)| (b.min(s1)).saturating_sub(a.max(s0)) as u64).sum::<u64>();
        }
    }
    valid
}

/// MG-02, 03, 04, 06, 07, 09 on what VoltGet 0.x itself left: its store, its
/// metadata files, librqbit's state and the files librqbit wrote, made by the
/// 0.x build (revision 5d0f554) and restored to the same place, untouched.
/// The fixture is made outside this repository (Torrent program S9 evidence:
/// `s9/core-0x/`); `VOLTGET_0X_FIXTURE` names its folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a fixture made by VoltGet 0.x (VOLTGET_0X_FIXTURE)"]
async fn a_store_written_by_voltget_0x_carries_on() {
    let root = PathBuf::from(std::env::var("VOLTGET_0X_FIXTURE").expect("VOLTGET_0X_FIXTURE"));
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("fixture.json")).unwrap()).unwrap();
    let home = PathBuf::from(manifest["home"].as_str().unwrap());
    // Restored where 0.x wrote it: the store's paths are absolute.
    let _ = std::fs::remove_dir_all(&home);
    copy_dir(&root.join("pristine"), &home);
    let downloads = home.join("downloads");
    let store: serde_json::Value = serde_json::from_slice(&std::fs::read(store_path(&home)).unwrap()).unwrap();
    let job = |key: &str| -> (DownloadId, serde_json::Value, serde_json::Value) {
        let m = manifest["jobs"].as_array().unwrap().iter().find(|j| j["key"] == key).unwrap().clone();
        let id = m["id"].as_u64().unwrap();
        let rec = store["jobs"].as_array().unwrap().iter().find(|j| j["id"].as_u64() == Some(id)).unwrap().clone();
        (DownloadId(id), m, rec)
    };
    let (id_a, m_a, rec_a) = job("paused");
    let (id_b, m_b, rec_b) = job("seeding");
    let (id_c, m_c, rec_c) = job("season");
    let (id_e, m_e, rec_e) = job("pack");
    let (id_f, m_f, rec_f) = job("finished");
    // The metadata is the copy 0.x kept. The seeder serves the fixture's data,
    // from the torrent's own folder (this build's seeder adds no folder of its own).
    let torrent_of = |m: &serde_json::Value| -> MadeTorrent {
        let hash = store["jobs"].as_array().unwrap().iter().find(|j| j["id"] == m["id"]).unwrap()["torrent"]["info_hash"].as_str().unwrap().to_owned();
        let bytes = std::fs::read(home.join("state").join("torrents").join(format!("{hash}.torrent"))).unwrap();
        let info = TorrentInfo::from_bytes(&bytes).unwrap();
        assert!(!info.single_file);
        MadeTorrent { bytes: bytes.into(), data_dir: root.join(m["seed"].as_str().unwrap()).join(&info.name) }
    };
    let truth_single = |m: &serde_json::Value| vec![body(m["body"][0].as_u64().unwrap() as u8, m["body"][1].as_u64().unwrap() as usize)];
    let pack_truth: Vec<Vec<u8>> = {
        let info = TorrentInfo::from_bytes(&torrent_of(&m_e).bytes).unwrap();
        let given: Vec<(String, usize)> = m_e["files"].as_array().unwrap().iter().map(|f| (f[0].as_str().unwrap().to_owned(), f[1].as_u64().unwrap() as usize)).collect();
        let seeds = [11u8, 12, 13, 14, 15];
        info.files
            .iter()
            .map(|f| match given.iter().position(|(n, _)| *n == f.display_path()) {
                Some(k) => body(seeds[k], given[k].1),
                None => vec![0; f.length as usize],
            })
            .collect()
    };
    let chosen_e: Vec<usize> = m_e["chosen"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as usize).collect();
    let dest = |rec: &serde_json::Value| PathBuf::from(rec["destination"].as_str().unwrap());

    // What 0.x left, before this build touches it.
    let legacy_before: std::collections::BTreeMap<_, _> = hashed_tree(&home.join("state").join("torrent"));
    assert!(legacy_before.keys().any(|k| k.starts_with("session/")), "librqbit's session folder is part of the fixture: {legacy_before:?}");
    assert!(!home.join("state").join("torrent").join("lt").exists(), "no libtorrent state yet");
    let downloads_before = hashed_tree(&downloads);
    let (made_a, made_b, made_c, made_e, made_f) = (torrent_of(&m_a), torrent_of(&m_b), torrent_of(&m_c), torrent_of(&m_e), torrent_of(&m_f));
    let (info_a, info_c, info_e) = (TorrentInfo::from_bytes(&made_a.bytes).unwrap(), TorrentInfo::from_bytes(&made_c.bytes).unwrap(), TorrentInfo::from_bytes(&made_e.bytes).unwrap());
    let (truth_a, truth_c, truth_b, truth_f) = (truth_single(&m_a), truth_single(&m_c), truth_single(&m_b), truth_single(&m_f));
    let wanted_e: u64 = chosen_e.iter().map(|&i| info_e.files[i].length).sum();
    // The seeders hold the whole of each torrent, or nothing here means anything.
    for (made, truth) in [(&made_a, &truth_a), (&made_b, &truth_b), (&made_c, &truth_c), (&made_e, &pack_truth), (&made_f, &truth_f)] {
        let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
        for (i, f) in info.files.iter().enumerate().filter(|(_, f)| !f.pad) {
            let p = f.path.iter().fold(made.data_dir.clone(), |p, c| p.join(c));
            assert!(std::fs::read(&p).unwrap_or_default() == truth[i], "the fixture's seeder data {} is not the torrent's", p.display());
        }
    }
    let valid_a = valid_on_disk(&dest(&rec_a), &info_a, &truth_a, &[0]);
    let valid_c = valid_on_disk(&dest(&rec_c), &info_c, &truth_c, &[0]);
    let valid_e = valid_on_disk(&dest(&rec_e), &info_e, &pack_truth, &chosen_e);
    eprintln!("0X: valid on disk: paused {valid_a} of {}, season {valid_c} of {}, pack {valid_e} of {wanted_e}", truth_a[0].len(), truth_c[0].len());
    assert!(valid_a > 0 && valid_c > 0 && valid_e > 0, "0.x stopped them part-way with data on disk");
    assert!(dest(&rec_c).ends_with("Season 1 (1)"), "0.x put it beside the user's own folder");
    let theirs = sha(&downloads.join("Season 1").join("e01.bin"));
    let unchosen_before: Vec<(usize, Vec<u8>)> = (0..info_e.files.len())
        .filter(|i| !chosen_e.contains(i) && !info_e.files[*i].pad)
        .map(|i| (i, std::fs::read(info_e.files[i].path.iter().fold(dest(&rec_e), |p, c| p.join(c))).unwrap_or_default()))
        .collect();

    // ---- This build, on it. Every seeder behind its own counting relay. ----
    let mut seeders = Vec::new();
    let mut relays = Vec::new();
    for m in [&made_a, &made_c, &made_e, &made_f] {
        let s = seed_with(m.bytes.clone(), &m.data_dir, SeedOptions::default()).await.unwrap();
        relays.push(TcpRelay::start(s.addr).await.unwrap());
        seeders.push(s);
    }
    let fetched = |k: usize| relays[k].connections().iter().map(|c| c.bytes_back).sum::<u64>();
    let mut cfg = CoreConfig::new(home.join("state"), home.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = relays.iter().map(|r| r.addr).collect();
    let core = VoltGetCore::start(cfg.clone()).await.unwrap();

    // The records read as 0.x wrote them.
    for (id, rec) in [(id_a, &rec_a), (id_b, &rec_b), (id_c, &rec_c), (id_e, &rec_e), (id_f, &rec_f)] {
        let d = core.get_download(id).await.unwrap();
        assert_eq!(d.summary.destination, rec["destination"].as_str().unwrap(), "{id:?}: same destination");
        let t = d.torrent.expect("a torrent");
        assert_eq!(t.info_hash, rec["torrent"]["info_hash"].as_str().unwrap(), "{id:?}: same torrent");
        let want_selected: Vec<usize> = if id == id_e { chosen_e.clone() } else { (0..t.files.len()).collect() };
        assert_eq!(t.files.iter().filter(|f| f.selected).map(|f| f.index).collect::<Vec<_>>(), want_selected, "{id:?}: same files chosen");
    }
    // Nothing the user had stopped runs, and nothing is fetched for it.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for id in [id_a, id_c, id_e] {
        assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Paused, "{id:?} stays paused");
    }
    let f_now = core.get_download(id_f).await.unwrap().summary;
    assert_eq!((f_now.state, f_now.torrent.as_ref().map(|t| t.phase)), (DownloadState::Completed, Some(TorrentPhase::Complete)), "a finished torrent stays finished, not seeding");
    for k in 0..relays.len() {
        assert_eq!(fetched(k), 0, "relay {k}: nothing fetched before the user starts anything");
    }

    // MG-07: the seeding torrent seeds again, upload count kept, file never rewritten; a peer gets all of it.
    let old_up = rec_b["torrent"]["uploaded_bytes"].as_u64().unwrap();
    assert!(old_up >= truth_b[0].len() as u64, "0.x had seeded it to a peer: {old_up}");
    let s = until(&core, id_b, "seeding again", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    assert_eq!(s.state, DownloadState::Completed);
    assert!(s.torrent.as_ref().unwrap().uploaded_bytes >= old_up, "upload count kept: {} < {old_up}", s.torrent.as_ref().unwrap().uploaded_bytes);
    let b_path = dest(&rec_b).join("b.bin");
    let port = core.torrent_listen_port().await.expect("listening");
    let leecher = voltget_torrent::engine::TorrentEngine::start(voltget_torrent::engine::TorrentEngineConfig {
        state_dir: root.join("leecher-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        fast_resume: false,
        local_test_swarm: true,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        ..Default::default()
    })
    .await
    .unwrap();
    let _ = std::fs::remove_dir_all(root.join("leeched"));
    let lid = leecher
        .add(voltget_torrent::engine::AddSpec {
            torrent_bytes: made_b.bytes.clone(),
            output_dir: root.join("leeched"),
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
    let deadline = Instant::now() + Duration::from_secs(60);
    while leecher.snapshot(lid).map(|s| s.phase) != Some(voltget_torrent::engine::TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the peer never got the file from the migrated seeder: {:?}", leecher.snapshot(lid));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(std::fs::read(root.join("leeched").join("b.bin")).unwrap() == truth_b[0]);
    // What it gave now counts on from what 0.x had counted, not beside it.
    until(&core, id_b, "counting on from 0.x's upload count", |s| s.torrent.as_ref().is_some_and(|t| t.uploaded_bytes >= old_up + truth_b[0].len() as u64)).await;
    leecher.shutdown().await;
    let _ = std::fs::remove_dir_all(root.join("leeched"));
    let _ = std::fs::remove_dir_all(root.join("leecher-state"));
    assert_eq!(sha(&b_path), downloads_before[&b_path.strip_prefix(&downloads).unwrap().to_string_lossy().replace('\\', "/")], "a seeding torrent's file is never rewritten");

    // MG-09, MG-04, MG-02/03: resumed, each fetches only what is missing, exact, where 0.x put it.
    for id in [id_a, id_c, id_e] {
        core.start_download(id).await.unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(90);
    for id in [id_a, id_c, id_e] {
        loop {
            let d = core.get_download(id).await.unwrap();
            if d.summary.state == DownloadState::Completed {
                break;
            }
            if Instant::now() > deadline {
                let files: Vec<_> = d.torrent.as_ref().map(|t| t.files.iter().map(|f| (f.index, f.selected, f.downloaded_bytes, f.length)).collect()).unwrap_or_default();
                let relay_bytes: Vec<u64> = (0..relays.len()).map(fetched).collect();
                eprintln!("0X DIAG peers of {id:?}: {:?}", core.torrent_peers(id).await);
                eprintln!("0X DIAG relays: {:?}", relays.iter().map(|r| r.addr).collect::<Vec<_>>());
                for c in relays.iter().flat_map(|r| r.connections()) {
                    eprintln!("0X DIAG conn {c:?}");
                }
                panic!("{id:?} never completed: {:?} {:?} {} of {:?}, files {files:?}, relays {relay_bytes:?}, error {:?}", d.summary.state, d.summary.torrent.as_ref().map(|t| t.phase), d.summary.downloaded_bytes, d.summary.total_bytes, d.summary.error);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    assert!(std::fs::read(dest(&rec_a).join("a.bin")).unwrap() == truth_a[0]);
    assert!(std::fs::read(dest(&rec_c).join("e01.bin")).unwrap() == truth_c[0]);
    assert_eq!(sha(&downloads.join("Season 1").join("e01.bin")), theirs, "the user's own folder of that name is untouched");
    for &i in &chosen_e {
        let p = info_e.files[i].path.iter().fold(dest(&rec_e), |p, c| p.join(c));
        assert!(std::fs::read(&p).unwrap() == pack_truth[i], "{} is the torrent's", info_e.files[i].display_path());
    }
    let plen = info_e.piece_length as usize;
    for (i, was) in &unchosen_before {
        let now = std::fs::read(info_e.files[*i].path.iter().fold(dest(&rec_e), |p, c| p.join(c))).unwrap_or_default();
        let real = &pack_truth[*i];
        let name = info_e.files[*i].display_path();
        assert!(now.len() >= was.len() && now[..was.len()] == was[..], "{name}, not chosen, lost bytes it had");
        for (k, b) in now.iter().enumerate() {
            if *b != 0 && (k >= was.len() || was[k] != *b) {
                assert_eq!(*b, real[k], "{name}, not chosen, holds a byte that is not its own at {k}");
                assert!(k < plen || k + plen >= real.len(), "{name}, not chosen, was given data away from its edges at {k}");
            }
        }
    }
    let protocol = |missing: u64| 4096 + missing / 1000;
    for (k, what, wanted, valid, boundary) in [
        (0usize, "paused", truth_a[0].len() as u64, valid_a, 0u64),
        (1, "season", truth_c[0].len() as u64, valid_c, 0),
        (2, "pack", wanted_e, valid_e, 4 * info_e.piece_length),
    ] {
        let missing = wanted - valid;
        let sent = fetched(k);
        eprintln!("0X: {what}: fetched {sent} for {missing} missing");
        assert!(sent >= missing && sent <= missing + protocol(missing) + boundary, "{what}: fetched {sent} for {missing} missing: verified data fetched again");
    }
    // Nothing removed, nothing renamed, nothing new but libtorrent's part file.
    let now = hashed_tree(&downloads);
    for p in downloads_before.keys() {
        assert!(now.contains_key(p), "{p}, which 0.x left, is gone");
    }
    let added: Vec<_> = now.keys().filter(|p| !downloads_before.contains_key(*p) && !p.ends_with(".parts")).collect();
    assert!(added.is_empty(), "this build created {added:?} where 0.x had nothing");

    // MG-06: the finished torrent, checked again, is whole without fetching.
    core.recheck_torrent(id_f).await.unwrap();
    let s = until(&core, id_f, "checked", |s| s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Complete) && s.downloaded_bytes == truth_f[0].len() as u64).await;
    assert!(s.error.is_none());
    assert!(fetched(3) <= 4096, "a finished torrent's check fetched {} bytes", fetched(3));
    assert!(std::fs::read(dest(&rec_f).join("f.bin")).unwrap() == truth_f[0]);

    // A later start finds it all as it was left.
    core.shutdown().await.unwrap();
    let core = VoltGetCore::start(cfg).await.unwrap();
    for id in [id_a, id_c, id_e, id_f] {
        assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Completed, "{id:?} after a restart");
    }
    until(&core, id_b, "seeding after a restart", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    core.shutdown().await.unwrap();

    // librqbit's state is exactly as 0.x left it (this build's own lives in lt/).
    let legacy_after: std::collections::BTreeMap<_, _> = hashed_tree(&home.join("state").join("torrent")).into_iter().filter(|(k, _)| !k.starts_with("lt/")).collect();
    assert_eq!(legacy_after, legacy_before, "librqbit's state is left exactly as it was");
    drop(seeders);
}
