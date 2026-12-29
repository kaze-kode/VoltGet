// SPDX-License-Identifier: AGPL-3.0-only
//! A digest the server states for the file is checked on the finished file
//! before it takes its name (ENG-035): `Repr-Digest`, `Digest`,
//! `x-goog-hash` and, on a whole-body answer, `Content-MD5`. The right one
//! verifies the download and says so; a wrong one fails it as `Integrity`,
//! with the part file kept and nothing under the final name; a header that
//! cannot be read changes nothing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use sha2::Digest as _;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1035),
        ipv6_if_index: 1035,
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
    Out(std::env::temp_dir().join(format!("voltget-server-digest-{tag}-{}.bin", std::process::id())))
}

const LEN: usize = 3 * 1024 * 1024 + 17;

fn body() -> Vec<u8> {
    Behaviour::pseudo_random(LEN).to_vec()
}

fn b64(raw: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(raw)
}

fn sha256(b: &[u8]) -> Vec<u8> {
    sha2::Sha256::digest(b).to_vec()
}

fn md5(b: &[u8]) -> Vec<u8> {
    use md5::Digest as _;
    md5::Md5::digest(b).to_vec()
}

async fn download(b: Behaviour, out: &Out) -> voltget_core::Result<DownloadSummary> {
    let o = TestOrigin::start(b).await.unwrap();
    let req = DownloadRequest::new(o.file_url(), &out.0).unwrap();
    let cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    DownloadSession::prepare(req, cfg, link()).await?.run(|_| {}).await
}

fn serving(headers: &[(&str, String)]) -> Behaviour {
    let mut b = Behaviour::serving(body());
    b.extra_headers = headers.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    b
}

#[tokio::test]
async fn a_repr_digest_that_matches_verifies_the_download() {
    let o = out("repr-ok");
    let want = sha256(&body());
    let s = download(serving(&[("repr-digest", format!("sha-256=:{}:", b64(&want)))]), &o).await.expect("completes");
    assert_eq!(std::fs::read(&o.0).unwrap(), body(), "exact file");
    assert_eq!(s.verified_by.as_deref(), Some("SHA-256 (Repr-Digest)"));
    assert_eq!(s.sha256.as_deref(), Some(hex::encode(&want).as_str()), "the verified SHA-256 is recorded");
}

#[tokio::test]
async fn a_repr_digest_that_does_not_match_fails_and_keeps_the_part() {
    let o = out("repr-bad");
    let mut wrong = sha256(&body());
    wrong[0] ^= 0xff;
    let e = download(serving(&[("repr-digest", format!("sha-256=:{}:", b64(&wrong)))]), &o).await.expect_err("a mismatch must fail");
    assert!(matches!(&e, Error::Integrity(m) if m.contains("Repr-Digest")), "{e:?}");
    assert!(!o.0.exists(), "nothing under the final name");
    let part = voltget_core::partial::part_path(&o.0);
    assert_eq!(std::fs::read(&part).unwrap(), body(), "the part file is kept, whole");
}

#[tokio::test]
async fn an_rfc_3230_md5_and_a_goog_hash_are_checked() {
    let o = out("digest-md5");
    let s = download(serving(&[("digest", format!("MD5={}", b64(&md5(&body()))))]), &o).await.expect("completes");
    assert_eq!(s.verified_by.as_deref(), Some("MD5 (Digest)"));
    assert_eq!(s.sha256, None, "an MD5 says nothing about the SHA-256");

    let o = out("goog-bad");
    let e = download(serving(&[("x-goog-hash", format!("crc32c=AAAAAA==, md5={}", b64(&[7u8; 16])))]), &o).await.expect_err("mismatch");
    assert!(matches!(&e, Error::Integrity(m) if m.contains("x-goog-hash")), "{e:?}");
}

#[tokio::test]
async fn content_md5_is_checked_on_a_whole_body_only() {
    // An origin without ranges answers the probe with the whole file (200):
    // its Content-MD5 is the file's.
    let o = out("cmd5-stream");
    let mut b = serving(&[("content-md5", b64(&[9u8; 16]))]);
    b.support_ranges = false;
    let e = download(b, &o).await.expect_err("a wrong Content-MD5 on a 200 fails");
    assert!(matches!(&e, Error::Integrity(m) if m.contains("Content-MD5")), "{e:?}");

    // On ranges, each 206's Content-MD5 would be its slice's: not read.
    let o = out("cmd5-ranges");
    let s = download(serving(&[("content-md5", b64(&[9u8; 16]))]), &o).await.expect("completes");
    assert_eq!(s.verified_by, None);
}

#[tokio::test]
async fn an_unreadable_digest_changes_nothing() {
    for (i, (k, v)) in [
        ("repr-digest", "sha-256=:%%%:".to_string()),
        ("repr-digest", format!("sha-256=:{}:", b64(&[1u8; 7]))),
        ("digest", "SHA=qvTGHdzF6KLavt4PO0gs2a6pQ00=".to_string()),
        ("content-digest", format!("sha-256=:{}:", b64(&[1u8; 32]))),
    ]
    .into_iter()
    .enumerate()
    {
        let o = out(&format!("unreadable-{i}"));
        let s = download(serving(&[(k, v.clone())]), &o).await.unwrap_or_else(|e| panic!("{k}: {v}: {e:?}"));
        assert_eq!(std::fs::read(&o.0).unwrap(), body(), "{k}");
        assert_eq!(s.verified_by, None, "{k}: {v}");
    }
}
