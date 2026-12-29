// SPDX-License-Identifier: AGPL-3.0-only
//! Long-run resource checks on the Core alone: rounds of downloads, each
//! forgotten afterwards, with the process's handle count after every round.
//! What the desktop app's soak (test-support/app-qa) sees, minus the shell and
//! the webview, so a growth there can be placed on one side or the other.
//!
//!   cargo test -p voltget-app-api --test soak -- --ignored --nocapture
//!
//! `VOLTGET_SOAK_ROUNDS` sets the number of rounds (default 40).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(941),
        ipv6_if_index: 941,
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

// Linux: the nearest /proc/self counterparts (voltget_testserver::proc_stats).
#[cfg(not(windows))]
use voltget_testserver::proc_stats;
#[cfg(not(windows))]
fn private_bytes() -> u64 {
    proc_stats::private_bytes()
}
#[cfg(not(windows))]
fn bytes_written() -> u64 {
    proc_stats::io_bytes().1
}
#[cfg(not(windows))]
fn handles() -> u32 {
    proc_stats::handles()
}

/// Private bytes: memory this process alone owns, the number that grows when
/// something is kept that should not be.
#[cfg(windows)]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    let mut pmc: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    pmc.cb = size;
    // SAFETY: `pmc` is sized and `cb` set as the API requires; the EX layout
    // begins with the plain one.
    let ok = unsafe {
        GetProcessMemoryInfo(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    };
    if ok != 0 { pmc.PrivateUsage as u64 } else { 0 }
}

/// Bytes this process has written through I/O calls (`WriteTransferCount`).
/// Over the bytes of the files downloaded meanwhile: write amplification
/// (N-RES-06), the resume journal and manifests included.
#[cfg(windows)]
fn bytes_written() -> u64 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};
    // SAFETY: a zeroed plain-data out-struct for the current process.
    unsafe {
        let mut c: IO_COUNTERS = std::mem::zeroed();
        if GetProcessIoCounters(GetCurrentProcess(), &mut c) == 0 {
            return 0;
        }
        c.WriteTransferCount
    }
}

