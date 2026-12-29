// SPDX-License-Identifier: AGPL-3.0-only
//! The download's cookie jar through the real download path (ENG-039): a
//! cookie set on the way to the file is sent for the file, every range of
//! it; a cookie never goes to another site.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1002),
        ipv6_if_index: 1002,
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
        let p = std::env::temp_dir().join(format!("voltget-jar-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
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
    SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() }
}

async fn download(url: String, tag: &str) -> (Out, voltget_core::Result<voltget_core::session::DownloadSummary>) {
    let out = Out::new(tag);
    let req = DownloadRequest::new(url, &out.0).unwrap();
    let r = match DownloadSession::prepare(req, cfg(), link()).await {
        Ok(s) => s.run(|_| {}).await,
        Err(e) => Err(e),
    };
    (out, r)
}

#[tokio::test]
async fn a_cookie_set_on_the_way_is_sent_for_every_range_of_the_file() {
    let body = Behaviour::pseudo_random(4 * 1024 * 1024 + 9);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(20_000_000);
    // The file answers only with the cookie the sign-in step set.
    b.require_cookie = Some("sid=abc123".into());
    b.routes = vec![Route::redirect("/start", "/file").with_header("Set-Cookie", "sid=abc123; Path=/; HttpOnly")];
    let o = TestOrigin::start(b).await.unwrap();
    let (out, r) = download(o.url("/start"), "set-on-redirect").await;
    let summary = r.expect("the file, with the cookie the redirect set");
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref());
    assert!(summary.boost.requests >= 2, "ranges, each carrying it");
}

#[tokio::test]
async fn a_cookie_never_follows_a_redirect_to_another_site() {
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut target = Behaviour::serving(body.clone());
    // Any request carrying the first site's cookie is refused.
    target.forbid_cookie_containing = Some("sid=".into());
    let target = TestOrigin::start(target).await.unwrap();
    let mut first = Behaviour::serving(Vec::new());
    first.routes = vec![Route::redirect("/start", format!("http://localhost:{}/file", target.addr().port())).with_header("Set-Cookie", "sid=secret; Path=/")];
    let first = TestOrigin::start(first).await.unwrap();
    let (out, r) = download(first.url("/start"), "cross-site").await;
    r.expect("downloaded without the other site's cookie");
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref());
}

/// ENG-039 through a download: a Domain cookie set by `www.` reaches the file
/// on `dl.` (a sibling under the same site), and a host-only cookie set
/// alongside it does not. The names are the test DNS's own, both answered by
/// one loopback origin; the file is served only to exactly `sid=dom`, so a
/// missing Domain cookie or a leaked host-only one is refused.
#[cfg(feature = "test-dns-faults")]
mod subdomains {
    use super::*;
    use voltget_core::net::client::test_dns;

    #[tokio::test]
    async fn a_domain_cookie_reaches_a_sibling_subdomain_and_a_host_only_one_does_not() {
        let body = Behaviour::pseudo_random(1024 * 1024 + 3);
        let mut b = Behaviour::serving(body.clone());
        b.require_cookie = Some("sid=dom".into());
        for host in ["www.shop.voltget.test", "dl.shop.voltget.test"] {
            test_dns::answer_for(host, vec!["127.0.0.1".parse().unwrap()], Duration::from_secs(60));
        }
        let o = TestOrigin::start(b).await.unwrap();
        let port = o.addr().port();
        o.set(|b| {
            b.routes = vec![Route::redirect("/start", format!("http://dl.shop.voltget.test:{port}/file"))
                .with_header("Set-Cookie", "sid=dom; Domain=shop.voltget.test; Path=/")
                .with_header("Set-Cookie", "host=only; Path=/")]
        });
        let (out, r) = download(format!("http://www.shop.voltget.test:{port}/start"), "subdomain").await;
        r.expect("the file on dl., with exactly the Domain cookie");
        assert!(std::fs::read(&out.0).unwrap() == body.as_ref());
    }
}
