// SPDX-License-Identifier: AGPL-3.0-only
//! An origin that answers every range request carrying `If-Range` with the
//! whole body (200), and serves ranges only without one. Wikimedia's media
//! servers did exactly this on 2026-10-12 (found by the Final Proof Pack's
//! public resolver corpus: `upload.wikimedia.org` failed in VoltGet and
//! downloaded with curl). The download must still finish, exact, and a file
//! that really changed must still never be spliced.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(993),
        ipv6_if_index: 993,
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

impl Out {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("voltget-ifrange-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&p));
        Self(p)
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn origin(body: bytes::Bytes, etag: Option<&str>, last_modified: Option<&str>) -> Behaviour {
    let mut b = Behaviour::serving(body);
    b.etag = etag.map(str::to_string);
    b.last_modified = last_modified.map(str::to_string);
    b.if_range_breaks_ranges = true;
    b.throttle_bps = Some(8_000_000);
    b
}

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() }
}

#[tokio::test]
async fn an_origin_that_answers_if_range_with_200_is_still_downloaded_exactly() {
    for (tag, etag, lm) in [
        ("etag", Some("\"v1\""), None),
        // Wikimedia's: an ETag without quotes, and a date.
        ("bare-etag", Some("a0480ac7f4f3bb017a699df1d004a854"), Some("Sun, 06 Oct 2013 05:58:41 GMT")),
        ("date", None, Some("Sun, 06 Oct 2013 05:58:41 GMT")),
    ] {
        let body = Behaviour::pseudo_random(6 * 1024 * 1024 + 3);
        let o = TestOrigin::start(origin(body.clone(), etag, lm)).await.unwrap();
        let out = Out::new(tag);
        let req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
        let summary = tokio::time::timeout(Duration::from_secs(60), async { DownloadSession::prepare(req, cfg(), link()).await.unwrap().run(|_| {}).await })
            .await
            .unwrap_or_else(|_| panic!("{tag}: hung"))
            .unwrap_or_else(|e| panic!("{tag}: failed: {e}"));
        assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "{tag}: not the origin's bytes");
        assert_eq!(summary.total_bytes, body.len() as u64);
    }
}

#[tokio::test]
async fn such_an_origin_still_never_has_a_changed_file_spliced() {
    // Interrupted, then the file replaced under the same URL: the resumed
    // download must be the new file whole, never old bytes and new ones.
    let old = Behaviour::pseudo_random(6 * 1024 * 1024);
    let new = bytes::Bytes::from(old.iter().map(|b| b ^ 0x33).collect::<Vec<u8>>());
    let mut b = origin(old.clone(), Some("\"v1\""), None);
    b.throttle_bps = Some(3_000_000);
    let o = TestOrigin::start(b).await.unwrap();
    let out = Out::new("changed");
    {
        let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), cfg(), link()).await.unwrap();
        let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let seen = committed.clone();
        let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, std::sync::atomic::Ordering::Relaxed)));
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(std::sync::atomic::Ordering::Relaxed) < 2 * 1024 * 1024 {
            assert!(std::time::Instant::now() < until, "never got going");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        running.abort();
        let _ = running.await;
    }
    o.set(|b| {
        b.body = new.clone();
        b.etag = Some("\"v2\"".into());
        b.throttle_bps = None;
    });
    let result = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), cfg(), link()).await;
    match result {
        Ok(session) => match session.run(|_| {}).await {
            Ok(_) => assert_eq!(std::fs::read(&out.0).unwrap(), new.as_ref(), "a changed file was spliced"),
            Err(e) => {
                assert!(!out.0.exists(), "failed ({e}) yet published");
            }
        },
        Err(e) => assert!(!out.0.exists(), "refused ({e}) yet published"),
    }
}
