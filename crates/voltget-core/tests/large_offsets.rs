// SPDX-License-Identifier: AGPL-3.0-only
//! Offsets past 4 GiB, end to end, without downloading 4 GiB.
//!
//! The origin serves a 5 GiB resource whose bytes are computed from their
//! offset (`virtual_len`). The part file is sparse and a resume manifest says
//! the first 5 GiB are already on disk, so the engine asks only for the tail
//! — `Range: bytes=5368709120-…` — writes it at that offset, and finishes the
//! file. What is checked is exactly what 32-bit arithmetic anywhere on the
//! path would break: the range asked for, the offsets written, the bytes
//! there, and the size of the finished file.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::{ResumeManifest, ResumeStore};
use voltget_core::scheduler::ByteRange;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig, WITNESS_BYTES};
use voltget_testserver::{virtual_byte, Behaviour, TestOrigin};

const GIB: u64 = 1024 * 1024 * 1024;

fn iface() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(971),
        ipv6_if_index: 971,
        name: "TestLink".into(),
        description: "synthetic loopback adapter".into(),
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

/// Mark a file sparse, so a 5 GiB file costs only what is written to it.
fn make_sparse(path: &std::path::Path) -> bool {
    std::process::Command::new("fsutil")
        .args(["sparse", "setflag"])
        .arg(path)
        .output()
        .is_ok_and(|o| o.status.success())
}

const TOTAL: u64 = 5 * GIB + 3 * 1024 * 1024 + 123; // odd length: the last range is short
const TAIL: u64 = 5 * GIB;

/// A 5 GiB origin, a sparse part file and a manifest claiming everything
/// before the tail. With `boundary`, the 16 KiB before the tail hold the
/// origin's bytes, as a part that was really downloaded does: a resume
/// compares them with the origin's (B-28, the seam a run resumes from).
/// `None` where the volume cannot make sparse files.
async fn resumed_at_the_tail(tag: &str, boundary: bool) -> Option<(TestOrigin, std::path::PathBuf, std::path::PathBuf, DownloadSession)> {
    let (total, tail_start) = (TOTAL, TAIL);
    let mut b = Behaviour::serving(Vec::<u8>::new());
    b.virtual_len = Some(total);
    let origin = TestOrigin::start(b).await.unwrap();

    let dir = std::env::temp_dir().join(format!("voltget-large-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("huge.bin");
    let part = voltget_core::partial::part_path(&dest);

    // What the origin is, as the engine sees it.
    let cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    let probe = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &dest).unwrap(), cfg.clone(), iface())
        .await
        .unwrap();
    let identity = probe.identity().clone();
    drop(probe);
    assert_eq!(identity.size, total, "the length survives parsing");

    // A sparse part file and a manifest claiming everything before the tail.
    let f = std::fs::File::create(&part).unwrap();
    drop(f);
    if !make_sparse(&part) {
        eprintln!("this volume cannot make sparse files; not writing 5 GiB to find out");
        let _ = std::fs::remove_dir_all(&dir);
        return None;
    }
    std::fs::OpenOptions::new().write(true).open(&part).unwrap().set_len(total).unwrap();
    if boundary {
        use std::io::Write;
        let from = tail_start - WITNESS_BYTES;
        let bytes: Vec<u8> = (from..tail_start).map(virtual_byte).collect();
        let mut f = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
        f.seek(SeekFrom::Start(from)).unwrap();
        f.write_all(&bytes).unwrap();
    }
    let mut m = ResumeManifest::new("large-offsets", origin.file_url(), identity, dest.clone());
    m.committed.insert(ByteRange::new(0, tail_start));
    m.bytes_committed = tail_start;
    ResumeStore::for_destination(&dest).save(&m).await.unwrap();

    // The manifest is made up over a sparse file of zeros: the bytes on disk
    // are not the file's, which a resume now checks (ENG-062) and would start
    // over for. This test is about offsets past 4 GiB, so it says the part is
    // proven, as a caller that compared it would.
    let mut req = DownloadRequest::new(origin.file_url(), &dest).unwrap();
    req.content_proven = true;
    let session = DownloadSession::prepare(req, cfg, iface())
        .await
        .unwrap();
    assert_eq!(session.restored_bytes(), tail_start);
    Some((origin, dir, dest, session))
}