#[cfg(windows)]
fn handles() -> u32 {
    let mut n = 0u32;
    // SAFETY: an out-parameter on the current process's pseudo handle.
    unsafe {
        windows_sys::Win32::System::Threading::GetProcessHandleCount(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            &mut n,
        )
    };
    n
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "long-run: cargo test -p voltget-app-api --test soak -- --ignored --nocapture"]
async fn rounds_of_downloads_leave_no_handles_behind() {
    let rounds: usize = std::env::var("VOLTGET_SOAK_ROUNDS").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
    let dir = std::env::temp_dir().join(format!("voltget-soak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    let core = VoltGetCore::start(cfg).await.unwrap();

    // The desktop soak's file: 32 MiB, 4 MiB/s per connection.
    let body = Behaviour::pseudo_random(32 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(4 * 1024 * 1024);

    let mut seen = Vec::new();
    let mut memory = Vec::new();
    for round in 1..=rounds {
        let started = Instant::now();
        let written = bytes_written();
        // A fresh origin each round: the test server keeps a record of every
        // response it served, which would otherwise be counted as the Core's.
        let origin = TestOrigin::start(b.clone()).await.unwrap();
        let folder: PathBuf = dir.join("downloads").join(round.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let mut ids = Vec::new();
        for _ in 0..10 {
            let req = CreateDownloadRequest::new(origin.file_url(), folder.to_string_lossy());
            ids.push(core.create_download(req).await.unwrap());
        }
        for id in &ids {
            let deadline = Instant::now() + Duration::from_secs(300);
            loop {
                let s = core.get_download(*id).await.unwrap().summary;
                if s.state == DownloadState::Completed {
                    break;
                }
                assert!(!matches!(s.state, DownloadState::Failed | DownloadState::Cancelled), "round {round}: {:?} {:?}", s.state, s.error);
                assert!(Instant::now() < deadline, "round {round}: stuck in {:?}", s.state);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let written = bytes_written() - written;
        core.remove_completed().await.unwrap();
        drop(origin);
        let _ = std::fs::remove_dir_all(&folder);
        tokio::time::sleep(Duration::from_secs(3)).await;
        let h = handles();
        let file_bytes = 10 * body.len() as u64;
        eprintln!(
            "round {round:>3}: {:>5.1}s, handles {h}, private {:.1} MiB, written {:.1} MiB / files {:.1} MiB = {:.4}",
            started.elapsed().as_secs_f64(),
            private_bytes() as f64 / 1048576.0,
            written as f64 / 1048576.0,
            file_bytes as f64 / 1048576.0,
            written as f64 / file_bytes as f64
        );
        seen.push(h);
        memory.push(private_bytes());
    }
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    // Level after warm-up against the end: pools and caches fill early, a leak
    // keeps going.
    let warm = seen[seen.len() / 4];
    let last = *seen.last().unwrap();
    eprintln!("handles after a quarter {warm}, at the end {last}");
    let mib = |b: u64| b as f64 / 1048576.0;
    eprintln!(
        "private after a quarter {:.1} MiB, at the end {:.1} MiB",
        mib(memory[memory.len() / 4]),
        mib(*memory.last().unwrap())
    );
    assert!(
        last <= warm + 64,
        "handles kept growing: {warm} after {} rounds, {last} after {rounds}",
        rounds / 4
    );
}

/// The A+B systems under a long mixed load: 300 watched addresses looked at
/// again and again, quotas counting every byte, and HTTP and FTP downloads
/// together, round after round. Handles must level off and nothing may fail.
///
///   VOLTGET_SOAK_ROUNDS=30 cargo test -p voltget-app-api --test soak mixed -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "long-run: cargo test -p voltget-app-api --test soak -- --ignored --nocapture"]
async fn a_mixed_workload_with_watches_and_quotas_stays_level() {
    use voltget_app_api::{QuotaInput, QuotaPeriod, QuotaScope, RetryTiming, VersionPolicy, WatchInput};
    use voltget_testserver::ftp::{FtpBehaviour, TestFtp};
    let rounds: usize = std::env::var("VOLTGET_SOAK_ROUNDS").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
    // To find which part keeps something: VOLTGET_SOAK_SKIP=ftp,looks,quota,watches
    let skip = std::env::var("VOLTGET_SOAK_SKIP").unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("voltget-soak-mixed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(200), cap: Duration::from_secs(2), tick: Duration::from_millis(200) };
    cfg.network_probe = Some(std::sync::Arc::new(|| true));
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.add_quota(QuotaInput { scope: QuotaScope::All, period: QuotaPeriod::Monthly(1), limit_bytes: 1 << 40, enabled: !skip.contains("quota"), action: Default::default(), warn_percent: None }).await.unwrap();

    // What the watches look at: small, strongly validated, never changing.
    let watched = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let wdir = dir.join("downloads").join("watched");
    std::fs::create_dir_all(&wdir).unwrap();
    let mut watch_ids = Vec::new();
    let watch_count = if skip.contains("watches") { 0 } else { 300 };
    for i in 0..watch_count {
        let id = core
            .add_watch(WatchInput {
                url: format!("{}?w={i}", watched.file_url()),
                folder: Some(wdir.to_string_lossy().into_owned()),
                file_name: Some(format!("w{i}.bin")),
                every_minutes: 5,
                policy: VersionPolicy::KeepLast(2),
                queue: None,
                enabled: true,
            })
            .await
            .unwrap();
        watch_ids.push(id);
    }
    // Every first version, before the rounds.
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let w = core.watches().await;
        if w.iter().all(|w| w.versions.len() == 1 && w.pending.is_none()) {
            break;
        }
        assert!(Instant::now() < deadline, "first versions: {} of 300", w.iter().filter(|w| w.versions.len() == 1).count());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    core.remove_completed().await.unwrap();

    let body = Behaviour::pseudo_random(8 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(4 * 1024 * 1024);
    let mut seen = Vec::new();
    let mut memory = Vec::new();
    for round in 1..=rounds {
        let started = Instant::now();
        let origin = TestOrigin::start(b.clone()).await.unwrap();
        let ftp = TestFtp::start(FtpBehaviour::serving("/r.bin", Behaviour::pseudo_random(2 * 1024 * 1024).to_vec())).await.unwrap();
        let folder: PathBuf = dir.join("downloads").join(round.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let mut ids = Vec::new();
        for _ in 0..5 {
            ids.push(core.create_download(CreateDownloadRequest::new(origin.file_url(), folder.to_string_lossy())).await.unwrap());
        }
        if !skip.contains("ftp") {
            ids.push(core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/r.bin", None), folder.to_string_lossy())).await.unwrap());
        }
        // Fifty watches look again this round; the file has not changed.
        let looks = if skip.contains("looks") { 0 } else { 50 };
        for id in watch_ids.iter().skip((round * 50) % 300).take(looks) {
            let _ = core.check_watch_now(*id).await;
        }
        for id in &ids {
            let deadline = Instant::now() + Duration::from_secs(300);
            loop {
                let s = core.get_download(*id).await.unwrap().summary;
                if s.state == DownloadState::Completed {
                    break;
                }
                assert!(!matches!(s.state, DownloadState::Failed | DownloadState::Cancelled), "round {round}: {:?} {:?}", s.state, s.error);
                assert!(Instant::now() < deadline, "round {round}: stuck in {:?}", s.state);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        core.remove_completed().await.unwrap();
        drop(origin);
        drop(ftp);
        let _ = std::fs::remove_dir_all(&folder);
        tokio::time::sleep(Duration::from_secs(3)).await;
        let h = handles();
        let w = core.watches().await;
        let failed = w.iter().filter(|w| matches!(w.last_result, Some(voltget_app_api::WatchResult::Failed(_)))).count();
        let versions: usize = w.iter().map(|w| w.versions.len()).sum();
        let used = core.quotas().await[0].used_bytes;
        eprintln!(
            "round {round:>3}: {:>5.1}s, handles {h}, private {:.1} MiB, watches {} ({} failed looks, {versions} versions), quota counted {:.1} MiB",
            started.elapsed().as_secs_f64(),
            private_bytes() as f64 / 1048576.0,
            w.len(),
            failed,
            used as f64 / 1048576.0
        );
        assert_eq!(failed, 0, "a look failed");
        assert_eq!(versions, watch_count, "an unchanged file fetched a new version");
        seen.push(h);
        memory.push(private_bytes());
    }
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let warm = seen[seen.len() / 4];
    let last = *seen.last().unwrap();
    let (mem_warm, mem_last) = (memory[memory.len() / 4] as f64 / 1048576.0, *memory.last().unwrap() as f64 / 1048576.0);
    eprintln!("handles after a quarter {warm}, at the end {last}; private {mem_warm:.1} → {mem_last:.1} MiB");
    // Tighter than the plain soak's: this one first passed with a test FTP
    // server left listening every round (+1 handle, +2 MiB a round).
    assert!(last <= warm + 16, "handles kept growing: {warm} → {last}");
    assert!(mem_last <= mem_warm + 16.0, "private memory kept growing: {mem_warm:.1} → {mem_last:.1} MiB");
}

/// N-END-02: every protocol together for hours. Each round: five throttled
/// HTTP/1.1 downloads and one FTP, HTTPS over HTTP/2 and over HTTP/3, an HLS
/// VOD stream, a torrent from a local seed (new content each round), the
/// HTTP/2 file exported to a fake S3 bucket, fifty of 300 watches looked at
/// again, and a quota counting it all. Every file is checked byte for byte
/// and every protocol must really have been used; nothing may fail, and
/// handles and private memory must level off.
///
///   VOLTGET_SOAK_MINUTES=480 cargo test -p voltget-app-api --test soak every_protocol -- --ignored --nocapture
///
/// The HTTPS origins are started again every 250 rounds (about 20 minutes),
/// not every round: a test origin keeps a record of every response it
/// serves, and each new one adds a certificate to the test trust list that
/// every download reads, so either would grow on the test's side and be
/// counted against the Core.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "long-run: VOLTGET_SOAK_MINUTES=480 cargo test -p voltget-app-api --test soak every_protocol -- --ignored --nocapture"]
async fn every_protocol_for_hours_stays_level() {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use bytes::Bytes;
    use voltget_app_api::cloud::{CloudDestinationInput, CloudSecretInput, ExportState};
    use voltget_app_api::{MediaKind, MediaQuality, MediaRequest, QuotaInput, QuotaPeriod, QuotaScope, RetryTiming, TorrentRequest, VersionPolicy, WatchInput};
    use voltget_cloud::testing::{self, FakeCloud};
    use voltget_cloud::{Conflict, Target};
    use voltget_testserver::ftp::{FtpBehaviour, TestFtp};
    use voltget_testserver::Route;
    use voltget_torrent::testing::{make_torrent, seed_with, SeedOptions};
    use voltget_torrent::TorrentInfo;

    let minutes: u64 = std::env::var("VOLTGET_SOAK_MINUTES").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
    let until = Instant::now() + Duration::from_secs(minutes * 60);
    let dir = std::env::temp_dir().join(format!("voltget-soak-every-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();

    // The torrent seed: one peer address for the Core's life, the seeder
    // started again on it with new content each round.
    let seed_root = dir.join("seed");
    let first = make_torrent(&seed_root.join("0"), "t0", &[("t.bin", Behaviour::pseudo_random(1 << 20).to_vec())]).await.unwrap();
    let mut seeder = seed_with(first.bytes.clone(), &first.data_dir, SeedOptions::default()).await.unwrap();
    let port = seeder.addr.port();

    let fake = Arc::new(FakeCloud::new());
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(200), cap: Duration::from_secs(2), tick: Duration::from_millis(200) };
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.cloud_transport = Some(fake.clone());
    cfg.cloud_endpoints = Some(testing::endpoints());
    cfg.cloud_chunk_override = Some(320 * 1024);
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![seeder.addr];
    cfg.torrent.metadata_timeout = Duration::from_secs(30);
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_http3(true).await.unwrap();
    core.add_quota(QuotaInput { scope: QuotaScope::All, period: QuotaPeriod::Monthly(1), limit_bytes: 1 << 50, enabled: true, action: Default::default(), warn_percent: None }).await.unwrap();
    let bucket = core
        .add_cloud_destination(
            None,
            CloudDestinationInput {
                label: "Bucket".into(),
                conflict: Conflict::KeepBoth,
                target: Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports".into(), path_style: true },
            },
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();

    // 300 watches, as in the mixed soak.
    let watched = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let wdir = dir.join("downloads").join("watched");
    std::fs::create_dir_all(&wdir).unwrap();
    let mut watch_ids = Vec::new();
    for i in 0..300 {
        let id = core
            .add_watch(WatchInput {
                url: format!("{}?w={i}", watched.file_url()),
                folder: Some(wdir.to_string_lossy().into_owned()),
                file_name: Some(format!("w{i}.bin")),
                every_minutes: 5,
                policy: VersionPolicy::KeepLast(2),
                queue: None,
                enabled: true,
            })
            .await
            .unwrap();
        watch_ids.push(id);
    }
    let deadline = Instant::now() + Duration::from_secs(600);
    while !core.watches().await.iter().all(|w| w.versions.len() == 1 && w.pending.is_none()) {
        assert!(Instant::now() < deadline, "first versions of the watches");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    core.remove_completed().await.unwrap();

    // HLS: sixteen TS segments of ten packets, served whole.
    let ts = |tag: u8| -> Vec<u8> {
        let mut v = Vec::with_capacity(10 * 188);
        for p in 0..10usize {
            v.push(0x47);
            v.extend((1..188).map(|i| tag.wrapping_mul(31).wrapping_add((p * 7 + i) as u8)));
        }
        v
    };
    let segments: Vec<Vec<u8>> = (1..=16).map(ts).collect();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 1..=16 {
        playlist.push_str(&format!("#EXTINF:2,\ns{i}.ts\n"));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    let mut routes = vec![Route::new("/u/v.m3u8", "application/vnd.apple.mpegurl", playlist)];
    routes.extend(segments.iter().enumerate().map(|(i, s)| Route::new(format!("/u/s{}.ts", i + 1), "video/mp2t", s.clone())));
    let mut hls_b = Behaviour::serving(Bytes::new());
    hls_b.routes = routes;

    let http_body = Behaviour::pseudo_random(8 * 1024 * 1024);
    let mut http_b = Behaviour::serving(http_body.clone());
    http_b.throttle_bps = Some(4 * 1024 * 1024);
    let tls_body = Behaviour::pseudo_random(8 * 1024 * 1024);
    let new_tls = || async {
        let (h2, ca2) = TestOrigin::start_tls(Behaviour::serving(tls_body.clone())).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca2);
        let (h3, ca3) = TestOrigin::start_tls_h3(Behaviour::serving(tls_body.clone())).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca3);
        (h2, h3)
    };
    let (mut h2, mut h3) = new_tls().await;

    let started_all = Instant::now();
    let (mut seen, mut memory) = (Vec::new(), Vec::new());
    let mut round = 0usize;
    while Instant::now() < until {
        round += 1;
        let started = Instant::now();
        if round % 250 == 0 {
            (h2, h3) = new_tls().await;
        }
        let h3_before = h3.stats().h3_connections.load(Ordering::Relaxed);
        let origin = TestOrigin::start(http_b.clone()).await.unwrap();
        let ftp_body = Behaviour::pseudo_random(2 * 1024 * 1024);
        let ftp = TestFtp::start(FtpBehaviour::serving("/r.bin", ftp_body.to_vec())).await.unwrap();
        let hls = TestOrigin::start(hls_b.clone()).await.unwrap();
        // New torrent content, seeded on the same port.
        let content: Vec<u8> = Behaviour::pseudo_random(2 << 20).iter().map(|b| b.wrapping_add(round as u8)).collect();
        let made = make_torrent(&seed_root.join(round.to_string()), &format!("t{round}"), &[("t.bin", content.clone())]).await.unwrap();
        seeder.session.stop().await;
        seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { port, upload_bps: None }).await.unwrap();
        let info = TorrentInfo::from_bytes(&made.bytes).unwrap();

        let folder: PathBuf = dir.join("downloads").join(round.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let at = |url: String, name: &str| {
            let mut r = CreateDownloadRequest::new(url, folder.to_string_lossy());
            r.file_name = Some(name.into());
            r
        };
        let mut plain = Vec::new();
        for i in 0..5 {
            plain.push(core.create_download(at(origin.file_url(), &format!("h1-{i}.bin"))).await.unwrap());
        }
        let ftp_id = core.create_download(at(ftp.url("ftp", "/r.bin", None), "ftp.bin")).await.unwrap();
        let h2_id = core.create_download(at(h2.file_url(), "h2.bin")).await.unwrap();
        let h3_id = core.create_download(at(h3.file_url(), "h3.bin")).await.unwrap();
        let hls_id = core
            .create_download(CreateDownloadRequest {
                media: Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best)),
                ..CreateDownloadRequest::new(hls.url("/u/v.m3u8"), folder.to_string_lossy())
            })
            .await
            .unwrap();
        let mut treq = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}&dn={}", info.info_hash, info.name), folder.to_string_lossy());
        treq.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
        let t_id = core.create_download(treq).await.unwrap();
        for id in watch_ids.iter().skip((round * 50) % 300).take(50) {
            let _ = core.check_watch_now(*id).await;
        }

        for id in &plain {
            let s = finished(&core, *id, round, "http/1.1").await;
            assert!(std::fs::read(&s.destination).unwrap() == http_body.as_ref(), "round {round}: http/1.1 bytes");
        }
        let s = finished(&core, ftp_id, round, "ftp").await;
        assert!(std::fs::read(&s.destination).unwrap() == ftp_body.as_ref(), "round {round}: ftp bytes");
        let s = finished(&core, h2_id, round, "h2").await;
        assert!(std::fs::read(&s.destination).unwrap() == tls_body.as_ref(), "round {round}: h2 bytes");
        assert!(h2.stats().h2_connections.load(Ordering::Relaxed) >= 1, "round {round}: HTTP/2 was agreed");
        let s = finished(&core, h3_id, round, "h3").await;
        assert!(std::fs::read(&s.destination).unwrap() == tls_body.as_ref(), "round {round}: h3 bytes");
        assert!(h3.stats().h3_connections.load(Ordering::Relaxed) > h3_before, "round {round}: QUIC was used");
        let s = finished(&core, hls_id, round, "hls").await;
        assert!(std::fs::read(&s.destination).unwrap() == segments.concat(), "round {round}: hls bytes");
        let s = finished(&core, t_id, round, "torrent").await;
        let t_path = PathBuf::from(&s.destination);
        let t_path = if t_path.is_dir() { t_path.join("t.bin") } else { t_path };
        assert!(std::fs::read(&t_path).unwrap() == content, "round {round}: torrent bytes");

        // The HTTP/2 file to the bucket, checked there.
        let seq = core.export_download(h2_id, bucket, false).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        let export = loop {
            let d = core.get_download(h2_id).await.unwrap();
            if let Some(e) = d.summary.exports.iter().find(|e| e.seq == seq && matches!(e.state, ExportState::Completed | ExportState::Failed)) {
                break e.clone();
            }
            assert!(Instant::now() < deadline, "round {round}: export stuck: {:?}", d.summary.exports);
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(export.state, ExportState::Completed, "round {round}: export");
        assert_eq!(export.committed, tls_body.len() as u64, "round {round}: export bytes");
        fake.state.lock().unwrap().files.clear();
        // The origins kept across rounds keep a record of every request;
        // dropped each round, so only the Core's memory is measured.
        for o in [&watched, &h2, &h3] {
            o.stats().forget_records();
        }

        core.remove_completed().await.unwrap();
        drop((origin, ftp, hls));
        let _ = std::fs::remove_dir_all(&folder);
        let _ = std::fs::remove_dir_all(seed_root.join(round.saturating_sub(1).to_string()));
        tokio::time::sleep(Duration::from_secs(2)).await;
        let staging_left = std::fs::read_dir(dir.join("state").join("staging")).map(|d| d.count()).unwrap_or(0);
        let w = core.watches().await;
        let failed = w.iter().filter(|w| matches!(w.last_result, Some(voltget_app_api::WatchResult::Failed(_)))).count();
        let versions: usize = w.iter().map(|w| w.versions.len()).sum();
        let h = handles();
        eprintln!(
            "round {round:>4} at {:>6.0}s: {:>5.1}s, handles {h}, private {:.1} MiB, failed looks {failed}, versions {versions}, staging left {staging_left}, quota {:.0} MiB",
            started_all.elapsed().as_secs_f64(),
            started.elapsed().as_secs_f64(),
            private_bytes() as f64 / 1048576.0,
            core.quotas().await[0].used_bytes as f64 / 1048576.0
        );
        let why: Vec<String> = w
            .iter()
            .filter_map(|w| match &w.last_result {
                Some(voltget_app_api::WatchResult::Failed(e)) => Some(format!("watch {}: {e}", w.id)),
                _ => None,
            })
            .collect();
        assert_eq!(failed, 0, "round {round}: a look failed: {why:?}");
        assert_eq!(versions, 300, "round {round}: an unchanged file fetched a new version");
        assert_eq!(staging_left, 0, "round {round}: media staging left behind");
        seen.push(h);
        memory.push(private_bytes());
    }
    seeder.session.stop().await;
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(round >= 4, "too short to judge: {round} rounds");
    let warm = seen[seen.len() / 4];
    let last = *seen.last().unwrap();
    let (mem_warm, mem_last) = (memory[memory.len() / 4] as f64 / 1048576.0, *memory.last().unwrap() as f64 / 1048576.0);
    eprintln!("{round} rounds in {:.0} s; handles after a quarter {warm}, at the end {last}; private {mem_warm:.1} → {mem_last:.1} MiB", started_all.elapsed().as_secs_f64());
    assert!(last <= warm + 16, "handles kept growing: {warm} → {last}");
    assert!(mem_last <= mem_warm + 16.0, "private memory kept growing: {mem_warm:.1} → {mem_last:.1} MiB");
}

/// Wait for a download to complete; any other end fails the round.
async fn finished(core: &VoltGetCore, id: voltget_app_api::DownloadId, round: usize, what: &str) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            return s;
        }
        assert!(!matches!(s.state, DownloadState::Failed | DownloadState::Cancelled), "round {round} {what}: {:?} {:?}", s.state, s.error);
        assert!(Instant::now() < deadline, "round {round} {what}: stuck in {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
