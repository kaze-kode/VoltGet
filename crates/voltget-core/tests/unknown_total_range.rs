// SPDX-License-Identifier: AGPL-3.0-only
//! An origin that answers the probe's `Range: bytes=0-0` with `206` and
//! `Content-Range: bytes 0-0/*`: a range it can serve, of a resource whose
//! complete length it does not state (RFC 9110 §14.4; GitHub's API does this
//! for its JSON). That is a resource of unknown length, downloaded as one
//! stream, not a mismatch (found by the Final Proof Pack's public corpus, g05).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(994),
        ipv6_if_index: 994,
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

#[tokio::test]
async fn a_range_of_a_resource_of_unstated_length_is_downloaded_as_one_stream() {
    for (tag, send_length) in [("length", true), ("chunked", false)] {
        let body = Behaviour::pseudo_random(300 * 1024 + 11);
        let mut b = Behaviour::serving(body.clone());
        b.content_range_override = Some("bytes 0-0/*".into());
        b.send_length = send_length;
        let o = TestOrigin::start(b).await.unwrap();
        let out = Out(std::env::temp_dir().join(format!("voltget-unknown-total-{tag}-{}", std::process::id())));
        let req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
        let cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
        let session = DownloadSession::prepare(req, cfg, link()).await.unwrap_or_else(|e| panic!("{tag}: probe refused it: {e}"));
        let summary = session.run(|_| {}).await.unwrap_or_else(|e| panic!("{tag}: failed: {e}"));
        assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "{tag}");
        assert_eq!(summary.total_bytes, body.len() as u64, "{tag}");
    }
}
