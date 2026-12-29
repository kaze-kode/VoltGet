// SPDX-License-Identifier: AGPL-3.0-only
//! Tracker passkeys, signed web seeds and logins in torrent addresses are
//! never written in plain text by VoltGet (owner decision 2026-10-08): they
//! are on disk only sealed with DPAPI, they come back after a restart through
//! DPAPI, and when they cannot be opened the job stops and asks for its link
//! or `.torrent` again rather than running without them.
//!
//! Sentinel secrets go in through every way a torrent's addresses reach
//! VoltGet — a `.torrent` file, a magnet link resolved from a peer, the
//! user's own tracker list, the Torrent Creator — and every file VoltGet
//! writes (job store, kept metadata, resume data, exported and created
//! `.torrent` files, anything else under its folders) is swept for them.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, CreateTorrentRequest, CreationState, DownloadId, DownloadState, ErrorCode, InterfaceSource, TorrentRequest, VoltGetCore,
};
use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::TorrentInfo;

/// The sentinels: each a secret in a different place of an address.
const PASSKEY: &str = "PK7f3a9c1e5b2d8046aa";
const SIGNATURE: &str = "SIG4c0ffee9zq";
const LOGIN: &str = "LGNpw55secret";
const USER_KEY: &str = "UTK9b8a7c6d5e4f3021";
const SENTINELS: [&str; 4] = [PASSKEY, SIGNATURE, LOGIN, USER_KEY];

// Every address is on this computer, where nothing answers (port 9): with
// trackers on, libtorrent holds them (and would write them into its resume
// data), and nothing leaves the machine.
fn passkey_tracker() -> String {
    format!("http://127.0.0.1:9/{PASSKEY}/announce")
}
fn signed_seed() -> String {
    format!("http://127.0.0.1:9/pub/?Signature={SIGNATURE}&Expires=1")
}
fn login_seed() -> String {
    format!("http://seeduser:{LOGIN}@127.0.0.1:9/pub/")
}
fn user_tracker() -> String {
    format!("http://127.0.0.1:9/{USER_KEY}/announce")
}
const PUBLIC: &str = "udp://127.0.0.1:9/announce";

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tsecrets-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(71).wrapping_add(seed)).collect()
}

fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// Every file under `roots`, and which sentinel (if any) it holds — in plain
/// text, or percent-encoded.
fn sweep(roots: &[&Path]) -> (usize, Vec<String>) {
    let mut files = 0;
    let mut found = Vec::new();
    for root in roots {
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                files += 1;
                let bytes = std::fs::read(&p).unwrap_or_default();
                for s in SENTINELS {
                    let enc: String = url::form_urlencoded::byte_serialize(s.as_bytes()).collect();
                    let hit = |n: &str| bytes.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n.as_bytes()));
                    if hit(s) || hit(&enc) {
                        // The finding names the file and which sentinel, never its value.
                        found.push(format!("{} holds sentinel #{}", p.display(), SENTINELS.iter().position(|x| *x == s).unwrap()));
                    }
                }
            }
        }
    }
    (files, found)
}

fn config(dir: &Path, peers: Vec<SocketAddr>) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    // Trackers on: the addresses with secrets must reach libtorrent, which
    // would otherwise write them into its resume data.
    cfg.torrent.disable_trackers = false;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = peers;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    cfg
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?}", s.state, s.error.as_ref().map(|e| e.code));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn seeder(dir: &Path, bytes: &bytes::Bytes, src: &Path) -> (TorrentEngine, SocketAddr) {
    let e = TorrentEngine::start(TorrentEngineConfig { state_dir: dir.to_path_buf(), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, ..Default::default() }).await.unwrap();
    let id = e
        .add(AddSpec { torrent_bytes: bytes.clone(), output_dir: src.to_path_buf(), only_files: None, paused: false, download_limit_bps: None, upload_limit_bps: None, trackers: vec![], multi_wan: None, uploaded_before: 0, replace_trackers: false, options: Default::default(), renamed: Vec::new(), writes: Default::default() })
        .await
        .unwrap();
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], e.listen_addr().unwrap().port()));
    (e, addr)
}

