// SPDX-License-Identifier: AGPL-3.0-only
//! RSS and Atom feeds of torrents (Torrent program S12 row 7).
//!
//! A feed is an address VoltGet reads on a schedule (a conditional GET: the
//! server's `ETag` and `Last-Modified` are sent back, and "not modified" costs
//! nothing). Its items are magnet links and `.torrent` files; anything else
//! (a page link) is shown in the preview and never followed. An item that
//! matches one of the feed's rules is added as a torrent download, once:
//! every item is remembered by every key it has — its GUID, its info hash,
//! its normalised link — so a feed that reorders, renames or re-posts an item
//! never adds it twice, across restarts too. What is remembered is a SHA-256
//! of each key, never the key: a link may carry a passkey.
//!
//! A feed's address may carry a passkey (private trackers): such an address
//! is kept only sealed for the current Windows user (DPAPI), shown with the
//! secret hidden, and a feed whose address cannot be sealed is not added. One
//! whose address cannot be unsealed (another user, another machine) stops and
//! asks for its address again. A `.torrent` named by an item is fetched by
//! VoltGet itself and added as its bytes; its address is never kept.
//!
//! Requests carry the site's saved login (`site_logins`) and go through the
//! proxy, as any download's do. An item link elsewhere than the feed's own
//! origin may never reach this computer or the local network. Documents are
//! read with `quick-xml`, which never expands entities; a DOCTYPE is refused.
//! A feed that fails waits longer each time (its interval doubled per
//! failure, at most a day), or as long as a 429/503 `Retry-After` asks; one
//! feed's failure never stops another.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::{ApiResult, CoreApiError, CoreEvent, CoreState, CreateDownloadRequest, DownloadId, TorrentRequest};

pub const MAX_FEEDS: usize = 100;
pub const MAX_RULES: usize = 50;
pub const MIN_EVERY_MINUTES: u32 = 5;
pub const MAX_EVERY_MINUTES: u32 = 7 * 24 * 60;
/// Items read from one document at most.
pub const MAX_ITEMS: usize = 500;
/// Keys remembered per feed at most (the oldest go first).
pub const MAX_SEEN: usize = 5000;
/// Largest feed document and `.torrent` accepted.
pub const MAX_DOCUMENT: u64 = 4 * 1024 * 1024;
pub const MAX_TORRENT: u64 = 16 * 1024 * 1024;
const MAX_TEXT: usize = 200;
/// The longest a failing feed waits.
const MAX_BACKOFF_SECS: i64 = 24 * 3600;

/// Which items of a feed are added: those whose title holds every word of
/// `contains` and none of `excludes` (letter case aside).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssRule {
    pub name: String,
    #[serde(default)]
    pub contains: Vec<String>,
    #[serde(default)]
    pub excludes: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

impl RssRule {
    pub fn matches(&self, title: &str) -> bool {
        let t = title.to_lowercase();
        self.enabled && self.contains.iter().all(|w| t.contains(&w.to_lowercase())) && !self.excludes.iter().any(|w| t.contains(&w.to_lowercase()))
    }
}

/// A feed as kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssFeed {
    pub id: u32,
    pub name: String,
    /// The address, when it carries nothing that may be a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The address sealed for the current Windows user, when it may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_url: Option<String>,
    /// The address as it may be shown.
    pub display_url: String,
    pub every_minutes: u32,
    pub enabled: bool,
    /// Add what the rules match; otherwise only show it.
    pub auto_download: bool,
    #[serde(default)]
    pub rules: Vec<RssRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default)]
    pub destination_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_check_unix: Option<i64>,
    #[serde(default)]
    pub failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// SHA-256 (hex) of every key of every item seen, oldest first.
    #[serde(default)]
    pub seen: Vec<String>,
}

/// What the user gives for a feed. An empty `url` on an update keeps the
/// address it has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssFeedInput {
    pub name: String,
    #[serde(default)]
    pub url: String,
    pub every_minutes: u32,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub auto_download: bool,
    #[serde(default)]
    pub rules: Vec<RssRule>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub destination_dir: String,
}

/// A feed as shown: never its address, only `display_url`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssFeedView {
    pub id: u32,
    pub name: String,
    pub display_url: String,
    /// Its address carries something that may be a secret (kept sealed).
    pub secret: bool,
    /// Its sealed address could not be opened: give it again.
    pub lost: bool,
    pub every_minutes: u32,
    pub enabled: bool,
    pub auto_download: bool,
    pub rules: Vec<RssRule>,
    pub category: Option<String>,
    pub destination_dir: String,
    pub last_checked_unix: Option<i64>,
    pub next_check_unix: Option<i64>,
    pub failures: u32,
    pub last_error: Option<String>,
}

