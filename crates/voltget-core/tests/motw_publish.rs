// SPDX-License-Identifier: AGPL-3.0-only
//! A download marked as from the Internet has its mark the moment its name
//! appears (ENG-067). The mark used to be written after the engine published
//! the file, so for a moment it could be opened, and run, with none of the
//! Internet zone's checks. A watcher looks at the destination as often as it
//! can and reads the mark the instant the file is there.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::motw::ZoneMark;
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1005),
        ipv6_if_index: 1005,
        name: "OnlyLink".into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })]
}

struct Out(PathBuf);

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn out(tag: &str) -> Out {
    Out(std::env::temp_dir().join(format!("voltget-motw-publish-{tag}-{}.exe", std::process::id())))
}

/// Watch `path` until it exists; then what its mark was at that moment.
fn watch(path: &Path, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<Option<Option<String>>> {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if std::fs::symlink_metadata(&path).is_ok() {
                return Some(voltget_core::motw::read(&path).unwrap_or(None));
            }
            std::hint::spin_loop();
        }
        None
    })
}

async fn download(b: Behaviour, out: &Out, mark: impl Fn(&str) -> Option<ZoneMark>) -> (Option<String>, PathBuf, String) {
    let o = TestOrigin::start(b).await.unwrap();
    let url = o.file_url();
    let mut req = DownloadRequest::new(url.clone(), &out.0).unwrap();
    req.mark_of_the_web = mark(&url);
    let stop = Arc::new(AtomicBool::new(false));
    let seen = watch(&out.0, stop.clone());
    let summary = DownloadSession::prepare(req, SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() }, link())
        .await
        .unwrap()
        .run(|_| {})
        .await
        .unwrap();
    stop.store(true, Ordering::Relaxed);
    let at_first_sight = seen.join().unwrap().expect("the watcher saw the file appear");
    (at_first_sight, summary.destination, url)
}

fn mark_for(url: &str) -> Option<ZoneMark> {
    Some(ZoneMark { host_url: Some(url.to_string()), referrer: Some("https://pages.example.com/downloads?id=7".into()) })
}

/// Origins only: no path, no query, nothing of a signed link.
fn expected(url: &str) -> String {
    let origin = url.split('/').take(3).collect::<Vec<_>>().join("/");
    format!("[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://pages.example.com/\r\nHostUrl={origin}/\r\n")
}

fn served(len: usize, ranges: bool) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len));
    b.support_ranges = ranges;
    b.advertise_accept_ranges = ranges;
    b.throttle_bps = Some(16_000_000);
    b
}

#[tokio::test]
async fn a_segmented_download_is_marked_when_its_name_appears() {
    let out = out("segmented");
    let (seen, landed, url) = download(served(4 * 1024 * 1024, true), &out, mark_for).await;
    assert_eq!(seen.as_deref(), Some(expected(&url).as_str()), "the file was there without its mark");
    assert_eq!(voltget_core::motw::read(&landed).unwrap().as_deref(), Some(expected(&url).as_str()));
}

#[tokio::test]
async fn a_single_stream_download_is_marked_when_its_name_appears() {
    let out = out("stream");
    let (seen, landed, url) = download(served(2 * 1024 * 1024, false), &out, mark_for).await;
    assert_eq!(seen.as_deref(), Some(expected(&url).as_str()), "the file was there without its mark");
    assert_eq!(landed, out.0);
}

#[tokio::test]
async fn without_a_mark_asked_for_none_is_written() {
    let out = out("unmarked");
    let (seen, landed, _) = download(served(1024 * 1024, true), &out, |_| None).await;
    assert_eq!(seen, None);
    assert_eq!(voltget_core::motw::read(&landed).unwrap(), None);
}