/// A `.torrent` with addresses carrying secrets, written the way another
/// program would: its info dictionary from VoltGet's creator, its address
/// lists added at the top level.
fn torrent_with_secret_addresses(clean: &[u8]) -> Vec<u8> {
    use voltget_torrent::bencode::{decode, write};
    let with_seeds = voltget_torrent::share::with_web_seeds(clean, &[signed_seed(), login_seed()]).unwrap();
    let top = decode(&with_seeds, Default::default()).unwrap();
    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = top.dict().unwrap().iter().map(|(k, v)| (k.to_vec(), with_seeds[v.span.clone()].to_vec())).collect();
    let mut announce = Vec::new();
    write::bytes(&mut announce, PUBLIC.as_bytes());
    let mut list = b"l".to_vec();
    list.push(b'l');
    write::bytes(&mut list, PUBLIC.as_bytes());
    write::bytes(&mut list, passkey_tracker().as_bytes());
    list.extend_from_slice(b"ee");
    entries.push((b"announce".to_vec(), announce));
    entries.push((b"announce-list".to_vec(), list));
    entries.sort();
    let mut out = vec![b'd'];
    for (k, v) in entries {
        write::bytes(&mut out, &k);
        out.extend_from_slice(&v);
    }
    out.push(b'e');
    out
}

