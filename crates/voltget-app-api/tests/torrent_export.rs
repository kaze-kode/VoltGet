// SPDX-License-Identifier: AGPL-3.0-only
//! Copy a torrent's link or identity, export its `.torrent` (Torrent program
//! S11, prep/09 "Copy / export"), under the owner's rule of 2026-10-08: no
//! address that may carry a secret (tracker passkey, signed or tokenised web
//! seed, login) leaves by default or is written to disk by an export or by
//! the metadata kept for a magnet; only how many were left out is reported;
//! the info dictionary is kept byte for byte.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_torrent::bencode::{decode, Limits};
use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::{MagnetLink, TorrentInfo};

const PASSKEY: &str = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6";
const SIGNATURE: &str = "SIGsecret9x";
const PUBLIC_TRACKER: &str = "udp://open.example:6969/announce";
const MIRROR: &str = "https://mirror.example/pub/";

fn passkey_tracker() -> String {
    format!("https://private.example/{PASSKEY}/announce")
}

fn signed_seed() -> String {
    format!("https://cdn.example/pub/?Signature={SIGNATURE}&Expires=1")
}

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-texport-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(67).wrapping_add(seed)).collect()
}

async fn made(dir: &Path, format: TorrentFormat, private: bool, trackers: Vec<String>, seeds: Vec<String>) -> (PathBuf, bytes::Bytes, TorrentInfo) {
    let src = dir.join("Share");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.bin"), body(1, 200_001)).unwrap();
    std::fs::write(src.join("sub").join("b.bin"), body(2, 70_003)).unwrap();
    // VoltGet's creator never writes an address with a secret, so the
    // addresses are added the way another program would write them: at the
    // top level, around the creator's info dictionary.
    let m = create_torrent(
        CreateOptions { source: src.clone(), format, private, piece_size: Some(32 * 1024), ..Default::default() },
        Arc::new(CreateProgress::default()),
    )
    .await
    .unwrap();
    let bytes = with_addresses(&m.bytes, &trackers, &seeds);
    let info = TorrentInfo::from_bytes(&bytes).unwrap();
    assert_eq!(info.hashes(), m.info.hashes());
    (src, bytes.into(), info)
}

/// `torrent` with these trackers (one tier) and web seeds at its top level.
fn with_addresses(torrent: &[u8], trackers: &[String], seeds: &[String]) -> Vec<u8> {
    use voltget_torrent::bencode::write;
    let top = decode(torrent, Limits::default()).unwrap();
    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = top
        .dict()
        .unwrap()
        .iter()
        .filter(|(k, _)| !matches!(*k, b"announce" | b"announce-list" | b"url-list"))
        .map(|(k, v)| (k.to_vec(), torrent[v.span.clone()].to_vec()))
        .collect();
    if let Some(first) = trackers.first() {
        let mut a = Vec::new();
        write::bytes(&mut a, first.as_bytes());
        entries.push((b"announce".to_vec(), a));
        let mut l = b"ll".to_vec();
        for t in trackers {
            write::bytes(&mut l, t.as_bytes());
        }
        l.extend_from_slice(b"ee");
        entries.push((b"announce-list".to_vec(), l));
    }
    if !seeds.is_empty() {
        let mut l = b"l".to_vec();
        for w in seeds {
            write::bytes(&mut l, w.as_bytes());
        }
        l.push(b'e');
        entries.push((b"url-list".to_vec(), l));
    }
    entries.sort();
    let mut out = vec![b'd'];
    for (k, v) in entries {
        write::bytes(&mut out, &k);
        out.extend_from_slice(&v);
    }
    out.push(b'e');
    out
}

async fn core(dir: &Path, peers: Vec<SocketAddr>) -> VoltGetCore {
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

fn as_file(bytes: &bytes::Bytes, info: &TorrentInfo, start: bool) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(bytes.to_vec()), files: None });
    req.start_immediately = start;
    req
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// The raw bytes of a top-level key.
fn raw<'a>(torrent: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let top = decode(torrent, Limits::default()).unwrap();
    top.get(key).map(|v| &torrent[v.span.clone()])
}

async fn seeder(dir: &Path, bytes: &bytes::Bytes, src: &Path) -> (TorrentEngine, SocketAddr) {
    let e = TorrentEngine::start(TorrentEngineConfig { state_dir: dir.join("seeder"), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, ..Default::default() }).await.unwrap();
    let id = e
        .add(AddSpec { torrent_bytes: bytes.clone(), output_dir: src.to_path_buf(), only_files: None, paused: false, download_limit_bps: None, upload_limit_bps: None, trackers: vec![], multi_wan: None, uploaded_before: 0, replace_trackers: false, options: Default::default(), renamed: Vec::new(), writes: Default::default() })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], e.listen_addr().unwrap().port()));
    (e, addr)
}

