// SPDX-License-Identifier: AGPL-3.0-only
//! The Cloud File Explorer in the Core, end to end: a connected Nextcloud or
//! WebDAV account browsed and changed, uploads queued with bounded
//! concurrency, cancelled, retried and carried across a restart, and files
//! downloaded through the engine with the account's credentials made at each
//! start and never stored.
//!
//! Browsing and uploads use `voltget_cloud::testing::FakeCloud` (in memory,
//! a model of the protocol, not the servers). Downloads go through the real
//! engine to a local HTTPS origin trusted by this test only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_app_api::cloud::{CloudAttention, CloudDestinationInput, CloudSecretInput};
use voltget_app_api::cloud_explorer::{ExplorerErrorCode, ExplorerItemRef, TransferState, TransferSummary, UploadConflict};
use voltget_app_api::cloud_status::ConnectionState;
use voltget_app_api::{CoreConfig, CoreEvent, DownloadState, InterfaceSource, VoltGetCore};
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::{CloudRequest, CloudResponse, CloudTransport, Conflict, Method, Target, TransportError};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(969),
        ipv6_if_index: 969,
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
    let d = std::env::temp_dir().join(format!("voltget-explorer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    std::fs::create_dir_all(d.join("local")).unwrap();
    Dir(d)
}

/// The fakes, with a server the test names (`https://localhost:PORT`)
/// answered as the fake WebDAV server, and every request counted.
struct Wire {
    fake: Arc<FakeCloud>,
    alias: Mutex<Option<String>>,
    puts: AtomicU64,
    chunk_puts: AtomicU64,
}

impl CloudTransport for Wire {
    fn send<'a>(&'a self, mut request: CloudRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CloudResponse, TransportError>> + Send + 'a>> {
        if let Some(a) = self.alias.lock().unwrap().clone() {
            request.url = request.url.replace(&a, "https://dav.fake");
            for (_, v) in request.headers.iter_mut() {
                *v = v.replace(&a, "https://dav.fake");
            }
        }
        if request.method == Method::Put {
            self.puts.fetch_add(1, Ordering::SeqCst);
            if request.url.contains("/remote.php/dav/uploads/") {
                self.chunk_puts.fetch_add(1, Ordering::SeqCst);
            }
        }
        self.fake.send(request)
    }
}

fn wire(fake: &Arc<FakeCloud>) -> Arc<Wire> {
    Arc::new(Wire { fake: fake.clone(), alias: Mutex::new(None), puts: AtomicU64::new(0), chunk_puts: AtomicU64::new(0) })
}

async fn start(dir: &Path, t: &Arc<Wire>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.cloud_transport = Some(t.clone());
    cfg.cloud_endpoints = Some(testing::endpoints());
    cfg.cloud_chunk_override = Some(64 * 1024);
    VoltGetCore::start(cfg).await.unwrap()
}

fn input(label: &str, target: Target) -> CloudDestinationInput {
    CloudDestinationInput { label: label.into(), target, conflict: Conflict::KeepBoth }
}

fn nextcloud() -> Target {
    Target::Nextcloud { server: testing::NC_SERVER.into(), folder: "VoltGet".into(), private_network: false }
}

fn webdav() -> Target {
    Target::WebDav { endpoint: testing::DAV_ENDPOINT.into(), folder: String::new(), private_network: false }
}

fn nc_secret() -> CloudSecretInput {
    CloudSecretInput::WebDavPassword { username: testing::NC_LOGIN.into(), password: testing::NC_APP_PASSWORD.into() }
}

fn dav_secret() -> CloudSecretInput {
    CloudSecretInput::WebDavPassword { username: testing::DAV_USER.into(), password: testing::DAV_PASSWORD.into() }
}

const NC: &str = "nc.fake/remote.php/dav/files/ana/";
const DV: &str = "dav.fake/dav/";

fn p(s: &[&str]) -> Vec<String> {
    s.iter().map(|x| x.to_string()).collect()
}

fn item(path: &[&str], folder: bool) -> ExplorerItemRef {
    ExplorerItemRef { path: p(path), folder, size: None, etag: None, checksums: Default::default() }
}

fn write(dir: &Path, name: &str, len: usize) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let bytes: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