/// One item of a feed as read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RssItem {
    pub title: String,
    pub guid: Option<String>,
    /// A magnet link, when it names one.
    pub magnet: Option<String>,
    /// A `.torrent` address, when it names one.
    pub torrent_url: Option<String>,
    /// Another link (a page): shown, never followed.
    pub page: Option<String>,
    pub info_hash: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RssItemKind {
    Magnet,
    Torrent,
    /// Not a torrent link: never followed.
    Page,
}

/// An item as the preview shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssItemView {
    pub title: String,
    pub kind: RssItemKind,
    /// Its link with every part that may be a secret hidden.
    pub display_link: String,
    /// The first enabled rule it matches.
    pub matched_rule: Option<String>,
    /// Already seen (added, or passed over) by this feed.
    pub seen: bool,
}

/// What one look at a feed did.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RssCheck {
    /// The server said nothing changed.
    pub not_modified: bool,
    pub items: u32,
    /// Downloads added (or found already there) for matching items.
    pub added: Vec<DownloadId>,
    /// Items seen before.
    pub already_seen: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RssError {
    #[error("a feed needs a name of 1 to {MAX_TEXT} characters")]
    Name,
    #[error("a feed address is an http or https address")]
    Url,
    #[error("a feed is looked at every {MIN_EVERY_MINUTES} minutes to every 7 days")]
    Every,
    #[error("a feed keeps at most {MAX_RULES} rules, each with a name and words of at most {MAX_TEXT} characters")]
    Rules,
    #[error("VoltGet keeps at most {MAX_FEEDS} feeds")]
    TooMany,
    #[error("a feed's folder is a full path that is not a system or Startup folder")]
    Folder,
    #[error("there is no such feed")]
    Unknown,
}

/// Every feed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RssBook {
    #[serde(default)]
    pub feeds: Vec<RssFeed>,
}

impl RssBook {
    pub fn get(&self, id: u32) -> Option<&RssFeed> {
        self.feeds.iter().find(|f| f.id == id)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut RssFeed> {
        self.feeds.iter_mut().find(|f| f.id == id)
    }

    fn next_id(&self) -> u32 {
        self.feeds.iter().map(|f| f.id).max().unwrap_or(0) + 1
    }

    /// Drop what a tampered store broke: feeds with no address at all, rules
    /// beyond the limits, too many remembered keys.
    pub fn repaired(mut self) -> Self {
        self.feeds.retain(|f| f.url.is_some() || f.sealed_url.is_some());
        self.feeds.truncate(MAX_FEEDS);
        for f in &mut self.feeds {
            f.rules.truncate(MAX_RULES);
            f.every_minutes = f.every_minutes.clamp(MIN_EVERY_MINUTES, MAX_EVERY_MINUTES);
            if f.seen.len() > MAX_SEEN {
                let cut = f.seen.len() - MAX_SEEN;
                f.seen.drain(..cut);
            }
        }
        self
    }
}

fn check_input(input: &RssFeedInput, need_url: bool) -> Result<(), RssError> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > MAX_TEXT || name.chars().any(char::is_control) {
        return Err(RssError::Name);
    }
    if need_url || !input.url.trim().is_empty() {
        let ok = url::Url::parse(input.url.trim()).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some());
        if !ok {
            return Err(RssError::Url);
        }
    }
    if !(MIN_EVERY_MINUTES..=MAX_EVERY_MINUTES).contains(&input.every_minutes) {
        return Err(RssError::Every);
    }
    // Empty is the download folder; any other must be one a rule could use
    // (not the Startup folder, a device or a relative path).
    let dir = input.destination_dir.trim();
    if !dir.is_empty() && crate::rules::check_folder(dir).is_err() {
        return Err(RssError::Folder);
    }
    let word_ok = |w: &String| !w.trim().is_empty() && w.chars().count() <= MAX_TEXT;
    if input.rules.len() > MAX_RULES
        || input.rules.iter().any(|r| r.name.trim().is_empty() || r.name.chars().count() > MAX_TEXT || !r.contains.iter().all(word_ok) || !r.excludes.iter().all(word_ok))
    {
        return Err(RssError::Rules);
    }
    Ok(())
}

/// The keys an item is known by: its GUID, its info hash, its normalised
/// link. Hashed: a link may carry a passkey.
pub fn item_keys(feed_id: u32, item: &RssItem) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(g) = item.guid.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        keys.push(format!("guid:{feed_id}:{g}"));
    }
    if let Some(h) = &item.info_hash {
        keys.push(format!("ih:{}", h.to_lowercase()));
    }
    for link in [&item.magnet, &item.torrent_url, &item.page].into_iter().flatten() {
        keys.push(format!("url:{}", normalised(link)));
    }
    keys.into_iter().map(|k| hex::encode(sha2::Sha256::digest(k.as_bytes()))).collect()
}

fn normalised(link: &str) -> String {
    match url::Url::parse(link.trim()) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => link.trim().to_string(),
    }
}