async fn until_complete(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            return s;
        }
        assert!(Instant::now() < deadline, "never complete: {:?} {:?}", s.state, s.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A hybrid with a public tracker, a passkey tracker, a mirror and a signed
/// web seed: the link and the exported file leave out the two that may carry
/// a secret and say only how many; the info dictionary and piece layers are
/// byte for byte the same; the file is never written over; it re-adds as the
/// same torrent and downloads whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_is_copied_and_exported_without_its_secrets() {
    let dir = scratch("public");
    let (src, bytes, info) = made(&dir.0, TorrentFormat::Hybrid, false, vec![PUBLIC_TRACKER.into(), passkey_tracker()], vec![MIRROR.into(), signed_seed()]).await;
    let here = core(&dir.0.join("a"), Vec::new()).await;
    let id = here.create_download(as_file(&bytes, &info, false)).await.unwrap();

    let ids = here.torrent_identities(id).await.unwrap();
    let h = info.hashes();
    assert_eq!((ids.v1, ids.v2), (h.v1.map(hex::encode), h.v2.map(hex::encode)));

    let link = here.torrent_link(id, false).await.unwrap();
    assert_eq!(link.omitted, 2);
    assert!(!link.link.contains(PASSKEY) && !link.link.contains(SIGNATURE), "a secret in the copied link");
    let m = MagnetLink::parse(&link.link).unwrap();
    assert_eq!((m.hashes.v1, m.hashes.v2), (h.v1, h.v2), "both identities");
    assert_eq!(m.trackers, vec![PUBLIC_TRACKER.to_string()]);
    assert_eq!(m.web_seeds, vec![MIRROR.to_string()]);
    let all = here.torrent_link(id, true).await.unwrap();
    assert_eq!(all.omitted, 0);
    assert_eq!(MagnetLink::parse(&all.link).unwrap().trackers.len(), 2, "asked for, every address");

    let out = dir.0.join("Share.torrent");
    let e = here.export_torrent(id, out.to_string_lossy().into_owned()).await.unwrap();
    assert_eq!((e.omitted, e.private), (2, false));
    let file = std::fs::read(&out).unwrap();
    assert!(!holds(&file, PASSKEY) && !holds(&file, SIGNATURE), "a secret written to disk");
    assert!(holds(&file, PUBLIC_TRACKER) && holds(&file, MIRROR));
    assert_eq!(raw(&file, "info"), raw(&bytes, "info"), "the info dictionary, byte for byte");
    assert!(raw(&bytes, "piece layers").is_some());
    assert_eq!(raw(&file, "piece layers"), raw(&bytes, "piece layers"), "and the piece layers");
    assert_eq!(TorrentInfo::from_bytes(&file).unwrap().hashes(), h);
    let again = here.export_torrent(id, out.to_string_lossy().into_owned()).await.expect_err("written over");
    assert!(again.to_string().contains("never replaced") && !again.to_string().contains(PASSKEY), "{again}");
    assert_eq!(std::fs::read(&out).unwrap(), file);
    // The exported file is the same torrent: the same job here; elsewhere,
    // a job that downloads it whole.
    assert_eq!(here.create_download(as_file(&file.clone().into(), &info, false)).await.unwrap(), id);
    here.shutdown().await.unwrap();
    let (seed, addr) = seeder(&dir.0, &bytes, &src).await;
    let other = core(&dir.0.join("b"), vec![addr]).await;
    let id2 = other.create_download(as_file(&file.into(), &info, true)).await.unwrap();
    let s = until_complete(&other, id2).await;
    for rel in ["a.bin", "sub/b.bin"] {
        assert!(std::fs::read(Path::new(&s.destination).join(rel)).unwrap() == std::fs::read(src.join(rel)).unwrap());
    }
    other.shutdown().await.unwrap();
    seed.shutdown().await;
}

/// A private torrent's trackers are its members' own: none leaves, by link
/// or by export; the export is still the private torrent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_torrents_trackers_never_leave() {
    let dir = scratch("private");
    let (_, bytes, info) = made(&dir.0, TorrentFormat::V1, true, vec!["https://members.example/announce".into()], vec![]).await;
    let core = core(&dir.0, Vec::new()).await;
    let id = core.create_download(as_file(&bytes, &info, false)).await.unwrap();
    let link = core.torrent_link(id, false).await.unwrap();
    assert_eq!(link.omitted, 1);
    assert!(MagnetLink::parse(&link.link).unwrap().trackers.is_empty());
    let out = dir.0.join("private.torrent");
    let e = core.export_torrent(id, out.to_string_lossy().into_owned()).await.unwrap();
    assert_eq!((e.omitted, e.private), (1, true));
    let file = std::fs::read(&out).unwrap();
    assert!(raw(&file, "announce").is_none() && raw(&file, "announce-list").is_none() && !holds(&file, "members.example"));
    let back = TorrentInfo::from_bytes(&file).unwrap();
    assert!(back.private);
    assert_eq!(back.hashes(), info.hashes());
    core.shutdown().await.unwrap();
}

