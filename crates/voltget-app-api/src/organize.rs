// SPDX-License-Identifier: AGPL-3.0-only
//! Organising downloads beyond categories: tags, saved filters, search,
//! grouping, and telling duplicates apart. See `docs/ORGANIZATION.md`.
//!
//! Tags are free text on each download, compared without case; the tag list
//! only adds a colour and a description to a name, and a tag need not be in
//! it. Nothing here moves or deletes a file: duplicate detection classifies,
//! and the user decides.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::DownloadState;

pub const MAX_TAG_LEN: usize = 40;
pub const MAX_TAGS_PER_DOWNLOAD: usize = 32;
pub const MAX_TAGS: usize = 1000;
pub const MAX_FILTERS: usize = 200;

/// A tag's comparison key: trimmed, lower-cased.
pub fn tag_key(tag: &str) -> String {
    tag.trim().to_lowercase()
}

/// A tag as it is stored: trimmed, inner runs of spaces collapsed, at most
/// [`MAX_TAG_LEN`] characters, no control characters. `None` when nothing
/// is left.
pub fn clean_tag(tag: &str) -> Option<String> {
    let words: Vec<&str> = tag.split_whitespace().collect();
    let joined: String = words.join(" ").chars().filter(|c| !c.is_control()).take(MAX_TAG_LEN).collect();
    let joined = joined.trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

/// Add `add` to `tags`, and take `remove` out, without case duplicates.
pub fn edit_tags(tags: &mut Vec<String>, add: &[String], remove: &[String]) -> Result<(), String> {
    let gone: BTreeSet<String> = remove.iter().map(|t| tag_key(t)).collect();
    tags.retain(|t| !gone.contains(&tag_key(t)));
    for t in add {
        let Some(t) = clean_tag(t) else { continue };
        if !tags.iter().any(|x| tag_key(x) == tag_key(&t)) {
            tags.push(t);
        }
    }
    if tags.len() > MAX_TAGS_PER_DOWNLOAD {
        return Err(format!("at most {MAX_TAGS_PER_DOWNLOAD} tags on one download"));
    }
    Ok(())
}

/// A tag's look, in the tag list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagInfo {
    pub name: String,
    /// `#rrggbb`, or none for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// A named search the user keeps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedFilter {
    pub id: u32,
    pub name: String,
    pub query: SearchQuery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<GroupBy>,
}

/// Tags, their looks and the saved filters, persisted with the store.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Organization {
    #[serde(default)]
    pub tags: Vec<TagInfo>,
    #[serde(default)]
    pub filters: Vec<SavedFilter>,
    #[serde(default)]
    next_filter: u32,
}