async fn wait_uploads(core: &VoltGetCore, ids: &[u64], secs: u64) -> Vec<TransferSummary> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let all = core.explorer_transfers();
        let mine: Vec<TransferSummary> = all.into_iter().filter(|t| ids.contains(&t.id)).collect();
        if mine.len() == ids.len() && mine.iter().all(|t| t.state.is_finished()) {
            return mine;
        }
        assert!(Instant::now() < deadline, "uploads did not finish: {mine:#?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Every file under the state folder, as text, so a test can show a secret
/// is in none of them.
fn state_text(dir: &Path) -> String {
    let mut out = String::new();
    for e in std::fs::read_dir(dir.join("state")).unwrap().flatten() {
        if e.path().is_file() {
            out.push_str(&String::from_utf8_lossy(&std::fs::read(e.path()).unwrap_or_default()));
        }
    }
    out
}

#[tokio::test]
async fn a_connected_nextcloud_opens_at_its_export_folder_lists_and_survives_a_restart() {
    let dir = scratch("open");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.dav_dirs.insert(format!("{NC}VoltGet/"));
        e.dav_dirs.insert(format!("{NC}Photos/"));
        e.dav_files.insert(format!("{NC}VoltGet/report – 2026.pdf"), vec![1; 10]);
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("Home cloud", nextcloud()), nc_secret()).await.unwrap();
    let account = core.explorer_open(id).await.unwrap();
    assert_eq!(account.start, p(&["VoltGet"]), "it opens where its exports go");
    assert!(account.capabilities.search && account.capabilities.resumable_uploads);
    assert_eq!(account.capabilities.trash, Some(true));
    let root = core.explorer_list(id, Vec::new(), None).await.unwrap();
    assert!(root.items.iter().any(|i| i.name == "Photos" && i.folder));
    let l = core.explorer_list(id, p(&["VoltGet"]), Some(7)).await.unwrap();
    assert_eq!(l.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["report – 2026.pdf"]);
    let c = core.cloud_connections().await.into_iter().find(|c| c.destination == id).unwrap();
    assert_eq!(c.state, ConnectionState::Connected, "a browse the server answered shows the account works");
    core.shutdown().await.unwrap();
    drop(core);

    let core = start(&dir.0, &t).await;
    let again = core.explorer_list(id, p(&["VoltGet"]), None).await.unwrap();
    assert_eq!(again.items.len(), 1, "the sealed sign-in (with its learned user id) carries across a restart");
    assert!(!state_text(&dir.0).contains(testing::NC_APP_PASSWORD), "no file in the state folder holds the app password");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_nextcloud_and_webdav_accounts_open_and_no_path_climbs_out() {
    let dir = scratch("scope");
    let fake = Arc::new(FakeCloud::new());
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let s3 = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    assert_eq!(core.explorer_open(s3).await.unwrap_err().code, ExplorerErrorCode::Unsupported);
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    for bad in [p(&[".."]), p(&["a", "..", ".."]), p(&["a/b"]), p(&["c:\\x"])] {
        assert_eq!(core.explorer_list(id, bad.clone(), None).await.unwrap_err().code, ExplorerErrorCode::InvalidName, "{bad:?}");
    }
    assert_eq!(core.explorer_delete(id, vec![item(&[], true)], None).await.unwrap_err().code, ExplorerErrorCode::Forbidden, "never the top folder");
    assert_eq!(core.explorer_list(999, Vec::new(), None).await.unwrap_err().code, ExplorerErrorCode::NotFound);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn create_rename_move_and_delete_report_each_item_and_never_overwrite() {
    let dir = scratch("bulk");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        for d in ["A/", "B/", "Target/"] {
            e.dav_dirs.insert(format!("{DV}{d}"));
        }
        e.dav_files.insert(format!("{DV}A/one.txt"), b"1".to_vec());
        e.dav_files.insert(format!("{DV}A/two.txt"), b"2".to_vec());
        e.dav_files.insert(format!("{DV}A/locked.txt"), b"L".to_vec());
        e.dav_locked.insert(format!("{DV}A/locked.txt"));
        e.dav_files.insert(format!("{DV}Target/two.txt"), b"theirs".to_vec());
        e.dav_files.insert(format!("{DV}B/inner.bin"), vec![0; 5]);
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    assert_eq!(core.explorer_mkdir(id, Vec::new(), "  Новая папка ".into()).await.unwrap(), p(&["Новая папка"]), "trimmed, Unicode kept");
    assert_eq!(core.explorer_mkdir(id, Vec::new(), "A".into()).await.unwrap_err().code, ExplorerErrorCode::AlreadyExists);
    assert_eq!(core.explorer_rename(id, p(&["A", "one.txt"]), false, "uno.txt".into()).await.unwrap(), p(&["A", "uno.txt"]));

    let moved = core.explorer_move(id, vec![item(&["A", "uno.txt"], false), item(&["A", "two.txt"], false), item(&["A", "locked.txt"], false), item(&["B"], true), item(&["A", "gone.txt"], false)], p(&["Target"]), Some(11)).await.unwrap();
    let by = |name: &str| moved.iter().find(|o| o.path.last().map(String::as_str) == Some(name)).unwrap().clone();
    assert!(by("uno.txt").ok && by("uno.txt").new_path == Some(p(&["Target", "uno.txt"])));
    assert_eq!(by("two.txt").error.unwrap().code, ExplorerErrorCode::AlreadyExists, "a taken name is never replaced");
    assert_eq!(fake.dav_file(&format!("{DV}Target/two.txt")).unwrap(), b"theirs".to_vec());
    assert_eq!(by("locked.txt").error.unwrap().code, ExplorerErrorCode::Locked);
    assert!(by("B").ok, "a folder moves with what is in it");
    assert!(fake.dav_file(&format!("{DV}Target/B/inner.bin")).is_some());
    assert_eq!(by("gone.txt").error.unwrap().code, ExplorerErrorCode::NotFound);
    assert_eq!(moved.len(), 5, "every item has its outcome, in order");

    let deleted = core.explorer_delete(id, vec![item(&["Target", "uno.txt"], false), item(&["A"], true), item(&["Target", "uno.txt"], false)], None).await.unwrap();
    assert!(deleted[0].ok);
    assert!(!deleted[1].ok && deleted[1].refused == vec![(p(&["A", "locked.txt"]), 423)], "{:?}", deleted[1]);
    assert!(deleted[2].ok, "already gone counts as done");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn uploads_run_at_most_the_setting_at_once_and_say_how_each_ended() {
    let dir = scratch("upload");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.dav_dirs.insert(format!("{DV}In/"));
        e.dav_files.insert(format!("{DV}In/taken.bin"), b"keep me".to_vec());
        e.delay_on = ".part".into();
        e.delay_ms = 150;
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    core.set_cloud_settings(Some(2), None).await.unwrap();
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    let local = dir.0.join("local");
    let files: Vec<String> = (0..6).map(|i| s(&write(&local, &format!("file {i} – é.bin"), 10_000 + i))).collect();
    let mut events = core.subscribe_events();
    let q = core.explorer_upload(id, p(&["In"]), files.clone(), UploadConflict::KeepBoth).await.unwrap();
    assert_eq!(q.queued.len(), 6);
    assert!(q.refused.is_empty());
    let done = wait_uploads(&core, &q.queued, 30).await;
    assert!(done.iter().all(|t| t.state == TransferState::Completed && t.sent == t.size), "{done:#?}");
    let peak = fake.with_ext(|e| e.max_in_flight);
    assert!((1..=2).contains(&peak), "at most the setting's two at once: {peak}");
    for i in 0..6 {
        assert_eq!(fake.dav_file(&format!("{DV}In/file {i} – é.bin")).unwrap().len(), 10_000 + i);
    }
    let mut heard = 0;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, CoreEvent::CloudTransfer(_)) {
            heard += 1;
        }
    }
    assert!(heard >= 12, "each upload is announced as it goes and when it ends ({heard})");

    // The three answers to a taken name.
    let taken = s(&write(&local, "taken.bin", 3));
    let skip = core.explorer_upload(id, p(&["In"]), vec![taken.clone()], UploadConflict::Skip).await.unwrap();
    let both = core.explorer_upload(id, p(&["In"]), vec![taken.clone()], UploadConflict::KeepBoth).await.unwrap();
    let ends = wait_uploads(&core, &[skip.queued[0], both.queued[0]], 20).await;
    let st = |q: u64| ends.iter().find(|t| t.id == q).unwrap().clone();
    assert_eq!(st(skip.queued[0]).state, TransferState::Skipped);
    assert_eq!(st(both.queued[0]).remote_name.as_deref(), Some("taken (2).bin"));
    assert_eq!(fake.dav_file(&format!("{DV}In/taken.bin")).unwrap(), b"keep me".to_vec(), "skip and keep both leave it");
    let replace = core.explorer_upload(id, p(&["In"]), vec![taken], UploadConflict::Replace).await.unwrap();
    let r = wait_uploads(&core, &replace.queued, 20).await;
    assert_eq!(r[0].state, TransferState::Completed);
    assert_eq!(fake.dav_file(&format!("{DV}In/taken.bin")).unwrap().len(), 3, "replaced only when chosen");
    assert!(!state_text(&dir.0).contains(testing::DAV_PASSWORD));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_folder_uploads_with_its_structure_and_unreadable_paths_are_told() {
    let dir = scratch("tree");
    let fake = Arc::new(FakeCloud::new());
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("Home", nextcloud()), nc_secret()).await.unwrap();
    let local = dir.0.join("local");
    write(&local, "Album/cover.jpg", 100);
    write(&local, "Album/Disc 1/01 – 日本.flac", 200_000);
    let q = core.explorer_upload(id, Vec::new(), vec![s(&local.join("Album")), s(&local.join("missing.txt")), "relative.txt".into()], UploadConflict::KeepBoth).await.unwrap();
    assert_eq!(q.queued.len(), 2);
    assert_eq!(q.refused.len(), 2, "{:?}", q.refused);
    let done = wait_uploads(&core, &q.queued, 30).await;
    assert!(done.iter().all(|t| t.state == TransferState::Completed), "{done:#?}");
    assert!(done.iter().all(|t| t.resumable), "Nextcloud uploads continue after an interruption");
    assert_eq!(fake.dav_file(&format!("{NC}Album/Disc 1/01 – 日本.flac")).unwrap().len(), 200_000);
    assert!(fake.dav_file(&format!("{NC}Album/cover.jpg")).is_some());
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_cancelled_upload_stops_at_once_and_leaves_nothing_on_the_server() {
    let dir = scratch("cancel");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.delay_on = ".part".into();
        e.delay_ms = 20_000;
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    let f = s(&write(&dir.0.join("local"), "slow.bin", 50_000));
    let q = core.explorer_upload(id, Vec::new(), vec![f], UploadConflict::KeepBoth).await.unwrap();
    let up = q.queued[0];
    let deadline = Instant::now() + Duration::from_secs(10);
    while fake.with_ext(|e| e.in_flight) == 0 {
        assert!(Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let at = Instant::now();
    core.explorer_cancel_transfer(up).await.unwrap();
    let t = wait_uploads(&core, &[up], 10).await;
    assert_eq!(t[0].state, TransferState::Cancelled);
    assert!(at.elapsed() < Duration::from_secs(3), "the request in flight ended: {:?}", at.elapsed());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fake.with_ext(|e| e.dav_files.keys().all(|k| !k.contains(".part") && !k.ends_with("slow.bin"))), "no temporary file and no file left");
    // Retry starts it again, and it finishes.
    fake.with_ext(|e| e.delay_ms = 10);
    core.explorer_retry_transfer(up).await.unwrap();
    let t = wait_uploads(&core, &[up], 20).await;
    assert_eq!(t[0].state, TransferState::Completed);
    assert_eq!(core.explorer_clear_transfers(Some(id)).await, 1);
    assert!(core.explorer_transfers().is_empty());
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_nextcloud_upload_interrupted_by_a_restart_goes_on_from_the_chunks_the_server_has() {
    let dir = scratch("resume");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.delay_on = "/remote.php/dav/uploads/".into();
        e.delay_ms = 120;
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("Home", nextcloud()), nc_secret()).await.unwrap();
    // 16 chunks of 64 KiB.
    let len = 16 * 64 * 1024;
    let f = s(&write(&dir.0.join("local"), "big.iso", len));
    let q = core.explorer_upload(id, Vec::new(), vec![f], UploadConflict::KeepBoth).await.unwrap();
    let up = q.queued[0];
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let now = core.explorer_transfers().into_iter().find(|t| t.id == up).unwrap();
        if now.committed >= 5 * 64 * 1024 {
            break;
        }
        assert!(Instant::now() < deadline, "no chunks went: {now:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.shutdown().await.unwrap();
    drop(core);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let before = t.chunk_puts.load(Ordering::SeqCst);
    let saved = std::fs::read_to_string(dir.0.join("state").join("cloud-transfers.json")).unwrap();
    assert!(!saved.contains("remote.php/dav/uploads"), "the upload's session is sealed, not written out");

    fake.with_ext(|e| e.delay_ms = 0);
    let core = start(&dir.0, &t).await;
    let done = wait_uploads(&core, &[up], 30).await;
    assert_eq!(done[0].state, TransferState::Completed, "{done:?}");
    let after = t.chunk_puts.load(Ordering::SeqCst);
    assert!(before >= 5, "{before}");
    assert!(before + (16 - 5) >= after - 1 && after < 16 + 3, "it went on from the server's chunks: {before} then {after} chunk PUTs in all");
    assert_eq!(fake.dav_file(&format!("{NC}big.iso")).unwrap().len(), len);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_refused_password_marks_the_account_and_an_offline_server_retries() {
    let dir = scratch("auth");
    let fake = Arc::new(FakeCloud::new());
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    core.explorer_list(id, Vec::new(), None).await.unwrap();
    fake.with_ext(|e| e.dav_revoked = true);
    let e = core.explorer_list(id, Vec::new(), None).await.unwrap_err();
    assert_eq!(e.code, ExplorerErrorCode::AuthRequired);
    assert!(!e.message.contains(testing::DAV_PASSWORD));
    let c = core.cloud_connections().await.into_iter().find(|c| c.destination == id).unwrap();
    assert_eq!(c.state, ConnectionState::AuthRequired);
    let d = core.cloud_destinations().await.into_iter().find(|d| d.id == id).unwrap();
    assert_eq!(d.attention, Some(CloudAttention::SignInAgain));
    // An upload refused the same way fails for good (the user signs in again).
    let f = s(&write(&dir.0.join("local"), "x.bin", 10));
    let q = core.explorer_upload(id, Vec::new(), vec![f], UploadConflict::KeepBoth).await.unwrap();
    let r = wait_uploads(&core, &q.queued, 20).await;
    assert_eq!(r[0].state, TransferState::Failed);
    assert_eq!(r[0].error.as_ref().unwrap().code, ExplorerErrorCode::AuthRequired);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_read_only_folder_refuses_uploads_and_changes_with_the_servers_reason() {
    let dir = scratch("limited");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.dav_dirs.insert(format!("{DV}Shared/"));
        e.dav_files.insert(format!("{DV}Shared/doc.txt"), b"d".to_vec());
        e.dav_read_only.insert(format!("{DV}Shared/"));
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    let l = core.explorer_list(id, p(&["Shared"]), None).await.unwrap();
    assert!(!l.folder.permissions.add_files && !l.items[0].permissions.delete, "the window is told what is allowed");
    let f = s(&write(&dir.0.join("local"), "new.bin", 10));
    let q = core.explorer_upload(id, p(&["Shared"]), vec![f], UploadConflict::KeepBoth).await.unwrap();
    let r = wait_uploads(&core, &q.queued, 20).await;
    assert_eq!(r[0].state, TransferState::Failed);
    assert_eq!(r[0].error.as_ref().unwrap().code, ExplorerErrorCode::Forbidden, "{:?}", r[0].error);
    let del = core.explorer_delete(id, vec![item(&["Shared", "doc.txt"], false)], None).await.unwrap();
    assert_eq!(del[0].error.as_ref().unwrap().code, ExplorerErrorCode::Forbidden);
    assert!(fake.dav_file(&format!("{DV}Shared/doc.txt")).is_some());
    // The account still works: a refused change is not a refused password.
    let c = core.cloud_connections().await.into_iter().find(|c| c.destination == id).unwrap();
    assert_eq!(c.state, ConnectionState::Connected);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_removed_account_takes_its_uploads_with_it() {
    let dir = scratch("removed");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.delay_on = ".part".into();
        e.delay_ms = 20_000;
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    let f = s(&write(&dir.0.join("local"), "a.bin", 100));
    core.explorer_upload(id, Vec::new(), vec![f], UploadConflict::KeepBoth).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    core.remove_cloud_destination(id).await.unwrap();
    assert!(core.explorer_transfers().is_empty());
    assert_eq!(core.explorer_list(id, Vec::new(), None).await.unwrap_err().code, ExplorerErrorCode::NotFound);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_hostile_listing_is_confined_in_the_core_too() {
    let dir = scratch("hostile");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.dav_dirs.insert(format!("{DV}D/"));
        e.dav_files.insert(format!("{DV}D/real.txt"), b"r".to_vec());
        e.dav_hostile = true;
    });
    let t = wire(&fake);
    let core = start(&dir.0, &t).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav()), dav_secret()).await.unwrap();
    let l = core.explorer_list(id, p(&["D"]), None).await.unwrap();
    assert_eq!(l.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["real.txt"]);
    assert_eq!(l.hidden, 5);
    core.shutdown().await.unwrap();
}

// ── downloads through the engine ───────────────────────────────────────────

async fn wait_download(core: &VoltGetCore, id: voltget_app_api::DownloadId, secs: u64) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let d = core.list_downloads().await.into_iter().find(|d| d.id == id).unwrap();
        if matches!(d.state, DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled) {
            return d;
        }
        assert!(Instant::now() < deadline, "download did not end: {d:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn files_and_folders_download_through_the_engine_with_the_accounts_authorization_and_none_is_stored() {
    let dir = scratch("download");
    let len = 3 * 1024 * 1024 + 17;
    let auth = format!("Basic {}", testing::b64(&format!("{}:{}", testing::DAV_USER, testing::DAV_PASSWORD)));
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len));
    b.require_auth = Some(auth.clone());
    let (origin, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let base = origin.url("").trim_end_matches('/').to_string();
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.dav_dirs.insert(format!("{DV}Music/"));
        e.dav_dirs.insert(format!("{DV}Music/Live/"));
        e.dav_files.insert(format!("{DV}Music/a.flac"), vec![0; 10]);
        e.dav_files.insert(format!("{DV}Music/Live/b – é.flac"), vec![0; 10]);
    });
    let t = wire(&fake);
    *t.alias.lock().unwrap() = Some(base.clone());
    let core = start(&dir.0, &t).await;
    // The user's own server on this computer: only with their say-so.
    let target = Target::WebDav { endpoint: format!("{base}/dav"), folder: String::new(), private_network: true };
    let id = core.add_cloud_destination(None, input("Local NAS", target), dav_secret()).await.unwrap();
    let out = dir.0.join("got");
    std::fs::create_dir_all(&out).unwrap();
    let made = core.explorer_download(id, vec![item(&["Music"], true)], s(&out), None).await.unwrap();
    assert_eq!(made.created.len(), 2, "{:?}", made.refused);
    for d in &made.created {
        let s = wait_download(&core, *d, 60).await;
        assert_eq!(s.state, DownloadState::Completed, "{s:?}");
        assert!(s.cloud_file.as_ref().is_some_and(|c| c.destination == id));
    }
    let a = std::fs::read(out.join("Music").join("a.flac")).unwrap();
    assert_eq!(a.len(), len);
    assert_eq!(a, Behaviour::pseudo_random(len).to_vec());
    assert!(out.join("Music").join("Live").join("b – é.flac").is_file(), "the folders' structure is kept");
    assert_eq!(origin.stats().header_seen("authorization").as_deref(), Some(auth.as_str()), "the account's Basic, to its own server");
    let text = state_text(&dir.0);
    assert!(!text.contains(testing::DAV_PASSWORD) && !text.contains(&auth[6..]), "the download's record holds no credential");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_download_from_a_server_here_without_consent_or_from_an_edited_account_is_refused() {
    let dir = scratch("refused");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1000));
    b.forbid_authorization = true;
    let (origin, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let base = origin.url("").trim_end_matches('/').to_string();
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| {
        e.dav_files.insert(format!("{DV}f.bin"), vec![0; 10]);
    });
    let t = wire(&fake);
    *t.alias.lock().unwrap() = Some(base.clone());
    let core = start(&dir.0, &t).await;
    // A server on this computer, without "this is my own server": its files
    // are listed (through the test's transport) but never downloaded.
    let unconsented = Target::WebDav { endpoint: format!("{base}/dav"), folder: String::new(), private_network: false };
    let id = core.add_cloud_destination(None, input("NAS", unconsented), dav_secret()).await.unwrap();
    let out = dir.0.join("got");
    std::fs::create_dir_all(&out).unwrap();
    let made = core.explorer_download(id, vec![item(&["f.bin"], false)], s(&out), None).await.unwrap();
    let d = wait_download(&core, made.created[0], 30).await;
    assert!(d.error.as_ref().is_some_and(|e| e.message.contains("own server")), "{d:?}");
    assert_eq!(d.state, DownloadState::Failed, "{d:?}");
    // The account edited to another address: its old files' downloads never
    // send the password there.
    core.update_cloud_destination(id, input("NAS", Target::WebDav { endpoint: format!("{base}/other"), folder: String::new(), private_network: true })).await.unwrap();
    core.resume(made.created[0]).await.ok();
    let d = wait_download(&core, made.created[0], 30).await;
    assert_eq!(d.state, DownloadState::Failed, "{d:?}");
    assert_eq!(origin.stats().leaked_authorization.load(Ordering::Relaxed), 0, "no credential reached the server");
    core.shutdown().await.unwrap();
}
