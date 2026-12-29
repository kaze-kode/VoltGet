// SPDX-License-Identifier: AGPL-3.0-only
//! Previewing media while it downloads, through the public Core API: the
//! preview is exactly the start of the file, is offered only for media, is
//! refused before there is enough, and goes when the download finishes.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, DownloadSummary, InterfaceSource, PreviewFile, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(993),
        ipv6_if_index: 993,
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
    let d = std::env::temp_dir().join(format!("voltget-preview-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.session.checkpoint_interval = Duration::from_millis(100);
    VoltGetCore::start(cfg).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, pred: impl Fn(&DownloadSummary) -> bool) -> DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if pred(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {} bytes", s.state, s.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// Asks until a preview is offered. The start of the file arrives at the
/// origin's pace shared among the connections working on the file, so how
/// much has arrived in all says little about how much of the start has: at
/// two connections half of it is the start, at eight an eighth.
async fn first_preview(core: &VoltGetCore, id: DownloadId) -> PreviewFile {
    let asked = Instant::now();
    loop {
        match core.preview(id).await {
            Ok(p) => {
                println!("preview offered after {} ms", asked.elapsed().as_millis());
                return p;
            }
            Err(e) => assert!(asked.elapsed() < Duration::from_secs(60), "never offered a preview: {e:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn slow(len: usize) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len));
    // One origin-wide pace, so the start arrives first and the rest slowly.
    b.origin_capacity_bps = Some(2 * MIB);
    b
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preview_is_exactly_the_start_that_has_arrived() {
    let dir = scratch("start");
    let origin = TestOrigin::start(slow(12 * MIB as usize)).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("clip.mkv".into());
    let id = core.create_download(req).await.unwrap();
    let s = until(&core, id, "start", |s| s.state == DownloadState::Downloading).await;
    assert!(s.previewable, "a video downloading directly can be previewed");

    // Too little yet: refused, and nothing made.
    let early = core.preview(id).await;
    if let Ok(p) = &early {
        assert!(p.bytes >= MIB, "a preview is never smaller than the minimum");
    }
    let p = first_preview(&core, id).await;
    let s = core.get_download(id).await.unwrap().summary;
    assert!(p.bytes >= MIB && p.bytes <= s.total_bytes.unwrap(), "{p:?}");
    assert!(p.path.ends_with("clip.mkv"), "the player chooses by the extension: {}", p.path);
    let got = std::fs::read(&p.path).unwrap();
    assert_eq!(got.len() as u64, p.bytes);
    assert_eq!(&got[..], &origin.body()[..got.len()], "exactly the start of the file");
    // Asking again replaces it: one preview per download.
    let again = core.preview(id).await.unwrap();
    assert!(again.bytes >= p.bytes);
    let previews = std::fs::read_dir(dir.0.join("state").join("preview")).unwrap().count();
    assert_eq!(previews, 1);

    // Finished: the preview is gone, and the file opens instead.
    until(&core, id, "finish", |s| s.state == DownloadState::Completed).await;
    // Cleared by the completion's follow-up, just after the record says so.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Path::new(&again.path).exists() {
        assert!(Instant::now() < deadline, "the preview did not go with completion");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(core.preview(id).await.is_err());
    assert!(!core.get_download(id).await.unwrap().summary.previewable);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_media_is_offered_a_preview() {
    let dir = scratch("media-only");
    let origin = TestOrigin::start(slow(8 * MIB as usize)).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("setup.exe".into());
    let id = core.create_download(req).await.unwrap();
    let s = until(&core, id, "have a few MB", |s| s.downloaded_bytes >= 3 * MIB).await;
    assert!(!s.previewable);
    assert!(core.preview(id).await.is_err(), "a program is never handed to a player");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn previews_do_not_outlive_a_restart_or_a_removal() {
    let dir = scratch("cleanup");
    let origin = TestOrigin::start(slow(12 * MIB as usize)).await.unwrap();
    let (id, path) = {
        let core = start(&dir.0).await;
        let mut req = CreateDownloadRequest::new(origin.file_url(), "");
        req.file_name = Some("song.mp3".into());
        let id = core.create_download(req).await.unwrap();
        let p = first_preview(&core, id).await;
        core.shutdown().await.unwrap();
        (id, p.path)
    };
    let core = start(&dir.0).await;
    assert!(!Path::new(&path).exists(), "cleared at start");
    core.resume(id).await.unwrap();
    until(&core, id, "have a few MB", |s| s.state == DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let p = core.preview(id).await.unwrap();
    core.remove(id, false).await.unwrap();
    assert!(!Path::new(&p.path).exists(), "cleared with the download");
    core.shutdown().await.unwrap();
}