impl Organization {
    pub fn set_tag_info(&mut self, info: TagInfo) -> Result<(), String> {
        let name = clean_tag(&info.name).ok_or("a tag needs a name")?;
        if let Some(c) = &info.color {
            let ok = c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit());
            if !ok {
                return Err("a colour is written #rrggbb".into());
            }
        }
        let description: String = info.description.chars().filter(|c| !c.is_control()).take(200).collect();
        let info = TagInfo { name, color: info.color, description };
        match self.tags.iter_mut().find(|t| tag_key(&t.name) == tag_key(&info.name)) {
            Some(t) => *t = info,
            None => {
                if self.tags.len() >= MAX_TAGS {
                    return Err(format!("at most {MAX_TAGS} tags in the list"));
                }
                self.tags.push(info);
            }
        }
        Ok(())
    }

    pub fn remove_tag_info(&mut self, name: &str) {
        self.tags.retain(|t| tag_key(&t.name) != tag_key(name));
    }

    pub fn save_filter(&mut self, id: Option<u32>, name: &str, query: SearchQuery, group_by: Option<GroupBy>) -> Result<u32, String> {
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(80).collect();
        if name.is_empty() {
            return Err("a saved filter needs a name".into());
        }
        let query = query.validated()?;
        match id {
            Some(id) => {
                let f = self.filters.iter_mut().find(|f| f.id == id).ok_or("there is no such saved filter")?;
                f.name = name;
                f.query = query;
                f.group_by = group_by;
                Ok(id)
            }
            None => {
                if self.filters.len() >= MAX_FILTERS {
                    return Err(format!("at most {MAX_FILTERS} saved filters"));
                }
                self.next_filter = self.next_filter.max(self.filters.iter().map(|f| f.id).max().unwrap_or(0)) + 1;
                let id = self.next_filter;
                self.filters.push(SavedFilter { id, name, query, group_by });
                Ok(id)
            }
        }
    }

    pub fn remove_filter(&mut self, id: u32) {
        self.filters.retain(|f| f.id != id);
    }

    /// Read from disk: bad entries dropped, not trusted.
    pub fn repaired(mut self) -> Self {
        let mut seen = BTreeSet::new();
        self.tags.retain(|t| clean_tag(&t.name).is_some() && seen.insert(tag_key(&t.name)));
        self.tags.truncate(MAX_TAGS);
        let mut ids = BTreeSet::new();
        self.filters.retain(|f| !f.name.trim().is_empty() && ids.insert(f.id) && f.query.clone().validated().is_ok());
        self.filters.truncate(MAX_FILTERS);
        self.next_filter = self.next_filter.max(self.filters.iter().map(|f| f.id).max().unwrap_or(0));
        self
    }
}

/// Which kind of transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferKind {
    Http,
    Ftp,
    Media,
    Torrent,
    Debrid,
}

/// A search. Every field that is set must hold.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Words that must each appear in the name, the address's host, the
    /// category or a tag. Case ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The host is this domain or below it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<DownloadState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<TransferKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Every one of these tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Created at or after / before, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_from: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_to: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

impl SearchQuery {
    pub fn validated(mut self) -> Result<Self, String> {
        self.text = self.text.map(|t| t.trim().chars().take(200).collect::<String>()).filter(|t| !t.is_empty());
        self.domain = self.domain.map(|d| d.trim().trim_start_matches("*.").to_lowercase()).filter(|d| !d.is_empty());
        if self.domain.as_deref().is_some_and(|d| d.contains(['/', ':', ' '])) {
            return Err("a domain is a host name such as example.com".into());
        }
        if self.tags.len() > MAX_TAGS_PER_DOWNLOAD {
            return Err("too many tags in one search".into());
        }
        if let (Some(a), Some(b)) = (self.min_bytes, self.max_bytes) {
            if a > b {
                return Err("the smallest size is larger than the largest".into());
            }
        }
        Ok(self)
    }
}

/// What a download looks like to search, grouping and duplicate checks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemFacts {
    pub id: u64,
    pub name: String,
    pub url: String,
    pub host: Option<String>,
    pub state: Option<DownloadState>,
    pub kind: Option<TransferKind>,
    pub category: String,
    pub tags: Vec<String>,
    pub created_unix: u64,
    pub size: Option<u64>,
    /// The destination folder, for "the same request".
    pub folder: String,
    /// SHA-256 of the finished file, when VoltGet hashed it.
    pub sha256: Option<String>,
    /// The origin's validator when it was fetched (a strong ETag, say).
    pub validator: Option<String>,
}

