// SPDX-License-Identifier: AGPL-3.0-only
//! A test process that has trusted many local HTTPS origins can still reach
//! every one of them (MP3 Phase N, found by the N-NET-05 benchmark).
//!
//! Every test origin trusts its own self-signed certificate. When they all
//! shared one subject name, path building tried every trusted anchor with
//! that name, and once a process had started about a hundred origins rustls
//! gave up with `MaximumSignatureChecksExceeded`: every later handshake failed
//! and a long benchmark measured TLS errors instead of downloads.
#![cfg(feature = "test-trust-roots")]

use std::path::PathBuf;
use std::sync::Arc;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

/// Well past the hundred that broke the benchmark.
const ORIGINS: usize = 160;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(9601),
        ipv6_if_index: 9601,
        name: "Link".into(),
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

struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn fetch(origin: &TestOrigin, tag: &str) -> voltget_core::Result<Vec<u8>> {
    let out = TempFile(std::env::temp_dir().join(format!("voltget-many-{tag}-{}.bin", std::process::id())));
    let req = DownloadRequest::new(origin.file_url(), &out.0)?;
    let session = DownloadSession::prepare(req, SessionConfig::default(), link()).await?;
    session.run(|_| {}).await?;
    Ok(std::fs::read(&out.0).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_trusted_origin_is_reachable_after_many_were_trusted() {
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut origins = Vec::with_capacity(ORIGINS);
    for _ in 0..ORIGINS {
        let (origin, ca) = TestOrigin::start_tls(Behaviour::serving(body.clone())).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca);
        origins.push(origin);
    }
    for (i, origin) in [(0, &origins[0]), (ORIGINS - 1, &origins[ORIGINS - 1])] {
        let got = fetch(origin, &format!("trusted{i}")).await.unwrap_or_else(|e| panic!("origin {i} of {ORIGINS}: {e:?}"));
        assert_eq!(got, body.as_ref(), "origin {i}: exact file");
    }

    // Trusting many origins trusts nothing more: one whose certificate was
    // never added is still refused.
    let (untrusted, _not_added) = TestOrigin::start_tls(Behaviour::serving(body.clone())).await.unwrap();
    let err = fetch(&untrusted, "untrusted").await.expect_err("an untrusted certificate is refused");
    assert!(format!("{err:?}").contains("certificate"), "refused for its certificate: {err:?}");
}
