// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-076: an IDM download list (`.ef2`) imported through the Core: every
//! address, with its referer where the list has one, its file name and
//! User-Agent; nothing starts; saved logins and cookies only when asked, and
//! then sealed. The sample is written here in IDM's format; an export from
//! the owner's own IDM is the external acceptance, pending.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-idm-import-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(969),
        ipv6_if_index: 969,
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

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.schedule_ticks = false;
    VoltGetCore::start(cfg).await.unwrap()
}

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) IDM-imported";

/// An IDM list as IDM writes it (CRLF, ANSI), for `origin`.
fn list(origin: &TestOrigin) -> Vec<u8> {
    let file = origin.file_url();
    format!(
        "<\r\n{file}?a\r\nreferer: https://www.example/downloads\r\nUser-Agent: {UA}\r\nfilename: first.bin\r\n>\r\n\
         <\r\n{file}?b\r\ncookie: sid=COOKIESECRET\r\nusername: ana\r\npassword: PWSECRET\r\n>\r\n\
         <\r\n{file}?c\r\nreferer: https://www.example/other?session=REFSESSION\r\n>\r\n\
         <\r\njavascript:alert(1)\r\n>\r\n\
         <\r\n{file}?a\r\n>\r\n"
    )
    .into_bytes()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idm_list_imports_every_address_with_its_referer_and_starts_nothing() {
    let dir = scratch("plain");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(200_000));
    b.require_user_agent = Some(UA.into());
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let bytes = list(&origin);

    let plan = core.plan_import_idm(&bytes).await.unwrap();
    assert_eq!((plan.total_new, plan.already_here, plan.invalid, plan.with_credentials), (3, 1, 1, 1), "{plan:?}");
    assert!(core.list_downloads().await.is_empty(), "a plan adds nothing");
    let shown = serde_json::to_string(&plan).unwrap();
    assert!(!shown.contains("COOKIESECRET") && !shown.contains("PWSECRET") && !shown.contains("REFSESSION"), "{shown}");
    assert!(core.plan_import_idm(b"not an IDM list").await.is_err());

    let report = core.import_idm(&bytes, false).await.unwrap();
    assert_eq!((report.created.len(), report.already_here, report.invalid), (3, 1, 1));
    tokio::time::sleep(Duration::from_millis(300)).await;
    for d in core.list_downloads().await {
        assert_ne!(d.state, DownloadState::Downloading, "nothing starts by itself");
    }
    // Imported again: all already here.
    assert_eq!(core.import_idm(&bytes, false).await.unwrap().created.len(), 0);

    let first = report.created[0];
    assert!(core.get_download(first).await.unwrap().summary.destination.ends_with("first.bin"), "its file name");

    // An imported address is trusted no more than a web page's: one that
    // points at this computer is refused, import or not.
    core.start_download(first).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let refused = loop {
        let s = core.get_download(first).await.unwrap().summary;
        if s.state == DownloadState::Failed {
            break s;
        }
        assert_ne!(s.state, DownloadState::Completed, "an imported address reached this computer");
        assert!(Instant::now() < deadline, "never settled: {s:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert_eq!(refused.error.map(|e| e.code), Some(voltget_app_api::ErrorCode::BlockedDestination));
    assert!(origin.stats().requests().is_empty(), "nothing was sent to it");

    // In the store: the referers and the User-Agent, and no credential
    // (none was asked for).
    core.shutdown().await.unwrap();
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(store.contains("https://www.example/downloads"), "the referer is kept");
    assert!(store.contains("https://www.example/other?session=REFSESSION"), "a referer is sent as the list has it");
    assert!(store.contains(UA), "the User-Agent is kept");
    for secret in ["COOKIESECRET", "PWSECRET", "sealed_cookie"] {
        assert!(!store.contains(secret), "{secret} without being asked");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saved_logins_and_cookies_come_only_when_asked_and_sealed() {
    let dir = scratch("creds");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1000))).await.unwrap();
    let core = start(&dir.0).await;
    let report = core.import_idm(&list(&origin), true).await.unwrap();
    assert_eq!(report.created.len(), 3);
    core.shutdown().await.unwrap();
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(store.contains("sealed_cookie"), "the cookie is kept, sealed");
    for secret in ["COOKIESECRET", "PWSECRET"] {
        assert!(!store.contains(secret), "{secret} in plaintext");
    }
}
