// SPDX-License-Identifier: AGPL-3.0-only
//! RSS and Atom feeds at the Core (Torrent program S12 row 7): matching items
//! added once (by GUID, info hash or link, across restarts), a conditional
//! GET that costs nothing when unchanged, a failing feed backing off on its
//! own (a 429's Retry-After obeyed) while the others carry on, a passkey in a
//! feed's address or an item's link never kept in the clear, and reading
//! through the proxy. The feeds are served by a small local server.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_app_api::rss::{RssFeedInput, RssItemKind, RssRule};
use voltget_app_api::{CoreConfig, InterfaceSource, ProxyInput, ProxyKind, VoltGetCore};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-trss-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

/// What the server answers for a path: status, headers, body.
type Route = (u16, Vec<(String, String)>, Vec<u8>);

#[derive(Default)]
struct Server {
    routes: HashMap<String, Route>,
    /// Every request: its path (query included) and its If-None-Match.
    seen: Vec<(String, Option<String>)>,
}

async fn serve() -> (SocketAddr, Arc<Mutex<Server>>) {
    let state = Arc::new(Mutex::new(Server::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let st = state.clone();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let st = st.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let inm = head.lines().find_map(|l| l.strip_prefix("If-None-Match: ").or_else(|| l.strip_prefix("if-none-match: ")).map(str::to_string));
                let path = target.split('?').next().unwrap_or("/").to_string();
                let (status, headers, body) = {
                    let mut s = st.lock().unwrap();
                    s.seen.push((target.clone(), inm.clone()));
                    let route = s.routes.get(&path).cloned().unwrap_or((404, Vec::new(), Vec::new()));
                    // An ETag the client already has: 304.
                    let etag = route.1.iter().find(|(k, _)| k == "ETag").map(|(_, v)| v.clone());
                    if route.0 == 200 && etag.is_some() && etag == inm {
                        (304, route.1.clone(), Vec::new())
                    } else {
                        route
                    }
                };
                let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
                for (k, v) in headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                let _ = conn.write_all(out.as_bytes()).await;
                let _ = conn.write_all(&body).await;
            });
        }
    });
    (addr, state)
}

fn route(s: &Arc<Mutex<Server>>, path: &str, status: u16, headers: &[(&str, &str)], body: &[u8]) {
    s.lock().unwrap().routes.insert(path.into(), (status, headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), body.to_vec()));
}

fn rss(items: &[String]) -> Vec<u8> {
    format!("<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>T</title>{}</channel></rss>", items.concat()).into_bytes()
}

fn magnet_item(title: &str, guid: &str, hash: &str) -> String {
    format!("<item><title>{title}</title><guid>{guid}</guid><link>magnet:?xt=urn:btih:{hash}&amp;dn=x</link></item>")
}

/// A synthetic adapter on 127.0.0.1: what the Core's HTTP needs to reach the
/// local servers (the torrent engine needs none).
fn loopback_adapter() -> voltget_core::interfaces::NetInterface {
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
    NetInterface {
        id: InterfaceId::new(912),
        ipv6_if_index: 912,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for S12 tests".into(),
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

fn config(dir: &Path) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    cfg
}

fn feed(name: &str, url: String, rules: Vec<RssRule>) -> RssFeedInput {
    RssFeedInput { name: name.into(), url, every_minutes: 30, enabled: true, auto_download: true, rules, category: None, destination_dir: String::new() }
}

fn rule(word: &str) -> RssRule {
    RssRule { name: format!("has {word}"), contains: vec![word.into()], excludes: vec!["beta".into()], enabled: true }
}

async fn downloads(core: &VoltGetCore) -> usize {
    core.snapshot().await.downloads.len()
}

/// Every file under `root` that holds `secret` in the clear.
fn sweep(root: &Path, secret: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::read(&p).is_ok_and(|b| b.windows(secret.len()).any(|w| w == secret.as_bytes())) {
                hits.push(p);
            }
        }
    }
    hits
}

const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333";

