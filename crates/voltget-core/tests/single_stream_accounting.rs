// SPDX-License-Identifier: AGPL-3.0-only
//! A download on one stream (an origin without ranges, FTP) reports what it
//! received in its finished summary as a segmented download does: useful and
//! received bytes of this attempt, equal to its per-adapter and per-source
//! credit. The progress readings already did; the summary said 0, so the
//! app's data quotas missed what arrived after the last reading, and Volt
//! Boost's diagnostics showed a finished stream as having moved nothing.
//! Found by `proof_session_properties.rs` (seed 3).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::ftp::{FtpBehaviour, TestFtp};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(991),
        ipv6_if_index: 991,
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
        let p = std::env::temp_dir().join(format!("voltget-stream-acct-{tag}-{}", std::process::id()));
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

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() }
}

/// The summary's wire counts are this attempt's bytes, and agree with its credit.
fn assert_counted(s: &DownloadSummary, this_attempt: u64) {
    let w = s.boost.wire;
    assert_eq!(w.useful_bytes, this_attempt, "useful bytes of a finished stream: {w:?}");
    assert_eq!(w.received_bytes, this_attempt, "received bytes of a finished stream: {w:?}");
    assert_eq!(s.per_interface_bytes.values().sum::<u64>(), this_attempt);
    assert_eq!(s.per_source_bytes.values().sum::<u64>(), this_attempt);
}

#[tokio::test]
async fn a_finished_download_from_an_origin_without_ranges_reports_what_it_received() {
    let body = Behaviour::pseudo_random(3 * 1024 * 1024 + 17);
    let mut b = Behaviour::serving(body.clone());
    b.support_ranges = false;
    b.advertise_accept_ranges = false;
    b.throttle_bps = Some(20_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = Out::new("http");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let summary = DownloadSession::prepare(req, cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    assert_counted(&summary, body.len() as u64);
}

#[tokio::test]
async fn a_finished_ftp_download_reports_this_attempts_bytes_after_a_resume() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024 + 5);
    let mut fb = FtpBehaviour::serving("/f.bin", body.clone());
    // The first data connection drops part way, so the second attempt resumes with REST.
    fb.drop_first_after = Some(700_000);
    fb.throttle_bps = Some(20_000_000);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), fb).await.unwrap();
    let url = ftp.url("ftp", "/f.bin", None).replace("localhost", "127.0.0.1");
    let out = Out::new("ftp");
    let mut restored = 0;
    let mut summary = None;
    for _ in 0..3 {
        let session = DownloadSession::prepare(DownloadRequest::new(&url, &out.0).unwrap(), cfg(), link()).await.unwrap();
        restored = session.restored_bytes();
        if let Ok(s) = session.run(|_| {}).await {
            summary = Some(s);
            break;
        }
    }
    let summary = summary.expect("the FTP download finished within three attempts");
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    assert_counted(&summary, body.len() as u64 - restored);
}
