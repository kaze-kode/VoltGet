// SPDX-License-Identifier: AGPL-3.0-only
//! Windows Media (MMS) streams as VoltGet downloads, recorded by the real,
//! approved FFmpeg from a test server that speaks MMS over HTTP the way
//! Windows Media Services did. The ASF being served is made by FFmpeg too.
//!
//! The recording tests need `VOLTGET_DEV_HELPERS` (docs/MEDIA-HELPERS.md) and
//! FAIL without it: they are the proof that recording works. The refusals
//! need no helper.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, MediaKind,
    ProxyInput, ProxyKind, QuotaInput, QuotaPeriod, QuotaScope, RetryPolicy, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_helpers::resolve::DevCache;
use voltget_helpers::{HelperKind, HelperSource, Helpers};
use voltget_testserver::mmsh::TestMmsh;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(991),
        ipv6_if_index: 991,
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

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-mms-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path, helpers: Option<Helpers>) -> VoltGetCore {
    start_over(dir, helpers, adapter()).await
}

/// A Core whose only adapter is `iface`: FFmpeg's MMS leaves over it
/// (O-NET-D6), so a server on another address needs an adapter that reaches it.
async fn start_over(dir: &Path, helpers: Option<Helpers>, iface: NetInterface) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![iface]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.helpers = helpers.map(Arc::new);
    let core = VoltGetCore::start(cfg).await.unwrap();
    // One attempt: what is under test is the MMS route, not retries.
    core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    core
}