/// RSS-01..03: matching items added once; unchanged costs a 304; a re-posted
/// item (new GUID, same info hash) and one seen before a restart are never
/// added again; a page link is shown, never followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_feeds_matching_items_are_added_once_across_changes_and_restarts() {
    let dir = scratch("once");
    let (addr, srv) = serve().await;
    let items = vec![
        magnet_item("Ubuntu 26.04 Desktop", "g1", H1),
        magnet_item("Ubuntu 26.04 Beta", "g2", H2),
        magnet_item("Something else", "g3", H3),
        "<item><title>Ubuntu news page</title><link>http://example.invalid/news</link></item>".to_string(),
    ];
    route(&srv, "/feed", 200, &[("ETag", "\"v1\"")], &rss(&items));
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let id = core.add_rss_feed(feed("Distros", format!("http://{addr}/feed"), vec![rule("ubuntu")])).await.unwrap();
    let c = core.check_rss_feed(id).await.unwrap();
    assert_eq!((c.items, c.added.len(), c.not_modified), (4, 1, false), "Ubuntu Desktop only (not the beta, not the page): {c:?}");
    assert_eq!(downloads(&core).await, 1);
    let preview = core.rss_preview(id).await.unwrap();
    assert_eq!(preview.len(), 4);
    assert_eq!((preview[0].matched_rule.as_deref(), preview[0].seen), (Some("has ubuntu"), true));
    assert_eq!(preview[1].matched_rule, None, "excluded");
    assert_eq!((preview[3].kind, preview[3].matched_rule.as_deref()), (RssItemKind::Page, None), "a page is never added");

    // Unchanged: a 304, nothing read, nothing added.
    let c = core.check_rss_feed(id).await.unwrap();
    assert!(c.not_modified, "{c:?}");
    assert_eq!(srv.lock().unwrap().seen.last().unwrap().1.as_deref(), Some("\"v1\""), "its ETag was sent back");

    // Changed: the first item re-posted under a new GUID (same info hash),
    // and a new one.
    let mut v2 = items.clone();
    v2.push(magnet_item("Ubuntu 26.04 Desktop (repost)", "g9", H1));
    v2.push(magnet_item("Ubuntu Server 26.04", "g4", "4444444444444444444444444444444444444444"));
    route(&srv, "/feed", 200, &[("ETag", "\"v2\"")], &rss(&v2));
    let c = core.check_rss_feed(id).await.unwrap();
    assert_eq!(c.added.len(), 1, "only the new one: {c:?}");
    assert_eq!(downloads(&core).await, 2);
    core.shutdown().await.unwrap();

    // After a restart, a new ETag and everything again: nothing added twice.
    route(&srv, "/feed", 200, &[("ETag", "\"v3\"")], &rss(&v2));
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let c = core.check_rss_feed(id).await.unwrap();
    assert_eq!((c.added.len(), c.already_seen), (0, 6), "{c:?}");
    assert_eq!(downloads(&core).await, 2);
    core.shutdown().await.unwrap();
}

/// RSS-04/05: a failing feed backs off (a 429's Retry-After obeyed) and says
/// why; another feed carries on; a DOCTYPE is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_feed_backs_off_alone() {
    let dir = scratch("fail");
    let (addr, srv) = serve().await;
    route(&srv, "/bad", 500, &[], b"no");
    route(&srv, "/busy", 429, &[("Retry-After", "7200")], b"later");
    route(&srv, "/bomb", 200, &[], b"<?xml version=\"1.0\"?><!DOCTYPE rss [<!ENTITY a \"aaa\">]><rss><channel><item><title>&a;</title></item></channel></rss>");
    route(&srv, "/good", 200, &[], &rss(&[magnet_item("Ubuntu 26.04 Desktop", "g1", H1)]));
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let ids: Vec<u32> = {
        let mut v = Vec::new();
        for p in ["bad", "busy", "bomb", "good"] {
            v.push(core.add_rss_feed(feed(p, format!("http://{addr}/{p}"), vec![rule("ubuntu")])).await.unwrap());
        }
        v
    };
    let now = 1_800_000_000i64;
    core.rss_tick_at(now).await;
    let feeds = core.rss_feeds().await;
    let get = |id: u32| feeds.iter().find(|f| f.id == id).unwrap().clone();
    let (bad, busy, bomb, good) = (get(ids[0]), get(ids[1]), get(ids[2]), get(ids[3]));
    assert_eq!((bad.failures, bad.next_check_unix), (1, Some(now + 3600)), "twice its interval: {bad:?}");
    assert!(bad.last_error.is_some());
    assert_eq!((busy.failures, busy.next_check_unix), (1, Some(now + 7200)), "as the server asked: {busy:?}");
    assert!(bomb.failures == 1 && bomb.last_error.as_deref().is_some_and(|e| e.contains("DOCTYPE")), "{bomb:?}");
    assert_eq!((good.failures, good.next_check_unix), (0, Some(now + 1800)), "the others carry on: {good:?}");
    assert_eq!(downloads(&core).await, 1);
    // Not due yet: not asked again.
    let asked = srv.lock().unwrap().seen.len();
    core.rss_tick_at(now + 60).await;
    assert_eq!(srv.lock().unwrap().seen.len(), asked, "nothing due");
    // Fixed: due again, it works and its failures are forgotten.
    route(&srv, "/bad", 200, &[], &rss(&[]));
    core.rss_tick_at(now + 3600).await;
    let bad = core.rss_feeds().await.into_iter().find(|f| f.id == ids[0]).unwrap();
    assert_eq!((bad.failures, bad.last_error), (0, None));
    core.shutdown().await.unwrap();
}