/// Every span the origin sent that starts below the tail, but for the
/// probe's byte at 0.
fn below_the_tail(origin: &TestOrigin) -> Vec<(u64, u64)> {
    origin.stats().spans().iter().filter(|s| s.end > s.start && s.start > 0 && s.start < TAIL).map(|s| (s.start, s.end)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tail_past_four_gibibytes_is_asked_for_written_and_finished_at_its_offset() {
    let (total, tail_start) = (TOTAL, TAIL);
    let Some((origin, dir, dest, session)) = resumed_at_the_tail("tail", true).await else { return };
    let summary = session.run(|_| {}).await.expect("the tail downloads");
    assert_eq!(summary.destination, dest);
    assert_eq!(summary.total_bytes, total);

    // Only the tail crossed the wire, and the witness of the boundary it
    // resumed from: one request starting exactly 16 KiB before 5 GiB, and
    // nothing else below it (the probe's one byte at 0 aside). Body sizes are
    // the origin's own record, so a tail range raced on two connections still
    // counts once per send.
    let below = below_the_tail(&origin);
    assert!(below.iter().all(|(s, _)| *s == tail_start - WITNESS_BYTES), "a range below 5 GiB other than the boundary's witness: {below:?}");
    assert!(below.len() <= 1, "the boundary was witnessed more than once: {below:?}");
    let i = &summary.integrity;
    assert_eq!(i.seam_witness_bytes + i.seam_check_bytes, WITNESS_BYTES, "one 16 KiB comparison of the boundary: {i:?}");
    assert_eq!(i.seam_witnesses + i.seam_checks, 1, "{i:?}");

    // The finished file has the full length and the right bytes where 32-bit
    // offsets would have put them somewhere else.
    let mut f = std::fs::File::open(&dest).unwrap();
    assert_eq!(f.metadata().unwrap().len(), total);
    for at in [tail_start, tail_start + 1, tail_start + 1_048_577, total - 1] {
        f.seek(SeekFrom::Start(at)).unwrap();
        let mut one = [0u8; 1];
        f.read_exact(&mut one).unwrap();
        assert_eq!(one[0], virtual_byte(at), "byte at {at}");
    }
    let mut tail = Vec::new();
    f.seek(SeekFrom::Start(tail_start)).unwrap();
    f.read_to_end(&mut tail).unwrap();
    assert!(tail.iter().enumerate().all(|(i, b)| *b == virtual_byte(tail_start + i as u64)), "every tail byte at its offset");
    drop(f);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same resume over a part whose bytes before the boundary are not the
/// origin's (zeros where its bytes should be) under the same strong ETag: not
/// a one-byte shift, so not damage to patch. The run stops as for two
/// versions, publishes nothing, and asked for nothing below the boundary's
/// one witness: no 5 GiB fetched again by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_over_bytes_that_are_not_the_origins_never_publishes_and_never_refetches_the_whole_part() {
    let Some((origin, dir, dest, session)) = resumed_at_the_tail("wrong", false).await else { return };
    let ran = session.run(|_| {}).await;
    assert!(matches!(ran, Err(voltget_core::error::Error::InconsistentSource(_))), "{ran:?}");
    assert!(!dest.exists(), "nothing published");
    let below = below_the_tail(&origin);
    assert!(below.iter().all(|(s, _)| *s == TAIL - WITNESS_BYTES), "{below:?}");
    let sent: u64 = origin.stats().spans().iter().map(|s| s.end - s.start).sum();
    assert!(sent <= 64 * 1024 * 1024 + 2 * WITNESS_BYTES, "sent {sent}");
    let _ = std::fs::remove_dir_all(&dir);
}