async fn done(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state.is_terminal() {
            return s;
        }
        assert!(Instant::now() < deadline, "stuck in {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// An ASF file made by the approved FFmpeg: three seconds of test picture
/// and tone in Windows Media codecs.
fn make_asf(dir: &Path) -> Option<(DevCache, Vec<u8>)> {
    let cache = DevCache::required();
    let ffmpeg = cache.candidate(HelperKind::Ffmpeg).expect("FFmpeg in the helper cache");
    let out = dir.join("source.asf");
    let ok = std::process::Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=3:size=160x120:rate=10", "-f", "lavfi", "-i", "sine=duration=3", "-c:v", "wmv2", "-c:a", "wmav2", "-f", "asf"])
        .arg(&out)
        .status()
        .ok()?
        .success();
    assert!(ok, "FFmpeg could not make the test ASF");
    Some((cache, std::fs::read(out).unwrap()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_mms_stream_is_recorded_through_ffmpeg() {
    let dir = scratch("record");
    let Some((cache, asf)) = make_asf(&dir.0) else { return };
    let server = TestMmsh::start(&asf).await.unwrap();
    let core = start(&dir.0, Some(Helpers::new(Box::new(cache), dir.0.join("verify")))).await;
    core.add_quota(QuotaInput { scope: QuotaScope::All, period: QuotaPeriod::Monthly(1), limit_bytes: 1 << 40, enabled: true, action: Default::default(), warn_percent: None })
        .await
        .unwrap();
    for (scheme, name) in [("mmsh", "/live/lecture.wmv"), ("mms", "/live/talk.wmv")] {
        let id = core.create_download(CreateDownloadRequest::new(server.url(scheme, name), "")).await.unwrap();
        assert_eq!(core.get_download(id).await.unwrap().summary.media, Some(MediaKind::Mms), "an MMS address is media");
        let s = done(&core, id).await;
        assert_eq!(s.state, DownloadState::Completed, "{scheme}: {:?}", s.error);
        assert!(s.destination.ends_with(".wmv"), "{}", s.destination);
        let got = std::fs::read(&s.destination).unwrap();
        // A remux, not a byte copy: the same stream, within a few bytes.
        assert!(got.len() as f64 > asf.len() as f64 * 0.9, "{scheme}: recorded {} of {}", got.len(), asf.len());
        assert_eq!(&got[..16], &asf[..16], "an ASF file");
    }
    assert!(server.stats.plays.load(Ordering::Relaxed) >= 2);
    core.shutdown().await.unwrap();
    // FFmpeg fetched it, not VoltGet: a data quota counts it all the same (104).
    let used = core.quotas().await[0].used_bytes;
    assert!(used as f64 > 2.0 * 0.9 * asf.len() as f64, "a quota counted {used} for two recordings of a {} byte stream", asf.len());
}

/// An MMS server cannot send FFmpeg into this computer (O-MED-D4): FFmpeg's
/// HTTP follows redirects on its own, after VoltGet's one check of the
/// address the user gave. A server on this computer's network address
/// answers every request with a redirect to a service on 127.0.0.1, which
/// must never be reached.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_mms_server_cannot_redirect_ffmpeg_into_this_computer() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = scratch("redirect");
    let Some((cache, _)) = make_asf(&dir.0) else { return };
    // A service on this computer that no download may reach.
    let canary = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let canary_port = canary.local_addr().unwrap().port();
    let reached = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let r = reached.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = canary.accept().await {
            r.fetch_add(1, Ordering::Relaxed);
            drop(s);
        }
    });
    // An MMS server at this computer's network address (not a local one to
    // the policy) that redirects every request there.
    // The download leaves over this adapter (O-NET-D6), so the canary on
    // loopback is out of its reach only by the policy, never by the route
    // alone: FFmpeg itself, unpinned, would reach it.
    let lan_adapter = voltget_core::interfaces::enumerate()
        .unwrap()
        .into_iter()
        .find(|i| i.is_usable() && i.ipv4.iter().any(|a| !a.is_loopback()))
        .expect("this test needs one network adapter with an IPv4 address");
    let lan = *lan_adapter.ipv4.iter().find(|a| !a.is_loopback()).unwrap();
    let redirector = tokio::net::TcpListener::bind((lan, 0)).await.unwrap();
    let port = redirector.local_addr().unwrap().port();
    let asked = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let a = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = redirector.accept().await {
            a.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let reply = format!("HTTP/1.0 302 Found\r\nLocation: http://127.0.0.1:{canary_port}/admin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(reply.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    let core = start_over(&dir.0, Some(Helpers::new(Box::new(cache), dir.0.join("verify"))), lan_adapter).await;
    let id = core.create_download(CreateDownloadRequest::new(format!("mmsh://{lan}:{port}/live/show.wmv"), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_ne!(s.state, DownloadState::Completed);
    assert!(asked.load(Ordering::Relaxed) >= 1, "FFmpeg never asked the MMS server");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(reached.load(Ordering::Relaxed), 0, "FFmpeg followed the redirect into this computer");
    core.shutdown().await.unwrap();
}

/// FFmpeg's MMS over HTTP leaves over the download's own adapter, as every
/// other download does (O-NET-D6; the same connection yt-dlp's requests take,
/// O-MED-D5). The download's only adapter is 127.0.0.2; the server records
/// where each connection came from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_mms_stream_leaves_over_the_downloads_own_adapter() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    assert!(std::net::TcpListener::bind("127.0.0.2:0").is_ok(), "this test needs the loopback alias 127.0.0.2");
    let dir = scratch("pinned");
    let Some((cache, _)) = make_asf(&dir.0) else { return };
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let peers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let p = peers.clone();
    tokio::spawn(async move {
        while let Ok((mut s, peer)) = server.accept().await {
            p.lock().unwrap().push(peer.ip());
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                let _ = s.shutdown().await;
            });
        }
    });
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    let mut phone = adapter();
    phone.id = InterfaceId::new(992);
    phone.ipv6_if_index = 992;
    phone.name = "Phone".into();
    phone.ipv4 = vec!["127.0.0.2".parse().unwrap()];
    cfg.interfaces = InterfaceSource::Fixed(vec![phone]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.helpers = Some(Arc::new(Helpers::new(Box::new(cache), dir.0.join("verify"))));
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(format!("mmsh://127.0.0.1:{port}/live/show.wmv"), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_ne!(s.state, DownloadState::Completed);
    let seen = peers.lock().unwrap().clone();
    assert!(!seen.is_empty(), "FFmpeg never reached the server");
    assert!(seen.iter().all(|ip| ip.to_string() == "127.0.0.2"), "a connection left over another adapter: {seen:?}");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn without_ffmpeg_an_mms_stream_is_refused_when_asked_for() {
    let dir = scratch("nohelper");
    let core = start(&dir.0, None).await;
    // Refused with the reason, and nothing is created to fail later.
    let e = core.create_download(CreateDownloadRequest::new("mms://media.example/live/show.asf", "")).await.unwrap_err();
    assert!(e.to_string().contains("FFmpeg") && e.to_string().contains("not set up"), "{e}");
    assert!(core.list_downloads().await.is_empty());
    let status = core.media_helpers().await;
    assert_eq!(status.ffmpeg.status, voltget_app_api::HelperStatus::Missing);
    core.shutdown().await.unwrap();
}

/// A folder the user chose: what is in it runs only if it is an approved
/// build; the choice is kept; a folder that is not a full path is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helper_folder_is_used_only_for_approved_builds() {
    let dir = scratch("folder");
    let core = start(&dir.0, None).await;
    assert!(core.set_helpers_dir(Some("relative\\folder".into())).await.is_err());
    assert!(core.set_helpers_dir(Some(dir.0.join("no-such").to_string_lossy().into_owned())).await.is_err());

    // Something else calling itself ffmpeg.exe: found, not approved.
    let fake = dir.0.join("fake");
    std::fs::create_dir_all(fake.join("bin")).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), fake.join("bin").join(voltget_helpers::HelperKind::Ffmpeg.file().1)).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), fake.join("bin").join(voltget_helpers::HelperKind::Ffprobe.file().1)).unwrap();
    let s = core.set_helpers_dir(Some(fake.to_string_lossy().into_owned())).await.unwrap();
    assert_eq!(s.ffmpeg.status, voltget_app_api::HelperStatus::NotApproved, "{s:?}");
    assert_eq!(s.yt_dlp.status, voltget_app_api::HelperStatus::Missing);
    assert_eq!(s.folder.as_deref(), Some(fake.to_string_lossy().as_ref()));
    let e = core.create_download(CreateDownloadRequest::new("mms://media.example/a.asf", "")).await.unwrap_err();
    assert!(e.to_string().contains("not an approved build"), "{e}");
    assert_eq!(core.snapshot().await.media_helpers.unwrap().ffmpeg.status, voltget_app_api::HelperStatus::NotApproved);

    // The real, approved build, from a folder of the user's choosing.
    {
        let cache = DevCache::required();
        let ffmpeg_dir = cache.candidate(HelperKind::Ffmpeg).unwrap().parent().unwrap().to_path_buf();
        let s = core.set_helpers_dir(Some(ffmpeg_dir.to_string_lossy().into_owned())).await.unwrap();
        assert_eq!(s.ffmpeg.status, voltget_app_api::HelperStatus::Ready, "{s:?}");
        assert!(s.ffmpeg.version.is_some());
    }
    core.shutdown().await.unwrap();

    // Kept across a restart; cleared on request.
    let core = start(&dir.0, None).await;
    assert!(core.settings().await.helpers_dir.is_some());
    let s = core.set_helpers_dir(None).await.unwrap();
    assert_eq!((s.folder, s.ffmpeg.status), (None, voltget_app_api::HelperStatus::Missing));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_mms_stream_never_goes_around_a_configured_proxy() {
    let dir = scratch("proxy");
    // FFmpeg must be there for an MMS download to be accepted at all.
    let cache = DevCache::required();
    let core = start(&dir.0, Some(Helpers::new(Box::new(cache), dir.0.join("verify")))).await;
    core.set_proxy(Some(ProxyInput { kind: ProxyKind::Socks5, host: "127.0.0.1".into(), port: 9, username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    let id = core.create_download(CreateDownloadRequest::new("mmsh://127.0.0.1:1/show.asf", "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Failed);
    assert!(s.error.unwrap().message.contains("proxy"));
    core.shutdown().await.unwrap();
}