/// RSS-06/07: a passkey in the feed's address and in an item's `.torrent`
/// link: the feed is kept sealed and shown hidden, works after a restart; the
/// `.torrent` is fetched and added as its bytes; a private torrent's tracker
/// passkey too: nothing of either is on disk in the clear.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_passkey_in_a_feed_or_its_links_is_never_kept_in_the_clear() {
    let dir = scratch("secret");
    let (addr, srv) = serve().await;
    const FEED_KEY: &str = "f00dfeedf00dfeedf00dfeed";
    const ITEM_KEY: &str = "beefcafebeefcafebeefcafe";
    const TRACKER_KEY: &str = "0badc0de0badc0de0badc0de";
    let data = dir.0.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("p.bin"), vec![5u8; 70_000]).unwrap();
    // Written directly: VoltGet's own creator never writes a passkey tracker.
    let content = std::fs::read(data.join("p.bin")).unwrap();
    let made = voltget_torrent::testing::write_v1_with("p.bin", &[(vec!["p.bin".to_string()], content.as_slice())], true, &[format!("http://{addr}/announce/{TRACKER_KEY}")], true);
    route(&srv, "/dl.torrent", 200, &[], &made);
    let item = format!("<item><title>Private Ubuntu</title><guid>p1</guid><enclosure url=\"http://{addr}/dl.torrent?passkey={ITEM_KEY}\" type=\"application/x-bittorrent\"/></item>");
    route(&srv, "/rss.php", 200, &[], &rss(&[item]));
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let id = core.add_rss_feed(feed("Private", format!("http://{addr}/rss.php?passkey={FEED_KEY}"), vec![rule("ubuntu")])).await.unwrap();
    let view = core.rss_feeds().await.into_iter().find(|f| f.id == id).unwrap();
    assert!(view.secret && !view.display_url.contains(FEED_KEY), "{view:?}");
    let c = core.check_rss_feed(id).await.unwrap();
    assert_eq!(c.added.len(), 1, "{c:?}");
    let job = core.get_download(c.added[0]).await.unwrap();
    assert!(job.torrent.is_some(), "added as the torrent's bytes");
    assert!(srv.lock().unwrap().seen.iter().any(|(p, _)| p.contains(ITEM_KEY)), "the .torrent was asked for with its passkey");
    core.shutdown().await.unwrap();
    for key in [FEED_KEY, ITEM_KEY, TRACKER_KEY] {
        assert!(sweep(&dir.0.join("state"), key).is_empty(), "{key} on disk in the clear");
    }
    // After a restart the sealed address is opened and used.
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let before = srv.lock().unwrap().seen.len();
    let c = core.check_rss_feed(id).await.unwrap();
    assert_eq!((c.added.len(), c.already_seen), (0, 1));
    assert!(srv.lock().unwrap().seen[before..].iter().any(|(p, _)| p.contains(FEED_KEY)), "asked with its passkey");
    core.shutdown().await.unwrap();
    for key in [FEED_KEY, ITEM_KEY, TRACKER_KEY] {
        assert!(sweep(&dir.0.join("state"), key).is_empty(), "{key} on disk in the clear");
    }
}

/// RSS-08: with a proxy, a feed is read through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_feed_is_read_through_the_proxy() {
    let dir = scratch("proxy");
    let (addr, srv) = serve().await;
    route(&srv, "/feed", 200, &[], &rss(&[magnet_item("Ubuntu 26.04 Desktop", "g1", H1)]));
    let proxy = voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Socks5, None).await.unwrap();
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    core.set_proxy(Some(ProxyInput { kind: ProxyKind::Socks5, host: "127.0.0.1".into(), port: proxy.port(), username: None, password: None, windows_sign_in: false, plain_http_via_get: false })).await.unwrap();
    let id = core.add_rss_feed(feed("Proxied", format!("http://{addr}/feed"), vec![rule("ubuntu")])).await.unwrap();
    let c = core.check_rss_feed(id).await.unwrap();
    assert_eq!(c.added.len(), 1);
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.iter().any(|t| t.contains(&addr.port().to_string())), "read through the proxy: {targets:?}");
    core.shutdown().await.unwrap();
}