/// How long a feed waits after `failures` failures in a row, or as long as
/// the server asked, if longer.
pub fn backoff_secs(every_minutes: u32, failures: u32, retry_after: Option<u64>) -> i64 {
    let base = i64::from(every_minutes) * 60;
    let doubled = base.saturating_mul(1i64 << failures.min(10)).min(MAX_BACKOFF_SECS).max(base);
    doubled.max(retry_after.map_or(0, |s| i64::try_from(s).unwrap_or(MAX_BACKOFF_SECS).min(MAX_BACKOFF_SECS)))
}

/// Read an RSS 2.0 or Atom document's items. A DOCTYPE is refused; entities
/// are never expanded.
pub fn parse_feed(text: &str) -> Result<Vec<RssItem>, String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(text);
    reader.config_mut().trim_text(true);
    let mut items = Vec::new();
    let mut current: Option<RssItem> = None;
    // The element whose text is being read, inside an item.
    let mut field: Option<String> = None;
    let mut links: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let mut saw_root = false;
    loop {
        match reader.read_event() {
            Err(e) => return Err(format!("not a readable feed: {e}")),
            Ok(Event::Eof) => break,
            Ok(Event::DocType(_)) => return Err("a feed with a DOCTYPE is not read".into()),
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_lowercase();
                saw_root |= matches!(name.as_str(), "rss" | "feed" | "rdf");
                if matches!(name.as_str(), "item" | "entry") {
                    current = Some(RssItem::default());
                    links.clear();
                } else if current.is_some() {
                    if name == "link" {
                        links.push(link_of(&e));
                    }
                    field = Some(name);
                }
            }
            Ok(Event::Empty(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_lowercase();
                if current.is_some() && matches!(name.as_str(), "link" | "enclosure") {
                    let (href, kind, rel) = link_of(&e);
                    links.push((href, kind, rel.or_else(|| (name == "enclosure").then(|| "enclosure".to_string()))));
                }
            }
            Ok(Event::Text(t)) => {
                if let (Some(item), Some(f)) = (current.as_mut(), field.as_deref()) {
                    let text = t.unescape().map_err(|e| format!("not a readable feed: {e}"))?.trim().to_string();
                    take_text(item, f, text, &mut links);
                }
            }
            Ok(Event::CData(t)) => {
                if let (Some(item), Some(f)) = (current.as_mut(), field.as_deref()) {
                    let text = String::from_utf8_lossy(&t.into_inner()).trim().to_string();
                    take_text(item, f, text, &mut links);
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_lowercase();
                if matches!(name.as_str(), "item" | "entry") {
                    if let Some(mut item) = current.take() {
                        settle_links(&mut item, &links);
                        items.push(item);
                        if items.len() >= MAX_ITEMS {
                            break;
                        }
                    }
                }
                field = None;
            }
            Ok(_) => {}
        }
    }
    if !saw_root {
        return Err("not an RSS or Atom feed".into());
    }
    Ok(items)
}

/// A `<link>`/`<enclosure>`'s address, type and rel.
fn link_of(e: &quick_xml::events::BytesStart<'_>) -> (String, Option<String>, Option<String>) {
    let attr = |k: &str| e.try_get_attribute(k).ok().flatten().and_then(|a| a.unescape_value().ok()).map(|v| v.trim().to_string());
    (attr("href").or_else(|| attr("url")).unwrap_or_default(), attr("type"), attr("rel"))
}

fn take_text(item: &mut RssItem, field: &str, text: String, links: &mut Vec<(String, Option<String>, Option<String>)>) {
    if text.is_empty() {
        return;
    }
    match field {
        "title" if item.title.is_empty() => item.title = text.chars().take(1000).collect(),
        "guid" | "id" => item.guid = Some(text),
        // An RSS <link> holds its address as text.
        "link" => {
            if let Some(last) = links.last_mut().filter(|l| l.0.is_empty()) {
                last.0 = text;
            } else {
                links.push((text, None, None));
            }
        }
        "magneturi" => links.push((text, None, Some("magnet".into()))),
        "infohash" => item.info_hash = Some(text.to_lowercase()),
        _ => {}
    }
}

/// Sort the item's links: a magnet link, a `.torrent` file, or a page.
fn settle_links(item: &mut RssItem, links: &[(String, Option<String>, Option<String>)]) {
    let candidates = links.iter().map(|(href, kind, _)| (href.as_str(), kind.as_deref())).chain(item.guid.as_deref().map(|g| (g, None)));
    for (href, kind) in candidates {
        let lower = href.to_lowercase();
        if lower.starts_with("magnet:?") {
            item.magnet.get_or_insert_with(|| href.to_string());
        } else if lower.starts_with("http://") || lower.starts_with("https://") {
            let path_is_torrent = url::Url::parse(href).is_ok_and(|u| u.path().to_lowercase().ends_with(".torrent"));
            if kind.is_some_and(|k| k.eq_ignore_ascii_case("application/x-bittorrent")) || path_is_torrent {
                item.torrent_url.get_or_insert_with(|| href.to_string());
            } else if item.page.is_none() {
                item.page = Some(href.to_string());
            }
        }
    }
    if item.info_hash.is_none() {
        item.info_hash = item.magnet.as_deref().and_then(|m| voltget_torrent::MagnetLink::parse(m).ok()).map(|m| m.info_hash.to_hex());
    }
}