/// Options › Export (the download list) and the summary every window is sent
/// carry a torrent's magnet link without a passkey tracker or a signed web
/// seed (O-LEAK-D1, O-TOR-D8): the job keeps them for the engine, in memory
/// and DPAPI-sealed on disk, and nothing else gets them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_download_list_export_and_the_window_hold_no_torrent_secret() {
    let dir = scratch("export-list");
    let core = VoltGetCore::start(config(&dir.0, Vec::new())).await.unwrap();
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let link = format!("magnet:?xt=urn:btih:{hash}&dn=list&tr={}&tr={}&ws={}", enc(PUBLIC), enc(&passkey_tracker()), enc(&signed_seed()));
    let mut req = CreateDownloadRequest::new(link, "");
    req.torrent = Some(TorrentRequest { torrent_file: None, files: None });
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();
    let doc = serde_json::to_string(&core.export().await).unwrap();
    assert!(SENTINELS.iter().all(|s| !doc.contains(s)), "a secret in the export: {doc}");
    assert!(doc.contains(hash), "the export still names the torrent: {doc}");
    let shown = core.get_download(id).await.unwrap().summary.url;
    assert!(SENTINELS.iter().all(|s| !shown.contains(s)), "a secret sent to the window: {shown}");
    assert!(shown.starts_with("magnet:") && shown.contains(hash), "{shown}");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_secret_in_a_torrent_address_is_ever_written_in_plain_text() {
    let dir = scratch("sweep");
    let user = dir.0.join("user");
    let out = dir.0.join("out");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::create_dir_all(&out).unwrap();

    // 1. A .torrent from elsewhere, with a passkey tracker, a signed and a
    //    login web seed. The user's file is never touched.
    let src_a = dir.0.join("seedA").join("Release");
    std::fs::create_dir_all(&src_a).unwrap();
    std::fs::write(src_a.join("a.bin"), body(1, 300_001)).unwrap();
    let made_a = create_torrent(CreateOptions { source: src_a.clone(), format: TorrentFormat::V1, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default())).await.unwrap();
    let user_file = user.join("release.torrent");
    std::fs::write(&user_file, torrent_with_secret_addresses(&made_a.bytes)).unwrap();
    let user_file_before = sha(&std::fs::read(&user_file).unwrap());
    let info_a = TorrentInfo::from_bytes(&std::fs::read(&user_file).unwrap()).unwrap();
    assert!(info_a.trackers.contains(&passkey_tracker()) && info_a.web_seeds.contains(&signed_seed()));

    // 2. A magnet with a passkey tracker and a signed web seed, resolved from a peer.
    let src_b = dir.0.join("seedB").join("Album");
    std::fs::create_dir_all(&src_b).unwrap();
    std::fs::write(src_b.join("b.bin"), body(2, 200_003)).unwrap();
    let made_b = create_torrent(CreateOptions { source: src_b.clone(), format: TorrentFormat::Hybrid, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default())).await.unwrap();
    let (seed, addr) = seeder(&dir.0.join("seeder"), &made_b.bytes, &src_b).await;

    let core = VoltGetCore::start(config(&dir.0, vec![addr])).await.unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info_a.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(std::fs::read(&user_file).unwrap()), files: None });
    req.start_immediately = false;
    let id_a = core.create_download(req).await.unwrap();
    core.set_torrent_trackers(id_a, Some(vec![PUBLIC.to_string(), user_tracker()])).await.unwrap();

    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let link_b = format!("magnet:?xt=urn:btih:{}&tr={}&tr={}&ws={}", made_b.info.info_hash, enc(PUBLIC), enc(&passkey_tracker()), enc(&signed_seed()));
    let mut req = CreateDownloadRequest::new(link_b, "");
    req.torrent = Some(TorrentRequest { torrent_file: None, files: None });
    let id_b = core.create_download(req).await.unwrap();
    until(&core, id_b, "complete", |s| s.state == DownloadState::Completed).await;

    // 3. What leaves: the copied link and the export carry none of them.
    let copied = core.torrent_link(id_a, false).await.unwrap();
    assert!(SENTINELS.iter().all(|s| !copied.link.contains(s)), "a secret in the copied link");
    core.export_torrent(id_a, out.join("a.torrent").to_string_lossy().into_owned()).await.unwrap();
    core.export_torrent(id_b, out.join("b.torrent").to_string_lossy().into_owned()).await.unwrap();

    // 4. The Torrent Creator: a secret address is refused; a clean one is made and shared.
    let src_c = dir.0.join("downloads").join("Mine");
    std::fs::create_dir_all(&src_c).unwrap();
    std::fs::write(src_c.join("c.bin"), body(3, 100_007)).unwrap();
    let bad = CreateTorrentRequest {
        source: src_c.to_string_lossy().into_owned(),
        output: out.join("c-bad.torrent").to_string_lossy().into_owned(),
        trackers: vec![passkey_tracker()],
        private: true,
        ..Default::default()
    };
    let e = core.create_torrent(bad).await.expect_err("a secret address written into a torrent");
    assert!(SENTINELS.iter().all(|s| !e.to_string().contains(s)), "a secret in an error");
    let good = CreateTorrentRequest {
        source: src_c.to_string_lossy().into_owned(),
        output: out.join("c.torrent").to_string_lossy().into_owned(),
        trackers: vec![PUBLIC.to_string()],
        start_seeding: true,
        ..Default::default()
    };
    let cid = core.create_torrent(good).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while core.torrent_creation(cid).await.unwrap().state == CreationState::Hashing {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(core.torrent_creation(cid).await.unwrap().state, CreationState::Done);
    core.shutdown().await.unwrap();

    // 5. Swept: every file VoltGet wrote.
    let (files, found) = sweep(&[&dir.0.join("state"), &dir.0.join("downloads"), &out]);
    assert!(files > 5, "the sweep saw {files} files");
    // The sweep finds a sentinel where there is one: the user's own file has them.
    assert!(sweep(&[&user]).1.len() >= 3, "the sweep cannot see what it looks for");
    assert!(found.is_empty(), "plain-text secrets on disk: {found:?}");
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(store.contains("\"sealed_torrent\""), "kept, sealed");
    assert_eq!(sha(&std::fs::read(&user_file).unwrap()), user_file_before, "the user's own file is untouched");

    // 6. After a restart, through DPAPI, everything is back.
    let core = VoltGetCore::start(config(&dir.0, vec![addr])).await.unwrap();
    let all = core.torrent_link(id_a, true).await.unwrap();
    assert!(all.link.contains(USER_KEY), "the user's own tracker list came back");
    let a = core.get_download(id_a).await.unwrap().torrent.unwrap();
    // The details carry it masked (S12: no tracker address leaves the Core
    // with its secret); the link above proves the address itself came back.
    assert!(a.trackers.iter().all(|t| !t.contains(USER_KEY)), "a secret in the details: {:?}", a.trackers);
    assert!(a.trackers.contains(&voltget_torrent::share::masked(&user_tracker())), "the user's list, masked: {:?}", a.trackers);
    let all_b = core.torrent_link(id_b, true).await.unwrap();
    assert!(all_b.link.contains(PASSKEY) && all_b.link.contains(SIGNATURE), "the link's addresses came back");
    assert!(core.get_download(id_a).await.unwrap().summary.error.is_none());
    // Back to the torrent's own trackers (the user's list, typed by hand, is
    // not in the .torrent given again below).
    core.set_torrent_trackers(id_a, None).await.unwrap();
    core.shutdown().await.unwrap();
    let (_, found) = sweep(&[&dir.0.join("state"), &dir.0.join("downloads"), &out]);
    assert!(found.is_empty(), "plain-text secrets on disk after a restart: {found:?}");

    // 7. Fail closed: a sealed blob that does not open, and a job whose
    //    secrets were never kept, stop and ask for their link again.
    let path = dir.0.join("state").join("voltget-jobs.json");
    let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for job in doc["jobs"].as_array_mut().unwrap() {
        let id = job["id"].as_u64().unwrap();
        if id == id_a.0 {
            let s = job["sealed_torrent"].as_str().unwrap().to_string();
            let mut b = s.into_bytes();
            let mid = b.len() / 2;
            b[mid] = if b[mid] == b'0' { b'1' } else { b'0' };
            job["sealed_torrent"] = String::from_utf8(b).unwrap().into();
        }
        if id == id_b.0 {
            job.as_object_mut().unwrap().remove("sealed_torrent");
            job["torrent_secrets_not_kept"] = true.into();
        }
    }
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let core = VoltGetCore::start(config(&dir.0, vec![addr])).await.unwrap();
    let a = core.get_download(id_a).await.unwrap().summary;
    assert_eq!((a.state, a.error.as_ref().map(|e| e.code)), (DownloadState::Failed, Some(ErrorCode::TorrentSecretUnavailable)));
    assert!(core.start_download(id_a).await.is_err(), "never run without it");
    assert!(core.resume(id_a).await.is_err());
    let b = core.get_download(id_b).await.unwrap().summary;
    assert_eq!((b.state, b.error.as_ref().map(|e| e.code)), (DownloadState::Completed, Some(ErrorCode::TorrentSecretUnavailable)), "finished: keeps its files");
    assert!(core.seed_torrent(id_b).await.is_err(), "never seeding without it");
    assert!(!core.torrent_link(id_a, true).await.unwrap().link.contains(PASSKEY), "nothing came back from plain text");
    // An agent giving a link for it changes nothing about the user's torrent.
    let mut theirs = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}&tr=udp%3A%2F%2Fother.example%3A80", info_a.info_hash), "");
    theirs.torrent = Some(TorrentRequest { torrent_file: None, files: None });
    theirs.agent = true;
    assert_eq!(core.create_download(theirs).await.unwrap(), id_a);
    let a = core.get_download(id_a).await.unwrap().summary;
    assert_eq!((a.state, a.error.as_ref().map(|e| e.code)), (DownloadState::Failed, Some(ErrorCode::TorrentSecretUnavailable)));
    assert!(!core.torrent_link(id_a, true).await.unwrap().link.contains("other.example"));
    // Its .torrent given again: what it lost is back, and it carries on.
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info_a.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(std::fs::read(&user_file).unwrap()), files: None });
    req.start_immediately = false;
    assert_eq!(core.create_download(req).await.unwrap(), id_a, "the same job");
    let a = core.get_download(id_a).await.unwrap().summary;
    assert!(a.error.is_none() && a.state == DownloadState::Paused, "{:?} {:?}", a.state, a.error.as_ref().map(|e| e.code));
    assert!(core.torrent_link(id_a, true).await.unwrap().link.contains(PASSKEY));
    core.shutdown().await.unwrap();
    let (_, found) = sweep(&[&dir.0.join("state"), &dir.0.join("downloads"), &out]);
    assert!(found.is_empty(), "plain-text secrets on disk after the link was given again: {found:?}");
    assert_eq!(sha(&std::fs::read(&user_file).unwrap()), user_file_before);
    seed.shutdown().await;
}