pub fn matches(q: &SearchQuery, f: &ItemFacts) -> bool {
    if let Some(text) = &q.text {
        let hay = format!("{}\n{}\n{}\n{}", f.name, f.host.as_deref().unwrap_or(""), f.category, f.tags.join("\n")).to_lowercase();
        if !text.to_lowercase().split_whitespace().all(|w| hay.contains(w)) {
            return false;
        }
    }
    if let Some(d) = &q.domain {
        if !f.host.as_deref().is_some_and(|h| h == d || h.ends_with(&format!(".{d}"))) {
            return false;
        }
    }
    if !q.states.is_empty() && !f.state.is_some_and(|s| q.states.contains(&s)) {
        return false;
    }
    if !q.kinds.is_empty() && !f.kind.is_some_and(|k| q.kinds.contains(&k)) {
        return false;
    }
    if q.category.as_deref().is_some_and(|c| !c.eq_ignore_ascii_case(&f.category)) {
        return false;
    }
    let have: BTreeSet<String> = f.tags.iter().map(|t| tag_key(t)).collect();
    if !q.tags.iter().all(|t| have.contains(&tag_key(t))) {
        return false;
    }
    if q.created_from.is_some_and(|from| f.created_unix < from) || q.created_to.is_some_and(|to| f.created_unix >= to) {
        return false;
    }
    if q.min_bytes.is_some() || q.max_bytes.is_some() {
        let Some(size) = f.size else { return false };
        if q.min_bytes.is_some_and(|m| size < m) || q.max_bytes.is_some_and(|m| size > m) {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    Domain,
    /// The day it was added (local time is the UI's business; this is UTC).
    Day,
    Month,
    Category,
    Kind,
    State,
    /// One group per tag; a download with several tags is in several.
    Tag,
}

/// The groups a download belongs to under `by`.
pub fn group_keys(by: GroupBy, f: &ItemFacts) -> Vec<String> {
    let day = || chrono::DateTime::from_timestamp(f.created_unix as i64, 0).unwrap_or_default();
    match by {
        GroupBy::Domain => vec![f.host.clone().unwrap_or_default()],
        GroupBy::Day => vec![day().format("%Y-%m-%d").to_string()],
        GroupBy::Month => vec![day().format("%Y-%m").to_string()],
        GroupBy::Category => vec![f.category.clone()],
        GroupBy::Kind => vec![f.kind.map(|k| format!("{k:?}").to_lowercase()).unwrap_or_default()],
        GroupBy::State => vec![f.state.map(|s| format!("{s:?}").to_lowercase()).unwrap_or_default()],
        GroupBy::Tag => {
            if f.tags.is_empty() {
                vec![String::new()]
            } else {
                f.tags.clone()
            }
        }
    }
}

/// `ids` grouped: key → ids, keys sorted.
pub fn group<'a>(by: GroupBy, items: impl IntoIterator<Item = &'a ItemFacts>) -> BTreeMap<String, Vec<u64>> {
    let mut out: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for f in items {
        for k in group_keys(by, f) {
            out.entry(k).or_default().push(f.id);
        }
    }
    out
}

/// How an existing download relates to a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateKind {
    /// Its finished file has the same SHA-256.
    ExactVerifiedDuplicate,
    /// The same address, and nothing known says the file has changed: the
    /// same request made again.
    SameRequest,
    /// The same address, not finished yet: resuming it is usually better.
    UnfinishedCounterpart,
    /// The same address, finished, but what the server now says differs
    /// (size or validator): a newer version.
    DifferentVersion,
    /// The same name and the same size, from another address.
    LikelySameContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateMatch {
    pub id: u64,
    pub kind: DuplicateKind,
}

/// Everything in `existing` that is a duplicate of `candidate`, strongest
/// relation first; each existing download at most once.
pub fn duplicates<'a>(candidate: &ItemFacts, existing: impl IntoIterator<Item = &'a ItemFacts>) -> Vec<DuplicateMatch> {
    let key = crate::batch::dedupe_key(&candidate.url);
    let mut out: Vec<DuplicateMatch> = Vec::new();
    for e in existing {
        if e.id == candidate.id {
            continue;
        }
        let same_url = crate::batch::dedupe_key(&e.url) == key;
        let completed = e.state == Some(DownloadState::Completed);
        let kind = if candidate.sha256.is_some() && e.sha256.is_some() && candidate.sha256.as_deref().map(str::to_lowercase) == e.sha256.as_deref().map(str::to_lowercase) {
            Some(DuplicateKind::ExactVerifiedDuplicate)
        } else if same_url && !completed && e.state != Some(DownloadState::Cancelled) {
            Some(DuplicateKind::UnfinishedCounterpart)
        } else if same_url && completed && differs(candidate, e) {
            Some(DuplicateKind::DifferentVersion)
        } else if same_url {
            Some(DuplicateKind::SameRequest)
        } else if !candidate.name.is_empty() && e.name.eq_ignore_ascii_case(&candidate.name) && candidate.size.is_some() && candidate.size == e.size {
            Some(DuplicateKind::LikelySameContent)
        } else {
            None
        };
        if let Some(kind) = kind {
            out.push(DuplicateMatch { id: e.id, kind });
        }
    }
    out.sort_by_key(|m| (m.kind, m.id));
    out
}