impl RssItem {
    pub fn kind(&self) -> RssItemKind {
        if self.magnet.is_some() {
            RssItemKind::Magnet
        } else if self.torrent_url.is_some() {
            RssItemKind::Torrent
        } else {
            RssItemKind::Page
        }
    }

    fn link(&self) -> &str {
        self.magnet.as_deref().or(self.torrent_url.as_deref()).or(self.page.as_deref()).unwrap_or_default()
    }
}

fn view(f: &RssFeed, lost: bool) -> RssFeedView {
    RssFeedView {
        id: f.id,
        name: f.name.clone(),
        display_url: f.display_url.clone(),
        secret: f.sealed_url.is_some(),
        lost,
        every_minutes: f.every_minutes,
        enabled: f.enabled,
        auto_download: f.auto_download,
        rules: f.rules.clone(),
        category: f.category.clone(),
        destination_dir: f.destination_dir.clone(),
        last_checked_unix: f.last_checked_unix,
        next_check_unix: f.next_check_unix,
        failures: f.failures,
        last_error: f.last_error.clone(),
    }
}

fn invalid(e: impl std::fmt::Display) -> CoreApiError {
    CoreApiError::InvalidRequest(e.to_string())
}

const LOST: &str = "this feed's address carried a secret (a passkey) that could not be opened here; give its address again";

/// Keep `url`: plain when nothing in it may be a secret, else sealed. `None`
/// when it should be sealed and cannot be (then it is not kept at all).
fn keep_url(url: &str) -> Option<(Option<String>, Option<String>)> {
    if voltget_torrent::share::carries_secret(url) {
        let sealed = crate::secret::seal(crate::secret::Purpose::FeedAddress, url.as_bytes()).ok()?;
        Some((None, Some(hex::encode(sealed))))
    } else {
        Some((Some(url.to_string()), None))
    }
}

fn open_url(f: &RssFeed) -> Option<String> {
    match (&f.url, &f.sealed_url) {
        (Some(u), _) => Some(u.clone()),
        (None, Some(s)) => crate::secret::open(crate::secret::Purpose::FeedAddress, &hex::decode(s).ok()?).ok().and_then(|b| String::from_utf8(b).ok()),
        (None, None) => None,
    }
}

impl CoreState {
    /// Every feed, as it may be shown.
    pub async fn rss_feeds(&self) -> Vec<RssFeedView> {
        let inner = self.inner.lock().await;
        inner.rss.feeds.iter().map(|f| view(f, open_url(f).is_none())).collect()
    }

    /// Add a feed. Its address is checked, and sealed when it may carry a
    /// secret; one that cannot be sealed is not added.
    pub async fn add_rss_feed(&self, input: RssFeedInput) -> ApiResult<u32> {
        check_input(&input, true).map_err(invalid)?;
        let url = input.url.trim().to_string();
        let (plain, sealed) = keep_url(&url).ok_or_else(|| CoreApiError::Store("the feed's address carries a secret that could not be kept safely; it was not added".into()))?;
        let id = {
            let mut inner = self.inner.lock().await;
            if inner.rss.feeds.len() >= MAX_FEEDS {
                return Err(invalid(RssError::TooMany));
            }
            let id = inner.rss.next_id();
            inner.rss.feeds.push(RssFeed {
                id,
                name: input.name.trim().to_string(),
                url: plain,
                sealed_url: sealed,
                display_url: voltget_torrent::share::masked(&url),
                every_minutes: input.every_minutes,
                enabled: input.enabled,
                auto_download: input.auto_download,
                rules: input.rules,
                category: input.category,
                destination_dir: input.destination_dir,
                etag: None,
                last_modified: None,
                last_checked_unix: None,
                next_check_unix: None,
                failures: 0,
                last_error: None,
                seen: Vec::new(),
            });
            id
        };
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(id)
    }