/// S11 row 4: a web seed whose address carries a login (the shape of a signed
/// mirror link) serves a torrent that is stopped part-way by a restart. After
/// the restart the address comes back through DPAPI only and the web seed
/// carries on from what was verified; the bytes are counted once. When the
/// sealed copy cannot be opened, nothing at all is asked of the web seed —
/// not with the secret, not without it — until the link is given again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sealed_web_seed_comes_back_after_a_restart_and_fails_closed_when_it_cannot() {
    use std::sync::atomic::Ordering::Relaxed;
    use voltget_testserver::{Behaviour, LoginScheme, TestLogin, TestOrigin};
    let dir = scratch("wsrestart");
    let content = body(4, 5 * 1024 * 1024 + 13);
    let len = content.len() as u64;
    let file = dir.0.join("src").join("film.bin");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, &content).unwrap();
    let made = create_torrent(CreateOptions { source: file, format: TorrentFormat::V1, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default()))
        .await
        .unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.require_login = Some(TestLogin::new("seeduser", LOGIN, LoginScheme::Basic));
    b.throttle_bps = Some(1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let seed_url = origin.file_url().replacen("://", &format!("://seeduser:{LOGIN}@"), 1);
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let link = format!("magnet:?xt=urn:btih:{}&ws={}", made.info.info_hash, enc(&seed_url));
    let request = || {
        let mut req = CreateDownloadRequest::new(link.clone(), "");
        req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
        req
    };
    let swept = |when: &str| {
        let (files, found) = sweep(&[&dir.0.join("state"), &dir.0.join("downloads")]);
        assert!(files > 2, "{when}: the sweep saw {files} files");
        assert!(found.is_empty(), "{when}: plain-text secrets on disk: {found:?}");
    };
    async fn running(core: &VoltGetCore, id: DownloadId) {
        let s = core.get_download(id).await.unwrap().summary;
        if !matches!(s.state, DownloadState::Downloading | DownloadState::Queued) {
            core.resume(id).await.unwrap();
        }
    }

    // 1. Part-way from the web seed alone (no peer, no tracker).
    let mut cfg = config(&dir.0, Vec::new());
    cfg.torrent.disable_trackers = true;
    let core = VoltGetCore::start(cfg.clone()).await.unwrap();
    let id = core.create_download(request()).await.unwrap();
    until(&core, id, "part-way", |s| s.downloaded_bytes >= 1024 * 1024).await;
    core.shutdown().await.unwrap();
    swept("after the first run");
    let admitted_1 = origin.stats().login.admitted.load(Relaxed);
    assert!(admitted_1 > 0, "the web seed was used with its login");

    // 2. Restart: the address is back through DPAPI; the web seed carries on.
    let core = VoltGetCore::start(cfg.clone()).await.unwrap();
    running(&core, id).await;
    let before = core.get_download(id).await.unwrap().summary.downloaded_bytes;
    until(&core, id, "further after the restart", |s| s.downloaded_bytes >= before + 1024 * 1024).await;
    assert!(origin.stats().login.admitted.load(Relaxed) > admitted_1, "asked again, with its login, after the restart");
    core.shutdown().await.unwrap();
    swept("after the second run");

    // 3. The sealed copy no longer opens: fail closed. Nothing is asked of the
    //    web seed at all, with or without its login.
    let path = dir.0.join("state").join("voltget-jobs.json");
    let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for job in doc["jobs"].as_array_mut().unwrap() {
        if job["id"].as_u64().unwrap() == id.0 {
            let mut s = job["sealed_torrent"].as_str().expect("kept sealed").as_bytes().to_vec();
            let mid = s.len() / 2;
            s[mid] = if s[mid] == b'0' { b'1' } else { b'0' };
            job["sealed_torrent"] = String::from_utf8(s).unwrap().into();
        }
    }
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let asked = origin.stats().total_requests.load(Relaxed);
    let core = VoltGetCore::start(cfg.clone()).await.unwrap();
    let s = core.get_download(id).await.unwrap().summary;
    assert_eq!((s.state, s.error.as_ref().map(|e| e.code)), (DownloadState::Failed, Some(ErrorCode::TorrentSecretUnavailable)));
    assert!(core.resume(id).await.is_err(), "never run without its secret");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(origin.stats().total_requests.load(Relaxed), asked, "the web seed was asked while its secret was unavailable");

    // 4. The link given again: the same job, and the web seed finishes it.
    origin.set(|b| b.throttle_bps = None);
    let mut req = request();
    req.start_immediately = false;
    assert_eq!(core.create_download(req).await.unwrap(), id, "the same job");
    running(&core, id).await;
    let s = until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    assert!(std::fs::read(&s.destination).unwrap() == content, "exact");
    assert_eq!(s.downloaded_bytes, len);
    core.shutdown().await.unwrap();
    swept("at the end");
}