/// A magnet link whose trackers and web seeds carry secrets, resolved from a
/// peer: the metadata kept on disk holds none of them; the link the user gave
/// (kept with the job, where announcing needs it) still does; the copied link
/// and the export leave them out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_metadata_kept_for_a_magnet_holds_no_secret() {
    let dir = scratch("magnet");
    let (src, bytes, info) = made(&dir.0, TorrentFormat::V1, false, vec![PUBLIC_TRACKER.into()], vec![]).await;
    let (seed, addr) = seeder(&dir.0, &bytes, &src).await;
    let core = core(&dir.0.join("core"), vec![addr]).await;
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let link = format!("magnet:?xt=urn:btih:{}&tr={}&tr={}&ws={}", info.info_hash, enc(PUBLIC_TRACKER), enc(&passkey_tracker()), enc(&signed_seed()));
    let mut req = CreateDownloadRequest::new(link, "");
    req.torrent = Some(TorrentRequest { torrent_file: None, files: None });
    let id = core.create_download(req).await.unwrap();
    until_complete(&core, id).await;
    let kept = std::fs::read(dir.0.join("core").join("state").join("torrents").join(format!("{}.torrent", info.info_hash))).unwrap();
    assert!(!holds(&kept, PASSKEY) && !holds(&kept, SIGNATURE), "a secret in the kept metadata");
    assert_eq!(raw(&kept, "info"), raw(&bytes, "info"));
    let with = core.torrent_link(id, true).await.unwrap();
    assert!(with.link.contains(PASSKEY) && with.link.contains(SIGNATURE), "the job still has what announcing needs");
    let without = core.torrent_link(id, false).await.unwrap();
    assert!(!without.link.contains(PASSKEY) && !without.link.contains(SIGNATURE));
    assert_eq!(without.omitted, 2);
    let out = dir.0.join("m.torrent");
    let e = core.export_torrent(id, out.to_string_lossy().into_owned()).await.unwrap();
    assert_eq!(e.omitted, 2);
    let file = std::fs::read(&out).unwrap();
    assert!(!holds(&file, PASSKEY) && !holds(&file, SIGNATURE));
    assert!(holds(&file, PUBLIC_TRACKER), "what may leave, leaves");
    core.shutdown().await.unwrap();
    seed.shutdown().await;
}

/// The kept metadata loses no function: a web seed with a secret known only from
/// the link (here the .torrent has none) is given to the engine in memory,
/// so with no peer at all the web seed alone brings the file — and the
/// copy on disk still holds no secret.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secret_web_seed_from_the_link_still_serves_the_torrent() {
    use voltget_testserver::{Behaviour, TestOrigin};
    let dir = scratch("wsrun");
    let content = body(9, 2 * 1024 * 1024 + 11);
    let file = dir.0.join("film.mkv");
    std::fs::write(&file, &content).unwrap();
    let made = create_torrent(CreateOptions { source: file, format: TorrentFormat::V1, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default()))
        .await
        .unwrap();
    let origin = TestOrigin::start(Behaviour::serving(content.clone())).await.unwrap();
    // A login in the address: libtorrent refuses a query string on a local
    // web seed (SSRF mitigation), so the test's secret travels as a login,
    // which counts as a secret just the same.
    let signed = origin.file_url().replacen("://", &format!("://seed:{SIGNATURE}@"), 1);
    assert!(voltget_torrent::share::carries_secret(&signed));
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let core = core(&dir.0.join("core"), Vec::new()).await;
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}&ws={}", made.info.info_hash, enc(&signed)), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    let id = core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let s = loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            break s;
        }
        if Instant::now() > deadline {
            let st = origin.stats();
            panic!(
                "never complete: {:?} {:?} {} bytes; the web seed was asked {} times ({} by range), sent {} bytes",
                s.state,
                s.torrent.as_ref().map(|t| t.phase),
                s.downloaded_bytes,
                st.total_requests.load(std::sync::atomic::Ordering::Relaxed),
                st.ranged_requests.load(std::sync::atomic::Ordering::Relaxed),
                st.body_bytes_sent.load(std::sync::atomic::Ordering::Relaxed)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(std::fs::read(&s.destination).unwrap() == content, "the web seed alone brought it");
    let kept = std::fs::read(dir.0.join("core").join("state").join("torrents").join(format!("{}.torrent", made.info.info_hash))).unwrap();
    assert!(!holds(&kept, SIGNATURE), "a secret in the kept metadata");
    core.shutdown().await.unwrap();
}
