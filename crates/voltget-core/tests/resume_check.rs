// SPDX-License-Identifier: AGPL-3.0-only
//! A resume proves the part file still holds the file's bytes (ENG-062): a
//! strong ETag proves the server's file is the same, not that nothing wrote
//! over the part since. Two sampled windows are compared; bytes that are not
//! the file's start the download over instead of finishing a corrupt file.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1004),
        ipv6_if_index: 1004,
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

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() }
}

/// Start the download and stop it once `at_least` bytes are committed.
async fn interrupted(o: &TestOrigin, out: &Out, at_least: u64) {
    let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), cfg(), link()).await.unwrap();
    let handle = session.handle();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(30);
    while committed.load(Ordering::Relaxed) < at_least {
        // A session that ended (finished the whole file, or failed) before the
        // stop point says so: "never got going" hid both.
        if running.is_finished() {
            let how = match running.await {
                Ok(Ok(_)) => "finished the whole file".to_string(),
                Ok(Err(e)) => format!("failed: {e:?}"),
                Err(e) => format!("task: {e:?}"),
            };
            panic!("the session ended before {at_least} bytes were committed ({} were): {how}", committed.load(Ordering::Relaxed));
        }
        assert!(Instant::now() < until, "never got going: {} of {at_least} bytes committed in 30 s", committed.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle.cancel();
    let _ = running.await;
}

async fn origin(len: usize) -> (TestOrigin, bytes::Bytes) {
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(4_000_000);
    (TestOrigin::start(b).await.unwrap(), body)
}

#[tokio::test]
async fn a_part_file_written_over_since_is_not_finished_as_the_file() {
    let (o, body) = origin(8 * 1024 * 1024).await;
    let out = Out(std::env::temp_dir().join(format!("voltget-resume-check-over-{}", std::process::id())));
    interrupted(&o, &out, 3 * 1024 * 1024).await;
    // Something else writes over what was downloaded; the record still
    // claims it.
    let part = voltget_core::partial::part_path(&out.0);
    let mut bytes = std::fs::read(&part).expect("a part file to resume");
    for b in bytes.iter_mut() {
        *b ^= 0x5A;
    }
    std::fs::write(&part, &bytes).unwrap();

    let summary = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
    assert!(std::fs::read(&summary.destination).unwrap() == body.as_ref(), "a corrupt part was finished as the file");
}

#[tokio::test]
async fn an_untouched_part_file_resumes_and_keeps_its_progress() {
    let (o, body) = origin(8 * 1024 * 1024).await;
    let out = Out(std::env::temp_dir().join(format!("voltget-resume-check-kept-{}", std::process::id())));
    interrupted(&o, &out, 3 * 1024 * 1024).await;
    let sent_before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), cfg(), link()).await.unwrap();
    let restored = session.restored_bytes();
    assert!(restored >= 2 * 1024 * 1024, "progress kept: {restored}");
    let summary = session.run(|_| {}).await.unwrap();
    assert!(std::fs::read(&summary.destination).unwrap() == body.as_ref());
    // But for the bytes asked again to compare where ranges meet (B-28, B-42),
    // as the download counts them.
    let compared = summary.integrity.witness_bytes + summary.integrity.seam_check_bytes;
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - sent_before - compared;
    // The rest, the probe's byte and two 64 KiB windows: not the whole file.
    assert!(sent <= body.len() as u64 - restored + 256 * 1024, "sent {sent} for {} left", body.len() as u64 - restored);
}