    /// Change a feed. An empty address keeps the one it has; a new address
    /// forgets what the old one's server said (its validators), never the
    /// items seen.
    pub async fn update_rss_feed(&self, id: u32, input: RssFeedInput) -> ApiResult<()> {
        check_input(&input, false).map_err(invalid)?;
        let url = input.url.trim().to_string();
        let kept = if url.is_empty() {
            None
        } else {
            Some(keep_url(&url).ok_or_else(|| CoreApiError::Store("the feed's address carries a secret that could not be kept safely; it was not changed".into()))?)
        };
        {
            let mut inner = self.inner.lock().await;
            let f = inner.rss.get_mut(id).ok_or_else(|| invalid(RssError::Unknown))?;
            if let Some((plain, sealed)) = kept {
                f.url = plain;
                f.sealed_url = sealed;
                f.display_url = voltget_torrent::share::masked(&url);
                f.etag = None;
                f.last_modified = None;
                f.failures = 0;
                f.last_error = None;
                f.next_check_unix = None;
            }
            f.name = input.name.trim().to_string();
            f.every_minutes = input.every_minutes;
            f.enabled = input.enabled;
            f.auto_download = input.auto_download;
            f.rules = input.rules;
            f.category = input.category;
            f.destination_dir = input.destination_dir;
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// Remove a feed. Downloads it added stay.
    pub async fn remove_rss_feed(&self, id: u32) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let before = inner.rss.feeds.len();
            inner.rss.feeds.retain(|f| f.id != id);
            if inner.rss.feeds.len() == before {
                return Err(invalid(RssError::Unknown));
            }
            inner.rss_items.remove(&id);
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(())
    }

    /// The items of a feed's last reading, each with the rule it matches and
    /// whether it was seen: what its rules would do. Empty before a reading.
    pub async fn rss_preview(&self, id: u32) -> ApiResult<Vec<RssItemView>> {
        let inner = self.inner.lock().await;
        let f = inner.rss.get(id).ok_or_else(|| invalid(RssError::Unknown))?;
        let seen: BTreeSet<&str> = f.seen.iter().map(String::as_str).collect();
        Ok(inner
            .rss_items
            .get(&id)
            .map(|items| {
                items
                    .iter()
                    .map(|item| RssItemView {
                        title: item.title.clone(),
                        kind: item.kind(),
                        display_link: voltget_torrent::share::masked(item.link()),
                        matched_rule: (item.kind() != RssItemKind::Page).then(|| f.rules.iter().find(|r| r.matches(&item.title)).map(|r| r.name.clone())).flatten(),
                        seen: item_keys(id, item).iter().any(|k| seen.contains(k.as_str())),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Add item `index` of a feed's last reading by hand, whatever its rules
    /// say (a page link is refused).
    pub async fn add_rss_item(&self, id: u32, index: usize) -> ApiResult<DownloadId> {
        let (item, feed_url, feed) = {
            let inner = self.inner.lock().await;
            let f = inner.rss.get(id).ok_or_else(|| invalid(RssError::Unknown))?;
            let item = inner.rss_items.get(&id).and_then(|i| i.get(index)).cloned().ok_or_else(|| invalid("that item is not in the feed's last reading"))?;
            (item, open_url(f).ok_or_else(|| invalid(LOST))?, f.clone())
        };
        let added = self.add_item(&feed, &feed_url, &item).await?;
        self.remember(id, &item_keys(id, &item)).await;
        self.persist().await?;
        Ok(added)
    }

    /// Look at the feeds that are due at `now` (the scheduler's tick).
    pub async fn rss_tick_at(&self, now: i64) {
        let due: Vec<u32> = {
            let inner = self.inner.lock().await;
            inner.rss.feeds.iter().filter(|f| f.enabled && f.next_check_unix.is_none_or(|n| n <= now) && !inner.rss_checking.contains(&f.id)).map(|f| f.id).collect()
        };
        for id in due {
            if let Err(e) = self.check_rss_feed_at(id, now).await {
                tracing::debug!(feed = id, error = %e, "a feed could not be looked at");
            }
        }
    }

    /// Look at a feed now.
    pub async fn check_rss_feed(&self, id: u32) -> ApiResult<RssCheck> {
        self.check_rss_feed_at(id, crate::unix_now() as i64).await
    }

    async fn check_rss_feed_at(&self, id: u32, now: i64) -> ApiResult<RssCheck> {
        let (feed, url) = {
            let mut inner = self.inner.lock().await;
            let f = inner.rss.get(id).cloned().ok_or_else(|| invalid(RssError::Unknown))?;
            if !inner.rss_checking.insert(id) {
                return Err(invalid("this feed is being looked at already"));
            }
            let url = open_url(&f);
            (f, url)
        };
        let result = match url {
            Some(url) => self.read_feed(&feed, &url, now).await,
            None => Err(FeedFailure::Other(invalid(LOST))),
        };
        self.inner.lock().await.rss_checking.remove(&id);
        if let Err(e) = &result {
            let retry_after = match e {
                FeedFailure::Throttled(s) => Some(*s),
                FeedFailure::Other(_) => None,
            };
            let message = match e {
                FeedFailure::Throttled(s) => format!("the server asked to wait {s} seconds"),
                FeedFailure::Other(e) => e.to_string(),
            };
            {
                let mut inner = self.inner.lock().await;
                if let Some(f) = inner.rss.get_mut(id) {
                    f.failures = f.failures.saturating_add(1);
                    f.last_checked_unix = Some(now);
                    f.next_check_unix = Some(now + backoff_secs(f.every_minutes, f.failures, retry_after));
                    // Cut to hosts: an address in an error may carry a passkey.
                    f.last_error = Some(voltget_core::redact::urls(&message));
                }
            }
            let _ = self.persist().await;
            self.emit(CoreEvent::ConfigurationChanged);
        }
        result.map_err(|e| match e {
            FeedFailure::Throttled(s) => CoreApiError::Engine(format!("the feed's server asked to wait {s} seconds")),
            FeedFailure::Other(e) => e,
        })
    }

    async fn read_feed(&self, feed: &RssFeed, url: &str, now: i64) -> Result<RssCheck, FeedFailure> {
        use voltget_core::net::fetch::IfChanged;
        let req = CreateDownloadRequest::new(url.to_string(), String::new());
        let sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
        let mut ctx = crate::request_context(&req, self.site_login_for(url).await, &sign_in)?;
        self.confine_to_typed_host(&mut ctx, &req).await;
        let got = self.fetch_document_if_changed(url, ctx, feed.etag.as_deref(), feed.last_modified.as_deref(), MAX_DOCUMENT).await?;
        let mut check = RssCheck::default();
        let (body, etag, last_modified) = match got {
            IfChanged::NotModified => {
                check.not_modified = true;
                self.feed_read(feed.id, now, None).await;
                return Ok(check);
            }
            IfChanged::Throttled(after) => return Err(FeedFailure::Throttled(after.map_or(0, |d| d.as_secs()))),
            IfChanged::Changed { fetched, etag, last_modified } => (fetched.body, etag, last_modified),
        };
        let text = String::from_utf8(body.to_vec()).map_err(|_| invalid("the feed is not UTF-8 text"))?;
        let items = parse_feed(&text).map_err(invalid)?;
        check.items = u32::try_from(items.len()).unwrap_or(u32::MAX);
        self.inner.lock().await.rss_items.insert(feed.id, items.clone());
        let seen: BTreeSet<String> = { self.inner.lock().await.rss.get(feed.id).map(|f| f.seen.iter().cloned().collect()).unwrap_or_default() };
        for item in &items {
            let keys = item_keys(feed.id, item);
            if keys.iter().any(|k| seen.contains(k)) {
                check.already_seen += 1;
                // Every key it has now is remembered too.
                self.remember(feed.id, &keys).await;
                continue;
            }
            let wanted = feed.auto_download && item.kind() != RssItemKind::Page && feed.rules.iter().any(|r| r.matches(&item.title));
            if wanted {
                match self.add_item(feed, url, item).await {
                    Ok(id) => check.added.push(id),
                    Err(e) => {
                        // Not remembered: tried again next time.
                        tracing::info!(feed = feed.id, error = %e, "a feed item could not be added");
                        continue;
                    }
                }
            }
            self.remember(feed.id, &keys).await;
        }
        self.feed_read(feed.id, now, Some((etag, last_modified))).await;
        Ok(check)
    }

    /// A reading that worked: no failures, the next look as usual.
    async fn feed_read(&self, id: u32, now: i64, validators: Option<(Option<String>, Option<String>)>) {
        {
            let mut inner = self.inner.lock().await;
            if let Some(f) = inner.rss.get_mut(id) {
                f.failures = 0;
                f.last_error = None;
                f.last_checked_unix = Some(now);
                f.next_check_unix = Some(now + i64::from(f.every_minutes) * 60);
                if let Some((etag, last_modified)) = validators {
                    f.etag = etag;
                    f.last_modified = last_modified;
                }
            }
        }
        let _ = self.persist().await;
        self.emit(CoreEvent::ConfigurationChanged);
    }

    async fn remember(&self, id: u32, keys: &[String]) {
        let mut inner = self.inner.lock().await;
        if let Some(f) = inner.rss.get_mut(id) {
            for k in keys {
                if !f.seen.contains(k) {
                    f.seen.push(k.clone());
                }
            }
            if f.seen.len() > MAX_SEEN {
                let cut = f.seen.len() - MAX_SEEN;
                f.seen.drain(..cut);
            }
        }
    }

    /// Add an item as a torrent download: a magnet link as it is; a
    /// `.torrent` fetched by VoltGet and added as its bytes (its address is
    /// not kept).
    async fn add_item(&self, feed: &RssFeed, feed_url: &str, item: &RssItem) -> ApiResult<DownloadId> {
        let dir = feed.destination_dir.clone();
        let mut req = if let Some(m) = &item.magnet {
            // A torrent, its metadata fetched from peers (the Core's magnet path).
            let mut r = CreateDownloadRequest::new(m.clone(), dir);
            r.torrent = Some(TorrentRequest { torrent_file: None, files: None });
            r
        } else if let Some(t) = &item.torrent_url {
            let probe = CreateDownloadRequest::new(t.clone(), String::new());
            // The feed's author chose this address: the Windows logon only at
            // a site the user listed (SEC-03).
            let mut sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
            sign_in.intranet = false;
            let mut ctx = crate::request_context(&probe, self.site_login_for(t).await, &sign_in)?;
            // The feed's own origin may be where the feed is (this computer,
            // when the user typed that); anywhere else, never a local address.
            let same_origin = |a: &str, b: &str| {
                let o = |s: &str| url::Url::parse(s).ok().map(|u| u.origin());
                o(a).is_some() && o(a) == o(b)
            };
            if same_origin(t, feed_url) {
                let feed_req = CreateDownloadRequest::new(feed_url.to_string(), String::new());
                self.confine_to_typed_host(&mut ctx, &feed_req).await;
            } else {
                ctx.local_destinations = voltget_core::net::context::LocalDestinations::Deny;
            }
            let bytes = self.fetch_document(t, ctx, MAX_TORRENT).await?;
            let info = voltget_torrent::TorrentInfo::from_bytes(&bytes).map_err(|e| invalid(format!("the feed's .torrent is not usable: {e}")))?;
            let mut r = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), dir);
            r.torrent = Some(TorrentRequest { torrent_file: Some(bytes.to_vec()), files: None });
            r
        } else {
            return Err(invalid("that item is not a torrent link"));
        };
        req.category = feed.category.clone();
        self.create_download(req).await
    }

    /// The whole body of `url` if it changed since `etag`/`last_modified`.
    pub(crate) async fn fetch_document_if_changed(
        &self,
        url: &str,
        ctx: voltget_core::net::context::RequestContext,
        etag: Option<&str>,
        last_modified: Option<&str>,
        max: u64,
    ) -> ApiResult<voltget_core::net::fetch::IfChanged> {
        let uri: http::Uri = url.parse().map_err(|_| CoreApiError::InvalidRequest("not a valid URL".into()))?;
        let mut client_cfg = self.config.session.client.clone();
        client_cfg.proxy = self.engine_proxy(url).await?;
        client_cfg.proxy_route = self.proxy_route().await;
        let adapters = self.select_interfaces(&crate::DownloadPolicy::default(), false).await.adapters;
        let tls = voltget_core::net::tls::client_config().map_err(|e| CoreApiError::Engine(e.to_string()))?;
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let limits = voltget_core::net::fetch::FetchLimits { max_bytes: max, idle: std::time::Duration::from_secs(20) };
        let mut last = CoreApiError::Engine("no usable network adapter is available".into());
        for a in adapters {
            let client = voltget_core::net::client::InterfaceClient::new(a, tls.clone(), client_cfg.clone(), counter.clone());
            let asked = voltget_core::net::fetch::fetch_if_changed(&client, &ctx, &uri, etag, last_modified, limits);
            match tokio::time::timeout(std::time::Duration::from_secs(30), asked).await {
                Ok(Ok(f)) => return Ok(f),
                Ok(Err(e)) => last = CoreApiError::Engine(voltget_core::redact::urls(&e.to_string())),
                Err(_) => last = CoreApiError::Engine("the server did not answer in time".into()),
            }
        }
        Err(last)
    }
}

/// Why a reading failed: the server asked to wait, or anything else.
enum FeedFailure {
    Throttled(u64),
    Other(CoreApiError),
}

impl From<CoreApiError> for FeedFailure {
    fn from(e: CoreApiError) -> Self {
        Self::Other(e)
    }
}

impl std::fmt::Display for FeedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Throttled(s) => write!(f, "the server asked to wait {s} seconds"),
            Self::Other(e) => e.fmt(f),
        }
    }
}

/// Where the Core keeps nothing of a feed's items (they are read again).
pub(crate) type ItemsByFeed = std::collections::BTreeMap<u32, Vec<RssItem>>;

#[cfg(test)]
mod tests {
    use super::*;

    const RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torrent="http://xmlns.ezrss.it/0.1/">
<channel><title>T</title>
<item><title>Ubuntu 26.04 Desktop</title><guid isPermaLink="false">ubuntu-2604</guid>
  <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=ubuntu</link></item>
<item><title><![CDATA[Debian 14 & netinst]]></title><link>https://example.org/news/debian</link>
  <enclosure url="https://tracker.example/download.php?id=7&amp;passkey=abcdef0123456789abcdef" type="application/x-bittorrent" length="1"/></item>
<item><title>A page only</title><link>https://example.org/page</link></item>
<item><title>Torznab</title><torrent:infoHash>89ABCDEF0123456789ABCDEF0123456789ABCDEF</torrent:infoHash>
  <torrent:magnetURI>magnet:?xt=urn:btih:89abcdef0123456789abcdef0123456789abcdef</torrent:magnetURI></item>
</channel></rss>"#;

    const ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title>A</title>
<entry><title>Fedora 44</title><id>urn:uuid:1</id><link rel="alternate" href="https://example.org/fedora"/>
  <link rel="enclosure" type="application/x-bittorrent" href="https://example.org/t/fedora-44.torrent"/></entry>
<entry><title>Arch</title><link href="https://example.org/arch.torrent"/></entry>
</feed>"#;

    #[test]
    fn rss_and_atom_items_are_read_and_their_links_sorted() {
        let items = parse_feed(RSS).unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].title, "Ubuntu 26.04 Desktop");
        assert_eq!((items[0].kind(), items[0].guid.as_deref()), (RssItemKind::Magnet, Some("ubuntu-2604")));
        assert_eq!(items[0].info_hash.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
        assert_eq!(items[1].title, "Debian 14 & netinst");
        assert_eq!(items[1].kind(), RssItemKind::Torrent);
        assert_eq!(items[1].torrent_url.as_deref(), Some("https://tracker.example/download.php?id=7&passkey=abcdef0123456789abcdef"));
        assert_eq!(items[2].kind(), RssItemKind::Page, "a page is never a torrent");
        assert_eq!(items[3].kind(), RssItemKind::Magnet);
        assert_eq!(items[3].info_hash.as_deref(), Some("89abcdef0123456789abcdef0123456789abcdef"));
        let atom = parse_feed(ATOM).unwrap();
        assert_eq!(atom.len(), 2);
        assert_eq!((atom[0].kind(), atom[0].torrent_url.as_deref()), (RssItemKind::Torrent, Some("https://example.org/t/fedora-44.torrent")));
        assert_eq!(atom[0].page.as_deref(), Some("https://example.org/fedora"));
        assert_eq!(atom[1].kind(), RssItemKind::Torrent, "a link to a .torrent path");
    }

    #[test]
    fn a_link_with_a_huge_attribute_list_is_read_in_linear_time() {
        // RUSTSEC-2026-0194: quick-xml's duplicate-attribute check is quadratic.
        // try_get_attribute skips it (quick-xml 0.37); this keeps any later
        // quick-xml from bringing it back into the feed reader.
        let junk: String = (0..60_000).map(|i| format!(" a{i}=\"\"")).collect();
        let feed = format!("<rss><channel><item><title>T</title><enclosure{junk} url=\"https://example.org/x.torrent\"/></item></channel></rss>");
        let started = std::time::Instant::now();
        let items = parse_feed(&feed).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(items[0].torrent_url.as_deref(), Some("https://example.org/x.torrent"));
        // The first of a repeated attribute counts, as before.
        let items = parse_feed(r#"<feed><entry><link href="https://example.org/a.torrent" href="https://example.org/b.torrent"/></entry></feed>"#).unwrap();
        assert_eq!(items[0].torrent_url.as_deref(), Some("https://example.org/a.torrent"));
    }

    #[test]
    fn a_doctype_or_something_else_is_not_read() {
        let bomb = "<?xml version=\"1.0\"?><!DOCTYPE rss [<!ENTITY a \"aaaa\">]><rss><channel><item><title>&a;</title></item></channel></rss>";
        assert!(parse_feed(bomb).unwrap_err().contains("DOCTYPE"));
        assert!(parse_feed("<html><body>hello</body></html>").is_err());
        assert!(parse_feed("not xml <<<").is_err());
    }

    #[test]
    fn an_item_is_known_by_every_key_it_has_and_none_is_kept_in_the_clear() {
        let items = parse_feed(RSS).unwrap();
        let keys = item_keys(1, &items[1]);
        assert_eq!(keys.len(), 2, "its link and its enclosure (no GUID, no hash)");
        assert!(keys.iter().all(|k| k.len() == 64 && !k.contains("passkey")), "hashes only");
        // The same item, its link written with a fragment: the same key.
        let mut again = items[0].clone();
        again.guid = None;
        again.magnet = Some(format!("{}#x", items[0].magnet.clone().unwrap()));
        assert!(item_keys(1, &again).iter().any(|k| item_keys(1, &items[0]).contains(k)), "by its info hash and link");
    }

    #[test]
    fn a_rule_wants_every_word_and_none_of_the_others_and_a_failing_feed_waits_longer() {
        let r = RssRule { name: "u".into(), contains: vec!["ubuntu".into(), "desktop".into()], excludes: vec!["beta".into()], enabled: true };
        assert!(r.matches("Ubuntu 26.04 DESKTOP"));
        assert!(!r.matches("Ubuntu 26.04 Server"));
        assert!(!r.matches("Ubuntu 26.04 Desktop Beta"));
        assert!(!RssRule { enabled: false, ..r }.matches("Ubuntu Desktop"));
        assert_eq!(backoff_secs(30, 1, None), 3600);
        assert_eq!(backoff_secs(30, 2, None), 7200);
        assert_eq!(backoff_secs(30, 30, None), 86_400, "at most a day");
        assert_eq!(backoff_secs(30, 1, Some(10_000)), 10_000, "or as long as the server asked");
        assert_eq!(backoff_secs(30, 1, Some(999_999)), 86_400);
    }
}