/// What the server says now differs from what was fetched then. Unknown on
/// either side is not a difference.
fn differs(now: &ItemFacts, then: &ItemFacts) -> bool {
    let size = matches!((now.size, then.size), (Some(a), Some(b)) if a != b);
    let validator = matches!((&now.validator, &then.validator), (Some(a), Some(b)) if a != b);
    size || validator
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, url: &str, name: &str) -> ItemFacts {
        ItemFacts {
            id,
            name: name.into(),
            url: url.into(),
            host: crate::rules::host_of(url),
            state: Some(DownloadState::Completed),
            kind: Some(TransferKind::Http),
            category: "Other".into(),
            folder: "D:\\Downloads".into(),
            created_unix: 1_758_800_000,
            ..Default::default()
        }
    }

    #[test]
    fn tags_are_cleaned_and_never_doubled() {
        let mut tags = vec!["Work".to_string()];
        edit_tags(&mut tags, &["  work ".into(), "big   files".into(), "".into()], &[]).unwrap();
        assert_eq!(tags, vec!["Work".to_string(), "big files".to_string()]);
        edit_tags(&mut tags, &[], &["WORK".into()]).unwrap();
        assert_eq!(tags, vec!["big files".to_string()]);
        let many: Vec<String> = (0..40).map(|i| format!("t{i}")).collect();
        assert!(edit_tags(&mut tags, &many, &[]).is_err());
        assert_eq!(clean_tag(&"x".repeat(100)).unwrap().len(), MAX_TAG_LEN);
    }

    #[test]
    fn search_needs_every_part() {
        let mut a = item(1, "https://dl.example.com/reports/q3.pdf", "q3.pdf");
        a.tags = vec!["Work".into()];
        a.size = Some(5_000);
        let b = item(2, "https://cdn.other.net/film.mkv", "film.mkv");
        let q = |q: SearchQuery| [&a, &b].iter().filter(|f| matches(&q, f)).map(|f| f.id).collect::<Vec<_>>();
        assert_eq!(q(SearchQuery { text: Some("Q3 example".into()), ..Default::default() }), vec![1]);
        assert_eq!(q(SearchQuery { domain: Some("example.com".into()), ..Default::default() }), vec![1]);
        assert_eq!(q(SearchQuery { tags: vec!["work".into()], ..Default::default() }), vec![1]);
        assert_eq!(q(SearchQuery { min_bytes: Some(1), ..Default::default() }), vec![1], "an unknown size never matches a size bound");
        assert_eq!(q(SearchQuery::default()), vec![1, 2]);
    }

    #[test]
    fn grouping_by_tag_puts_a_download_in_each_of_its_tags() {
        let mut a = item(1, "https://a/x", "x");
        a.tags = vec!["one".into(), "two".into()];
        let b = item(2, "https://b/y", "y");
        let g = group(GroupBy::Tag, [&a, &b]);
        assert_eq!(g["one"], vec![1]);
        assert_eq!(g["two"], vec![1]);
        assert_eq!(g[""], vec![2]);
        assert_eq!(group(GroupBy::Domain, [&a, &b]).len(), 2);
        assert_eq!(group(GroupBy::Month, [&a, &b]).keys().next().unwrap(), "2025-09");
    }

    #[test]
    fn duplicates_are_told_apart_by_how_they_relate() {
        let mut done = item(1, "https://example.com/setup.exe#x", "setup.exe");
        done.size = Some(100);
        done.validator = Some("\"v1\"".into());
        done.sha256 = Some("AA".into());
        let mut running = item(2, "https://user@example.com/setup.exe", "setup.exe");
        running.state = Some(DownloadState::Downloading);
        let mut elsewhere = item(3, "https://mirror.net/setup.exe", "setup.exe");
        elsewhere.size = Some(100);
        let mut verified = item(4, "https://other.org/renamed.bin", "renamed.bin");
        verified.sha256 = Some("aa".into());

        let mut new = item(9, "https://EXAMPLE.com/setup.exe", "setup.exe");
        new.state = None;
        new.size = Some(100);
        new.sha256 = Some("aA".into());
        let found = duplicates(&new, [&done, &running, &elsewhere, &verified]);
        assert_eq!(
            found,
            vec![
                DuplicateMatch { id: 1, kind: DuplicateKind::ExactVerifiedDuplicate },
                DuplicateMatch { id: 4, kind: DuplicateKind::ExactVerifiedDuplicate },
                DuplicateMatch { id: 2, kind: DuplicateKind::UnfinishedCounterpart },
                DuplicateMatch { id: 3, kind: DuplicateKind::LikelySameContent },
            ]
        );

        // Without a checksum: the same address, a new size, is a new version.
        let mut newer = item(9, "https://example.com/setup.exe", "setup.exe");
        newer.size = Some(200);
        assert_eq!(duplicates(&newer, [&done])[0].kind, DuplicateKind::DifferentVersion);
        // Same address, nothing known that differs: the same request.
        let same = item(9, "https://example.com/setup.exe", "setup.exe");
        assert_eq!(duplicates(&same, [&done])[0].kind, DuplicateKind::SameRequest);
        // A name alone is not enough.
        let mut other = item(9, "https://x.org/setup.exe", "setup.exe");
        other.size = None;
        assert!(duplicates(&other, [&elsewhere]).is_empty());
    }

    #[test]
    fn saved_filters_and_the_tag_list_are_validated_and_repaired() {
        let mut o = Organization::default();
        let id = o.save_filter(None, "Big work files", SearchQuery { tags: vec!["work".into()], min_bytes: Some(1 << 30), ..Default::default() }, Some(GroupBy::Domain)).unwrap();
        assert!(o.save_filter(None, " ", SearchQuery::default(), None).is_err());
        assert!(o.save_filter(None, "bad", SearchQuery { min_bytes: Some(2), max_bytes: Some(1), ..Default::default() }, None).is_err());
        o.save_filter(Some(id), "Renamed", SearchQuery::default(), None).unwrap();
        assert_eq!(o.filters[0].name, "Renamed");
        assert!(o.set_tag_info(TagInfo { name: "work".into(), color: Some("red".into()), description: String::new() }).is_err());
        o.set_tag_info(TagInfo { name: "work".into(), color: Some("#aa0000".into()), description: "day job".into() }).unwrap();
        o.set_tag_info(TagInfo { name: "WORK".into(), color: None, description: String::new() }).unwrap();
        assert_eq!(o.tags.len(), 1);
        let mut raw = serde_json::to_value(&o).unwrap();
        raw["tags"].as_array_mut().unwrap().push(serde_json::json!({ "name": "   " }));
        let first = raw["filters"][0].clone();
        raw["filters"].as_array_mut().unwrap().push(first);
        let o: Organization = serde_json::from_value(raw).unwrap();
        let o = o.repaired();
        assert_eq!((o.tags.len(), o.filters.len()), (1, 1));
    }
}
