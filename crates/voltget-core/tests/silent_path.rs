// SPDX-License-Identifier: AGPL-3.0-only
//! The download's only path goes silent for a few seconds and comes back
//! (MP3 Phase N, N-NET-05): a Wi-Fi roam, a router restart, a mobile handover.
//!
//! Silence on the only path is not a dead link: nothing else can carry the
//! download, and benching the link ends it. Measured before the fix, a 2 s
//! silence on the only link ended the download in half the runs and 4–15 s
//! silences in most. Here the session must ride the silence out and finish
//! exact, while a silent link beside a delivering one is still benched (the
//! `multilink.rs` silent-link tests, unchanged).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::relay::TcpRelay;
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(9701),
        ipv6_if_index: 9701,
        name: "LinkA".into(),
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

/// One 64 MiB download at 100 MB/s through a relay that goes silent for
/// `silence` a second after it starts. Returns the longest gap between
/// commits.
///
/// Each answer starts 300 ms after its request, as across a long path, so
/// at any moment most requests in flight have had nothing back yet. Those
/// are what a silence counts against the link (a request that has started
/// delivering is not), and here there are always enough of them to have
/// benched it before the fix: 24 of 24 probes ended. Without the delay it
/// took Volt Boost opening connections just as the path went quiet, about
/// one run in two.
async fn through_a_silence(silence: Duration, tag: &str) -> Duration {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * MIB as usize));
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 100_000_000)];
    b.live_link_capacity = true;
    b.response_delay = Some(Duration::from_millis(300));
    let origin = TestOrigin::start(b).await.unwrap();
    let relay = Arc::new(TcpRelay::start(origin.addr()).await.unwrap());
    let url = format!("http://127.0.0.1:{}/file", relay.addr.port());

    let out = TempFile(std::env::temp_dir().join(format!("voltget-silent-{tag}-{}.bin", std::process::id())));
    let cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    let req = DownloadRequest::new(&url, &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, link()).await.unwrap();

    // (last commit, bytes then, longest gap, silenced)
    let commits: Arc<Mutex<(Instant, u64, Duration, bool)>> = Arc::new(Mutex::new((Instant::now(), 0, Duration::ZERO, false)));
    let cut = tokio::spawn({
        let (quiet, seen) = (relay.clone(), commits.clone());
        async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            quiet.silence(silence);
            seen.lock().unwrap().3 = true;
        }
    });
    let seen = commits.clone();
    let result = tokio::time::timeout(
        silence + Duration::from_secs(120),
        session.run(move |s| {
            let mut c = seen.lock().unwrap();
            if s.committed_bytes > c.1 {
                let now = Instant::now();
                c.2 = c.2.max(now - c.0);
                (c.0, c.1) = (now, s.committed_bytes);
            }
        }),
    )
    .await
    .expect("the download ends");
    cut.await.unwrap();
    let (_, _, longest, silenced) = *commits.lock().unwrap();
    assert!(silenced, "{tag}: the path went silent");
    if let Err(e) = result {
        panic!("{tag}: a {silence:?} silence on the only path ended the download: {e:?}");
    }
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "{tag}: exact file");
    // The silence was real: nothing was committed through it.
    assert!(longest >= silence - Duration::from_millis(500), "{tag}: longest gap {longest:?} for a {silence:?} silence");
    longest
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_few_seconds_of_silence_on_the_only_path_does_not_end_the_download() {
    for secs in [2u64, 6] {
        let gap = through_a_silence(Duration::from_secs(secs), &format!("s{secs}")).await;
        println!("{secs} s silence: longest gap between commits {gap:?}");
    }
}
